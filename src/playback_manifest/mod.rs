use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    codec::aac::parse_audio_specific_config,
    container::matroska::{
        MatroskaTrack, MatroskaTrackKind, parse_basic_metadata as parse_matroska_basic_metadata,
        parse_chunk_plan as parse_matroska_chunk_plan,
    },
    container::mp4::{
        Mp4TrackKind, parse_basic_metadata, parse_chunk_plan_with_peak_bitrate, parse_codec_config,
    },
    packet::NativeChunk,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
/// Native playback manifest produced during media analysis.
pub struct NativePlaybackManifest {
    /// Manifest schema version.
    pub schema_version: u32,
    /// Source path represented by the manifest.
    #[serde(default)]
    pub source_path: String,
    /// Source duration in milliseconds when known.
    pub duration_ms: Option<u64>,
    /// Target chunk duration used to build track chunk plans.
    pub chunk_target_ms: u64,
    /// Tracks available for native playback.
    pub tracks: Vec<ManifestTrack>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
/// Track-level playback metadata and packet chunk plan.
pub struct ManifestTrack {
    /// Stable semantic track identifier such as `v0` or `a1`.
    pub id: String,
    /// Track kind, for example `video` or `audio`.
    pub kind: String,
    /// Normalized codec family identifier.
    pub codec: String,
    /// Browser or platform codec string when available.
    pub codec_string: Option<String>,
    /// Source Dolby Vision decoder configuration for Matroska remuxing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dolby_vision_config: Option<Vec<u8>>,
    /// Explicit source transfer range using HLS values PQ, HLG, or SDR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_range: Option<String>,
    /// Positive encoded video dimensions when known; absent for audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Positive encoded video height when known; absent for audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Maximum MP4 sample timing frequency, or Matroska declared default rate.
    /// Never an unlabeled average of variable frame durations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    /// ISO language tag when available.
    pub language: Option<String>,
    /// Track title from the container when available.
    pub title: Option<String>,
    /// Audio channel count for audio tracks.
    pub channels: Option<u32>,
    /// Audio sample rate for audio tracks.
    pub sample_rate: Option<u32>,
    /// Dolby Digital Plus JOC complexity index from the source configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eac3_joc_complexity: Option<u8>,
    /// Whether the container marks this track as default.
    pub default: bool,
    /// Whether the container marks this subtitle track as forced.
    pub forced: bool,
    /// Codec configuration box name when one is available.
    pub config_box: Option<String>,
    /// Hex-encoded decoder configuration bytes.
    pub decoder_config_hex: Option<String>,
    /// Maximum elementary-stream chunk bitrate, excluding mux overhead.
    /// Available when the bounded container sample tables provide packet sizes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_bitrate_bps: Option<u64>,
    /// Keyframe-aligned chunks for this track.
    pub chunks: Vec<NativeChunk>,
    /// Audio is extracted by source time windows, without a global packet index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub time_window_addressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Options for building an MP4 native playback manifest.
pub struct Mp4ManifestOptions {
    /// Target chunk duration in milliseconds.
    pub chunk_target_ms: u64,
    /// Whether audio tracks should be included.
    pub include_audio: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Options for building a Matroska native playback manifest.
pub struct MatroskaManifestOptions {
    /// Target chunk duration in milliseconds.
    pub chunk_target_ms: u64,
    /// Whether audio tracks should be included.
    pub include_audio: bool,
}

impl Default for MatroskaManifestOptions {
    fn default() -> Self {
        Self {
            chunk_target_ms: 4_000,
            include_audio: true,
        }
    }
}

impl Default for Mp4ManifestOptions {
    fn default() -> Self {
        Self {
            chunk_target_ms: 4_000,
            include_audio: true,
        }
    }
}

/// Builds a native playback manifest for an MP4/MOV source.
pub fn build_mp4_playback_manifest(
    bytes: &[u8],
    source_path: &Path,
    options: Mp4ManifestOptions,
) -> Option<NativePlaybackManifest> {
    let metadata = parse_basic_metadata(bytes);
    let mut tracks = Vec::new();

    if metadata
        .tracks
        .iter()
        .any(|track| track.kind == Mp4TrackKind::Video)
    {
        tracks.push(manifest_track(bytes, "v0", options.chunk_target_ms)?);
    }

    if options.include_audio {
        for track_id in mp4_audio_track_ids(&metadata.tracks) {
            if let Some(track) = manifest_track(bytes, &track_id, options.chunk_target_ms) {
                tracks.push(track);
            }
        }
    }

    Some(NativePlaybackManifest {
        schema_version: 2,
        source_path: source_path.display().to_string(),
        duration_ms: metadata.duration_ms,
        chunk_target_ms: options.chunk_target_ms,
        tracks,
    })
}

/// Build file-backed MP4 manifests one track at a time, retaining only headers
/// and the current track's exact sample tables for oversized multi-track sources.
pub(crate) fn build_file_mp4_playback_manifest(
    source: &crate::source::MediaSource,
    source_path: &Path,
    options: Mp4ManifestOptions,
) -> anyhow::Result<NativePlaybackManifest> {
    let metadata = parse_basic_metadata(source.as_ref());
    let mut ids = Vec::new();
    if metadata
        .tracks
        .iter()
        .any(|track| track.kind == Mp4TrackKind::Video)
    {
        ids.push("v0".to_string());
    }
    if options.include_audio {
        ids.extend(mp4_audio_track_ids(&metadata.tracks));
    }
    let mut tracks = Vec::new();
    for id in ids {
        let selected = source.mp4_metadata_for_tracks(&[&id])?;
        if let Some(track) = manifest_track(&selected, &id, options.chunk_target_ms) {
            tracks.push(track);
        } else if id == "v0" {
            anyhow::bail!("missing MP4 video manifest track");
        }
    }
    source.validate_current()?;
    Ok(NativePlaybackManifest {
        schema_version: 2,
        source_path: source_path.display().to_string(),
        duration_ms: metadata.duration_ms,
        chunk_target_ms: options.chunk_target_ms,
        tracks,
    })
}

/// Builds a native playback manifest for a Matroska/WebM source.
pub(crate) fn build_file_matroska_manifest(
    source: &crate::source::MediaSource,
    source_path: &Path,
    options: MatroskaManifestOptions,
) -> anyhow::Result<NativePlaybackManifest> {
    build_file_matroska_manifest_mode(source, source_path, options, false)
}

/// Import-time HLS needs video seek points and audio decoder metadata. Audio
/// packets are selected from the source by time at segment extraction.
pub(crate) fn build_file_matroska_streaming_manifest(
    source: &crate::source::MediaSource,
    source_path: &Path,
    options: MatroskaManifestOptions,
) -> anyhow::Result<NativePlaybackManifest> {
    build_file_matroska_manifest_mode(source, source_path, options, true)
}

/// Refresh E-AC-3 configuration without rebuilding any playback chunk plan.
pub(crate) fn read_eac3_joc_metadata(
    source: &crate::source::MediaSource,
) -> anyhow::Result<BTreeMap<String, Option<u8>>> {
    let tracks = match crate::container::sniff_container(source.as_ref()) {
        crate::container::ContainerKind::Mp4 | crate::container::ContainerKind::Mov => {
            let metadata = parse_basic_metadata(source.as_ref());
            mp4_audio_track_ids(&metadata.tracks)
                .into_iter()
                .filter_map(|id| {
                    let track = mp4_track_by_semantic_id(&metadata.tracks, &id)?;
                    (track.codec == "eac3").then(|| {
                        let complexity = parse_codec_config(source.as_ref(), Some(&id))
                            .as_ref()
                            .and_then(mp4_joc_complexity);
                        (id, complexity)
                    })
                })
                .collect()
        }
        crate::container::ContainerKind::Matroska | crate::container::ContainerKind::Webm => {
            let metadata = parse_matroska_basic_metadata(source.as_ref());
            let ids = matroska_audio_tracks(&metadata.tracks)
                .into_iter()
                .filter_map(|(id, track)| (track.codec == "eac3").then_some(id))
                .collect::<Vec<_>>();
            let selected = ids.iter().map(String::as_str).collect::<Vec<_>>();
            let values = source.matroska_index()?.eac3_joc_complexities(
                source,
                &selected,
                metadata.duration_ms.unwrap_or(30_000).min(30_000),
            )?;
            ids.into_iter().zip(values).collect()
        }
        _ => anyhow::bail!("unsupported source container for E-AC-3 metadata"),
    };
    source.validate_current()?;
    Ok(tracks)
}

fn mp4_joc_complexity(config: &crate::container::mp4::Mp4CodecConfig) -> Option<u8> {
    if config.config_box.as_deref()? != "dec3" {
        return None;
    }
    crate::codec::ac3::eac3_joc_complexity(&hex_bytes(config.description_hex.as_deref()?)?)
}

fn build_file_matroska_manifest_mode(
    source: &crate::source::MediaSource,
    source_path: &Path,
    options: MatroskaManifestOptions,
    streaming: bool,
) -> anyhow::Result<NativePlaybackManifest> {
    let metadata = parse_matroska_basic_metadata(source.as_ref());
    let mut selected = Vec::new();
    let mut video_index = 0;
    let mut audio_index = 0;
    for track in &metadata.tracks {
        let id = match track.kind {
            MatroskaTrackKind::Video => next_semantic_track_id("v", &mut video_index),
            MatroskaTrackKind::Audio => next_semantic_track_id("a", &mut audio_index),
            _ => continue,
        };
        if track.kind == MatroskaTrackKind::Audio && !options.include_audio {
            continue;
        }
        selected.push((id, track));
    }
    let ids = selected
        .iter()
        .filter(|(_, track)| !streaming || track.kind != MatroskaTrackKind::Audio)
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>();
    let plans = source.matroska_chunk_plans(&ids, options.chunk_target_ms)?;
    let mut tracks = Vec::new();
    if streaming {
        let audio_ids = selected
            .iter()
            .filter(|(_, track)| track.kind == MatroskaTrackKind::Audio)
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>();
        if !audio_ids.is_empty() {
            let first_end = plans
                .first()
                .and_then(|plan| plan.chunks.first())
                .map(|chunk| chunk.start.as_millis().saturating_add(1000))
                .unwrap_or(1000)
                // A valid mux may delay its first audio packets. Presence is
                // an early-exit probe, not a requirement for audio at time zero.
                .max(30_000)
                .min(metadata.duration_ms.unwrap_or(30_000));
            let sample = source
                .matroska_index()?
                .tracks_present(source, &audio_ids, 0, first_end);
            if !sample.unwrap_or(false) {
                return build_file_matroska_manifest_mode(source, source_path, options, false);
            }
        }
    }
    let mut plans = plans.into_iter();
    let eac3_ids = selected
        .iter()
        .filter(|(_, track)| track.kind == MatroskaTrackKind::Audio && track.codec == "eac3")
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>();
    let mut joc = if eac3_ids.is_empty() {
        Vec::new()
    } else {
        source
            .matroska_index()?
            .eac3_joc_complexities(
                source,
                &eac3_ids,
                metadata.duration_ms.unwrap_or(30_000).min(30_000),
            )
            .unwrap_or_default()
    }
    .into_iter();
    for (id, track) in selected {
        let time_window_addressed = streaming && track.kind == MatroskaTrackKind::Audio;
        let chunks = if time_window_addressed {
            Vec::new()
        } else {
            plans
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing Matroska track plan"))?
                .chunks
        };
        let private = track.codec_private.as_deref();
        tracks.push(ManifestTrack {
            id: id.clone(),
            kind: matroska_track_kind_name(track.kind).into(),
            codec: track.codec.clone(),
            codec_string: matroska_codec_string(track, private),
            dolby_vision_config: track.dolby_vision_config.clone(),
            video_range: (track.kind == MatroskaTrackKind::Video)
                .then(|| track.video_range())
                .flatten()
                .map(str::to_string),
            width: track
                .width
                .filter(|value| track.kind == MatroskaTrackKind::Video && *value > 0),
            height: track
                .height
                .filter(|value| track.kind == MatroskaTrackKind::Video && *value > 0),
            frame_rate: matroska_declared_frame_rate(track),
            language: track.language.clone(),
            title: track.name.clone(),
            channels: track.channels,
            sample_rate: track.sample_rate,
            eac3_joc_complexity: if track.kind == MatroskaTrackKind::Audio && track.codec == "eac3"
            {
                joc.next().flatten()
            } else {
                None
            },
            default: track.default,
            forced: track.forced,
            config_box: matroska_config_box(track, private).map(str::to_string),
            decoder_config_hex: private.map(hex_string),
            peak_bitrate_bps: None,
            chunks,
            time_window_addressed,
        });
    }
    source.validate_current()?;
    Ok(NativePlaybackManifest {
        schema_version: 2,
        source_path: source_path.display().to_string(),
        duration_ms: metadata.duration_ms,
        chunk_target_ms: options.chunk_target_ms,
        tracks,
    })
}

/// Builds a native playback manifest from an owned Matroska/WebM byte slice.
pub fn build_matroska_playback_manifest(
    bytes: &[u8],
    source_path: &Path,
    options: MatroskaManifestOptions,
) -> Option<NativePlaybackManifest> {
    let metadata = parse_matroska_basic_metadata(bytes);
    let mut tracks = Vec::new();

    if let Some(video) = metadata
        .tracks
        .iter()
        .filter(|track| track.kind == MatroskaTrackKind::Video)
        .find(|track| matches!(track.codec.as_str(), "h264" | "hevc"))
    {
        tracks.push(matroska_manifest_track(
            bytes,
            video,
            "v0",
            options.chunk_target_ms,
            metadata.duration_ms,
        )?);
    }

    if options.include_audio {
        for (track_id, audio) in matroska_audio_tracks(&metadata.tracks) {
            if let Some(track) = matroska_manifest_track(
                bytes,
                audio,
                &track_id,
                options.chunk_target_ms,
                metadata.duration_ms,
            ) {
                tracks.push(track);
            }
        }
    }

    Some(NativePlaybackManifest {
        schema_version: 2,
        source_path: source_path.display().to_string(),
        duration_ms: metadata.duration_ms,
        chunk_target_ms: options.chunk_target_ms,
        tracks,
    })
}

fn mp4_audio_track_ids(tracks: &[crate::container::mp4::Mp4Track]) -> Vec<String> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;
    let mut out = Vec::new();
    for track in tracks {
        let track_id = match track.kind {
            Mp4TrackKind::Video => next_semantic_track_id("v", &mut video_index),
            Mp4TrackKind::Audio => next_semantic_track_id("a", &mut audio_index),
            Mp4TrackKind::Subtitle => next_semantic_track_id("s", &mut subtitle_index),
            Mp4TrackKind::Unknown => next_semantic_track_id("x", &mut unknown_index),
        };
        if track.kind == Mp4TrackKind::Audio {
            out.push(track_id);
        }
    }
    out
}

fn matroska_audio_tracks(tracks: &[MatroskaTrack]) -> Vec<(String, &MatroskaTrack)> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;
    let mut out = Vec::new();
    for track in tracks {
        let track_id = match track.kind {
            MatroskaTrackKind::Video => next_semantic_track_id("v", &mut video_index),
            MatroskaTrackKind::Audio => next_semantic_track_id("a", &mut audio_index),
            MatroskaTrackKind::Subtitle => next_semantic_track_id("s", &mut subtitle_index),
            MatroskaTrackKind::Unknown => next_semantic_track_id("x", &mut unknown_index),
        };
        if track.kind == MatroskaTrackKind::Audio {
            out.push((track_id, track));
        }
    }
    out
}

fn next_semantic_track_id(prefix: &str, counter: &mut u32) -> String {
    let id = format!("{prefix}{counter}");
    *counter = counter.saturating_add(1);
    id
}

fn manifest_track(bytes: &[u8], track_id: &str, target_ms: u64) -> Option<ManifestTrack> {
    let config = parse_codec_config(bytes, Some(track_id))?;
    let eac3_joc_complexity = mp4_joc_complexity(&config);
    let (plan, peak_bitrate_bps) =
        parse_chunk_plan_with_peak_bitrate(bytes, Some(track_id), target_ms)?;
    let metadata = parse_basic_metadata(bytes);
    let track_meta = mp4_track_by_semantic_id(&metadata.tracks, track_id);
    let codec_string = if matches!(config.sample_entry.as_str(), "dvh1" | "dvhe") {
        // A Dolby Vision sample entry requires its own configuration record.
        // Do not relabel a malformed/missing record as an HEVC base layer.
        config.codec_string.clone()
    } else {
        config
            .codec_string
            .clone()
            .or_else(|| {
                codec_string_from_decoder_config(
                    config.codec.as_str(),
                    config.description_hex.as_deref(),
                )
            })
            .or_else(|| fallback_codec_string(config.codec.as_str()))
    };
    Some(ManifestTrack {
        id: config.track_id,
        kind: config.track_kind,
        codec_string,
        dolby_vision_config: None,
        video_range: config
            .source_video_sample_entry
            .as_ref()
            .and_then(|entry| entry.video_range())
            .map(str::to_string),
        width: track_meta
            .filter(|track| track.kind == Mp4TrackKind::Video)
            .and_then(|track| track.width)
            .filter(|value| *value > 0),
        height: track_meta
            .filter(|track| track.kind == Mp4TrackKind::Video)
            .and_then(|track| track.height)
            .filter(|value| *value > 0),
        frame_rate: config
            .maximum_frame_rate
            .filter(|value| value.is_finite() && *value > 0.0),
        codec: config.codec,
        language: track_meta.and_then(|track| track.language.clone()),
        title: track_meta.and_then(|track| track.title.clone()),
        channels: track_meta.and_then(|track| track.channels),
        sample_rate: track_meta.and_then(|track| track.sample_rate),
        eac3_joc_complexity,
        default: track_meta.map(|track| track.default).unwrap_or(false),
        forced: track_meta.map(|track| track.forced).unwrap_or(false),
        config_box: config.config_box,
        decoder_config_hex: config.description_hex,
        peak_bitrate_bps,
        chunks: plan.chunks,
        time_window_addressed: false,
    })
}

fn mp4_track_by_semantic_id<'a>(
    tracks: &'a [crate::container::mp4::Mp4Track],
    target_id: &str,
) -> Option<&'a crate::container::mp4::Mp4Track> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;
    for track in tracks {
        let track_id = match track.kind {
            Mp4TrackKind::Video => next_semantic_track_id("v", &mut video_index),
            Mp4TrackKind::Audio => next_semantic_track_id("a", &mut audio_index),
            Mp4TrackKind::Subtitle => next_semantic_track_id("s", &mut subtitle_index),
            Mp4TrackKind::Unknown => next_semantic_track_id("x", &mut unknown_index),
        };
        if track_id == target_id {
            return Some(track);
        }
    }
    None
}

fn fallback_codec_string(codec: &str) -> Option<String> {
    match codec {
        "ac3" => Some("ac-3".to_string()),
        "eac3" => Some("ec-3".to_string()),
        _ => None,
    }
}

fn codec_string_from_decoder_config(codec: &str, config_hex: Option<&str>) -> Option<String> {
    let config = hex_bytes(config_hex?)?;
    match codec {
        "aac" => parse_audio_specific_config(&config)
            .ok()
            .map(|config| format!("mp4a.40.{}", config.object_type)),
        _ => None,
    }
}

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let clean = hex.trim();
    if !clean.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for chunk in clean.as_bytes().as_chunks::<2>().0 {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn matroska_manifest_track(
    bytes: &[u8],
    track: &MatroskaTrack,
    track_id: &str,
    target_ms: u64,
    duration_ms: Option<u64>,
) -> Option<ManifestTrack> {
    let chunks = parse_matroska_chunk_plan(bytes, Some(track_id), target_ms)
        .map(|plan| plan.chunks)
        .or_else(|| Some(duration_chunks(duration_ms?, target_ms)))?;
    let private = track.codec_private.as_deref();
    Some(ManifestTrack {
        id: track_id.to_string(),
        kind: matroska_track_kind_name(track.kind).to_string(),
        codec: track.codec.clone(),
        codec_string: matroska_codec_string(track, private),
        dolby_vision_config: track.dolby_vision_config.clone(),
        video_range: (track.kind == MatroskaTrackKind::Video)
            .then(|| track.video_range())
            .flatten()
            .map(str::to_string),
        width: track
            .width
            .filter(|value| track.kind == MatroskaTrackKind::Video && *value > 0),
        height: track
            .height
            .filter(|value| track.kind == MatroskaTrackKind::Video && *value > 0),
        frame_rate: matroska_declared_frame_rate(track),
        language: track.language.clone(),
        title: track.name.clone(),
        channels: track.channels,
        sample_rate: track.sample_rate,
        eac3_joc_complexity: None,
        default: track.default,
        forced: track.forced,
        config_box: matroska_config_box(track, private).map(str::to_string),
        decoder_config_hex: private.map(hex_string),
        peak_bitrate_bps: None,
        chunks,
        time_window_addressed: false,
    })
}

fn matroska_declared_frame_rate(track: &MatroskaTrack) -> Option<f64> {
    if track.kind != MatroskaTrackKind::Video {
        return None;
    }
    let duration = track.default_duration_ns.filter(|duration| *duration > 0)?;
    let frequency = 1_000_000_000.0 / duration as f64;
    (frequency.is_finite() && frequency > 0.0).then_some(frequency)
}

fn duration_chunks(duration_ms: u64, target_ms: u64) -> Vec<NativeChunk> {
    if duration_ms == 0 || target_ms == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0_u64;
    while start < duration_ms {
        let len = duration_ms.saturating_sub(start).min(target_ms);
        chunks.push(NativeChunk {
            index: chunks.len() as u32,
            start: crate::packet::TimePoint::millis(start),
            duration: crate::packet::TimeDelta::millis(len),
            packet_range: crate::packet::PacketRange { start: 0, end: 0 },
            key_aligned: true,
        });
        start = start.saturating_add(len);
    }
    chunks
}

fn matroska_track_kind_name(kind: MatroskaTrackKind) -> &'static str {
    match kind {
        MatroskaTrackKind::Video => "video",
        MatroskaTrackKind::Audio => "audio",
        MatroskaTrackKind::Subtitle => "subtitle",
        MatroskaTrackKind::Unknown => "unknown",
    }
}

fn matroska_config_box(track: &MatroskaTrack, private: Option<&[u8]>) -> Option<&'static str> {
    match (track.codec.as_str(), private) {
        ("h264", Some(_)) => Some("avcC"),
        ("hevc", Some(_)) => Some("hvcC"),
        ("aac", Some(_)) => Some("asc"),
        _ => None,
    }
}

fn matroska_codec_string(track: &MatroskaTrack, private: Option<&[u8]>) -> Option<String> {
    match (track.codec.as_str(), private) {
        ("h264", Some(config)) if config.len() >= 4 => Some(format!(
            "avc1.{:02X}{:02X}{:02X}",
            config[1], config[2], config[3]
        )),
        ("hevc", Some(_)) if track.dolby_vision_config.is_some() => {
            let config = track.dolby_vision_config.as_ref()?;
            Some(format!(
                "dvh1.{:02}.{:02}",
                config[2] >> 1,
                ((config[2] & 1) << 5) | (config[3] >> 3)
            ))
        }
        ("hevc", Some(config)) => hevc_codec_string(config),
        ("aac", Some(config)) => parse_audio_specific_config(config)
            .ok()
            .map(|config| format!("mp4a.40.{}", config.object_type)),
        _ => None,
    }
}

fn hevc_codec_string(config: &[u8]) -> Option<String> {
    crate::container::mp4::hevc_codec_string(config, b"hev1")
}

fn hex_string(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn builds_mp4_manifest_with_video_and_audio_tracks() {
        let data = fixture_mp4();
        let manifest = build_mp4_playback_manifest(
            &data,
            &PathBuf::from("/tmp/sample.mp4"),
            Mp4ManifestOptions {
                chunk_target_ms: 2_000,
                include_audio: true,
            },
        )
        .unwrap();

        assert_eq!(manifest.schema_version, 2);
        assert_eq!(manifest.duration_ms, Some(3_000));
        assert_eq!(manifest.tracks.len(), 3);
        assert_eq!(manifest.tracks[0].id, "v0");
        assert_eq!(manifest.tracks[0].width, Some(1920));
        assert_eq!(manifest.tracks[0].height, Some(1080));
        assert_eq!(manifest.tracks[0].frame_rate, Some(1.0));
        assert!(
            manifest
                .tracks
                .iter()
                .skip(1)
                .all(|track| track.width.is_none()
                    && track.height.is_none()
                    && track.frame_rate.is_none())
        );
        assert_eq!(
            manifest.tracks[0].codec_string.as_deref(),
            Some("avc1.64001F")
        );
        assert_eq!(manifest.tracks[0].chunks.len(), 2);
        assert_eq!(manifest.tracks[1].id, "a0");
        assert_eq!(
            manifest.tracks[1].codec_string.as_deref(),
            Some("mp4a.40.2")
        );
        assert_eq!(manifest.tracks[2].id, "a1");
        assert_eq!(
            manifest.tracks[2].codec_string.as_deref(),
            Some("mp4a.40.2")
        );
    }

    #[test]
    fn derives_aac_codec_string_from_decoder_config_hex() {
        assert_eq!(
            codec_string_from_decoder_config("aac", Some("1190")).as_deref(),
            Some("mp4a.40.2")
        );
        assert_eq!(codec_string_from_decoder_config("aac", Some("bad")), None);
        assert_eq!(codec_string_from_decoder_config("ac3", Some("1190")), None);
    }

    #[test]
    fn derives_hevc_codec_string_with_reversed_compatibility_flags() {
        let mut config = vec![0_u8; 23];
        config[1] = 0x22;
        config[2..6].copy_from_slice(&0x2000_0000_u32.to_be_bytes());
        config[12] = 153;

        assert_eq!(hevc_codec_string(&config).as_deref(), Some("hev1.2.4.H153"));
        config[6] = 0xb0;
        assert_eq!(
            hevc_codec_string(&config).as_deref(),
            Some("hev1.2.4.H153.B0")
        );
    }

    #[test]
    fn manifest_video_range_requires_explicit_source_color_transfer() {
        for (transfer, expected) in [
            (None, None),
            (Some(16), Some("PQ")),
            (Some(18), Some("HLG")),
            (Some(1), Some("SDR")),
            (Some(2), None),
        ] {
            let data = fixture_mp4_with_color(transfer);
            let manifest = build_mp4_playback_manifest(
                &data,
                Path::new("sample.mp4"),
                Mp4ManifestOptions::default(),
            )
            .unwrap();
            assert_eq!(manifest.tracks[0].video_range.as_deref(), expected);
            assert!(
                manifest
                    .tracks
                    .iter()
                    .skip(1)
                    .all(|track| track.video_range.is_none())
            );
            let encoded = serde_json::to_value(&manifest).unwrap();
            assert_eq!(
                encoded["tracks"][0]
                    .get("videoRange")
                    .and_then(|value| value.as_str()),
                expected
            );
            let mut legacy = encoded;
            for field in ["videoRange", "width", "height", "frameRate"] {
                legacy["tracks"][0].as_object_mut().unwrap().remove(field);
            }
            assert!(
                serde_json::from_value::<NativePlaybackManifest>(legacy)
                    .unwrap()
                    .tracks[0]
                    .video_range
                    .is_none()
            );
        }
    }

    fn fixture_mp4() -> Vec<u8> {
        fixture_mp4_with_color(None)
    }

    fn fixture_mp4_with_color(transfer: Option<u16>) -> Vec<u8> {
        let mut config = atom(b"avcC", &[1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0, 0]);
        if let Some(transfer) = transfer {
            let mut color = b"nclx".to_vec();
            color.extend_from_slice(&9_u16.to_be_bytes());
            color.extend_from_slice(&transfer.to_be_bytes());
            color.extend_from_slice(&9_u16.to_be_bytes());
            color.push(0);
            config.extend_from_slice(&atom(b"colr", &color));
        }
        let video = trak(
            b"vide",
            b"avc1",
            video_sample_entry_payload(Some((1920, 1080)), &config),
            &[100, 120, 140],
            &[1000, 1000, 1000],
            &[1, 3],
            &[500, 900],
            &[(1, 2), (2, 1)],
        );
        let audio = trak(
            b"soun",
            b"mp4a",
            audio_sample_entry_payload(
                2,
                48_000,
                &atom(
                    b"esds",
                    &[
                        [0, 0, 0, 0].as_slice(),
                        &es_descriptor(&decoder_config_descriptor(&decoder_specific_descriptor(
                            &[0x12, 0x10],
                        ))),
                    ]
                    .concat(),
                ),
            ),
            &[10, 10, 10],
            &[1000, 1000, 1000],
            &[1, 2, 3],
            &[1000, 1100, 1200],
            &[(1, 1)],
        );
        let audio_secondary = trak(
            b"soun",
            b"mp4a",
            audio_sample_entry_payload(
                2,
                48_000,
                &atom(
                    b"esds",
                    &[
                        [0, 0, 0, 0].as_slice(),
                        &es_descriptor(&decoder_config_descriptor(&decoder_specific_descriptor(
                            &[0x12, 0x10],
                        ))),
                    ]
                    .concat(),
                ),
            ),
            &[12, 12, 12],
            &[1000, 1000, 1000],
            &[1, 2, 3],
            &[1300, 1400, 1500],
            &[(1, 1)],
        );

        let mut data = atom(
            b"ftyp",
            &[
                b"isom".as_slice(),
                &0_u32.to_be_bytes(),
                b"isom".as_slice(),
                b"mp42".as_slice(),
            ]
            .concat(),
        );
        data.extend_from_slice(&atom(
            b"moov",
            &[mvhd(1000, 3000), video, audio, audio_secondary].concat(),
        ));
        data
    }

    #[allow(clippy::too_many_arguments)]
    fn trak(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        sample_entry_payload: Vec<u8>,
        sample_sizes: &[u32],
        sample_durations: &[u32],
        sync_samples: &[u32],
        chunk_offsets: &[u32],
        sample_to_chunk: &[(u32, u32)],
    ) -> Vec<u8> {
        atom(
            b"trak",
            &[
                tkhd(Some((1920, 1080))),
                atom(
                    b"mdia",
                    &[
                        mdhd(1000, sample_durations.iter().sum()),
                        hdlr(handler),
                        atom(
                            b"minf",
                            &atom(
                                b"stbl",
                                &[
                                    stsd(sample_entry, &sample_entry_payload),
                                    stts(sample_durations),
                                    stss(sync_samples),
                                    stsc(sample_to_chunk),
                                    stsz(sample_sizes),
                                    stco(chunk_offsets),
                                ]
                                .concat(),
                            ),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        )
    }

    fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0_u8; 20];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        atom(b"mvhd", &payload)
    }

    fn tkhd(size: Option<(u32, u32)>) -> Vec<u8> {
        let mut payload = vec![0_u8; 84];
        if let Some((w, h)) = size {
            payload[76..80].copy_from_slice(&(w << 16).to_be_bytes());
            payload[80..84].copy_from_slice(&(h << 16).to_be_bytes());
        }
        atom(b"tkhd", &payload)
    }

    fn mdhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0_u8; 20];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        atom(b"mdhd", &payload)
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0_u8; 12];
        payload[8..12].copy_from_slice(handler);
        atom(b"hdlr", &payload)
    }

    fn stsd(sample_entry: &[u8; 4], entry_payload: &[u8]) -> Vec<u8> {
        let entry = atom(sample_entry, entry_payload);
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&1_u32.to_be_bytes());
        payload.extend_from_slice(&entry);
        atom(b"stsd", &payload)
    }

    fn stts(sample_durations: &[u32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&(sample_durations.len() as u32).to_be_bytes());
        for duration in sample_durations {
            payload.extend_from_slice(&1_u32.to_be_bytes());
            payload.extend_from_slice(&duration.to_be_bytes());
        }
        atom(b"stts", &payload)
    }

    fn stss(sync_samples: &[u32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
        for sample in sync_samples {
            payload.extend_from_slice(&sample.to_be_bytes());
        }
        atom(b"stss", &payload)
    }

    fn stsc(entries: &[(u32, u32)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (first_chunk, samples_per_chunk) in entries {
            payload.extend_from_slice(&first_chunk.to_be_bytes());
            payload.extend_from_slice(&samples_per_chunk.to_be_bytes());
            payload.extend_from_slice(&1_u32.to_be_bytes());
        }
        atom(b"stsc", &payload)
    }

    fn stsz(sample_sizes: &[u32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&0_u32.to_be_bytes());
        payload.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
        for size in sample_sizes {
            payload.extend_from_slice(&size.to_be_bytes());
        }
        atom(b"stsz", &payload)
    }

    fn stco(chunk_offsets: &[u32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
        for offset in chunk_offsets {
            payload.extend_from_slice(&offset.to_be_bytes());
        }
        atom(b"stco", &payload)
    }

    fn video_sample_entry_payload(size: Option<(u32, u32)>, child_boxes: &[u8]) -> Vec<u8> {
        let mut payload = vec![0_u8; 78];
        if let Some((w, h)) = size {
            payload[24..26].copy_from_slice(&(w as u16).to_be_bytes());
            payload[26..28].copy_from_slice(&(h as u16).to_be_bytes());
        }
        payload.extend_from_slice(child_boxes);
        payload
    }

    fn audio_sample_entry_payload(channels: u16, sample_rate: u32, child_boxes: &[u8]) -> Vec<u8> {
        let mut payload = vec![0_u8; 28];
        payload[16..18].copy_from_slice(&channels.to_be_bytes());
        payload[24..28].copy_from_slice(&(sample_rate << 16).to_be_bytes());
        payload.extend_from_slice(child_boxes);
        payload
    }

    fn es_descriptor(nested: &[u8]) -> Vec<u8> {
        descriptor(0x03, &[[0, 1, 0].as_slice(), nested].concat())
    }

    fn decoder_config_descriptor(nested: &[u8]) -> Vec<u8> {
        descriptor(
            0x04,
            &[
                [0x40, 0x15].as_slice(),
                &[0, 0, 0],
                &128_000_u32.to_be_bytes(),
                &128_000_u32.to_be_bytes(),
                nested,
            ]
            .concat(),
        )
    }

    fn decoder_specific_descriptor(config: &[u8]) -> Vec<u8> {
        descriptor(0x05, config)
    }

    fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 0x80);
        let mut out = Vec::with_capacity(payload.len() + 2);
        out.push(tag);
        out.push(payload.len() as u8);
        out.extend_from_slice(payload);
        out
    }

    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }
}
