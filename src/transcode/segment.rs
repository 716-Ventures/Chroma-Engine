use std::{
    cell::RefCell,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
mod audio_pipeline;
mod metrics;
use audio_pipeline::AudioPipeline;
use metrics::{StageCounters, StageTimer};

use super::scaler::constrained_h264_format;
#[cfg(test)]
use super::scaler::scale_bgra;
use super::scaler::{BgraScaler, constrained_h264_format_with_bounds};
use crate::{
    codec::ac3::{parse_ac3_specific_box, parse_eac3_specific_box},
    container::{
        ContainerKind,
        matroska::{MatroskaTrack, MatroskaTrackKind},
        mp4::{
            Mp4Track, Mp4TrackKind, parse_basic_metadata as parse_mp4_metadata,
            parse_chunk_plan as parse_mp4_chunk_plan, parse_codec_config as parse_mp4_codec_config,
            parse_packet_track as parse_mp4_packet_track,
        },
        sniff_container,
    },
    fmp4::{
        Fmp4SampleEntry, Fmp4Track, Fmp4TrackKind, fragment_track_from_chunk_samples,
        fragment_track_from_encoded_audio_frames, fragment_track_from_encoded_video_frames,
    },
    output::publish_bytes,
    packet::{
        ChunkPlan, ChunkSample, ExtractedChunk, NativeChunk, PacketRange, PacketRef, TimeDelta,
        TimePoint, TimeScale, packet_samples_for_range,
    },
    source::{MappedMediaFile, PacketSource},
    transcode::{
        AudioDecodeCodec, BgraDecoderSession, H264EncoderSession, RawVideoFormat, RawVideoFrameRef,
        RawVideoPixelFormat, VideoCodec, build_audio_decode_input, build_video_decode_input,
        decode_dts_to_interleaved_i16, decode_opus_to_interleaved_i16,
        decode_truehd_to_interleaved_i16, encode_aac_from_interleaved_i16,
    },
};

const VIDEO_TRACK_ID: u32 = 1;
const AUDIO_TRACK_ID: u32 = 2;
const DEFAULT_VIDEO_BITRATE: u32 = 16_000_000;
const DEFAULT_AUDIO_BITRATE: u32 = 384_000;
const DEFAULT_SEGMENT_MS: u64 = 4_000;
const VIDEO_DECODE_BATCH_PACKETS: usize = 16;
#[cfg(test)]
const VIDEO_DECODE_BATCH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
/// Options for native MP4/MOV or Matroska/WebM-to-fMP4 HLS transcoding.
pub struct NativeFmp4TranscodeOptions {
    /// Source video track id, such as `v0`.
    pub video_track_id: Option<String>,
    /// Source audio track id, such as `a0`.
    pub audio_track_id: Option<String>,
    /// Target chunk duration used by packet extraction.
    pub segment_ms: u64,
    /// Target H.264 bitrate, capped further when source fragments need a lower
    /// rate to fit the configured retained-output budget.
    pub video_bitrate: u32,
    /// Maximum output dimensions; absent limits retain the legacy 1080p cap.
    pub max_width: Option<u32>,
    /// Maximum output height; absent limits retain the legacy 1080p cap.
    pub max_height: Option<u32>,
    /// Target bitrate for transcoded audio.
    pub audio_bitrate: u32,
    /// Preserve all source video samples for aligned HLS renditions.
    pub preserve_frames: bool,
    /// Output video path.
    pub video_mode: NativeFmp4VideoMode,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
/// Native fMP4 video output mode.
pub enum NativeFmp4VideoMode {
    /// Packet-copy source video into fMP4.
    Copy,
    /// Decode source video and encode browser-oriented H.264.
    H264,
    /// Convert compatible HDR HEVC to BT.709 SDR H.264 using VideoToolbox.
    H264Sdr,
}

impl NativeFmp4VideoMode {
    fn encodes_video(self) -> bool {
        self != Self::Copy
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
/// Summary emitted after writing a native transcode init segment.
pub struct NativeFmp4TranscodeInitOutput {
    /// Output path written by the engine.
    pub output: String,
    /// Selected source video track id.
    pub video_track_id: String,
    /// Selected source audio track id.
    pub audio_track_id: String,
    /// Init segment byte count.
    pub byte_count: u64,
    /// Encoded or copied output video codec.
    pub video_codec: String,
    /// Encoded output audio codec.
    pub audio_codec: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
/// Summary emitted after writing a native transcode media segment.
pub struct NativeFmp4TranscodeSegmentOutput {
    /// Output path written by the engine.
    pub output: String,
    /// Segment index.
    pub index: u32,
    /// Selected source video track id.
    pub video_track_id: String,
    /// Selected source audio track id.
    pub audio_track_id: String,
    /// Media segment byte count.
    pub byte_count: u64,
    /// Decoded video frame count.
    pub decoded_video_frames: usize,
    /// Output video sample count.
    pub video_sample_count: usize,
    /// Encoded video frame count. Deprecated for packet-copy output; use `video_sample_count`.
    pub encoded_video_frames: usize,
    /// Encoded audio frame count.
    pub encoded_audio_frames: usize,
    /// Encoded or copied output audio codec.
    pub audio_codec: String,
    /// First video timestamp in milliseconds.
    pub first_video_pts_ms: Option<u64>,
    /// First audio timestamp in milliseconds.
    pub first_audio_pts_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
/// Summary emitted after writing native transcode startup assets.
pub struct NativeFmp4TranscodeStartOutput {
    /// First video presentation timestamp, including the first segment in a window.
    pub first_video_pts_ms: Option<u64>,
    /// First audio presentation timestamp, including the first segment in a window.
    pub first_audio_pts_ms: Option<u64>,
    /// RFC 6381 AVC codec identifier derived from the emitted decoder configuration.
    pub avc_codec_string: Option<String>,
    /// Emitted AVC sample entry width.
    pub video_width: Option<u16>,
    /// Emitted AVC sample entry height.
    pub video_height: Option<u16>,
    /// Init segment path written by the engine.
    pub init_output: String,
    /// Media segment path written by the engine.
    pub segment_output: String,
    /// Segment index.
    pub index: u32,
    /// Selected source video track id.
    pub video_track_id: String,
    /// Selected source audio track id.
    pub audio_track_id: String,
    /// Init segment byte count.
    pub init_byte_count: u64,
    /// Media segment byte count.
    pub segment_byte_count: u64,
    /// Decoded video frame count.
    pub decoded_video_frames: usize,
    /// Output video sample count.
    pub video_sample_count: usize,
    /// Encoded video frame count. Deprecated for packet-copy output; use `video_sample_count`.
    pub encoded_video_frames: usize,
    /// Encoded audio frame count.
    pub encoded_audio_frames: usize,
    /// Encoded or copied output audio codec.
    pub audio_codec: String,
}

/// Immutable segment plan exposed by a retained native fMP4 transcode session.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeFmp4TranscodePlan {
    /// Selected source video track id.
    pub video_track_id: String,
    /// Selected source audio track id.
    pub audio_track_id: String,
    /// Planned video operation.
    pub video_mode: NativeFmp4VideoMode,
    /// Keyframe-aligned output segment windows.
    pub chunks: ChunkPlan,
}

/// Lifecycle counters for a retained native fMP4 transcode session.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeFmp4TranscodeSessionStats {
    /// Positional index/payload bytes read after the initial metadata pass.
    pub source_bytes_read: u64,
    /// Positional index/payload read operations after the metadata pass.
    pub source_read_operations: u64,
    /// Local clusters scanned for requested packet windows.
    pub clusters_visited: u64,
    /// Session open, metadata, index and codec initialization microseconds.
    pub open_micros: u64,
    /// Cumulative packet indexing and payload-read microseconds.
    pub read_micros: u64,
    /// Cumulative video copy or decode/scale/encode microseconds.
    pub video_micros: u64,
    /// Cumulative audio copy or decode/encode microseconds.
    pub audio_micros: u64,
    /// Cumulative fragment assembly and validation microseconds.
    pub mux_micros: u64,
    /// Cumulative atomic output-publication microseconds.
    pub publish_micros: u64,
    /// Selected video decoder, or copy.
    pub decoder_backend: &'static str,
    /// Selected video encoder, or copy.
    pub encoder_backend: &'static str,
    /// Source snapshots created by this session.
    pub source_opens: u64,
    /// Track-selection and cue-plan passes completed at session open.
    pub index_parses: u64,
    /// Segment transcode requests served by this session.
    pub segment_requests: u64,
    /// Source identity validations performed before transcoding.
    pub source_validations: u64,
    /// Native video decoder sessions created, including discontinuity resets.
    pub video_decoder_sessions_created: u64,
    /// Native video encoder sessions created, including discontinuity resets.
    pub video_encoder_sessions_created: u64,
    /// Sequential segment requests that reused both native video sessions.
    pub codec_session_reuses: u64,
    /// Discontinuous requests that required fresh native video sessions.
    pub codec_session_resets: u64,
}

/// Stateful modern-container-to-fMP4 session retaining owned metadata and a
/// validated source handle. Payloads are bounded positional reads, not mappings.
#[derive(Debug)]
pub struct NativeFmp4TranscodeSession {
    metrics: StageCounters,
    validated_caches: RefCell<std::collections::HashSet<std::path::PathBuf>>,
    audio_pipeline: RefCell<Option<AudioPipeline>>,
    source: MappedMediaFile,
    options: NativeFmp4TranscodeOptions,
    prepared: PreparedTranscode,
    codec_pipeline: RefCell<Option<NativeVideoCodecPipeline>>,
    segment_requests: AtomicU64,
    source_validations: AtomicU64,
    control: crate::WorkControl,
}

impl NativeFmp4TranscodeSession {
    /// Opens and validates a reusable transcode session.
    pub fn open(input: &Path, options: NativeFmp4TranscodeOptions) -> Result<Self> {
        Self::open_with_control(input, options, crate::WorkControl::default())
    }

    /// Opens a session sharing the host's cancellation/deadline control.
    pub fn open_with_control(
        input: &Path,
        options: NativeFmp4TranscodeOptions,
        control: crate::WorkControl,
    ) -> Result<Self> {
        Self::open_with_runtime(input, options, control, crate::EngineRuntime::global()?)
    }

    /// Opens a session in the host's shared admission pool.
    pub fn open_with_runtime(
        input: &Path,
        options: NativeFmp4TranscodeOptions,
        control: crate::WorkControl,
        runtime: std::sync::Arc<crate::EngineRuntime>,
    ) -> Result<Self> {
        options.validate()?;
        let metrics = StageCounters::default();
        let timer = StageTimer::new(&metrics.open);
        control.check()?;
        let source = MappedMediaFile::open_with_context(input, runtime, control.clone())?;
        let prepared = match sniff_container(source.as_ref()) {
            ContainerKind::Mp4 | ContainerKind::Mov => prepare_mp4_transcode(&source, &options)?,
            ContainerKind::Matroska | ContainerKind::Webm => {
                prepare_matroska_transcode(&source, &options)?
            }
            ContainerKind::Unknown => bail!(
                "native fMP4 transcode supports only modern MP4/MOV and Matroska/WebM sources"
            ),
        };
        control.check()?;
        let codec_pipeline = match options.video_mode {
            NativeFmp4VideoMode::Copy => None,
            NativeFmp4VideoMode::H264 | NativeFmp4VideoMode::H264Sdr => {
                Some(NativeVideoCodecPipeline::new_with_policy(
                    &prepared,
                    &options,
                    source.policy().clone(),
                )?)
            }
        };
        drop(timer);
        Ok(Self {
            metrics,
            validated_caches: RefCell::default(),
            audio_pipeline: RefCell::new(AudioPipeline::new(&prepared.audio_track)?),
            source,
            options,
            prepared,
            codec_pipeline: RefCell::new(codec_pipeline),
            segment_requests: AtomicU64::new(0),
            source_validations: AtomicU64::new(0),
            control,
        })
    }

    /// Returns measured session lifecycle counters.
    pub fn stats(&self) -> NativeFmp4TranscodeSessionStats {
        let codec_pipeline = self.codec_pipeline.borrow();
        let codec_stats = codec_pipeline
            .as_ref()
            .map(NativeVideoCodecPipeline::stats)
            .unwrap_or_default();
        NativeFmp4TranscodeSessionStats {
            source_bytes_read: self.source.io_stats().0,
            source_read_operations: self.source.io_stats().1,
            clusters_visited: self.source.io_stats().2,
            open_micros: self.metrics.open.load(Ordering::Relaxed),
            read_micros: self.metrics.read.load(Ordering::Relaxed),
            video_micros: self.metrics.video.load(Ordering::Relaxed),
            audio_micros: self.metrics.audio.load(Ordering::Relaxed),
            mux_micros: self.metrics.mux.load(Ordering::Relaxed),
            publish_micros: self.metrics.publish.load(Ordering::Relaxed),
            decoder_backend: codec_pipeline
                .as_ref()
                .map(|pipeline| pipeline.decoder.backend_name())
                .unwrap_or("copy"),
            encoder_backend: codec_pipeline
                .as_ref()
                .map(|pipeline| pipeline.encoder.backend_name())
                .unwrap_or("copy"),
            source_opens: 1,
            index_parses: 1,
            segment_requests: self.segment_requests.load(Ordering::Relaxed),
            source_validations: self.source_validations.load(Ordering::Relaxed),
            video_decoder_sessions_created: codec_stats.decoder_sessions_created,
            video_encoder_sessions_created: codec_stats.encoder_sessions_created,
            codec_session_reuses: codec_stats.reuses,
            codec_session_resets: codec_stats.resets,
        }
    }

    /// Returns the immutable routing and segment plan retained by the session.
    pub fn plan(&self) -> NativeFmp4TranscodePlan {
        NativeFmp4TranscodePlan {
            video_track_id: self.prepared.video_track_id.clone(),
            audio_track_id: self.prepared.audio_track_id.clone(),
            video_mode: self.options.video_mode,
            chunks: self.prepared.video_chunks.clone(),
        }
    }

    fn validate_output_cache(&self, output: &Path) -> Result<()> {
        self.control.check()?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut caches = self.validated_caches.borrow_mut();
        if !caches.contains(parent) {
            crate::output::validate_cache_directory(parent)?;
            if caches.len() >= 16 {
                caches.clear();
            }
            caches.insert(parent.to_path_buf());
        }
        Ok(())
    }

    fn render(&self, index: u32, include_init: bool) -> Result<TranscodedSegment> {
        self.control.check()?;
        self.segment_requests.fetch_add(1, Ordering::Relaxed);
        self.source.validate_current()?;
        self.source_validations.fetch_add(1, Ordering::Relaxed);
        let mut codec_pipeline = self.codec_pipeline.borrow_mut();
        if self.options.video_mode.encodes_video() && codec_pipeline.is_none() {
            bail!("video pipeline is closed after failed recovery; reopen the session");
        }
        let mut audio_pipeline = self.audio_pipeline.borrow_mut();
        if let Some(pipeline) = audio_pipeline.as_mut() {
            pipeline.prepare(index, &self.prepared.audio_track)?;
        }
        if let Some(pipeline) = codec_pipeline.as_mut() {
            pipeline.prepare_for(index, &self.prepared, &self.options)?;
            // Any error after packet submission invalidates reuse, even if audio or
            // muxing fails after video has advanced successfully.
            pipeline.poisoned = true;
            pipeline.control = self.control.clone();
        }
        let mut result = transcode_prepared_segment(
            &self.source,
            (index, include_init),
            &self.options,
            &self.prepared,
            codec_pipeline.as_mut(),
            audio_pipeline.as_mut(),
            &self.metrics,
        );
        let backend_failed = result.as_ref().err().is_some_and(|error| {
            matches!(
                error.downcast_ref::<super::VideoDecodeError>(),
                Some(super::VideoDecodeError::BackendFailed { .. })
            ) || matches!(
                error.downcast_ref::<super::VideoEncodeError>(),
                Some(super::VideoEncodeError::BackendFailed { .. })
            )
        });
        if backend_failed
            && codec_pipeline.as_ref().is_some_and(|pipeline| {
                !pipeline.software_only
                    && pipeline.policy.allow_software_video
                    && !(matches!(
                        pipeline.decoder,
                        BgraDecoderSession::CpuH264(_)
                            | BgraDecoderSession::CpuHevc(_)
                            | BgraDecoderSession::CpuAv1(_)
                    ) && matches!(pipeline.encoder, H264EncoderSession::Cpu(_)))
            })
        {
            // Discard all partially advanced state before one eligible fallback.
            // No output has been published; restart from the same keyframe window.
            let initial_error = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            self.control.check()?;
            let prior = codec_pipeline.as_ref().unwrap().stats;
            *codec_pipeline = None;
            *audio_pipeline = None;
            let mut replacement = NativeVideoCodecPipeline::new_backend(
                &self.prepared,
                &self.options,
                self.source.policy().clone(),
                true,
            )?;
            replacement.stats = NativeVideoCodecStats {
                decoder_sessions_created: prior.decoder_sessions_created.saturating_add(1),
                encoder_sessions_created: prior.encoder_sessions_created.saturating_add(1),
                reuses: prior.reuses,
                resets: prior.resets.saturating_add(1),
            };
            replacement.control = self.control.clone();
            replacement.poisoned = true;
            *codec_pipeline = Some(replacement);
            *audio_pipeline = AudioPipeline::new(&self.prepared.audio_track)?;
            if let Some(audio) = audio_pipeline.as_mut() {
                audio.prepare(index, &self.prepared.audio_track)?;
            }
            result = transcode_prepared_segment(
                &self.source,
                (index, include_init),
                &self.options,
                &self.prepared,
                codec_pipeline.as_mut(),
                audio_pipeline.as_mut(),
                &self.metrics,
            )
            .map_err(|error| {
                anyhow::anyhow!("{error}; initial native backend error: {initial_error}")
            });
        }
        if result.is_ok()
            && let Some(pipeline) = audio_pipeline.as_mut()
        {
            pipeline.complete(index);
        }
        self.control.check()?;
        if result.is_ok()
            && let Some(pipeline) = codec_pipeline.as_mut()
        {
            pipeline.mark_completed(index);
        }
        result
    }

    /// Writes a native fMP4 init segment, deriving encoder configuration from segment zero.
    pub fn write_init(&self, output: &Path) -> Result<NativeFmp4TranscodeInitOutput> {
        self.validate_output_cache(output)?;
        let segment = self.render(0, true)?;
        self.source.validate_current()?;
        let _timer = StageTimer::new(&self.metrics.publish);
        publish_bytes(output, &segment.init_segment)?;
        Ok(NativeFmp4TranscodeInitOutput {
            output: output.display().to_string(),
            video_track_id: segment.video_track_id,
            audio_track_id: segment.audio_track_id,
            byte_count: segment.init_segment.len() as u64,
            video_codec: segment.video_codec,
            audio_codec: segment.audio_codec,
        })
    }

    /// Writes one media segment while retaining the source snapshot for later requests.
    pub fn write_segment(
        &self,
        output: &Path,
        index: u32,
    ) -> Result<NativeFmp4TranscodeSegmentOutput> {
        self.validate_output_cache(output)?;
        let segment = self.render(index, false)?;
        self.source.validate_current()?;
        let _timer = StageTimer::new(&self.metrics.publish);
        segment.media_segment.publish(output)?;
        Ok(NativeFmp4TranscodeSegmentOutput {
            output: output.display().to_string(),
            index,
            video_track_id: segment.video_track_id,
            audio_track_id: segment.audio_track_id,
            byte_count: segment.media_segment.len() as u64,
            decoded_video_frames: segment.decoded_video_frames,
            video_sample_count: segment.video_sample_count,
            encoded_video_frames: segment.encoded_video_frames,
            encoded_audio_frames: segment.encoded_audio_frames,
            audio_codec: segment.audio_codec,
            first_video_pts_ms: segment.first_video_pts.map(TimePoint::as_millis),
            first_audio_pts_ms: segment.first_audio_pts.map(TimePoint::as_millis),
        })
    }

    /// Writes a contiguous media-segment window while reusing native codecs.
    pub fn write_segments(
        &self,
        output_dir: &Path,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<NativeFmp4TranscodeSegmentOutput>> {
        validate_segment_window(start_index, count, self.prepared.video_chunks.chunks.len())?;
        let mut outputs = Vec::with_capacity(usize::try_from(count)?);
        for offset in 0..count {
            let index = start_index
                .checked_add(offset)
                .ok_or_else(|| anyhow::anyhow!("transcode segment index overflowed"))?;
            outputs
                .push(self.write_segment(&output_dir.join(format!("seg-{index:05}.m4s")), index)?);
        }
        Ok(outputs)
    }

    /// Writes aligned video-only and E-AC-3-only assets from the same source windows.
    pub(crate) fn write_separate_audio_window(
        &mut self,
        output_dir: &Path,
        init_output: Option<&Path>,
        start_index: u32,
        count: u32,
    ) -> Result<()> {
        anyhow::ensure!(
            self.options.video_mode == NativeFmp4VideoMode::Copy
                && self.prepared.audio_track.codec == "eac3",
            "separate audio requires packet-copy video and E-AC-3 audio"
        );
        anyhow::ensure!(count > 0, "separate audio requires at least one segment");
        validate_segment_window(start_index, count, self.prepared.video_chunks.chunks.len())?;
        self.validate_output_cache(&output_dir.join("audio-init.mp4"))?;
        if let Some(init_output) = init_output {
            self.validate_output_cache(init_output)?;
        }
        self.prepared.separate_audio = true;
        let result = (|| {
            for offset in 0..count {
                let index = start_index
                    .checked_add(offset)
                    .context("segment index overflow")?;
                let segment = self.render(index, init_output.is_some() && offset == 0)?;
                self.source.validate_current()?;
                let _timer = StageTimer::new(&self.metrics.publish);
                let audio = segment
                    .separate_audio
                    .context("missing separate audio fragment")?;
                if let Some(init_output) = init_output.filter(|_| offset == 0) {
                    publish_bytes(&output_dir.join("audio-init.mp4"), &audio.init)?;
                    publish_bytes(init_output, &segment.init_segment)?;
                }
                audio
                    .media
                    .publish(&output_dir.join(format!("audio-seg-{index:05}.m4s")))?;
                segment
                    .media_segment
                    .publish(&output_dir.join(format!("seg-{index:05}.m4s")))?;
            }
            Ok(())
        })();
        self.prepared.separate_audio = false;
        result
    }

    /// Writes an fMP4 HLS media playlist for a planned contiguous window.
    pub fn write_media_playlist(
        &self,
        output: &Path,
        init_uri: &str,
        start_index: u32,
        count: u32,
    ) -> Result<()> {
        let start = usize::try_from(start_index)?;
        let end = start
            .checked_add(usize::try_from(count)?)
            .ok_or_else(|| anyhow::anyhow!("playlist segment window overflowed"))?;
        let chunks = self
            .prepared
            .video_chunks
            .chunks
            .get(start..end)
            .ok_or_else(|| anyhow::anyhow!("playlist segment window is out of range"))?;
        let playlist = render_transcode_media_playlist(
            chunks,
            init_uri,
            start_index,
            end == self.prepared.video_chunks.chunks.len(),
        );
        publish_bytes(output, playlist.as_bytes())?;
        Ok(())
    }

    /// Writes init and media artifacts from one segment pass.
    pub fn write_start(
        &self,
        init_output: &Path,
        segment_output: &Path,
        index: u32,
    ) -> Result<NativeFmp4TranscodeStartOutput> {
        for output in [init_output, segment_output] {
            self.validate_output_cache(output)?;
        }
        let segment = self.render(index, true)?;
        self.source.validate_current()?;
        let _timer = StageTimer::new(&self.metrics.publish);
        publish_bytes(init_output, &segment.init_segment)?;
        self.source.validate_current()?;
        segment.media_segment.publish(segment_output)?;
        Ok(NativeFmp4TranscodeStartOutput {
            first_video_pts_ms: segment.first_video_pts.map(TimePoint::as_millis),
            first_audio_pts_ms: segment.first_audio_pts.map(TimePoint::as_millis),
            avc_codec_string: segment.avc.as_ref().map(|(codec, _, _)| codec.clone()),
            video_width: segment.avc.as_ref().map(|(_, width, _)| *width),
            video_height: segment.avc.as_ref().map(|(_, _, height)| *height),
            init_output: init_output.display().to_string(),
            segment_output: segment_output.display().to_string(),
            index,
            video_track_id: segment.video_track_id,
            audio_track_id: segment.audio_track_id,
            init_byte_count: segment.init_segment.len() as u64,
            segment_byte_count: segment.media_segment.len() as u64,
            decoded_video_frames: segment.decoded_video_frames,
            video_sample_count: segment.video_sample_count,
            encoded_video_frames: segment.encoded_video_frames,
            encoded_audio_frames: segment.encoded_audio_frames,
            audio_codec: segment.audio_codec,
        })
    }
}

fn render_transcode_media_playlist(
    chunks: &[NativeChunk],
    init_uri: &str,
    media_sequence: u32,
    end_list: bool,
) -> String {
    let target_duration = chunks
        .iter()
        .map(|chunk| chunk.duration.as_millis().div_ceil(1_000))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target_duration}\n#EXT-X-MEDIA-SEQUENCE:{media_sequence}\n#EXT-X-MAP:URI=\"{init_uri}\"\n"
    );
    for chunk in chunks {
        playlist.push_str(&format!(
            "#EXTINF:{:.3},\nseg-{:05}.m4s\n",
            chunk.duration.as_millis() as f64 / 1_000.0,
            chunk.index
        ));
    }
    if end_list {
        playlist.push_str("#EXT-X-ENDLIST\n");
    }
    playlist
}

impl NativeFmp4TranscodeOptions {
    fn validate(&self) -> Result<()> {
        if self
            .max_width
            .is_some_and(|width| !(2..=3840).contains(&width))
            || self
                .max_height
                .is_some_and(|height| !(2..=2160).contains(&height))
        {
            bail!("native H.264 output limits must be within 3840x2160 and at least 2 pixels");
        }
        if self.video_mode.encodes_video() && !(1..=100_000_000).contains(&self.video_bitrate) {
            bail!("native H.264 video bitrate must be between 1 and 100000000 bits per second");
        }
        Ok(())
    }
}

impl Default for NativeFmp4TranscodeOptions {
    fn default() -> Self {
        Self {
            video_track_id: None,
            audio_track_id: None,
            segment_ms: DEFAULT_SEGMENT_MS,
            video_bitrate: DEFAULT_VIDEO_BITRATE,
            max_width: None,
            max_height: None,
            audio_bitrate: DEFAULT_AUDIO_BITRATE,
            preserve_frames: false,
            video_mode: NativeFmp4VideoMode::Copy,
        }
    }
}

/// Writes a native fMP4 init segment for the Matroska transcode path.
pub fn write_native_fmp4_transcode_init(
    input: &Path,
    output: &Path,
    options: NativeFmp4TranscodeOptions,
) -> Result<NativeFmp4TranscodeInitOutput> {
    NativeFmp4TranscodeSession::open(input, options)?.write_init(output)
}

/// Writes one native fMP4 media segment for the Matroska transcode path.
pub fn write_native_fmp4_transcode_segment(
    input: &Path,
    output: &Path,
    index: u32,
    options: NativeFmp4TranscodeOptions,
) -> Result<NativeFmp4TranscodeSegmentOutput> {
    NativeFmp4TranscodeSession::open(input, options)?.write_segment(output, index)
}

/// Writes a native fMP4 init segment and one media segment from a single transcode pass.
pub fn write_native_fmp4_transcode_start(
    input: &Path,
    init_output: &Path,
    segment_output: &Path,
    index: u32,
    options: NativeFmp4TranscodeOptions,
) -> Result<NativeFmp4TranscodeStartOutput> {
    NativeFmp4TranscodeSession::open(input, options)?.write_start(
        init_output,
        segment_output,
        index,
    )
}

struct TranscodedSegment {
    avc: Option<(String, u16, u16)>,
    video_track_id: String,
    audio_track_id: String,
    video_codec: String,
    audio_codec: String,
    init_segment: Vec<u8>,
    media_segment: crate::fmp4::OwnedMediaFragment,
    separate_audio: Option<SeparateAudioSegment>,
    decoded_video_frames: usize,
    video_sample_count: usize,
    encoded_video_frames: usize,
    encoded_audio_frames: usize,
    first_video_pts: Option<TimePoint>,
    first_audio_pts: Option<TimePoint>,
}

struct SeparateAudioSegment {
    init: Vec<u8>,
    media: crate::fmp4::OwnedMediaFragment,
}

struct VideoSegment {
    fragment: crate::fmp4::Fmp4FragmentTrack,
    sample_entry: Fmp4SampleEntry,
    timescale: u32,
    default_sample_duration: u32,
    codec: String,
    decoded_frame_count: usize,
    sample_count: usize,
    encoded_frame_count: usize,
    first_pts: Option<TimePoint>,
}

struct AudioSegment {
    fragment: crate::fmp4::Fmp4FragmentTrack,
    sample_entry: Fmp4SampleEntry,
    codec: String,
    timescale: u32,
    default_sample_duration: u32,
    encoded_frame_count: usize,
    first_pts: Option<TimePoint>,
}

#[derive(Debug)]
struct PreparedTranscode {
    video_track_id: String,
    audio_track_id: String,
    video_track: PreparedVideoTrack,
    audio_track: PreparedAudioTrack,
    video_codec: VideoCodec,
    decoder_config: Vec<u8>,
    video_chunks: ChunkPlan,
    source_index: PreparedSourceIndex,
    separate_audio: bool,
    copy_edits: Vec<(u32, u64, u64)>,
}

#[derive(Debug, Clone)]
struct PreparedVideoTrack {
    codec: String,
    width: u32,
    height: u32,
    frame_rate: Option<f64>,
    hdr: bool,
    source_sample_entry: Option<crate::container::mp4::Mp4SourceVideoSampleEntry>,
    dolby_vision_config: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct PreparedAudioTrack {
    codec: String,
    channels: u32,
    sample_rate: u32,
    codec_private: Option<Vec<u8>>,
}

#[derive(Debug)]
enum PreparedSourceIndex {
    Matroska,
    Mp4 {
        video_packets: Vec<PacketRef>,
        audio_packets: Vec<PacketRef>,
    },
}

#[derive(Debug, Default, Clone, Copy)]
struct NativeVideoCodecStats {
    decoder_sessions_created: u64,
    encoder_sessions_created: u64,
    reuses: u64,
    resets: u64,
}

#[derive(Debug)]
struct NativeVideoCodecPipeline {
    software_only: bool,
    policy: crate::ResourcePolicy,
    decoder: BgraDecoderSession,
    scaler: BgraScaler,
    scaled_buffers: Vec<Vec<u8>>,
    decoder_output_format: RawVideoFormat,
    encoder: H264EncoderSession,
    encode_format: RawVideoFormat,
    last_completed_index: Option<u32>,
    poisoned: bool,
    control: crate::WorkControl,
    stats: NativeVideoCodecStats,
}

/// Native fragments follow source keyframes and can be much longer than the
/// requested segment target. Pick one rate from the complete immutable plan so
/// a later long fragment cannot predictably overflow retained encoded payloads,
/// and seeking/fallback never changes the encoder's rate between windows.
fn resource_bounded_h264_bitrate(
    requested: u32,
    plan: &ChunkPlan,
    policy: &crate::ResourcePolicy,
) -> Result<u32> {
    if requested == 0 {
        bail!("native H.264 video bitrate must be positive");
    }
    // The encoder retains access units while fragment assembly owns another
    // copy. This is the same half-output ceiling checked after every batch.
    // Keep 25% headroom for rate-control variability and access-unit overhead.
    let retained_bits = (policy.output_bytes / 2) as u128 * 8 * 3 / 4;
    let mut bitrate = u128::from(requested);
    for chunk in &plan.chunks {
        let duration = chunk.duration;
        if duration.units == 0 || duration.scale.units_per_second == 0 {
            bail!("native H.264 fragment duration must be positive with a valid time scale");
        }
        // Round upward in the original time base; millisecond truncation could
        // undercount a fractional final second. Allow one additional second of
        // encoder burst beyond that complete duration. Existing payload checks
        // remain authoritative if a backend overshoots its target.
        let seconds =
            u128::from(duration.units).div_ceil(u128::from(duration.scale.units_per_second)) + 1;
        bitrate = bitrate.min(retained_bits / seconds);
    }
    if bitrate == 0 {
        bail!("native H.264 fragment duration cannot fit the encoded-video output budget");
    }
    Ok(bitrate as u32)
}

impl NativeVideoCodecPipeline {
    #[cfg(test)]
    fn new(prepared: &PreparedTranscode, options: &NativeFmp4TranscodeOptions) -> Result<Self> {
        Self::new_with_policy(prepared, options, crate::ResourcePolicy::default())
    }

    fn new_with_policy(
        prepared: &PreparedTranscode,
        options: &NativeFmp4TranscodeOptions,
        policy: crate::ResourcePolicy,
    ) -> Result<Self> {
        Self::new_backend(prepared, options, policy, false)
    }

    fn new_backend(
        prepared: &PreparedTranscode,
        options: &NativeFmp4TranscodeOptions,
        policy: crate::ResourcePolicy,
        software_only: bool,
    ) -> Result<Self> {
        let tone_map = options.video_mode == NativeFmp4VideoMode::H264Sdr;
        if tone_map
            && (!prepared.video_track.hdr
                || prepared.video_codec != VideoCodec::Hevc
                || prepared.video_track.dolby_vision_config.as_ref().is_some_and(|config| {
                    !matches!((config.get(2), config.get(4)), (Some(profile), Some(compatibility))
                        if profile >> 1 == 8 && matches!(compatibility >> 4, 1 | 4))
                }))
        {
            bail!("HDR-to-SDR requires HDR10, HLG or Dolby Vision with a compatible HDR base layer");
        }
        if prepared.video_track.hdr && !tone_map {
            bail!(
                "HDR-to-SDR video transcode requires tone mapping; select compatible HDR video copy"
            );
        }
        let video_bitrate =
            resource_bounded_h264_bitrate(options.video_bitrate, &prepared.video_chunks, &policy)?;
        let (decode_format, encode_format) = video_formats(&prepared.video_track, options);
        let pixels = u64::from(decode_format.width) * u64::from(decode_format.height);
        policy.check(
            "video pixels",
            usize::try_from(pixels)?,
            usize::try_from(policy.frame_pixels)?,
        )?;
        let frame_bytes = usize::try_from(pixels)?
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("frame size overflow"))?;
        policy.check("decoded frame", frame_bytes, policy.decoded_batch_bytes)?;
        let estimate = frame_bytes
            .saturating_mul(17)
            .saturating_add(policy.index_bytes)
            .saturating_add(policy.metadata_bytes)
            .saturating_add(policy.compressed_window_bytes.saturating_mul(2))
            .saturating_add(policy.decoded_batch_bytes)
            .saturating_add(policy.output_bytes);
        policy.check(
            "video working-set reservation",
            estimate,
            policy.session_memory_bytes,
        )?;
        let (decoder, decoder_output_format, encoder) = if tone_map {
            let portable = || -> Result<_> {
                let decoder = super::video_decode::CpuHevcBgraDecoderSession::new_tone_mapped(
                    decode_format,
                    &prepared.decoder_config,
                )?;
                let encoder =
                    H264EncoderSession::new_sdr_software(encode_format, video_bitrate, &policy)?;
                Ok((
                    BgraDecoderSession::CpuHevc(Box::new(decoder)),
                    decode_format,
                    encoder,
                ))
            };
            #[cfg(target_os = "macos")]
            let codecs = if software_only {
                portable()?
            } else {
                let native = || -> Result<_> {
                    let decoder =
                        super::video_decode::VideoToolboxBgraDecoderSession::new_tone_mapped(
                            encode_format,
                            &prepared.decoder_config,
                        )?;
                    let encoder = super::video_encode::VideoToolboxH264EncoderSession::new_bt709(
                        encode_format,
                        video_bitrate,
                    )?;
                    Ok((
                        BgraDecoderSession::VideoToolbox(decoder),
                        encode_format,
                        H264EncoderSession::VideoToolbox(encoder),
                    ))
                };
                native().or_else(|_| portable())?
            };
            #[cfg(not(target_os = "macos"))]
            let codecs = portable()?;
            codecs
        } else if software_only {
            (
                BgraDecoderSession::new_software(
                    prepared.video_codec,
                    decode_format,
                    &prepared.decoder_config,
                    &policy,
                )?,
                decode_format,
                H264EncoderSession::new_software(
                    encode_format,
                    video_bitrate,
                    &policy,
                    options.preserve_frames,
                )?,
            )
        } else {
            let (decoder, format) = BgraDecoderSession::new_scaled_with_policy(
                prepared.video_codec,
                decode_format,
                encode_format,
                &prepared.decoder_config,
                &policy,
            )?;
            let encoder = H264EncoderSession::new_with_policy(
                encode_format,
                video_bitrate,
                &policy,
                options.preserve_frames,
            )?;
            (decoder, format, encoder)
        };
        Ok(Self {
            software_only,
            encoder,
            policy,
            decoder,
            encode_format,
            scaler: BgraScaler::new(decoder_output_format, encode_format)?,
            scaled_buffers: Vec::new(),
            decoder_output_format,
            last_completed_index: None,
            poisoned: false,
            control: crate::WorkControl::default(),
            stats: NativeVideoCodecStats {
                decoder_sessions_created: 1,
                encoder_sessions_created: 1,
                ..NativeVideoCodecStats::default()
            },
        })
    }

    fn prepare_for(
        &mut self,
        index: u32,
        prepared: &PreparedTranscode,
        options: &NativeFmp4TranscodeOptions,
    ) -> Result<()> {
        match self.last_completed_index {
            None if !self.poisoned => Ok(()),
            Some(previous) if !self.poisoned && previous.checked_add(1) == Some(index) => {
                self.stats.reuses = self.stats.reuses.saturating_add(1);
                Ok(())
            }
            _ => {
                let prior = self.stats;
                let replacement =
                    Self::new_backend(prepared, options, self.policy.clone(), self.software_only)?;
                *self = replacement;
                self.stats = NativeVideoCodecStats {
                    decoder_sessions_created: prior.decoder_sessions_created.saturating_add(1),
                    encoder_sessions_created: prior.encoder_sessions_created.saturating_add(1),
                    reuses: prior.reuses,
                    resets: prior.resets.saturating_add(1),
                };
                Ok(())
            }
        }
    }

    fn mark_completed(&mut self, index: u32) {
        self.last_completed_index = Some(index);
        self.poisoned = false;
    }

    fn stats(&self) -> NativeVideoCodecStats {
        self.stats
    }
}

fn prepare_matroska_transcode(
    source: &MappedMediaFile,
    options: &NativeFmp4TranscodeOptions,
) -> Result<PreparedTranscode> {
    let bytes = source.as_ref();
    let source_index = source.matroska_index()?;
    let meta = crate::container::matroska::parse_basic_metadata(bytes);
    let (video_track_id, video_track) = select_matroska_track(
        &meta.tracks,
        MatroskaTrackKind::Video,
        options.video_track_id.as_deref(),
    )
    .ok_or_else(|| anyhow::anyhow!("no matching Matroska video track found"))?;
    let (audio_track_id, audio_track) =
        select_matroska_audio_track(&meta.tracks, options.audio_track_id.as_deref())
            .ok_or_else(|| anyhow::anyhow!("no matching Matroska audio track found"))?;
    let video_codec = video_codec_from_label(&video_track.codec)?;
    let decoder_config = video_track
        .codec_private
        .clone()
        .or_else(|| (video_codec == VideoCodec::Av1).then(Vec::new))
        .ok_or_else(|| anyhow::anyhow!("missing Matroska video decoder config"))?;
    let video_chunks = normalize_chunk_durations(source_index.plan(
        source,
        &video_track_id,
        options.segment_ms.max(1),
    )?);
    if video_chunks.chunks.is_empty() {
        bail!("selected Matroska video track produced no transcode segments");
    }

    Ok(PreparedTranscode {
        video_track_id,
        audio_track_id,
        video_track: PreparedVideoTrack::from(video_track),
        audio_track: PreparedAudioTrack::from(audio_track),
        video_codec,
        decoder_config,
        video_chunks,
        source_index: PreparedSourceIndex::Matroska,
        separate_audio: false,
        copy_edits: Vec::new(),
    })
}

fn prepare_mp4_transcode(
    source: &MappedMediaFile,
    options: &NativeFmp4TranscodeOptions,
) -> Result<PreparedTranscode> {
    let headers = parse_mp4_metadata(source.as_ref());
    let video = select_mp4_track(
        &headers.tracks,
        Mp4TrackKind::Video,
        options.video_track_id.as_deref(),
    )
    .ok_or_else(|| anyhow::anyhow!("no matching MP4/MOV video track found"))?
    .0;
    let audio = select_mp4_audio_track(&headers.tracks, options.audio_track_id.as_deref())
        .ok_or_else(|| anyhow::anyhow!("no executable MP4/MOV audio track found"))?
        .0;
    let selected = source.mp4_metadata_for_tracks(&[&video, &audio])?;
    let bytes = selected.as_ref();
    let meta = parse_mp4_metadata(bytes);
    let (video_track_id, video_track) = select_mp4_track(
        &meta.tracks,
        Mp4TrackKind::Video,
        options.video_track_id.as_deref(),
    )
    .ok_or_else(|| anyhow::anyhow!("no matching MP4/MOV video track found"))?;
    let (audio_track_id, audio_track) =
        select_mp4_audio_track(&meta.tracks, options.audio_track_id.as_deref())
            .ok_or_else(|| anyhow::anyhow!("no executable MP4/MOV audio track found"))?;
    let video_codec = video_codec_from_label(&video_track.codec)?;
    let decoder_config = if video_codec == VideoCodec::Av1 {
        Vec::new()
    } else {
        mp4_decoder_config(bytes, &video_track_id, "video")?
    };
    let video_index = parse_mp4_packet_track(bytes, Some(&video_track_id))
        .ok_or_else(|| anyhow::anyhow!("missing MP4/MOV video packet index"))?;
    let audio_index = parse_mp4_packet_track(bytes, Some(&audio_track_id))
        .ok_or_else(|| anyhow::anyhow!("missing MP4/MOV audio packet index"))?;
    let video_chunks = normalize_chunk_durations(
        parse_mp4_chunk_plan(bytes, Some(&video_track_id), options.segment_ms.max(1))
            .ok_or_else(|| anyhow::anyhow!("could not plan selected MP4/MOV video track"))?,
    );
    if video_chunks.chunks.is_empty() {
        bail!("selected MP4/MOV video track produced no transcode segments");
    }
    let mut prepared_audio = PreparedAudioTrack::from(audio_track);
    if matches!(prepared_audio.codec.as_str(), "aac" | "flac" | "alac") || audio_track.atmos {
        prepared_audio.codec_private = Some(mp4_decoder_config(bytes, &audio_track_id, "audio")?);
    }
    let mut prepared_video = PreparedVideoTrack::from(video_track);
    if video_codec == VideoCodec::Hevc && options.video_mode == NativeFmp4VideoMode::Copy {
        prepared_video.source_sample_entry = Some(
            parse_mp4_codec_config(bytes, Some(&video_track_id))
                .and_then(|config| config.source_video_sample_entry)
                .ok_or_else(|| anyhow::anyhow!("missing or oversized source HEVC sample entry"))?,
        );
    }
    let copy_edits = if options.video_mode == NativeFmp4VideoMode::Copy
        && matches!(
            audio_track.codec.as_str(),
            "aac" | "ac3" | "eac3" | "flac" | "alac"
        ) {
        [
            (VIDEO_TRACK_ID, video_index.initial_edit),
            (AUDIO_TRACK_ID, audio_index.initial_edit),
        ]
        .into_iter()
        .filter_map(|(id, edit)| edit.map(|(start, duration)| (id, start, duration)))
        .collect()
    } else {
        Vec::new()
    };
    Ok(PreparedTranscode {
        video_track_id,
        audio_track_id,
        video_track: prepared_video,
        audio_track: prepared_audio,
        video_codec,
        decoder_config,
        video_chunks,
        source_index: PreparedSourceIndex::Mp4 {
            video_packets: video_index.packets,
            audio_packets: audio_index.packets,
        },
        separate_audio: false,
        copy_edits,
    })
}

fn mp4_decoder_config(bytes: &[u8], track_id: &str, kind: &str) -> Result<Vec<u8>> {
    let config = parse_mp4_codec_config(bytes, Some(track_id))
        .ok_or_else(|| anyhow::anyhow!("missing MP4/MOV {kind} decoder config"))?;
    let hex = config
        .description_hex
        .ok_or_else(|| anyhow::anyhow!("missing MP4/MOV {kind} decoder config payload"))?;
    decode_hex(&hex).ok_or_else(|| anyhow::anyhow!("invalid MP4/MOV {kind} decoder config hex"))
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(text, 16).ok()
        })
        .collect()
}

fn normalize_chunk_durations(mut plan: ChunkPlan) -> ChunkPlan {
    for index in 0..plan.chunks.len().saturating_sub(1) {
        let start_ms = plan.chunks[index].start.as_millis();
        let next_start_ms = plan.chunks[index + 1].start.as_millis();
        plan.chunks[index].duration =
            TimeDelta::millis(next_start_ms.saturating_sub(start_ms).max(1));
    }
    plan
}

impl From<&MatroskaTrack> for PreparedVideoTrack {
    fn from(track: &MatroskaTrack) -> Self {
        let frame_rate = track
            .default_duration_ns
            .filter(|duration| *duration > 0)
            .map(|duration| 1_000_000_000.0 / duration as f64);
        Self {
            codec: track.codec.clone(),
            width: track.width.unwrap_or(1_920),
            height: track.height.unwrap_or(1_080),
            frame_rate,
            hdr: track.dolby_vision_config.is_some()
                || matches!(track.transfer_characteristics, Some(16 | 18)),
            source_sample_entry: None,
            dolby_vision_config: track.dolby_vision_config.clone(),
        }
    }
}

impl From<&Mp4Track> for PreparedVideoTrack {
    fn from(track: &Mp4Track) -> Self {
        Self {
            codec: track.codec.clone(),
            width: track.width.unwrap_or(1_920),
            height: track.height.unwrap_or(1_080),
            frame_rate: track.frame_rate,
            hdr: matches!(
                track.dynamic_range,
                crate::container::mp4::Mp4DynamicRange::Hdr10
                    | crate::container::mp4::Mp4DynamicRange::DolbyVision
                    | crate::container::mp4::Mp4DynamicRange::Hlg
            ),
            source_sample_entry: None,
            dolby_vision_config: None,
        }
    }
}

impl From<&MatroskaTrack> for PreparedAudioTrack {
    fn from(track: &MatroskaTrack) -> Self {
        Self {
            codec: track.codec.clone(),
            channels: track.channels.unwrap_or(2),
            sample_rate: track.sample_rate.unwrap_or(48_000),
            codec_private: track
                .codec_private
                .as_ref()
                .filter(|_| track.codec != "eac3")
                .cloned(),
        }
    }
}

impl From<&Mp4Track> for PreparedAudioTrack {
    fn from(track: &Mp4Track) -> Self {
        Self {
            codec: track.codec.clone(),
            channels: track.channels.unwrap_or(2),
            sample_rate: track.sample_rate.unwrap_or(48_000),
            codec_private: None,
        }
    }
}

fn transcode_prepared_segment(
    source: &MappedMediaFile,
    (index, include_init): (u32, bool),
    options: &NativeFmp4TranscodeOptions,
    prepared: &PreparedTranscode,
    codec_pipeline: Option<&mut NativeVideoCodecPipeline>,
    audio_pipeline: Option<&mut AudioPipeline>,
    metrics: &StageCounters,
) -> Result<TranscodedSegment> {
    let read_timer = StageTimer::new(&metrics.read);
    let mut video_chunk = prepared
        .video_chunks
        .chunks
        .get(usize::try_from(index)?)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("transcode segment {index} is out of range"))?;
    let video_start_ms = video_chunk.start.as_millis();
    let video_end_ms = video_start_ms.saturating_add(video_chunk.duration.as_millis());
    let media_end_ms = prepared
        .video_chunks
        .chunks
        .last()
        .map_or(video_end_ms, |chunk| {
            chunk
                .start
                .as_millis()
                .saturating_add(chunk.duration.as_millis())
        });
    let short_audio_tail =
        video_end_ms.saturating_add(audio_pipeline::MAX_AUDIO_TAIL_MS) >= media_end_ms;
    let audio_decode_window = audio_pipeline.as_ref().map(|pipeline| {
        // At the actual media tail, exhaust source audio before permitting
        // bounded silence. Missing lookahead elsewhere remains an error.
        let read_end = if short_audio_tail {
            media_end_ms
        } else {
            video_end_ms
        };
        let (read_start, read_end) =
            pipeline.input_window(&prepared.audio_track, video_start_ms, read_end);
        (
            if short_audio_tail {
                read_start.saturating_sub(audio_pipeline::MAX_AUDIO_TAIL_MS)
            } else {
                read_start
            },
            read_end,
        )
    });
    let (audio_read_start, audio_read_end) =
        audio_decode_window.unwrap_or((video_start_ms.saturating_sub(1_000), video_end_ms));
    // Share the sparse index and scan interleaved blocks once, with independent
    // video and audio-preroll windows.
    let owned_windows = match &prepared.source_index {
        PreparedSourceIndex::Matroska => Some(source.matroska_index()?.packet_windows(
            source,
            &[
                (&prepared.video_track_id, video_start_ms, video_end_ms),
                (&prepared.audio_track_id, audio_read_start, audio_read_end),
            ],
        )?),
        PreparedSourceIndex::Mp4 { .. } => None,
    };
    let (video_packets, audio_packets) = match &prepared.source_index {
        PreparedSourceIndex::Matroska => {
            let windows = owned_windows
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing packet windows"))?;
            video_chunk.packet_range = PacketRange {
                start: 0,
                end: u32::try_from(windows[0].packets.len())?,
            };
            (windows[0].packets.as_slice(), windows[1].packets.as_slice())
        }
        PreparedSourceIndex::Mp4 {
            video_packets,
            audio_packets,
        } => (video_packets.as_slice(), audio_packets.as_slice()),
    };
    let (video_manifest, video_payload) = extract_indexed_chunk(
        source,
        &prepared.video_track_id,
        video_packets,
        video_chunk,
        if options.video_mode == NativeFmp4VideoMode::Copy {
            PacketReadMode::Copy
        } else {
            PacketReadMode::Normal
        },
    )?;
    let (audio_manifest, audio_payload) = extract_indexed_time_range(
        source,
        &prepared.audio_track_id,
        audio_packets,
        (video_start_ms, video_end_ms),
        index,
        &prepared.audio_track.codec,
        audio_decode_window,
    )?;

    drop(read_timer);
    let video_timer = StageTimer::new(&metrics.video);
    let video_segment = native_video_segment(
        &prepared.video_track,
        prepared.video_codec,
        prepared.decoder_config.clone(),
        video_manifest,
        video_payload,
        options,
        codec_pipeline,
    )?;

    drop(video_timer);
    let audio_timer = StageTimer::new(&metrics.audio);
    let streaming_audio = audio_pipeline.is_some();
    let audio_segment = if let Some(pipeline) = audio_pipeline {
        pipeline.allow_short_tail(short_audio_tail);
        pipeline.render(
            audio_manifest,
            &audio_payload,
            audio_packets,
            options.audio_bitrate,
            index as usize + 1 == prepared.video_chunks.chunks.len(),
            source,
        )?
    } else {
        native_audio_segment(
            &prepared.audio_track,
            audio_manifest,
            audio_payload,
            options.audio_bitrate,
        )?
    };

    drop(audio_timer);
    let _mux_timer = StageTimer::new(&metrics.mux);
    let avc = match &video_segment.sample_entry {
        Fmp4SampleEntry::Avc {
            codec_config,
            width,
            height,
        } => codec_config.get(1..4).map(|config| {
            (
                format!("avc1.{:02X}{:02X}{:02X}", config[0], config[1], config[2]),
                *width,
                *height,
            )
        }),
        _ => None,
    };
    let tracks = [
        Fmp4Track {
            id: VIDEO_TRACK_ID,
            kind: Fmp4TrackKind::Video,
            timescale: video_segment.timescale,
            default_sample_duration: video_segment.default_sample_duration,
            default_sample_size: 0,
            default_sample_flags: 0x0101_0000,
            sample_entry: video_segment.sample_entry,
        },
        Fmp4Track {
            id: AUDIO_TRACK_ID,
            kind: Fmp4TrackKind::Audio,
            timescale: audio_segment.timescale,
            default_sample_duration: audio_segment.default_sample_duration,
            default_sample_size: 0,
            default_sample_flags: 0x0200_0000,
            sample_entry: audio_segment.sample_entry,
        },
    ];
    let init_tracks = if prepared.separate_audio {
        &tracks[..1]
    } else {
        &tracks[..]
    };
    let init = if !include_init {
        Vec::new()
    } else if streaming_audio {
        let duration = prepared
            .video_chunks
            .chunks
            .last()
            .map(|chunk| {
                chunk
                    .start
                    .as_millis()
                    .saturating_add(chunk.duration.as_millis())
            })
            .unwrap_or(0);
        crate::fmp4::init_segment_with_edits(init_tracks, &[(AUDIO_TRACK_ID, 1024, duration)])?
    } else {
        crate::fmp4::init_segment_with_edits(init_tracks, &prepared.copy_edits)?
    };
    let sequence = index.saturating_add(1);
    let limit = source.policy().output_bytes;
    let (media, separate_audio) = if prepared.separate_audio {
        let video = crate::fmp4::OwnedMediaFragment::new(
            sequence,
            vec![video_segment.fragment],
            &[tracks[0].timescale],
            limit,
        )?;
        let audio = crate::fmp4::OwnedMediaFragment::new(
            sequence,
            vec![audio_segment.fragment],
            &[tracks[1].timescale],
            limit,
        )?;
        source.policy().check(
            "separate output fragments",
            video.len().saturating_add(audio.len()),
            limit,
        )?;
        let init = if include_init {
            crate::fmp4::init_segment_with_edits(&tracks[1..], &prepared.copy_edits)?
        } else {
            Vec::new()
        };
        (video, Some(SeparateAudioSegment { init, media: audio }))
    } else {
        (
            crate::fmp4::OwnedMediaFragment::new(
                sequence,
                vec![video_segment.fragment, audio_segment.fragment],
                &[tracks[0].timescale, tracks[1].timescale],
                limit,
            )?,
            None,
        )
    };

    Ok(TranscodedSegment {
        avc,
        video_track_id: prepared.video_track_id.clone(),
        audio_track_id: prepared.audio_track_id.clone(),
        video_codec: video_segment.codec,
        audio_codec: audio_segment.codec,
        init_segment: init,
        media_segment: media,
        separate_audio,
        decoded_video_frames: video_segment.decoded_frame_count,
        video_sample_count: video_segment.sample_count,
        encoded_video_frames: video_segment.encoded_frame_count,
        encoded_audio_frames: audio_segment.encoded_frame_count,
        first_video_pts: video_segment.first_pts,
        first_audio_pts: audio_segment.first_pts,
    })
}

enum PacketReadMode {
    Copy,
    Normal,
    InterleavedAudio,
}

fn extract_indexed_chunk(
    bytes: &impl PacketSource,
    track_id: &str,
    packets: &[PacketRef],
    chunk: NativeChunk,
    read_mode: PacketReadMode,
) -> Result<(ExtractedChunk, Vec<u8>)> {
    let payload = match read_mode {
        PacketReadMode::Copy => bytes.packet_copy_payload(packets, chunk.packet_range)?,
        PacketReadMode::Normal => bytes.packet_payload(packets, chunk.packet_range)?,
        PacketReadMode::InterleavedAudio => {
            bytes.interleaved_audio_payload(packets, chunk.packet_range)?
        }
    };
    let samples = packet_samples_for_range(packets, chunk.packet_range)?;
    Ok((
        ExtractedChunk {
            track_id: track_id.to_string(),
            packet_count: chunk
                .packet_range
                .end
                .saturating_sub(chunk.packet_range.start),
            byte_count: payload.len() as u64,
            chunk,
            samples,
        },
        payload,
    ))
}

fn extract_indexed_time_range(
    bytes: &impl PacketSource,
    track_id: &str,
    packets: &[PacketRef],
    window: (u64, u64),
    index: u32,
    codec: &str,
    decode_window: Option<(u64, u64)>,
) -> Result<(ExtractedChunk, Vec<u8>)> {
    let (start_ms, end_ms) = window;
    let (read_start_ms, read_end_ms) = decode_window.unwrap_or((start_ms, end_ms));
    let decode_start = packets.partition_point(|packet| {
        packet
            .pts
            .as_millis()
            .saturating_add(packet.duration.as_millis().max(1))
            <= read_start_ms
    });
    if decode_start == packets.len() {
        bail!("audio track has no packets for segment {index}");
    }
    let start = match codec {
        "aac" | "ac3" | "eac3" | "flac" | "alac" => {
            packets.partition_point(|packet| packet.pts.as_millis() < read_start_ms)
        }
        "truehd" => {
            let mut start = 0;
            for packet_index in (0..=decode_start).rev() {
                if packet_contains_truehd_major_sync(bytes, &packets[packet_index])? {
                    start = packet_index;
                    break;
                }
            }
            start
        }
        // A fresh Opus decoder needs the bounded Matroska seek preroll so its
        // prediction and overlap state are warm before samples are cropped.
        "opus" => 0,
        _ => decode_start,
    };
    let end = packets.partition_point(|packet| packet.pts.as_millis() < read_end_ms);
    if end <= start {
        bail!("audio track has no packets for segment {index}");
    }
    let range = PacketRange {
        start: u32::try_from(start)?,
        end: u32::try_from(end)?,
    };
    let chunk = NativeChunk {
        index,
        start: TimePoint::millis(start_ms),
        duration: TimeDelta::millis(end_ms.saturating_sub(start_ms).max(1)),
        packet_range: range,
        key_aligned: true,
    };
    let read_mode = if codec == "truehd" {
        PacketReadMode::InterleavedAudio
    } else {
        PacketReadMode::Normal
    };
    extract_indexed_chunk(bytes, track_id, packets, chunk, read_mode)
}

fn packet_contains_truehd_major_sync(
    bytes: &impl PacketSource,
    packet: &PacketRef,
) -> Result<bool> {
    let payload = bytes.packet_window(packet.source_offset, packet.size as usize)?;
    Ok(payload
        .windows(4)
        .any(|window| matches!(window, [0xF8, 0x72, 0x6F, 0xBA] | [0xF8, 0x72, 0x6F, 0xBB])))
}

fn select_matroska_track<'a>(
    tracks: &'a [MatroskaTrack],
    kind: MatroskaTrackKind,
    requested_track_id: Option<&str>,
) -> Option<(String, &'a MatroskaTrack)> {
    let mut fallback = None;
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    for track in tracks {
        let track_id = match track.kind {
            MatroskaTrackKind::Video => {
                let id = format!("v{video_index}");
                video_index += 1;
                id
            }
            MatroskaTrackKind::Audio => {
                let id = format!("a{audio_index}");
                audio_index += 1;
                id
            }
            MatroskaTrackKind::Subtitle | MatroskaTrackKind::Unknown => continue,
        };
        if track.kind != kind {
            continue;
        }
        if fallback.is_none() {
            fallback = Some((track_id.clone(), track));
        }
        if requested_track_id
            .map(|requested| requested == track_id)
            .unwrap_or(track.default)
        {
            return Some((track_id, track));
        }
    }
    if requested_track_id.is_some() {
        None
    } else {
        fallback
    }
}

fn select_matroska_audio_track<'a>(
    tracks: &'a [MatroskaTrack],
    requested_track_id: Option<&str>,
) -> Option<(String, &'a MatroskaTrack)> {
    let audio_tracks = tracks
        .iter()
        .filter(|track| track.kind == MatroskaTrackKind::Audio)
        .enumerate()
        .map(|(index, track)| (format!("a{index}"), track))
        .collect::<Vec<_>>();
    if let Some(requested) = requested_track_id {
        return audio_tracks
            .into_iter()
            .find(|(track_id, _)| track_id == requested);
    }

    audio_tracks
        .iter()
        .find(|(_, track)| track.default && matroska_audio_track_executable(track))
        .or_else(|| {
            audio_tracks
                .iter()
                .find(|(_, track)| matroska_audio_track_executable(track))
        })
        .or_else(|| audio_tracks.iter().find(|(_, track)| track.default))
        .or_else(|| audio_tracks.first())
        .map(|(track_id, track)| (track_id.clone(), *track))
}

fn matroska_audio_track_executable(track: &MatroskaTrack) -> bool {
    matches!(
        track.codec.as_str(),
        "aac" | "ac3" | "eac3" | "flac" | "alac" | "opus" | "dts" | "truehd"
    )
}

fn select_mp4_track<'a>(
    tracks: &'a [Mp4Track],
    kind: Mp4TrackKind,
    requested_track_id: Option<&str>,
) -> Option<(String, &'a Mp4Track)> {
    let prefix = match kind {
        Mp4TrackKind::Video => 'v',
        Mp4TrackKind::Audio => 'a',
        Mp4TrackKind::Subtitle => 's',
        Mp4TrackKind::Unknown => 'x',
    };
    let candidates = tracks
        .iter()
        .filter(|track| track.kind == kind)
        .enumerate()
        .map(|(index, track)| (format!("{prefix}{index}"), track))
        .collect::<Vec<_>>();
    if let Some(requested) = requested_track_id {
        return candidates
            .into_iter()
            .find(|(track_id, _)| track_id == requested);
    }
    candidates
        .iter()
        .find(|(_, track)| track.default)
        .or_else(|| candidates.first())
        .map(|(track_id, track)| (track_id.clone(), *track))
}

fn select_mp4_audio_track<'a>(
    tracks: &'a [Mp4Track],
    requested_track_id: Option<&str>,
) -> Option<(String, &'a Mp4Track)> {
    let candidates = tracks
        .iter()
        .filter(|track| track.kind == Mp4TrackKind::Audio)
        .enumerate()
        .map(|(index, track)| (format!("a{index}"), track))
        .collect::<Vec<_>>();
    if let Some(requested) = requested_track_id {
        return candidates
            .into_iter()
            .find(|(track_id, track)| track_id == requested && mp4_audio_track_executable(track));
    }
    candidates
        .iter()
        .find(|(_, track)| track.default && mp4_audio_track_executable(track))
        .or_else(|| {
            candidates
                .iter()
                .find(|(_, track)| mp4_audio_track_executable(track))
        })
        .map(|(track_id, track)| (track_id.clone(), *track))
}

fn mp4_audio_track_executable(track: &Mp4Track) -> bool {
    matches!(
        track.codec.as_str(),
        "aac" | "ac3" | "eac3" | "flac" | "alac" | "dts"
    )
}

fn video_codec_from_label(codec: &str) -> Result<VideoCodec> {
    match codec {
        "h264" => Ok(VideoCodec::H264),
        "hevc" => Ok(VideoCodec::Hevc),
        "av1" => Ok(VideoCodec::Av1),
        _ => bail!("selected video track codec {codec} is not supported by native decode"),
    }
}

fn native_video_sample_entry(
    track: &PreparedVideoTrack,
    codec_config: Vec<u8>,
) -> Result<Fmp4SampleEntry> {
    match track.codec.as_str() {
        "h264" => Ok(Fmp4SampleEntry::Avc {
            codec_config,
            width: track.width.min(u32::from(u16::MAX)) as u16,
            height: track.height.min(u32::from(u16::MAX)) as u16,
        }),
        "hevc" if track.source_sample_entry.is_some() => Ok(Fmp4SampleEntry::SourceHevc {
            source: track
                .source_sample_entry
                .clone()
                .expect("checked source sample entry"),
            width: track.width.min(u32::from(u16::MAX)) as u16,
            height: track.height.min(u32::from(u16::MAX)) as u16,
        }),
        "hevc" if uses_profile7_base_layer(track) => Ok(crate::fmp4::matroska_hdr10_base_entry(
            &codec_config,
            track.width.min(u32::from(u16::MAX)) as u16,
            track.height.min(u32::from(u16::MAX)) as u16,
        )),
        "hevc" => crate::fmp4::matroska_hevc_entry(
            codec_config,
            track.width.min(u32::from(u16::MAX)) as u16,
            track.height.min(u32::from(u16::MAX)) as u16,
            track.dolby_vision_config.as_deref(),
        ),
        other => bail!("selected video track codec {other} is not supported by fMP4 packet-copy"),
    }
}

fn uses_profile7_base_layer(track: &PreparedVideoTrack) -> bool {
    track.dolby_vision_config.as_deref().is_some_and(|config| {
        config.get(2).is_some_and(|byte| byte >> 1 == 7)
            && config.get(3).is_some_and(|byte| byte & 1 != 0)
            && config.get(4).is_some_and(|byte| byte >> 4 == 6)
    })
}

fn retain_hdr10_samples(
    samples: &mut [ChunkSample],
    payload: &mut Vec<u8>,
    length_size: usize,
) -> Result<()> {
    let mut written = 0;
    for sample in samples {
        let mut offset = usize::try_from(sample.payload_offset)?;
        let end = offset
            .checked_add(sample.byte_count as usize)
            .filter(|end| *end <= payload.len())
            .context("invalid Profile 7 HEVC sample range")?;
        let start = written;
        let mut has_picture = false;
        while offset < end {
            let prefix_end = offset + length_size;
            let prefix = payload
                .get(offset..prefix_end)
                .filter(|_| prefix_end <= end)
                .context("truncated Profile 7 NAL length")?;
            let len = prefix
                .iter()
                .fold(0usize, |n, byte| (n << 8) | usize::from(*byte));
            let next = prefix_end
                .checked_add(len)
                .filter(|next| len >= 2 && *next <= end)
                .context("invalid Profile 7 NAL size")?;
            let kind = (payload[prefix_end] >> 1) & 63;
            let layer = ((payload[prefix_end] & 1) << 5) | (payload[prefix_end + 1] >> 3);
            // Dolby RPU and wrapped enhancement data use NAL types 62/63.
            // Retain the original HEVC base picture and static HDR metadata.
            if layer == 0 && kind < 62 {
                has_picture |= kind <= 31;
                if written != offset {
                    payload.copy_within(offset..next, written);
                }
                written += next - offset;
            }
            offset = next;
        }
        anyhow::ensure!(has_picture, "Profile 7 sample has no HDR10 base picture");
        sample.payload_offset = start as u64;
        sample.byte_count = u32::try_from(written - start)?;
    }
    payload.truncate(written);
    Ok(())
}

fn video_codec_string(track: &PreparedVideoTrack) -> String {
    match track.codec.as_str() {
        "h264" => "h264".to_string(),
        "hevc" => "hevc".to_string(),
        other => other.to_string(),
    }
}

fn native_video_segment(
    track: &PreparedVideoTrack,
    codec: VideoCodec,
    decoder_config: Vec<u8>,
    manifest: ExtractedChunk,
    payload: Vec<u8>,
    options: &NativeFmp4TranscodeOptions,
    codec_pipeline: Option<&mut NativeVideoCodecPipeline>,
) -> Result<VideoSegment> {
    match options.video_mode {
        NativeFmp4VideoMode::Copy => {
            copy_native_video_segment(track, decoder_config, manifest, payload)
        }
        NativeFmp4VideoMode::H264 | NativeFmp4VideoMode::H264Sdr => transcode_h264_video_segment(
            track,
            codec,
            decoder_config,
            &manifest,
            &payload,
            codec_pipeline
                .ok_or_else(|| anyhow::anyhow!("missing retained video codec pipeline"))?,
        ),
    }
}

fn copy_native_video_segment(
    track: &PreparedVideoTrack,
    decoder_config: Vec<u8>,
    mut manifest: ExtractedChunk,
    mut payload: Vec<u8>,
) -> Result<VideoSegment> {
    if uses_profile7_base_layer(track) {
        let length_size = decoder_config
            .get(21)
            .context("missing Profile 7 HEVC configuration")?;
        retain_hdr10_samples(
            &mut manifest.samples,
            &mut payload,
            usize::from(length_size & 3) + 1,
        )?;
    }
    let timescale = chunk_time_scale(&manifest).units_per_second;
    let sample_entry = native_video_sample_entry(track, decoder_config)?;
    let default_sample_duration = default_sample_duration(&manifest, timescale);
    let first_pts = manifest.samples.first().map(|sample| sample.pts);
    let sample_count = manifest.samples.len();
    let fragment =
        fragment_track_from_chunk_samples(VIDEO_TRACK_ID, &manifest.samples, payload, timescale)?;
    Ok(VideoSegment {
        fragment,
        sample_entry,
        timescale,
        default_sample_duration,
        codec: video_codec_string(track),
        decoded_frame_count: 0,
        sample_count,
        encoded_frame_count: 0,
        first_pts,
    })
}

/// Decode batches follow packet order, which can place later reference pictures
/// ahead of B-frames belonging to the next batch. A low-delay encoder must see
/// the pictures in presentation order across every batch, not just within one.
struct PresentationQueue<Frame> {
    pending: Vec<Frame>,
    last: Option<TimePoint>,
}

impl<Frame> PresentationQueue<Frame> {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            last: None,
        }
    }

    fn take_ready(
        &mut self,
        frames: Vec<Frame>,
        earliest_unsubmitted: Option<TimePoint>,
        pts: impl Fn(&Frame) -> TimePoint,
    ) -> Result<Vec<Frame>> {
        self.pending.extend(frames);
        self.pending
            .sort_by(|a, b| presentation_cmp(pts(a), pts(b)));
        let ready_count = self.pending.partition_point(|frame| {
            earliest_unsubmitted.is_none_or(|cutoff| presentation_cmp(pts(frame), cutoff).is_lt())
        });
        let waiting = self.pending.split_off(ready_count);
        let ready = std::mem::replace(&mut self.pending, waiting);
        for frame in &ready {
            let position = pts(frame);
            if self
                .last
                .is_some_and(|last| !presentation_cmp(last, position).is_lt())
            {
                bail!("decoded video did not advance in presentation order");
            }
            self.last = Some(position);
        }
        Ok(ready)
    }
}

fn presentation_cmp(a: TimePoint, b: TimePoint) -> std::cmp::Ordering {
    (u128::from(a.units) * u128::from(b.scale.units_per_second))
        .cmp(&(u128::from(b.units) * u128::from(a.scale.units_per_second)))
}

fn earliest_unsubmitted_pts(samples: &[ChunkSample]) -> Vec<Option<TimePoint>> {
    let mut bounds = vec![None; samples.len() + 1];
    for (index, sample) in samples.iter().enumerate().rev() {
        bounds[index] = Some(match bounds[index + 1] {
            Some(next) if presentation_cmp(next, sample.pts).is_lt() => next,
            _ => sample.pts,
        });
    }
    bounds
}

fn transcode_h264_video_segment(
    _track: &PreparedVideoTrack,
    codec: VideoCodec,
    decoder_config: Vec<u8>,
    manifest: &ExtractedChunk,
    payload: &[u8],
    codec_pipeline: &mut NativeVideoCodecPipeline,
) -> Result<VideoSegment> {
    let encode_format = codec_pipeline.encode_format;
    let decode_format = codec_pipeline.decoder_output_format;
    let batch_packets = video_batch_packets_with_budget(
        decode_format,
        encode_format,
        codec_pipeline.policy.decoded_batch_bytes,
    )?;
    let presentation_bounds = earliest_unsubmitted_pts(&manifest.samples);
    let mut cpu_frames = PresentationQueue::new();
    #[cfg(target_os = "macos")]
    let mut native_frames = PresentationQueue::new();
    let mut encoded_frames = Vec::new();
    let mut output_decoder_config = None;
    let mut output_time_scale = None;
    let mut decoded_frame_count = 0;
    let mut encoded_bytes = 0usize;
    let hevc_length_size = if codec == VideoCodec::Hevc {
        Some(crate::codec::hevc::parse_hevc_decoder_config(&decoder_config)?.nalu_length_size)
    } else {
        None
    };
    let mut skip_initial_rasl = codec_pipeline.last_completed_index.is_none();
    let mut seen_irap = false;
    // Retain encoder state, but each independently requested HLS fragment
    // still needs a sync access unit at its first encoded presentation frame.
    let mut submitted_frame = false;

    let mut offset = 0;
    while offset < manifest.samples.len() {
        codec_pipeline.control.check()?;
        let pending = cpu_frames.pending.len();
        #[cfg(target_os = "macos")]
        let pending = pending + native_frames.pending.len();
        let capacity = batch_packets.saturating_sub(pending);
        if capacity == 0 {
            bail!("video presentation reorder exceeds decoded batch memory budget");
        }
        let end = (offset + capacity).min(manifest.samples.len());
        let mut decode_input = build_video_decode_input(
            codec,
            chunk_time_scale(manifest),
            Some(&decoder_config),
            &manifest.samples[offset..end],
            payload,
            end == manifest.samples.len(),
        )?;
        offset = end;
        let earliest_unsubmitted = presentation_bounds[end];
        if let Some(length_size) = hevc_length_size {
            // H.265 random access: leading RASL pictures at the initial CRA
            // may reference pictures before the seek and must not be decoded.
            // Preserve RASL pictures at subsequent IRAPs during continuous play.
            let mut retained = Vec::with_capacity(decode_input.packets.len());
            for packet in decode_input.packets {
                let kind = crate::codec::hevc::sample_vcl_type(packet.bytes, length_size)?;
                if kind.is_some_and(|kind| (16..=23).contains(&kind)) {
                    if seen_irap {
                        skip_initial_rasl = false;
                    }
                    seen_irap = true;
                }
                if !(skip_initial_rasl && matches!(kind, Some(8 | 9))) {
                    retained.push(packet);
                }
            }
            decode_input.packets = retained;
        }
        #[cfg(target_os = "macos")]
        let surface_output = if let (
            BgraDecoderSession::VideoToolbox(decoder),
            H264EncoderSession::VideoToolbox(encoder),
        ) = (&mut codec_pipeline.decoder, &mut codec_pipeline.encoder)
        {
            let decoded = decoder.decode_surfaces(&decode_input)?;
            decoded_frame_count += decoded.len();
            let mut surfaces = native_frames.take_ready(
                decoded,
                earliest_unsubmitted,
                |frame: &super::surface::AppleVideoFrame| frame.pts,
            )?;
            if surfaces.is_empty() {
                continue;
            }
            if !submitted_frame {
                surfaces[0].keyframe = true;
            }
            Some(encoder.encode_surfaces(&surfaces)?)
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let surface_output: Option<super::EncodedVideoOutput> = None;
        let encoded = if let Some(encoded) = surface_output {
            encoded
        } else {
            let decoded = codec_pipeline.decoder.decode(&decode_input)?;
            decoded_frame_count += decoded.frames.len();
            let frames = cpu_frames.take_ready(
                decoded.frames,
                earliest_unsubmitted,
                |frame: &super::DecodedVideoFrame| frame.pts,
            )?;
            if frames.is_empty() {
                continue;
            }
            let needs_scale = decode_format.width != encode_format.width
                || decode_format.height != encode_format.height;
            if needs_scale {
                codec_pipeline
                    .scaled_buffers
                    .resize_with(frames.len(), Vec::new);
                for (frame, buffer) in frames.iter().zip(&mut codec_pipeline.scaled_buffers) {
                    codec_pipeline.scaler.scale_into(&frame.pixels, buffer)?;
                }
            }
            let raw_frames = frames
                .iter()
                .enumerate()
                .map(|(index, frame)| RawVideoFrameRef {
                    pts: frame.pts,
                    // The encoder disables reordering, so presentation order is decode order.
                    dts: frame.pts,
                    duration: frame.duration,
                    bytes: if needs_scale {
                        &codec_pipeline.scaled_buffers[index]
                    } else {
                        &frame.pixels
                    },
                    keyframe: frame.keyframe || (!submitted_frame && index == 0),
                })
                .collect::<Vec<_>>();
            codec_pipeline.encoder.encode(&raw_frames)?
        };
        submitted_frame = true;
        for frame in &encoded.frames {
            encoded_bytes = encoded_bytes
                .checked_add(frame.payload.len())
                .ok_or_else(|| anyhow::anyhow!("encoded video byte count overflow"))?;
        }
        // Leave room for assembly while retained access-unit payloads are alive.
        codec_pipeline.policy.check(
            "encoded video",
            encoded_bytes,
            codec_pipeline.policy.output_bytes / 2,
        )?;
        output_time_scale = Some(encoded.stream.time_scale);
        if output_decoder_config.is_none() {
            output_decoder_config = encoded.stream.decoder_config;
        }
        encoded_frames.extend(encoded.frames);
    }

    let decoder_config = output_decoder_config
        .ok_or_else(|| anyhow::anyhow!("H.264 encoder did not return decoder config"))?;
    let fragment = fragment_track_from_encoded_video_frames(VIDEO_TRACK_ID, &encoded_frames)?;
    let default_sample_duration = encoded_frames
        .first()
        .map(|frame| frame.duration.units.max(1).min(u64::from(u32::MAX)) as u32)
        .unwrap_or(1);
    Ok(VideoSegment {
        fragment,
        sample_entry: Fmp4SampleEntry::Avc {
            codec_config: decoder_config,
            width: encode_format.width.min(u32::from(u16::MAX)) as u16,
            height: encode_format.height.min(u32::from(u16::MAX)) as u16,
        },
        timescale: output_time_scale
            .ok_or_else(|| anyhow::anyhow!("H.264 encoder emitted no frames"))?
            .units_per_second,
        default_sample_duration,
        codec: "h264".to_string(),
        decoded_frame_count,
        sample_count: encoded_frames.len(),
        encoded_frame_count: encoded_frames.len(),
        first_pts: encoded_frames.first().map(|frame| frame.pts),
    })
}

#[cfg(test)]
fn video_batch_packets(source: RawVideoFormat, output: RawVideoFormat) -> Result<usize> {
    video_batch_packets_with_budget(source, output, VIDEO_DECODE_BATCH_BYTES)
}

fn video_batch_packets_with_budget(
    source: RawVideoFormat,
    output: RawVideoFormat,
    budget: usize,
) -> Result<usize> {
    let pixels = u64::from(source.width)
        .checked_mul(u64::from(source.height))
        .and_then(|source_pixels| {
            if (source.width, source.height) == (output.width, output.height) {
                Some(source_pixels)
            } else {
                source_pixels.checked_add(u64::from(output.width) * u64::from(output.height))
            }
        })
        .ok_or_else(|| anyhow::anyhow!("video frame budget overflow"))?;
    let bytes = usize::try_from(
        pixels
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("video frame budget overflow"))?,
    )?;
    if bytes == 0 || bytes > budget {
        bail!("video frame exceeds decoded batch memory budget");
    }
    Ok((budget / bytes).clamp(1, VIDEO_DECODE_BATCH_PACKETS))
}

fn validate_segment_window(start: u32, count: u32, available: usize) -> Result<()> {
    let end = usize::try_from(start)?
        .checked_add(usize::try_from(count)?)
        .ok_or_else(|| anyhow::anyhow!("segment window overflow"))?;
    if end > available {
        bail!("segment window is out of range");
    }
    Ok(())
}

fn video_formats(
    track: &PreparedVideoTrack,
    options: &NativeFmp4TranscodeOptions,
) -> (RawVideoFormat, RawVideoFormat) {
    let (frame_rate_num, frame_rate_den) = frame_rate_ratio(track.frame_rate);
    let decode_format = RawVideoFormat {
        width: track.width,
        height: track.height,
        frame_rate_num,
        frame_rate_den,
        pixel_format: RawVideoPixelFormat::Bgra,
    };
    let output = if options.max_width.is_none() && options.max_height.is_none() {
        constrained_h264_format(decode_format)
    } else {
        constrained_h264_format_with_bounds(
            decode_format,
            options.max_width.unwrap_or(1920),
            options.max_height.unwrap_or(1080),
        )
    };
    (decode_format, output)
}

fn frame_rate_ratio(frame_rate: Option<f64>) -> (u32, u32) {
    let rate = frame_rate.filter(|rate| rate.is_finite() && *rate > 0.0);
    let Some(rate) = rate else {
        return (24, 1);
    };
    for (candidate, ratio) in [
        (23.976, (24_000, 1_001)),
        (29.97, (30_000, 1_001)),
        (59.94, (60_000, 1_001)),
    ] {
        if (rate - candidate).abs() < 0.01 {
            return ratio;
        }
    }
    let denominator = 1_000_u32;
    let numerator = (rate * f64::from(denominator))
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32;
    let divisor = gcd_u64(u64::from(numerator), u64::from(denominator)) as u32;
    (numerator / divisor, denominator / divisor)
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    a.max(1)
}

fn native_audio_segment(
    track: &PreparedAudioTrack,
    manifest: ExtractedChunk,
    payload: Vec<u8>,
    bitrate: u32,
) -> Result<AudioSegment> {
    match track.codec.as_str() {
        "opus" => transcode_compressed_audio_segment(
            AudioDecodeCodec::Opus,
            track.codec_private.as_deref(),
            manifest,
            payload,
            bitrate,
        ),
        "dts" => transcode_compressed_audio_segment(
            AudioDecodeCodec::Dts,
            None,
            manifest,
            payload,
            bitrate,
        ),
        "truehd" => transcode_compressed_audio_segment(
            AudioDecodeCodec::TrueHd,
            None,
            manifest,
            payload,
            bitrate,
        ),
        "aac" | "ac3" | "eac3" | "flac" | "alac" => {
            copy_native_audio_segment(track, manifest, payload)
        }
        other => bail!("selected audio track codec {other} is not supported by native fMP4 output"),
    }
}

fn transcode_compressed_audio_segment(
    codec: AudioDecodeCodec,
    codec_private: Option<&[u8]>,
    manifest: ExtractedChunk,
    payload: Vec<u8>,
    bitrate: u32,
) -> Result<AudioSegment> {
    let input = build_audio_decode_input(
        codec,
        chunk_time_scale(&manifest),
        &manifest.samples,
        &payload,
        codec == AudioDecodeCodec::TrueHd,
    )?;
    let decoded = match codec {
        AudioDecodeCodec::Opus => decode_opus_to_interleaved_i16(
            codec_private.ok_or_else(|| anyhow::anyhow!("missing OpusHead codec private data"))?,
            &input,
        )?,
        AudioDecodeCodec::TrueHd => decode_truehd_to_interleaved_i16(&input)?,
        AudioDecodeCodec::Dts => decode_dts_to_interleaved_i16(&input)?,
    };
    let codec_label = match codec {
        AudioDecodeCodec::Opus => "Opus",
        AudioDecodeCodec::TrueHd => "TrueHD",
        AudioDecodeCodec::Dts => "DTS",
    };
    let output_scale = decoded.format.sample_rate;
    let window_start = rescale_units(
        manifest.chunk.start.units,
        manifest.chunk.start.scale,
        output_scale,
    );
    let window_end = window_start.saturating_add(rescale_units(
        manifest.chunk.duration.units,
        manifest.chunk.duration.scale,
        output_scale,
    ));
    let channels = decoded.format.channels as usize;
    let mut first_sample = None;
    let mut reanchored = false;
    let mut pcm = Vec::new();
    for frame in &decoded.frames {
        let frame_start = frame.timing.start_sample;
        let frame_end = frame_start.saturating_add(u64::from(frame.timing.sample_count));
        let overlap_start = frame_start.max(window_start);
        let overlap_end = frame_end.min(window_end);
        if overlap_start >= overlap_end {
            continue;
        }
        let first_frame = first_sample.is_none();
        first_sample.get_or_insert(overlap_start);
        if first_frame {
            reanchored = frame.timing.reanchored || overlap_start != frame_start;
        }
        let skip_frames = usize::try_from(overlap_start.saturating_sub(frame_start))?;
        let take_frames = usize::try_from(overlap_end.saturating_sub(overlap_start))?;
        let sample_start = skip_frames
            .checked_mul(channels)
            .ok_or_else(|| anyhow::anyhow!("{codec_label} PCM crop offset overflowed"))?;
        let sample_count = take_frames
            .checked_mul(channels)
            .ok_or_else(|| anyhow::anyhow!("{codec_label} PCM crop length overflowed"))?;
        let sample_end = sample_start
            .checked_add(sample_count)
            .ok_or_else(|| anyhow::anyhow!("{codec_label} PCM crop range overflowed"))?;
        pcm.extend_from_slice(
            frame.samples.get(sample_start..sample_end).ok_or_else(|| {
                anyhow::anyhow!("{codec_label} PCM frame was shorter than declared")
            })?,
        );
    }
    let first_sample = first_sample.ok_or_else(|| {
        anyhow::anyhow!("{codec_label} decoder emitted no PCM in the segment window")
    })?;
    let mut encoded = encode_aac_from_interleaved_i16(decoded.format, &pcm, bitrate)?;
    for (index, frame) in encoded.frames.iter_mut().enumerate() {
        frame.timing.start_sample = frame.timing.start_sample.saturating_add(first_sample);
        frame.timing.pts.units = frame.timing.pts.units.saturating_add(first_sample);
        if index == 0 {
            frame.timing.reanchored = reanchored;
            frame.discontinuity = reanchored;
        }
    }

    let decoder_config = encoded
        .stream
        .decoder_config
        .clone()
        .ok_or_else(|| anyhow::anyhow!("AAC encoder returned no decoder configuration"))?;
    let channel_count = u16::try_from(encoded.stream.channels)
        .map_err(|_| anyhow::anyhow!("AAC channel count exceeds u16"))?;
    let timescale = encoded.stream.sample_rate;
    let default_sample_duration = encoded
        .frames
        .first()
        .map(|frame| frame.timing.sample_count.max(1))
        .unwrap_or(1);
    let first_pts = encoded.frames.first().map(|frame| frame.timing.pts);
    let fragment = fragment_track_from_encoded_audio_frames(AUDIO_TRACK_ID, &encoded.frames)?;

    Ok(AudioSegment {
        fragment,
        sample_entry: Fmp4SampleEntry::Aac {
            decoder_config,
            channel_count,
            sample_rate: timescale,
        },
        codec: "aac".to_string(),
        timescale,
        default_sample_duration,
        encoded_frame_count: encoded.frames.len(),
        first_pts,
    })
}

fn copy_native_audio_segment(
    track: &PreparedAudioTrack,
    manifest: ExtractedChunk,
    payload: Vec<u8>,
) -> Result<AudioSegment> {
    let timescale = chunk_time_scale(&manifest).units_per_second;
    let sample_entry = native_audio_sample_entry(track, &manifest.samples, &payload)?;
    let default_sample_duration = default_sample_duration(&manifest, timescale);
    let first_pts = manifest.samples.first().map(|sample| sample.pts);
    let fragment =
        fragment_track_from_chunk_samples(AUDIO_TRACK_ID, &manifest.samples, payload, timescale)?;
    Ok(AudioSegment {
        fragment,
        sample_entry,
        codec: fmp4_audio_codec_string(track),
        timescale,
        default_sample_duration,
        encoded_frame_count: 0,
        first_pts,
    })
}

fn native_audio_sample_entry(
    track: &PreparedAudioTrack,
    samples: &[ChunkSample],
    payload: &[u8],
) -> Result<Fmp4SampleEntry> {
    match track.codec.as_str() {
        "aac" => Ok(Fmp4SampleEntry::Aac {
            decoder_config: track
                .codec_private
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing Matroska AAC private data"))?,
            channel_count: track.channels.min(u32::from(u16::MAX)) as u16,
            sample_rate: track.sample_rate,
        }),
        "ac3" => {
            let frame = first_sample_payload(samples, payload)?;
            Ok(Fmp4SampleEntry::Ac3 {
                dac3: parse_ac3_specific_box(frame)?.dac3_payload(),
                channel_count: track.channels.min(u32::from(u16::MAX)) as u16,
                sample_rate: track.sample_rate,
            })
        }
        "eac3" => {
            let dec3 = match &track.codec_private {
                Some(config) if crate::codec::ac3::eac3_joc_complexity(config).is_some() => {
                    config.clone()
                }
                _ => {
                    parse_eac3_specific_box(first_sample_payload(samples, payload)?)?.dec3_payload()
                }
            };
            Ok(Fmp4SampleEntry::Eac3 {
                dec3,
                channel_count: track.channels.min(u32::from(u16::MAX)) as u16,
                sample_rate: track.sample_rate,
            })
        }
        "flac" => Ok(Fmp4SampleEntry::Flac {
            stream_info: track
                .codec_private
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing FLAC STREAMINFO"))?,
            channel_count: track.channels.min(u32::from(u16::MAX)) as u16,
            sample_rate: track.sample_rate,
        }),
        "alac" => Ok(Fmp4SampleEntry::Alac {
            codec_config: track
                .codec_private
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing ALAC codec config"))?,
            channel_count: track.channels.min(u32::from(u16::MAX)) as u16,
            sample_rate: track.sample_rate,
        }),
        other => bail!("selected audio track codec {other} is not supported by fMP4 packet-copy"),
    }
}

fn fmp4_audio_codec_string(track: &PreparedAudioTrack) -> String {
    match track.codec.as_str() {
        "aac" => "aac".to_string(),
        "ac3" => "ac-3".to_string(),
        "eac3" => "ec-3".to_string(),
        "flac" => "flac".to_string(),
        "alac" => "alac".to_string(),
        other => other.to_string(),
    }
}

fn first_sample_payload<'a>(samples: &[ChunkSample], payload: &'a [u8]) -> Result<&'a [u8]> {
    let sample = samples
        .first()
        .ok_or_else(|| anyhow::anyhow!("audio chunk has no samples"))?;
    let start = usize::try_from(sample.payload_offset)?;
    let size = usize::try_from(sample.byte_count)?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| anyhow::anyhow!("audio sample byte range overflowed"))?;
    payload
        .get(start..end)
        .ok_or_else(|| anyhow::anyhow!("audio sample byte range is outside chunk payload"))
}

fn default_sample_duration(chunk: &ExtractedChunk, timescale: u32) -> u32 {
    chunk
        .samples
        .first()
        .map(|sample| {
            rescale_units(sample.duration.units, sample.duration.scale, timescale)
                .max(1)
                .min(u64::from(u32::MAX)) as u32
        })
        .unwrap_or(1)
}

fn chunk_time_scale(chunk: &ExtractedChunk) -> TimeScale {
    chunk
        .samples
        .first()
        .map(|sample| sample.pts.scale)
        .unwrap_or(TimeScale::MILLIS)
}

fn rescale_units(units: u64, from: TimeScale, to_units_per_second: u32) -> u64 {
    if from.units_per_second == 0 || to_units_per_second == 0 {
        return 0;
    }
    let numerator = u128::from(units) * u128::from(to_units_per_second);
    let denominator = u128::from(from.units_per_second);
    ((numerator + (denominator / 2)) / denominator).min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile7_filter_retains_base_pictures_and_rewrites_sample_offsets() {
        let picture = [0, 3, 38, 1, 0xaa];
        let rpu = [0, 3, 124, 1, 0xbb];
        let enhancement = [0, 3, 126, 1, 0xcc];
        let mut payload = [picture, rpu, enhancement, picture, rpu].concat();
        let sample = |index, payload_offset, byte_count| ChunkSample {
            index,
            payload_offset,
            byte_count,
            pts: TimePoint::millis(40 * u64::from(index)),
            dts: TimePoint::millis(40 * u64::from(index)),
            duration: TimeDelta::millis(40),
            keyframe: true,
        };
        let mut samples = [sample(0, 0, 15), sample(1, 15, 10)];
        retain_hdr10_samples(&mut samples, &mut payload, 2).unwrap();
        assert_eq!(payload, [picture, picture].concat());
        assert_eq!(samples, [sample(0, 0, 5), sample(1, 5, 5)]);
        assert!(retain_hdr10_samples(&mut [sample(0, 0, 5)], &mut rpu.to_vec(), 2).is_err());
    }

    fn h264_rate_plan(durations: &[TimeDelta]) -> ChunkPlan {
        ChunkPlan {
            track_ids: vec!["v0".into()],
            chunks: durations
                .iter()
                .enumerate()
                .map(|(index, &duration)| NativeChunk {
                    index: index as u32,
                    start: TimePoint::zero(duration.scale),
                    duration,
                    packet_range: PacketRange { start: 0, end: 1 },
                    key_aligned: true,
                })
                .collect(),
        }
    }

    #[test]
    fn h264_rate_uses_the_longest_source_fragment_for_every_window() {
        let policy = crate::ResourcePolicy::default();
        let plan = h264_rate_plan(&[
            TimeDelta::millis(5_005),
            TimeDelta::millis(10_010),
            TimeDelta::millis(13_764),
        ]);
        let bitrate = resource_bounded_h264_bitrate(100_000_000, &plan, &policy).unwrap();
        assert_eq!(bitrate, 26_843_545);
        assert_eq!(
            bitrate,
            resource_bounded_h264_bitrate(
                100_000_000,
                &h264_rate_plan(&[TimeDelta::millis(13_764)]),
                &policy
            )
            .unwrap()
        );
        let retained_limit = policy.output_bytes / 2;
        assert_eq!(retained_limit, 64 * 1024 * 1024);
        assert!(u128::from(bitrate) * 15 / 8 <= retained_limit as u128 * 3 / 4);
    }

    #[test]
    fn h264_rate_preserves_lower_requests_and_short_source_fragments() {
        let policy = crate::ResourcePolicy::default();
        let long = h264_rate_plan(&[TimeDelta::millis(13_764)]);
        assert_eq!(
            resource_bounded_h264_bitrate(16_000_000, &long, &policy).unwrap(),
            16_000_000
        );
        let short = h264_rate_plan(&[TimeDelta::millis(2_000)]);
        assert_eq!(
            resource_bounded_h264_bitrate(100_000_000, &short, &policy).unwrap(),
            100_000_000
        );
        assert_eq!(
            resource_bounded_h264_bitrate(16_000_000, &h264_rate_plan(&[]), &policy).unwrap(),
            16_000_000
        );
    }

    #[test]
    fn h264_rate_obeys_custom_output_budgets_and_fractional_time_bases() {
        let policy = crate::ResourcePolicy {
            output_bytes: 32 * 1024 * 1024,
            ..Default::default()
        };
        // Just over two seconds must round up even when converting to whole
        // milliseconds would discard that final unit.
        let plan = h264_rate_plan(&[TimeDelta {
            units: 180_001,
            scale: TimeScale {
                units_per_second: 90_000,
            },
        }]);
        assert_eq!(
            resource_bounded_h264_bitrate(100_000_000, &plan, &policy).unwrap(),
            25_165_824
        );
    }

    #[test]
    fn h264_rate_rejects_invalid_or_unrepresentably_large_fragment_workloads() {
        let policy = crate::ResourcePolicy::default();
        for duration in [
            TimeDelta::millis(0),
            TimeDelta {
                units: 1,
                scale: TimeScale {
                    units_per_second: 0,
                },
            },
            TimeDelta {
                units: u64::MAX,
                scale: TimeScale {
                    units_per_second: 1,
                },
            },
        ] {
            assert!(
                resource_bounded_h264_bitrate(100_000_000, &h264_rate_plan(&[duration]), &policy)
                    .is_err()
            );
        }
        assert!(resource_bounded_h264_bitrate(0, &h264_rate_plan(&[]), &policy).is_err());
        let large_budget = crate::ResourcePolicy {
            output_bytes: usize::MAX,
            ..Default::default()
        };
        assert_eq!(
            resource_bounded_h264_bitrate(
                100_000_000,
                &h264_rate_plan(&[TimeDelta::millis(1)]),
                &large_budget
            )
            .unwrap(),
            100_000_000
        );
        let small_budget = crate::ResourcePolicy {
            output_bytes: 2,
            ..Default::default()
        };
        assert!(
            resource_bounded_h264_bitrate(
                100_000_000,
                &h264_rate_plan(&[TimeDelta::millis(10_000)]),
                &small_budget
            )
            .is_err()
        );
    }

    #[test]
    fn later_decode_batch_can_contain_earlier_presentation_frames() {
        let mut queue = PresentationQueue::new();
        let staged = queue
            .take_ready(
                vec![TimePoint::millis(0), TimePoint::millis(120)],
                Some(TimePoint::millis(40)),
                |frame| *frame,
            )
            .unwrap();
        assert_eq!(staged, vec![TimePoint::millis(0)]);

        let remainder = queue
            .take_ready(
                vec![TimePoint::millis(80), TimePoint::millis(40)],
                None,
                |frame| *frame,
            )
            .unwrap();
        assert_eq!(
            remainder,
            vec![
                TimePoint::millis(40),
                TimePoint::millis(80),
                TimePoint::millis(120)
            ]
        );
        assert!(
            queue
                .take_ready(vec![TimePoint::millis(100)], None, |frame| *frame)
                .is_err()
        );
    }

    #[test]
    fn chunk_durations_reach_the_next_keyframe_boundary() {
        let plan = ChunkPlan {
            track_ids: vec!["v0".into()],
            chunks: vec![
                NativeChunk {
                    index: 0,
                    start: TimePoint::millis(0),
                    duration: TimeDelta::millis(6_632),
                    packet_range: PacketRange { start: 0, end: 1 },
                    key_aligned: true,
                },
                NativeChunk {
                    index: 1,
                    start: TimePoint::millis(6_673),
                    duration: TimeDelta::millis(6_549),
                    packet_range: PacketRange { start: 1, end: 2 },
                    key_aligned: true,
                },
                NativeChunk {
                    index: 2,
                    start: TimePoint::millis(13_263),
                    duration: TimeDelta::millis(5_840),
                    packet_range: PacketRange { start: 2, end: 3 },
                    key_aligned: true,
                },
            ],
        };

        let normalized = normalize_chunk_durations(plan);

        assert_eq!(normalized.chunks[0].duration.as_millis(), 6_673);
        assert_eq!(normalized.chunks[1].duration.as_millis(), 6_590);
        assert_eq!(normalized.chunks[2].duration.as_millis(), 5_840);
    }

    #[test]
    fn packet_copy_audio_ranges_do_not_repeat_boundary_spanning_packets() {
        let bytes = vec![0_u8; 4];
        let packets = [0_u64, 32, 64, 96]
            .into_iter()
            .enumerate()
            .map(|(index, pts_ms)| PacketRef {
                source_offset: index as u64,
                size: 1,
                pts: TimePoint::millis(pts_ms),
                dts: TimePoint::millis(pts_ms),
                duration: TimeDelta::millis(32),
                keyframe: true,
            })
            .collect::<Vec<_>>();

        let (first, _) =
            extract_indexed_time_range(&bytes, "a0", &packets, (0, 50), 0, "eac3", None)
                .expect("first packet-copy range");
        let (second, _) =
            extract_indexed_time_range(&bytes, "a0", &packets, (50, 110), 1, "eac3", None)
                .expect("second packet-copy range");

        assert_eq!(first.chunk.packet_range, PacketRange { start: 0, end: 2 });
        assert_eq!(second.chunk.packet_range, PacketRange { start: 2, end: 4 });
        assert_eq!(first.samples.last().expect("first sample").index, 1);
        assert_eq!(second.samples.first().expect("second sample").index, 2);
    }

    #[test]
    fn decoder_backed_audio_keeps_boundary_preroll_for_cropping() {
        let bytes = vec![0_u8; 4];
        let packets = [0_u64, 32, 64, 96]
            .into_iter()
            .enumerate()
            .map(|(index, pts_ms)| PacketRef {
                source_offset: index as u64,
                size: 1,
                pts: TimePoint::millis(pts_ms),
                dts: TimePoint::millis(pts_ms),
                duration: TimeDelta::millis(32),
                keyframe: true,
            })
            .collect::<Vec<_>>();

        let (range, _) =
            extract_indexed_time_range(&bytes, "a0", &packets, (50, 110), 1, "dts", None)
                .expect("decoder-backed range");

        assert_eq!(range.chunk.packet_range, PacketRange { start: 1, end: 4 });
    }

    #[test]
    fn matroska_audio_selection_prefers_executable_alternate() {
        let tracks = vec![
            test_audio_track("dts", true),
            test_audio_track("truehd", false),
            test_audio_track("ac3", false),
        ];

        let (track_id, track) =
            select_matroska_audio_track(&tracks, None).expect("selected audio track");

        assert_eq!(track_id, "a0");
        assert_eq!(track.codec, "dts");
        let (explicit_id, explicit) =
            select_matroska_audio_track(&tracks, Some("a0")).expect("explicit audio track");
        assert_eq!(explicit_id, "a0");
        assert_eq!(explicit.codec, "dts");
    }

    #[test]
    fn mp4_dts_audio_is_routed_through_the_native_bridge() {
        let track = Mp4Track {
            index: 1,
            kind: Mp4TrackKind::Audio,
            codec: "dts".into(),
            duration_ms: Some(1_000),
            language: Some("eng".into()),
            title: None,
            default: true,
            forced: false,
            frame_rate: None,
            bitrate_bps: Some(1_500_000),
            dynamic_range: crate::container::mp4::Mp4DynamicRange::Unknown,
            pixel_format: None,
            width: None,
            height: None,
            channels: Some(6),
            sample_rate: Some(48_000),
            atmos: false,
        };

        assert!(mp4_audio_track_executable(&track));
    }

    #[test]
    fn transcodes_truehd_fixture_to_clocked_aac_fragment() {
        let payload = truehd::process::EXAMPLE_DATA.to_vec();
        let source_pts = TimePoint::millis(500);
        let manifest = ExtractedChunk {
            track_id: "a0".to_string(),
            chunk: NativeChunk {
                index: 0,
                start: source_pts,
                duration: TimeDelta::millis(10),
                packet_range: PacketRange { start: 0, end: 1 },
                key_aligned: true,
            },
            packet_count: 1,
            byte_count: payload.len() as u64,
            samples: vec![ChunkSample {
                index: 0,
                payload_offset: 0,
                byte_count: payload.len() as u32,
                pts: source_pts,
                dts: source_pts,
                duration: TimeDelta::millis(10),
                keyframe: true,
            }],
        };

        let segment = transcode_compressed_audio_segment(
            AudioDecodeCodec::TrueHd,
            None,
            manifest,
            payload,
            384_000,
        )
        .expect("transcode TrueHD fixture");

        assert_eq!(segment.codec, "aac");
        assert!(segment.encoded_frame_count > 0);
        assert_eq!(segment.fragment.samples.len(), segment.encoded_frame_count);
        assert!(!segment.fragment.payload.is_empty());
        assert_eq!(segment.first_pts.unwrap().as_millis(), 500);
        assert!(matches!(segment.sample_entry, Fmp4SampleEntry::Aac { .. }));
    }

    #[test]
    fn transcodes_dts_core_to_clocked_aac_fragment() {
        let config = oxideav_dts::EncoderConfig::new(48_000, 2).expect("DTS encoder config");
        let mut encoder = oxideav_dts::CoreEncoder::new(config).expect("DTS encoder");
        let left = vec![0.0_f64; 4_096];
        let right = vec![0.0_f64; 4_096];
        let mut encoded = encoder.push(&[&left, &right]).expect("encode DTS");
        encoded.extend(encoder.flush());
        assert!(!encoded.is_empty());

        let scale = TimeScale {
            units_per_second: 48_000,
        };
        let source_start = 24_000_u64;
        let mut payload = Vec::new();
        let samples = encoded
            .iter()
            .enumerate()
            .map(|(index, frame)| {
                let payload_offset = payload.len() as u64;
                payload.extend_from_slice(frame);
                let pts = TimePoint {
                    units: source_start + (index as u64 * 512),
                    scale,
                };
                ChunkSample {
                    index: index as u32,
                    payload_offset,
                    byte_count: frame.len() as u32,
                    pts,
                    dts: pts,
                    duration: TimeDelta { units: 512, scale },
                    keyframe: true,
                }
            })
            .collect::<Vec<_>>();
        let duration = (samples.len() as u64) * 512;
        let manifest = ExtractedChunk {
            track_id: "a0".to_string(),
            chunk: NativeChunk {
                index: 0,
                start: TimePoint {
                    units: source_start,
                    scale,
                },
                duration: TimeDelta {
                    units: duration,
                    scale,
                },
                packet_range: PacketRange {
                    start: 0,
                    end: samples.len() as u32,
                },
                key_aligned: true,
            },
            packet_count: samples.len() as u32,
            byte_count: payload.len() as u64,
            samples,
        };

        let segment = transcode_compressed_audio_segment(
            AudioDecodeCodec::Dts,
            None,
            manifest,
            payload,
            192_000,
        )
        .expect("transcode DTS Core");

        assert_eq!(segment.codec, "aac");
        assert!(segment.encoded_frame_count > 0);
        assert_eq!(segment.fragment.samples.len(), segment.encoded_frame_count);
        assert!(!segment.fragment.payload.is_empty());
        assert_eq!(segment.first_pts.expect("first PTS").units, source_start);
        assert!(matches!(segment.sample_entry, Fmp4SampleEntry::Aac { .. }));
    }

    #[test]
    fn transcodes_opus_packet_to_clocked_aac_fragment() {
        let mut encoder =
            opus_pure::OpusEncoder::new(48_000, 2, opus_pure::Application::Audio).unwrap();
        let mut payload = vec![0_u8; opus_pure::MAX_PACKET_BYTES];
        let size = encoder
            .encode_s16(&vec![0_i16; 960 * 2], 960, &mut payload)
            .unwrap();
        payload.truncate(size);
        let mut codec_private = Vec::from(*b"OpusHead");
        codec_private.extend_from_slice(&[1, 2]);
        codec_private.extend_from_slice(&0_u16.to_le_bytes());
        codec_private.extend_from_slice(&48_000_u32.to_le_bytes());
        codec_private.extend_from_slice(&0_i16.to_le_bytes());
        codec_private.push(0);
        let scale = TimeScale {
            units_per_second: 48_000,
        };
        let start = TimePoint {
            units: 48_000,
            scale,
        };
        let manifest = ExtractedChunk {
            track_id: "a0".to_string(),
            chunk: NativeChunk {
                index: 0,
                start,
                duration: TimeDelta { units: 960, scale },
                packet_range: PacketRange { start: 0, end: 1 },
                key_aligned: true,
            },
            packet_count: 1,
            byte_count: payload.len() as u64,
            samples: vec![ChunkSample {
                index: 0,
                payload_offset: 0,
                byte_count: payload.len() as u32,
                pts: start,
                dts: start,
                duration: TimeDelta { units: 960, scale },
                keyframe: true,
            }],
        };

        let segment = transcode_compressed_audio_segment(
            AudioDecodeCodec::Opus,
            Some(&codec_private),
            manifest,
            payload,
            192_000,
        )
        .expect("transcode Opus packet");

        assert_eq!(segment.codec, "aac");
        assert!(segment.encoded_frame_count > 0);
        assert_eq!(segment.first_pts.expect("first PTS").units, 48_000);
        assert!(matches!(segment.sample_entry, Fmp4SampleEntry::Aac { .. }));
    }

    #[test]
    fn request_quality_formats_preserve_aspect_and_do_not_upscale() {
        let source = RawVideoFormat {
            width: 3840,
            height: 1600,
            frame_rate_num: 24,
            frame_rate_den: 1,
            pixel_format: RawVideoPixelFormat::Bgra,
        };
        for (width, height, expected) in [
            (1920, 1080, (1920, 800)),
            (2560, 1440, (2560, 1066)),
            (3840, 2160, (3840, 1600)),
        ] {
            let output = constrained_h264_format_with_bounds(source, width, height);
            assert_eq!((output.width, output.height), expected);
        }
        let small = RawVideoFormat {
            width: 1280,
            height: 720,
            ..source
        };
        assert_eq!(
            constrained_h264_format_with_bounds(small, 3840, 2160),
            small
        );
        let invalid = NativeFmp4TranscodeOptions {
            max_width: Some(99999),
            ..Default::default()
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn scaler_borrows_frames_when_dimensions_already_match() {
        let pixels = [1_u8, 2, 3, 255, 4, 5, 6, 255];
        let scaled = scale_bgra(&pixels, 2, 1, 2, 1).expect("scale");

        assert!(matches!(scaled, std::borrow::Cow::Borrowed(_)));
        assert_eq!(scaled.as_ref(), pixels);
    }

    #[test]
    fn software_fallback_keeps_source_dimensions_and_bounds_batches() {
        let source = RawVideoFormat {
            width: 3_840,
            height: 2_160,
            frame_rate_num: 24_000,
            frame_rate_den: 1_001,
            pixel_format: RawVideoPixelFormat::Bgra,
        };
        let constrained = constrained_h264_format(source);

        // Empty AV1 config cannot open VideoToolbox; the in-band software
        // decoder must retain source dimensions even on macOS.
        let (_, actual) =
            BgraDecoderSession::new_scaled(VideoCodec::Av1, source, constrained, &[]).unwrap();
        assert_eq!(actual, source);
        assert_eq!(video_batch_packets(source, constrained).unwrap(), 1);
        assert!(validate_segment_window(0, u32::MAX, 20).is_err());
        assert!(validate_segment_window(19, 2, 20).is_err());
        assert!(validate_segment_window(19, 1, 20).is_ok());
    }

    #[test]
    fn half_scaler_averages_four_source_pixels() {
        let pixels = [
            0_u8, 0, 0, 0, 100, 100, 100, 100, 200, 200, 200, 200, 252, 252, 252, 252,
        ];
        let scaled = scale_bgra(&pixels, 2, 2, 1, 1).expect("scale");

        assert_eq!(scaled.as_ref(), [138, 138, 138, 138]);
    }

    #[test]
    fn transcode_playlist_uses_planned_durations_and_sequence() {
        let chunks = [
            NativeChunk {
                index: 4,
                start: TimePoint::millis(10_000),
                duration: TimeDelta::millis(4_125),
                packet_range: PacketRange { start: 0, end: 1 },
                key_aligned: true,
            },
            NativeChunk {
                index: 5,
                start: TimePoint::millis(14_125),
                duration: TimeDelta::millis(3_875),
                packet_range: PacketRange { start: 1, end: 2 },
                key_aligned: true,
            },
        ];

        let playlist = render_transcode_media_playlist(&chunks, "init.mp4", 4, true);

        assert!(playlist.contains("#EXT-X-TARGETDURATION:5"));
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:4"));
        assert!(playlist.contains("#EXTINF:4.125,\nseg-00004.m4s"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
    }

    fn test_audio_track(codec: &str, default: bool) -> MatroskaTrack {
        MatroskaTrack {
            index: 0,
            number: 1,
            kind: MatroskaTrackKind::Audio,
            codec: codec.to_string(),
            language: Some("eng".to_string()),
            name: None,
            default,
            forced: false,
            width: None,
            height: None,
            pixel_format: None,
            transfer_characteristics: None,
            channels: Some(6),
            sample_rate: Some(48_000),
            atmos: false,
            object_audio_candidate: false,
            default_duration_ns: None,
            codec_private: None,
            dolby_vision_config: None,
        }
    }
}
#[test]
fn failed_pipeline_is_recreated_before_retrying_next_segment() {
    let prepared = PreparedTranscode {
        separate_audio: false,
        copy_edits: Vec::new(),
        video_track_id: "v0".into(),
        audio_track_id: "a0".into(),
        video_track: PreparedVideoTrack {
            codec: "av1".into(),
            width: 32,
            height: 32,
            frame_rate: Some(24.0),
            hdr: false,
            source_sample_entry: None,
            dolby_vision_config: None,
        },
        audio_track: PreparedAudioTrack {
            codec: "aac".into(),
            channels: 2,
            sample_rate: 48_000,
            codec_private: None,
        },
        video_codec: VideoCodec::Av1,
        decoder_config: vec![],
        video_chunks: ChunkPlan {
            track_ids: vec!["v0".into()],
            chunks: vec![],
        },
        source_index: PreparedSourceIndex::Mp4 {
            video_packets: vec![],
            audio_packets: vec![],
        },
    };
    let options = NativeFmp4TranscodeOptions::default();
    let mut pipeline = NativeVideoCodecPipeline::new(&prepared, &options).unwrap();
    pipeline.mark_completed(0);
    pipeline.poisoned = true;
    pipeline.prepare_for(1, &prepared, &options).unwrap();
    assert_eq!(pipeline.stats().resets, 1);
    assert_eq!(pipeline.stats().decoder_sessions_created, 2);
    assert_eq!(pipeline.stats().reuses, 0);
    assert!(!pipeline.poisoned);
    // A failure before any segment completes must also recreate the pair.
    pipeline.poisoned = true;
    pipeline.prepare_for(1, &prepared, &options).unwrap();
    assert_eq!(pipeline.stats().resets, 2);
}
