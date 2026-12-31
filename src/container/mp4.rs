mod atom;
pub(crate) mod dolby_recovery;
#[cfg(test)]
use crate::packet::{
    ExtractedChunk, PacketExtractError, extract_packet_payload, packet_samples_for_range,
    plan_track_chunks,
};

pub(crate) fn validate_metadata_budget(bytes: &[u8], limits: ParseLimits) -> anyhow::Result<()> {
    let mut budget = super::ParseBudget::new(limits);
    let mut largest_track_samples = 0usize;
    let mut second_largest_track_samples = 0usize;
    let mut pending = vec![(bytes, 0)];
    while let Some((bytes, depth)) = pending.pop() {
        for atom in AtomIter::new(bytes) {
            let nested = matches!(
                &atom.kind,
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"udta" | b"edts"
            );
            let allocation = if &atom.kind == b"mdat" || nested {
                0
            } else {
                atom.payload.len()
            };
            budget.visit(depth, &atom.kind == b"trak", allocation)?;
            if &atom.kind == b"stsz" && atom.payload.len() >= 12 {
                let samples = read_u32(&atom.payload[8..12]).unwrap_or(0) as usize;
                if samples > limits.max_samples_per_track {
                    // Index builders reject this track before allocating its
                    // sample arrays. Do not reject the entire source here: a
                    // different video/audio track may still be playable.
                    continue;
                }
                // Playback can retain a video and an audio packet index at
                // once. Other tracks are only parsed when selected, so their
                // projected indexes must not be summed into this source-wide
                // budget. Keep the two largest tracks as a conservative peak.
                if samples >= largest_track_samples {
                    second_largest_track_samples = largest_track_samples;
                    largest_track_samples = samples;
                } else if samples > second_largest_track_samples {
                    second_largest_track_samples = samples;
                }
            }
            if nested {
                pending.push((atom.payload, depth + 1));
            }
        }
    }
    budget.visit(
        0,
        false,
        largest_track_samples
            .checked_add(second_largest_track_samples)
            .and_then(|samples| samples.checked_mul(std::mem::size_of::<PacketRef>()))
            .ok_or_else(|| anyhow::anyhow!("sample index budget overflow"))?,
    )?;
    // 48 bytes/sample covers the size/duration/CTO/sync arrays plus normalized
    // timing. Normalization uses two passes, not an additional raw tuple array. Table entries are also
    // charged above by their serialized payload size; owned source metadata has
    // a separate ceiling.
    budget.visit(
        0,
        false,
        largest_track_samples
            .checked_mul(48)
            .ok_or_else(|| anyhow::anyhow!("sample scratch budget overflow"))?,
    )?;
    Ok(())
}

use crate::{
    codec::pixel_format::{
        pixel_format_from_avc_decoder_config, pixel_format_from_hevc_decoder_config,
    },
    container::{ContainerKind, ParseLimits},
    packet::{ChunkPlan, NativeChunk, PacketRange, PacketRef, TimeDelta, TimePoint, TimeScale},
};
use serde::{Deserialize, Serialize};

use atom::{AtomIter, read_i32, read_u16, read_u32, read_u64};

#[derive(Debug, Clone, PartialEq)]
pub struct Mp4BasicMetadata {
    pub major_brand: Option<String>,
    pub compatible_brands: Vec<String>,
    pub duration_ms: Option<u64>,
    pub tracks: Vec<Mp4Track>,
    pub chapters: Vec<Mp4Chapter>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mp4Track {
    pub index: u32,
    pub kind: Mp4TrackKind,
    pub codec: String,
    pub duration_ms: Option<u64>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub frame_rate: Option<f64>,
    pub bitrate_bps: Option<u64>,
    pub dynamic_range: Mp4DynamicRange,
    pub pixel_format: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub atmos: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4DynamicRange {
    Sdr,
    Hdr10,
    Hlg,
    DolbyVision,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Chapter {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub title: Option<String>,
    pub language: Option<String>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4PacketIndex {
    pub tracks: Vec<Mp4TrackPacketIndex>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4TrackPacketIndex {
    pub track_id: String,
    pub track_index: u32,
    pub kind: Mp4TrackKind,
    pub timescale: TimeScale,
    pub packets: Vec<PacketRef>,
    pub(crate) initial_edit: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Mp4CodecConfig {
    pub track_id: String,
    pub track_kind: String,
    pub codec: String,
    pub sample_entry: String,
    pub config_box: Option<String>,
    pub codec_string: Option<String>,
    pub nalu_length_size: Option<u8>,
    pub description_hex: Option<String>,
    /// Bounded original HEVC visual sample entry for lossless fMP4 repackaging.
    #[serde(skip)]
    pub source_video_sample_entry: Option<Mp4SourceVideoSampleEntry>,
    /// Maximum sample timing frequency, not an average VFR estimate.
    #[serde(skip)]
    pub maximum_frame_rate: Option<f64>,
}

/// Original HEVC sample description, including its explicit HDR metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4SourceVideoSampleEntry {
    pub codec_fourcc: [u8; 4],
    pub payload: Vec<u8>,
}

/// Keeps optional vendor metadata from creating an unbounded init segment.
pub const MAX_COPY_VIDEO_SAMPLE_ENTRY_BYTES: usize = 256 * 1024;

impl Mp4SourceVideoSampleEntry {
    /// HLS range derived only from an explicitly declared color transfer.
    pub fn video_range(&self) -> Option<&'static str> {
        let children =
            sample_entry_child_boxes(Mp4TrackKind::Video, self.codec_fourcc, &self.payload)?;
        if let Some(color) = AtomIter::new(children).find(|atom| atom.kind == *b"colr")
            && matches!(color.payload.get(..4), Some(b"nclx" | b"nclc"))
            && let Some(range) =
                video_range_from_transfer(color.payload.get(6..8).and_then(read_u16).map(u64::from))
        {
            return Some(range);
        }
        // Dolby Vision profile 5 defines a PQ signal even though its colr
        // transfer is intentionally unspecified. Other profiles require their
        // explicit transfer; bit depth or the Dolby Vision brand is insufficient.
        (dolby_vision_profile_level(self.codec_fourcc, &self.payload)?.0 == 5).then_some("PQ")
    }
}

fn dolby_vision_profile_level(fourcc: [u8; 4], payload: &[u8]) -> Option<(u8, u8)> {
    if !matches!(&fourcc, b"dvh1" | b"dvhe") {
        return None;
    }
    let children = sample_entry_child_boxes(Mp4TrackKind::Video, fourcc, payload)?;
    let config = AtomIter::new(children).find(|atom| matches!(&atom.kind, b"dvcC" | b"dvvC"))?;
    let profile = config.payload.get(2)? >> 1;
    let level = ((config.payload.get(2)? & 1) << 5) | (config.payload.get(3)? >> 3);
    (profile != 0 && level != 0).then_some((profile, level))
}

pub(crate) fn video_range_from_transfer(transfer: Option<u64>) -> Option<&'static str> {
    match transfer? {
        16 => Some("PQ"),
        18 => Some("HLG"),
        1 | 6 | 13 | 14 | 15 => Some("SDR"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4TrackKind {
    Video,
    Audio,
    Subtitle,
    Unknown,
}

pub fn looks_like_mp4(head: &[u8]) -> bool {
    head.len() >= 12 && &head[4..8] == b"ftyp"
}

pub fn sniff_mp4_brand(head: &[u8]) -> ContainerKind {
    if !looks_like_mp4(head) || head.len() < 12 {
        return ContainerKind::Unknown;
    }

    let major = &head[8..12];
    match major {
        b"qt  " => ContainerKind::Mov,
        _ => ContainerKind::Mp4,
    }
}

pub fn parse_basic_metadata(bytes: &[u8]) -> Mp4BasicMetadata {
    let mut meta = Mp4BasicMetadata {
        major_brand: None,
        compatible_brands: Vec::new(),
        duration_ms: None,
        tracks: Vec::new(),
        chapters: Vec::new(),
    };

    for atom in AtomIter::new(bytes) {
        if atom.kind == *b"ftyp" {
            parse_ftyp(atom.payload, &mut meta);
        } else if atom.kind == *b"moov" {
            parse_moov(atom.payload, &mut meta);
        }
    }

    meta
}

#[cfg(test)]
pub fn parse_packet_index(bytes: &[u8]) -> Mp4PacketIndex {
    let mut tracks = Vec::new();
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;

    for atom in AtomIter::new(bytes) {
        if atom.kind != *b"moov" {
            continue;
        }

        for trak in AtomIter::new(atom.payload).filter(|atom| atom.kind == *b"trak") {
            let track_index = tracks.len() as u32;
            let Some(kind) = parse_trak_kind(trak.payload) else {
                continue;
            };
            let track_id = match kind {
                Mp4TrackKind::Video => next_track_id("v", &mut video_index),
                Mp4TrackKind::Audio => next_track_id("a", &mut audio_index),
                Mp4TrackKind::Subtitle => next_track_id("s", &mut subtitle_index),
                Mp4TrackKind::Unknown => next_track_id("x", &mut unknown_index),
            };
            if let Some(track) =
                parse_trak_packet_index(trak.payload, track_index, kind, track_id, atom.payload)
            {
                tracks.push(track);
            }
        }
    }

    Mp4PacketIndex { tracks }
}

pub fn parse_packet_track(
    bytes: &[u8],
    requested_track_id: Option<&str>,
) -> Option<Mp4TrackPacketIndex> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;
    let mut absolute_track_index = 0_u32;

    for atom in AtomIter::new(bytes) {
        if atom.kind != *b"moov" {
            continue;
        }

        for trak in AtomIter::new(atom.payload).filter(|atom| atom.kind == *b"trak") {
            let Some(kind) = parse_trak_kind(trak.payload) else {
                absolute_track_index += 1;
                continue;
            };
            let track_id = match kind {
                Mp4TrackKind::Video => next_track_id("v", &mut video_index),
                Mp4TrackKind::Audio => next_track_id("a", &mut audio_index),
                Mp4TrackKind::Subtitle => next_track_id("s", &mut subtitle_index),
                Mp4TrackKind::Unknown => next_track_id("x", &mut unknown_index),
            };
            let should_parse = requested_track_id
                .map(|requested| requested == track_id)
                .unwrap_or(kind == Mp4TrackKind::Video);
            if should_parse {
                return parse_trak_packet_index(
                    trak.payload,
                    absolute_track_index,
                    kind,
                    track_id,
                    atom.payload,
                );
            }
            absolute_track_index += 1;
        }
    }

    None
}

pub fn parse_chunk_plan(
    bytes: &[u8],
    requested_track_id: Option<&str>,
    target_ms: u64,
) -> Option<ChunkPlan> {
    parse_chunk_plan_with_peak_bitrate(bytes, requested_track_id, target_ms).map(|(plan, _)| plan)
}

/// Compute segment bandwidth from the same bounded sample tables used to plan
/// chunks. No media payload or second packet index is required.
pub(crate) fn parse_chunk_plan_with_peak_bitrate(
    bytes: &[u8],
    requested_track_id: Option<&str>,
    target_ms: u64,
) -> Option<(ChunkPlan, Option<u64>)> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;

    for atom in AtomIter::new(bytes) {
        if atom.kind != *b"moov" {
            continue;
        }

        for trak in AtomIter::new(atom.payload).filter(|atom| atom.kind == *b"trak") {
            let Some(kind) = parse_trak_kind(trak.payload) else {
                continue;
            };
            let track_id = match kind {
                Mp4TrackKind::Video => next_track_id("v", &mut video_index),
                Mp4TrackKind::Audio => next_track_id("a", &mut audio_index),
                Mp4TrackKind::Subtitle => next_track_id("s", &mut subtitle_index),
                Mp4TrackKind::Unknown => next_track_id("x", &mut unknown_index),
            };
            let should_parse = requested_track_id
                .map(|requested| requested == track_id)
                .unwrap_or(kind == Mp4TrackKind::Video);
            if should_parse {
                let (scale, table) = parse_trak_sample_table(trak.payload)?;
                let plan = table.chunk_plan(&track_id, scale, target_ms);
                let peak = table.peak_chunk_bitrate(&plan);
                return Some((plan, peak));
            }
        }
    }

    None
}

#[cfg(test)]
pub fn extract_chunk(
    bytes: &[u8],
    requested_track_id: Option<&str>,
    target_ms: u64,
    chunk_index: u32,
) -> Result<(ExtractedChunk, Vec<u8>), Mp4ChunkExtractError> {
    let track =
        parse_packet_track(bytes, requested_track_id).ok_or(Mp4ChunkExtractError::NoTrack)?;
    let plan = plan_track_chunks(&track.track_id, &track.packets, target_ms);
    let chunk = plan
        .chunks
        .into_iter()
        .find(|chunk| chunk.index == chunk_index)
        .ok_or(Mp4ChunkExtractError::NoChunk)?;
    let payload = extract_packet_payload(bytes, &track.packets, chunk.packet_range)?;
    let samples = packet_samples_for_range(&track.packets, chunk.packet_range)?;
    let packet_count = chunk
        .packet_range
        .end
        .saturating_sub(chunk.packet_range.start);
    let manifest = ExtractedChunk {
        track_id: track.track_id,
        chunk,
        packet_count,
        byte_count: payload.len() as u64,
        samples,
    };
    Ok((manifest, payload))
}

pub fn parse_codec_config(
    bytes: &[u8],
    requested_track_id: Option<&str>,
) -> Option<Mp4CodecConfig> {
    let mut video_index = 0_u32;
    let mut audio_index = 0_u32;
    let mut subtitle_index = 0_u32;
    let mut unknown_index = 0_u32;

    for atom in AtomIter::new(bytes) {
        if atom.kind != *b"moov" {
            continue;
        }

        for trak in AtomIter::new(atom.payload).filter(|atom| atom.kind == *b"trak") {
            let kind = parse_trak_kind(trak.payload)?;
            let track_id = match kind {
                Mp4TrackKind::Video => next_track_id("v", &mut video_index),
                Mp4TrackKind::Audio => next_track_id("a", &mut audio_index),
                Mp4TrackKind::Subtitle => next_track_id("s", &mut subtitle_index),
                Mp4TrackKind::Unknown => next_track_id("x", &mut unknown_index),
            };
            let should_parse = requested_track_id
                .map(|requested| requested == track_id)
                .unwrap_or(kind == Mp4TrackKind::Video);
            if should_parse {
                return parse_trak_codec_config(trak.payload, kind, track_id);
            }
        }
    }

    None
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[cfg(test)]
pub enum Mp4ChunkExtractError {
    #[error("no matching MP4 packet-indexed track found")]
    NoTrack,
    #[error("no matching native chunk found")]
    NoChunk,
    #[error("{0}")]
    Packet(#[from] PacketExtractError),
}

fn parse_ftyp(payload: &[u8], meta: &mut Mp4BasicMetadata) {
    if payload.len() < 8 {
        return;
    }
    meta.major_brand = fourcc_to_string(&payload[0..4]);
    let mut offset = 8;
    while offset + 4 <= payload.len() {
        if let Some(brand) = fourcc_to_string(&payload[offset..offset + 4]) {
            meta.compatible_brands.push(brand);
        }
        offset += 4;
    }
}

fn parse_moov(payload: &[u8], meta: &mut Mp4BasicMetadata) {
    for atom in AtomIter::new(payload) {
        if atom.kind == *b"mvhd" {
            meta.duration_ms = parse_mvhd_duration_ms(atom.payload);
        } else if atom.kind == *b"trak" {
            let index = meta.tracks.len() as u32;
            if let Some(track) = parse_trak(atom.payload, index) {
                meta.tracks.push(track);
            }
        } else if atom.kind == *b"chpl" {
            let chapters = parse_chpl(atom.payload);
            if !chapters.is_empty() {
                meta.chapters = chapters;
            }
        } else if atom.kind == *b"udta" && meta.chapters.is_empty() {
            // Nero/HandBrake commonly stores the chapter list under moov/udta.
            // The bounded compact reader already preserves this metadata tree.
            for child in AtomIter::new(atom.payload) {
                if child.kind == *b"chpl" {
                    let chapters = parse_chpl(child.payload);
                    if !chapters.is_empty() {
                        meta.chapters = chapters;
                        break;
                    }
                }
            }
        }
    }
}

fn parse_trak(payload: &[u8], index: u32) -> Option<Mp4Track> {
    let mut tkhd: Option<TkhdInfo> = None;
    let mut mdia: Option<MdiaInfo> = None;
    let mut title = None;

    for atom in AtomIter::new(payload) {
        if atom.kind == *b"tkhd" {
            tkhd = parse_tkhd(atom.payload);
        } else if atom.kind == *b"mdia" {
            mdia = parse_mdia(atom.payload);
        } else if atom.kind == *b"udta" {
            title = title.or_else(|| parse_udta_title(atom.payload));
        }
    }

    let mdia = mdia?;
    let stsd = mdia.sample_entry?;
    let kind = handler_to_track_kind(mdia.handler.kind.as_deref());
    let codec = stsd.codec.clone();
    let (width, height) = if stsd.width.is_some() || stsd.height.is_some() {
        (stsd.width, stsd.height)
    } else {
        tkhd.as_ref()
            .and_then(|info| info.size)
            .map(|(w, h)| (Some(w), Some(h)))
            .unwrap_or((None, None))
    };

    Some(Mp4Track {
        index,
        kind,
        codec,
        duration_ms: mdia.duration_ms,
        language: mdia.language,
        title: title.or(mdia.handler.name),
        default: tkhd.map(|info| info.enabled).unwrap_or(false),
        forced: false,
        frame_rate: mdia.frame_rate,
        bitrate_bps: mdia.bitrate_bps,
        dynamic_range: stsd.dynamic_range,
        pixel_format: stsd.pixel_format,
        width,
        height,
        channels: stsd.channels,
        sample_rate: stsd.sample_rate,
        atmos: stsd.atmos,
    })
}

#[derive(Debug, Clone)]
struct MdiaInfo {
    handler: HandlerInfo,
    duration_ms: Option<u64>,
    language: Option<String>,
    frame_rate: Option<f64>,
    bitrate_bps: Option<u64>,
    sample_entry: Option<SampleEntryInfo>,
}

#[derive(Debug, Clone, Default)]
struct HandlerInfo {
    kind: Option<String>,
    name: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct TkhdInfo {
    enabled: bool,
    size: Option<(u32, u32)>,
}

#[derive(Debug, Clone)]
struct SampleEntryInfo {
    codec: String,
    width: Option<u32>,
    height: Option<u32>,
    channels: Option<u32>,
    sample_rate: Option<u32>,
    dynamic_range: Mp4DynamicRange,
    pixel_format: Option<String>,
    atmos: bool,
}

fn parse_mdia(payload: &[u8]) -> Option<MdiaInfo> {
    let mut handler = HandlerInfo::default();
    let mut duration_ms = None;
    let mut language = None;
    let mut timescale = None;
    let mut sample_entry = None;
    let mut sample_timing = None;

    for atom in AtomIter::new(payload) {
        if atom.kind == *b"hdlr" {
            handler = parse_hdlr(atom.payload);
        } else if atom.kind == *b"mdhd" {
            duration_ms = parse_mdhd_duration_ms(atom.payload);
            language = parse_mdhd_language(atom.payload);
            timescale = parse_mdhd_timescale(atom.payload);
        } else if atom.kind == *b"minf" {
            let stbl = find_atom(atom.payload, b"stbl");
            sample_entry = stbl.and_then(parse_stbl);
            sample_timing = stbl.and_then(parse_sample_timing);
        }
    }

    Some(MdiaInfo {
        handler,
        duration_ms,
        language,
        frame_rate: frame_rate_from_sample_timing(timescale, sample_timing),
        bitrate_bps: bitrate_from_sample_timing(timescale, sample_timing),
        sample_entry,
    })
}

fn parse_stbl(payload: &[u8]) -> Option<SampleEntryInfo> {
    for atom in AtomIter::new(payload) {
        if atom.kind == *b"stsd" {
            return parse_stsd(atom.payload);
        }
    }
    None
}

fn parse_trak_kind(payload: &[u8]) -> Option<Mp4TrackKind> {
    let mdia = find_atom(payload, b"mdia")?;
    Some(handler_to_track_kind(
        parse_hdlr(find_atom(mdia, b"hdlr")?).kind.as_deref(),
    ))
}

fn parse_trak_packet_index(
    payload: &[u8],
    track_index: u32,
    kind: Mp4TrackKind,
    track_id: String,
    movie: &[u8],
) -> Option<Mp4TrackPacketIndex> {
    let (scale, table) = parse_trak_sample_table(payload)?;
    let packets = table.into_packets(scale);

    Some(Mp4TrackPacketIndex {
        track_id,
        track_index,
        kind,
        timescale: scale,
        packets,
        initial_edit: single_track_edit(payload, movie),
    })
}

/// Preserve a single unit-rate source edit when remuxing.
fn single_track_edit(track: &[u8], movie: &[u8]) -> Option<(u64, u64)> {
    let edit = find_atom(find_atom(track, b"edts")?, b"elst")?;
    if read_u32(edit.get(4..8)?)? != 1 {
        return None;
    }
    let (duration, media_time, rate) = match *edit.first()? {
        0 => (
            u64::from(read_u32(edit.get(8..12)?)?),
            u64::try_from(read_i32(edit.get(12..16)?)?).ok()?,
            read_u32(edit.get(16..20)?)?,
        ),
        1 => (
            read_u64(edit.get(8..16)?)?,
            u64::try_from(i64::from_be_bytes(edit.get(16..24)?.try_into().ok()?)).ok()?,
            read_u32(edit.get(24..28)?)?,
        ),
        _ => return None,
    };
    if rate != 0x0001_0000 || media_time == 0 {
        return None;
    }
    let header = find_atom(movie, b"mvhd")?;
    let offset = if *header.first()? == 1 { 20 } else { 12 };
    let duration_ms = duration_to_ms(duration, read_u32(header.get(offset..offset + 4)?)?)?;
    (duration_ms > 0).then_some((media_time, duration_ms))
}

fn parse_trak_sample_table(payload: &[u8]) -> Option<(TimeScale, SampleTable)> {
    let mdia = find_atom(payload, b"mdia")?;
    let timescale = parse_mdhd_timescale(find_atom(mdia, b"mdhd")?)?;
    let stbl = find_atom(find_atom(mdia, b"minf")?, b"stbl")?;
    let table = parse_sample_table(stbl)?;
    Some((
        TimeScale {
            units_per_second: timescale,
        },
        table,
    ))
}

fn parse_trak_codec_config(
    payload: &[u8],
    kind: Mp4TrackKind,
    track_id: String,
) -> Option<Mp4CodecConfig> {
    let mdia = find_atom(payload, b"mdia")?;
    let stbl = find_atom(find_atom(mdia, b"minf")?, b"stbl")?;
    let entry = parse_stsd_entry(find_atom(stbl, b"stsd")?)?;
    let sample_entry = fourcc_to_string(&entry.codec_fourcc)?;
    let config = codec_config_from_sample_entry(kind, &entry);
    let codec = sample_entry_codec_from_config(&entry.codec_fourcc, kind, config.as_ref());

    Some(Mp4CodecConfig {
        track_id,
        track_kind: mp4_track_kind_name(kind).to_string(),
        codec,
        sample_entry,
        config_box: config
            .as_ref()
            .and_then(|config| fourcc_to_string(&config.box_type)),
        codec_string: config
            .as_ref()
            .and_then(|config| config.codec_string.clone()),
        nalu_length_size: config.as_ref().and_then(|config| config.nalu_length_size),
        description_hex: config.map(|config| hex_string(config.description)),
        source_video_sample_entry: (kind == Mp4TrackKind::Video
            && (78..=MAX_COPY_VIDEO_SAMPLE_ENTRY_BYTES).contains(&entry.payload.len()))
        .then(|| Mp4SourceVideoSampleEntry {
            codec_fourcc: entry.codec_fourcc,
            payload: entry.payload.to_vec(),
        }),
        maximum_frame_rate: (kind == Mp4TrackKind::Video)
            .then(|| {
                maximum_frame_rate_from_stts(
                    parse_mdhd_timescale(find_atom(mdia, b"mdhd")?)?,
                    find_atom(stbl, b"stts")?,
                )
            })
            .flatten(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SampleEntry<'a> {
    codec_fourcc: [u8; 4],
    payload: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SampleTable {
    sample_sizes: Vec<u32>,
    sample_durations: Vec<u64>,
    composition_offsets: Vec<i64>,
    keyframes: Vec<bool>,
    chunk_offsets: Vec<u64>,
    sample_to_chunk: Vec<SampleToChunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleToChunk {
    first_chunk: u32,
    samples_per_chunk: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NormalizedSampleTiming {
    pts: u64,
    dts: u64,
    duration: u64,
}

impl SampleTable {
    fn into_packets(self, scale: TimeScale) -> Vec<PacketRef> {
        let mut packets = Vec::with_capacity(self.sample_sizes.len());
        let mut sample_index = 0_usize;
        let Some(timing) = self.normalized_timing() else {
            return Vec::new();
        };
        let mut sample_to_chunk_index = 0_usize;

        for (chunk_idx, chunk_offset) in self.chunk_offsets.iter().copied().enumerate() {
            let chunk_number = (chunk_idx + 1) as u32;
            sample_to_chunk_index =
                self.advance_sample_to_chunk(sample_to_chunk_index, chunk_number);
            let samples_per_chunk =
                self.sample_to_chunk[sample_to_chunk_index].samples_per_chunk as usize;
            let mut offset_in_chunk = 0_u64;

            for _ in 0..samples_per_chunk {
                let Some(size) = self.sample_sizes.get(sample_index).copied() else {
                    break;
                };
                let timing = timing[sample_index];
                packets.push(PacketRef {
                    source_offset: chunk_offset.saturating_add(offset_in_chunk),
                    size,
                    pts: TimePoint {
                        units: timing.pts,
                        scale,
                    },
                    dts: TimePoint {
                        units: timing.dts,
                        scale,
                    },
                    duration: TimeDelta {
                        units: timing.duration,
                        scale,
                    },
                    keyframe: self.keyframes.get(sample_index).copied().unwrap_or(true),
                });
                sample_index += 1;
                offset_in_chunk = offset_in_chunk.saturating_add(u64::from(size));
            }

            if sample_index >= self.sample_sizes.len() {
                break;
            }
        }

        packets
    }

    fn normalized_timing(&self) -> Option<Vec<NormalizedSampleTiming>> {
        let mut dts = 0_i128;
        let mut min_time = 0_i128;

        for sample_index in 0..self.sample_sizes.len() {
            let duration = i128::from(
                self.sample_durations
                    .get(sample_index)
                    .copied()
                    .unwrap_or(0),
            );
            let offset = i128::from(*self.composition_offsets.get(sample_index)?);
            let pts = dts.checked_add(offset)?;
            min_time = min_time.min(pts).min(dts);
            dts = dts.checked_add(duration)?;
        }

        let shift = min_time.checked_neg()?;
        dts = 0;
        (0..self.sample_sizes.len())
            .map(|sample_index| {
                let duration = i128::from(*self.sample_durations.get(sample_index)?);
                let pts =
                    dts.checked_add(i128::from(*self.composition_offsets.get(sample_index)?))?;
                let current_dts = dts;
                dts = dts.checked_add(duration)?;
                Some(NormalizedSampleTiming {
                    pts: u64::try_from(pts.checked_add(shift)?).ok()?,
                    dts: u64::try_from(current_dts.checked_add(shift)?).ok()?,
                    duration: u64::try_from(duration).ok()?,
                })
            })
            .collect()
    }

    fn advance_sample_to_chunk(&self, mut index: usize, chunk_number: u32) -> usize {
        while self
            .sample_to_chunk
            .get(index + 1)
            .is_some_and(|entry| chunk_number >= entry.first_chunk)
        {
            index += 1;
        }
        index
    }

    fn chunk_plan(&self, track_id: &str, scale: TimeScale, target_ms: u64) -> ChunkPlan {
        if self.sample_sizes.is_empty() || target_ms == 0 {
            return ChunkPlan {
                track_ids: Vec::new(),
                chunks: Vec::new(),
            };
        }

        let mut chunks = Vec::new();
        let mut sample_index = 0_usize;
        let Some(timing) = self.normalized_timing() else {
            return ChunkPlan {
                track_ids: Vec::new(),
                chunks: Vec::new(),
            };
        };
        let mut chunk_start_sample = 0_u32;
        let mut chunk_start_ms = 0_u64;
        let mut last_end_ms = 0_u64;
        let mut key_aligned = self.keyframes.first().copied().unwrap_or(true);
        let mut sample_to_chunk_index = 0_usize;

        'chunks: for (chunk_idx, _) in self.chunk_offsets.iter().enumerate() {
            let chunk_number = (chunk_idx + 1) as u32;
            sample_to_chunk_index =
                self.advance_sample_to_chunk(sample_to_chunk_index, chunk_number);
            let samples_per_chunk =
                self.sample_to_chunk[sample_to_chunk_index].samples_per_chunk as usize;

            for _ in 0..samples_per_chunk {
                if sample_index >= self.sample_sizes.len() {
                    break 'chunks;
                }

                let timing = timing[sample_index];
                let packet_start_ms = scale.to_millis(timing.pts);
                let packet_end_ms = scale.to_millis(timing.pts.saturating_add(timing.duration));
                let packet_is_keyframe = self.keyframes.get(sample_index).copied().unwrap_or(true);
                let should_cut = sample_index as u32 > chunk_start_sample
                    && packet_is_keyframe
                    && packet_start_ms.saturating_sub(chunk_start_ms) >= target_ms;
                if should_cut {
                    chunks.push(NativeChunk {
                        index: chunks.len() as u32,
                        start: TimePoint::millis(chunk_start_ms),
                        duration: TimeDelta::millis(last_end_ms.saturating_sub(chunk_start_ms)),
                        packet_range: PacketRange {
                            start: chunk_start_sample,
                            end: sample_index as u32,
                        },
                        key_aligned,
                    });
                    chunk_start_sample = sample_index as u32;
                    chunk_start_ms = packet_start_ms;
                    key_aligned = packet_is_keyframe;
                }

                last_end_ms = if should_cut {
                    packet_end_ms
                } else {
                    last_end_ms.max(packet_end_ms)
                };
                sample_index += 1;
            }
        }

        chunks.push(NativeChunk {
            index: chunks.len() as u32,
            start: TimePoint::millis(chunk_start_ms),
            duration: TimeDelta::millis(last_end_ms.saturating_sub(chunk_start_ms)),
            packet_range: PacketRange {
                start: chunk_start_sample,
                end: sample_index as u32,
            },
            key_aligned,
        });

        ChunkPlan {
            track_ids: vec![track_id.to_string()],
            chunks,
        }
    }

    fn peak_chunk_bitrate(&self, plan: &ChunkPlan) -> Option<u64> {
        plan.chunks
            .iter()
            .enumerate()
            .filter_map(|(index, chunk)| {
                let sizes = self
                    .sample_sizes
                    .get(chunk.packet_range.start as usize..chunk.packet_range.end as usize)?;
                let bytes: u128 = sizes.iter().map(|size| u128::from(*size)).sum();
                let duration = plan.chunks.get(index + 1).map_or_else(
                    || chunk.duration.as_millis(),
                    |next| {
                        next.start
                            .as_millis()
                            .saturating_sub(chunk.start.as_millis())
                    },
                );
                (duration > 0).then(|| {
                    (bytes * 8_000)
                        .div_ceil(u128::from(duration))
                        .min(u128::from(u64::MAX)) as u64
                })
            })
            .max()
            .filter(|peak| *peak > 0)
    }
}

fn parse_sample_table(stbl: &[u8]) -> Option<SampleTable> {
    parse_sample_table_with_limits(stbl, ParseLimits::default())
}

fn parse_sample_table_with_limits(stbl: &[u8], limits: ParseLimits) -> Option<SampleTable> {
    let sample_sizes = find_atom(stbl, b"stsz").and_then(|payload| parse_stsz(payload, limits))?;
    let sample_count = sample_sizes.len();
    let sample_durations = parse_stts(find_atom(stbl, b"stts")?, sample_count, limits)?;
    let composition_offsets = match find_atom(stbl, b"ctts") {
        Some(payload) => parse_ctts(payload, sample_count, limits)?,
        None => vec![0; sample_count],
    };
    let keyframes = match find_atom(stbl, b"stss") {
        Some(payload) => parse_stss(payload, sample_count, limits)?,
        None => vec![true; sample_count],
    };
    let chunk_offsets = find_atom(stbl, b"stco")
        .and_then(|payload| parse_stco(payload, limits))
        .or_else(|| find_atom(stbl, b"co64").and_then(|payload| parse_co64(payload, limits)))?;
    let sample_to_chunk =
        find_atom(stbl, b"stsc").and_then(|payload| parse_stsc(payload, limits))?;

    Some(SampleTable {
        sample_sizes,
        sample_durations,
        composition_offsets,
        keyframes,
        chunk_offsets,
        sample_to_chunk,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleTiming {
    sample_count: u64,
    total_size_bytes: u64,
    total_duration_units: u64,
}

fn parse_sample_timing(stbl: &[u8]) -> Option<SampleTiming> {
    let limits = ParseLimits::default();
    let (sample_count, total_size_bytes) =
        find_atom(stbl, b"stsz").and_then(|payload| parse_stsz_totals(payload, limits))?;
    let total_duration_units =
        find_atom(stbl, b"stts").and_then(|payload| parse_stts_total_duration(payload, limits))?;
    Some(SampleTiming {
        sample_count,
        total_size_bytes,
        total_duration_units,
    })
}

fn frame_rate_from_sample_timing(
    timescale: Option<u32>,
    timing: Option<SampleTiming>,
) -> Option<f64> {
    let timescale = u64::from(timescale?);
    let timing = timing?;
    if timescale == 0 || timing.sample_count == 0 || timing.total_duration_units == 0 {
        return None;
    }
    Some((timing.sample_count as f64 * timescale as f64) / timing.total_duration_units as f64)
}

fn maximum_frame_rate_from_stts(timescale: u32, payload: &[u8]) -> Option<f64> {
    if timescale == 0 {
        return None;
    }
    let count = checked_table_entry_count(payload, 8, 8, ParseLimits::default())?;
    let mut minimum_delta = None;
    for row in payload.get(8..)?.as_chunks::<8>().0.iter().take(count) {
        if read_u32(&row[..4])? == 0 {
            continue;
        }
        let delta = read_u32(&row[4..])?;
        if delta == 0 {
            return None;
        }
        minimum_delta = Some(minimum_delta.map_or(delta, |previous: u32| previous.min(delta)));
    }
    let frequency = f64::from(timescale) / f64::from(minimum_delta?);
    (frequency.is_finite() && frequency > 0.0).then_some(frequency)
}

fn bitrate_from_sample_timing(timescale: Option<u32>, timing: Option<SampleTiming>) -> Option<u64> {
    let timescale = u128::from(timescale?);
    let timing = timing?;
    if timescale == 0 || timing.total_size_bytes == 0 || timing.total_duration_units == 0 {
        return None;
    }
    let bits = u128::from(timing.total_size_bytes).saturating_mul(8);
    let bps = bits.saturating_mul(timescale) / u128::from(timing.total_duration_units);
    Some(bps.min(u128::from(u64::MAX)) as u64)
}

fn next_track_id(prefix: &str, counter: &mut u32) -> String {
    let id = format!("{prefix}{counter}");
    *counter += 1;
    id
}

fn find_atom<'a>(payload: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    AtomIter::new(payload)
        .find(|atom| atom.kind == *kind)
        .map(|atom| atom.payload)
}

fn parse_mdhd_timescale(payload: &[u8]) -> Option<u32> {
    let version = *payload.first()?;
    if version == 1 {
        if payload.len() < 24 {
            return None;
        }
        read_u32(&payload[20..24])
    } else {
        if payload.len() < 16 {
            return None;
        }
        read_u32(&payload[12..16])
    }
}

fn parse_stts(payload: &[u8], sample_count: usize, limits: ParseLimits) -> Option<Vec<u64>> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 8, limits)?;
    let mut offset = 8;
    let mut durations = Vec::with_capacity(sample_count);
    for _ in 0..entry_count {
        let count = usize::try_from(read_u32(&payload[offset..offset + 4])?).ok()?;
        let delta = u64::from(read_u32(&payload[offset + 4..offset + 8])?);
        if count > sample_count.checked_sub(durations.len())? {
            return None;
        }
        durations.try_reserve(count).ok()?;
        durations.extend(std::iter::repeat_n(delta, count));
        offset += 8;
    }
    if durations.len() == sample_count {
        Some(durations)
    } else {
        None
    }
}

fn parse_stts_total_duration(payload: &[u8], limits: ParseLimits) -> Option<u64> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 8, limits)?;
    let mut offset = 8;
    let mut total = 0_u64;
    for _ in 0..entry_count {
        let count = u64::from(read_u32(&payload[offset..offset + 4])?);
        let delta = u64::from(read_u32(&payload[offset + 4..offset + 8])?);
        total = total.checked_add(count.checked_mul(delta)?)?;
        offset += 8;
    }
    (total > 0).then_some(total)
}

fn parse_ctts(payload: &[u8], sample_count: usize, limits: ParseLimits) -> Option<Vec<i64>> {
    if payload.len() < 8 {
        return None;
    }
    let version = payload[0];
    let entry_count = checked_table_entry_count(payload, 8, 8, limits)?;
    let mut offset = 8;
    let mut offsets = Vec::with_capacity(sample_count);
    for _ in 0..entry_count {
        let count = usize::try_from(read_u32(&payload[offset..offset + 4])?).ok()?;
        let sample_offset = match version {
            0 => i64::from(read_u32(&payload[offset + 4..offset + 8])?),
            1 => i64::from(read_i32(&payload[offset + 4..offset + 8])?),
            _ => return None,
        };
        if count > sample_count.checked_sub(offsets.len())? {
            return None;
        }
        offsets.try_reserve(count).ok()?;
        offsets.extend(std::iter::repeat_n(sample_offset, count));
        offset += 8;
    }
    if offsets.len() == sample_count {
        Some(offsets)
    } else {
        None
    }
}

fn parse_stss(payload: &[u8], sample_count: usize, limits: ParseLimits) -> Option<Vec<bool>> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 4, limits)?;
    if sample_count > limits.max_samples_per_track {
        return None;
    }
    let mut out = vec![false; sample_count];
    let mut offset = 8;
    for _ in 0..entry_count {
        let sample_number = read_u32(&payload[offset..offset + 4])? as usize;
        if !(1..=sample_count).contains(&sample_number) || out[sample_number - 1] {
            return None;
        }
        out[sample_number - 1] = true;
        offset += 4;
    }
    Some(out)
}

fn parse_stsc(payload: &[u8], limits: ParseLimits) -> Option<Vec<SampleToChunk>> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 12, limits)?;
    let mut offset = 8;
    let mut out = Vec::new();
    out.try_reserve(entry_count).ok()?;
    for _ in 0..entry_count {
        out.push(SampleToChunk {
            first_chunk: read_u32(&payload[offset..offset + 4])?,
            samples_per_chunk: read_u32(&payload[offset + 4..offset + 8])?,
        });
        offset += 12;
    }
    if out.is_empty() { None } else { Some(out) }
}

fn parse_stsz(payload: &[u8], limits: ParseLimits) -> Option<Vec<u32>> {
    if payload.len() < 12 {
        return None;
    }
    let fixed_size = read_u32(&payload[4..8])?;
    let sample_count = usize::try_from(read_u32(&payload[8..12])?).ok()?;
    if sample_count > limits.max_samples_per_track {
        return None;
    }
    if fixed_size != 0 {
        let bytes = sample_count.checked_mul(std::mem::size_of::<u32>())?;
        if bytes > limits.max_index_bytes {
            return None;
        }
        return Some(vec![fixed_size; sample_count]);
    }
    if sample_count > checked_payload_entries(payload, 12, 4)? {
        return None;
    }
    let mut offset = 12;
    let mut out = Vec::new();
    out.try_reserve(sample_count).ok()?;
    for _ in 0..sample_count {
        out.push(read_u32(&payload[offset..offset + 4])?);
        offset += 4;
    }
    Some(out)
}

fn parse_stsz_totals(payload: &[u8], limits: ParseLimits) -> Option<(u64, u64)> {
    if payload.len() < 12 {
        return None;
    }
    let fixed_size = u64::from(read_u32(&payload[4..8])?);
    let sample_count = u64::from(read_u32(&payload[8..12])?);
    if sample_count > limits.max_samples_per_track as u64 {
        return None;
    }
    if fixed_size != 0 {
        return Some((sample_count, fixed_size.checked_mul(sample_count)?));
    }
    if usize::try_from(sample_count).ok()? > checked_payload_entries(payload, 12, 4)? {
        return None;
    }
    let mut offset = 12;
    let mut total_size_bytes = 0_u64;
    for _ in 0..sample_count {
        total_size_bytes =
            total_size_bytes.checked_add(u64::from(read_u32(&payload[offset..offset + 4])?))?;
        offset += 4;
    }
    Some((sample_count, total_size_bytes))
}

fn parse_stco(payload: &[u8], limits: ParseLimits) -> Option<Vec<u64>> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 4, limits)?;
    let mut offset = 8;
    let mut out = Vec::new();
    out.try_reserve(entry_count).ok()?;
    for _ in 0..entry_count {
        out.push(u64::from(read_u32(&payload[offset..offset + 4])?));
        offset += 4;
    }
    Some(out)
}

fn parse_co64(payload: &[u8], limits: ParseLimits) -> Option<Vec<u64>> {
    if payload.len() < 8 {
        return None;
    }
    let entry_count = checked_table_entry_count(payload, 8, 8, limits)?;
    let mut offset = 8;
    let mut out = Vec::new();
    out.try_reserve(entry_count).ok()?;
    for _ in 0..entry_count {
        out.push(read_u64(&payload[offset..offset + 8])?);
        offset += 8;
    }
    Some(out)
}

fn checked_table_entry_count(
    payload: &[u8],
    header_len: usize,
    entry_width: usize,
    limits: ParseLimits,
) -> Option<usize> {
    let declared = usize::try_from(read_u32(payload.get(4..8)?)?).ok()?;
    if declared > limits.max_table_entries {
        return None;
    }
    if declared > checked_payload_entries(payload, header_len, entry_width)? {
        return None;
    }
    let bytes = declared.checked_mul(entry_width)?;
    if bytes > limits.max_index_bytes {
        return None;
    }
    Some(declared)
}

fn checked_payload_entries(payload: &[u8], header_len: usize, entry_width: usize) -> Option<usize> {
    if entry_width == 0 || payload.len() < header_len {
        return None;
    }
    Some((payload.len() - header_len) / entry_width)
}

fn parse_stsd(payload: &[u8]) -> Option<SampleEntryInfo> {
    let entry = parse_stsd_entry(payload)?;
    Some(parse_sample_entry(entry.codec_fourcc, entry.payload))
}

fn parse_stsd_entry(payload: &[u8]) -> Option<SampleEntry<'_>> {
    if payload.len() < 16 {
        return None;
    }
    let entry_count = read_u32(&payload[4..8])?;
    if entry_count == 0 {
        return None;
    }
    let entry_size = read_u32(&payload[8..12])? as usize;
    if entry_size < 8 || 8 + entry_size > payload.len() {
        return None;
    }
    let codec_fourcc: [u8; 4] = payload[12..16].try_into().ok()?;
    let entry_payload = &payload[16..8 + entry_size];
    Some(SampleEntry {
        codec_fourcc,
        payload: entry_payload,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SampleEntryCodecConfig {
    box_type: [u8; 4],
    codec_string: Option<String>,
    nalu_length_size: Option<u8>,
    description: Vec<u8>,
}

fn codec_config_from_sample_entry(
    kind: Mp4TrackKind,
    entry: &SampleEntry<'_>,
) -> Option<SampleEntryCodecConfig> {
    let child_boxes = sample_entry_child_boxes(kind, entry.codec_fourcc, entry.payload)?;
    for atom in AtomIter::new(child_boxes) {
        match atom.kind {
            kind if kind == *b"avcC" => {
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: avc_codec_string(atom.payload),
                    nalu_length_size: avc_nalu_length_size(atom.payload),
                    description: atom.payload.to_vec(),
                });
            }
            kind if kind == *b"hvcC" => {
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: if matches!(&entry.codec_fourcc, b"dvh1" | b"dvhe") {
                        dolby_vision_profile_level(entry.codec_fourcc, entry.payload).map(
                            |(profile, level)| {
                                format!(
                                    "{}.{profile:02}.{level:02}",
                                    std::str::from_utf8(&entry.codec_fourcc).expect("known fourcc")
                                )
                            },
                        )
                    } else {
                        hevc_codec_string(atom.payload, &entry.codec_fourcc)
                    },
                    nalu_length_size: hevc_nalu_length_size(atom.payload),
                    description: atom.payload.to_vec(),
                });
            }
            kind if kind == *b"esds" => {
                let asc = audio_specific_config_from_esds(atom.payload);
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: asc.as_ref().and_then(mp4a_codec_string),
                    nalu_length_size: None,
                    description: asc.map_or_else(
                        || atom.payload.to_vec(),
                        |config| {
                            if config.object_type_indication == 0x40 && !config.bytes.is_empty() {
                                config.bytes
                            } else {
                                atom.payload.to_vec()
                            }
                        },
                    ),
                });
            }
            kind if kind == *b"dfLa" => {
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: Some("fLaC".to_string()),
                    nalu_length_size: None,
                    description: flac_stream_info_from_dfla(atom.payload)
                        .map_or_else(|| atom.payload.to_vec(), |stream_info| stream_info.to_vec()),
                });
            }
            kind if kind == *b"alac" => {
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: Some("alac".to_string()),
                    nalu_length_size: None,
                    description: atom.payload.to_vec(),
                });
            }
            kind if kind == *b"dec3"
                && entry.codec_fourcc == *b"ec-3"
                && crate::codec::ac3::eac3_joc_complexity(atom.payload).is_some() =>
            {
                return Some(SampleEntryCodecConfig {
                    box_type: atom.kind,
                    codec_string: Some("ec-3".to_string()),
                    nalu_length_size: None,
                    description: atom.payload.to_vec(),
                });
            }
            _ => {}
        }
    }
    None
}

fn sample_entry_child_boxes(
    kind: Mp4TrackKind,
    codec_fourcc: [u8; 4],
    payload: &[u8],
) -> Option<&[u8]> {
    let offset = if is_video_sample_entry(&codec_fourcc) {
        78
    } else if is_audio_sample_entry(&codec_fourcc) {
        28
    } else if kind == Mp4TrackKind::Subtitle {
        8
    } else {
        return None;
    };
    payload.get(offset..)
}

fn avc_codec_string(payload: &[u8]) -> Option<String> {
    if payload.len() < 4 {
        return None;
    }
    Some(format!(
        "avc1.{:02X}{:02X}{:02X}",
        payload[1], payload[2], payload[3]
    ))
}

fn avc_nalu_length_size(payload: &[u8]) -> Option<u8> {
    payload.get(4).map(|byte| (byte & 0x03) + 1)
}

pub(crate) fn hevc_codec_string(payload: &[u8], sample_entry: &[u8; 4]) -> Option<String> {
    if payload.len() < 13 {
        return None;
    }
    let prefix = if sample_entry == b"hev1" {
        "hev1"
    } else {
        "hvc1"
    };
    let profile_space = payload[1] >> 6;
    let profile_idc = payload[1] & 0x1f;
    let compatibility = read_u32(&payload[2..6])?;
    // ISO/IEC 14496-15 stores general_tier_flag beside general_profile_idc
    // in byte 1. general_level_idc is the complete byte at offset 12; its
    // high bit is data, not the tier flag (levels such as 5.1 are 153).
    let tier = if payload[1] & 0x20 != 0 { "H" } else { "L" };
    let level = payload[12];
    let space = match profile_space {
        1 => "A",
        2 => "B",
        3 => "C",
        _ => "",
    };
    let mut codec = format!(
        "{prefix}.{space}{profile_idc}.{:X}.{tier}{level}",
        compatibility.reverse_bits()
    );
    // RFC 6381 / ISO 14496-15: omit only trailing zero constraint bytes.
    if let Some(last) = payload[6..12].iter().rposition(|byte| *byte != 0) {
        for byte in &payload[6..=6 + last] {
            codec.push_str(&format!(".{byte:02X}"));
        }
    }
    Some(codec)
}

fn hevc_nalu_length_size(payload: &[u8]) -> Option<u8> {
    payload.get(21).map(|byte| (byte & 0x03) + 1)
}

fn flac_stream_info_from_dfla(payload: &[u8]) -> Option<&[u8]> {
    let metadata = payload.get(4..)?;
    let block_header = metadata.first()?;
    let block_type = block_header & 0x7f;
    if block_type != 0 {
        return None;
    }
    let len = ((usize::from(*metadata.get(1)?)) << 16)
        | ((usize::from(*metadata.get(2)?)) << 8)
        | usize::from(*metadata.get(3)?);
    metadata.get(4..4 + len)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioSpecificConfig {
    object_type_indication: u8,
    audio_object_type: Option<u8>,
    bytes: Vec<u8>,
}

fn audio_specific_config_from_esds(payload: &[u8]) -> Option<AudioSpecificConfig> {
    let descriptors = payload.get(4..).unwrap_or(payload);
    let decoder_config = find_descriptor_payload(descriptors, 0x04)?;
    let object_type_indication = *decoder_config.first()?;
    let config = find_descriptor_payload(descriptors, 0x05).unwrap_or_default();
    let audio_object_type = match (config.first(), config.get(1)) {
        (Some(first), Some(second)) => {
            let _frequency_index = ((*first & 0x07) << 1) | (*second >> 7);
            Some(*first >> 3)
        }
        _ => None,
    };
    Some(AudioSpecificConfig {
        object_type_indication,
        audio_object_type,
        bytes: config.to_vec(),
    })
}

fn mp4a_codec_string(config: &AudioSpecificConfig) -> Option<String> {
    if config.object_type_indication == 0x40 {
        return config
            .audio_object_type
            .filter(|object_type| *object_type > 0)
            .map(|object_type| format!("mp4a.40.{object_type}"));
    }
    Some(format!("mp4a.{:02x}", config.object_type_indication))
}

fn find_descriptor_payload(payload: &[u8], tag: u8) -> Option<&[u8]> {
    let mut offset = 0;
    while offset + 2 <= payload.len() {
        let descriptor_tag = payload[offset];
        offset += 1;
        let (size, size_len) = read_descriptor_size(&payload[offset..])?;
        offset += size_len;
        let end = offset.checked_add(size)?;
        if end > payload.len() {
            return None;
        }
        let body = &payload[offset..end];
        if descriptor_tag == tag {
            return Some(body);
        }
        let nested_body = match descriptor_tag {
            0x03 => body.get(3..).unwrap_or_default(),
            0x04 => body.get(13..).unwrap_or_default(),
            _ => body,
        };
        if let Some(nested) = find_descriptor_payload(nested_body, tag) {
            return Some(nested);
        }
        offset = end;
    }
    None
}

fn read_descriptor_size(payload: &[u8]) -> Option<(usize, usize)> {
    let mut size = 0_usize;
    for (idx, byte) in payload.iter().take(4).enumerate() {
        size = (size << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some((size, idx + 1));
        }
    }
    None
}

fn parse_sample_entry(codec_fourcc: [u8; 4], payload: &[u8]) -> SampleEntryInfo {
    let kind = if is_video_sample_entry(&codec_fourcc) {
        Mp4TrackKind::Video
    } else if is_audio_sample_entry(&codec_fourcc) {
        Mp4TrackKind::Audio
    } else {
        Mp4TrackKind::Unknown
    };
    let config = codec_config_from_sample_entry(
        kind,
        &SampleEntry {
            codec_fourcc,
            payload,
        },
    );
    let mut out = SampleEntryInfo {
        codec: sample_entry_codec_from_config(&codec_fourcc, kind, config.as_ref()),
        width: None,
        height: None,
        channels: None,
        sample_rate: None,
        dynamic_range: Mp4DynamicRange::Unknown,
        pixel_format: None,
        atmos: false,
    };

    if is_video_sample_entry(&codec_fourcc) {
        if payload.len() >= 28 {
            out.width = read_u16(&payload[24..26]).map(u32::from);
            out.height = read_u16(&payload[26..28]).map(u32::from);
        }
        out.dynamic_range = parse_video_sample_entry_dynamic_range(codec_fourcc, payload);
        out.pixel_format = parse_video_sample_entry_pixel_format(codec_fourcc, payload);
    } else if is_audio_sample_entry(&codec_fourcc) && payload.len() >= 28 {
        out.channels = read_u16(&payload[16..18]).map(u32::from);
        out.sample_rate = read_u32(&payload[24..28]).map(|v| v >> 16);
        out.atmos = config.is_some_and(|config| config.box_type == *b"dec3");
    }

    out
}

fn parse_video_sample_entry_pixel_format(codec_fourcc: [u8; 4], payload: &[u8]) -> Option<String> {
    let child_boxes = sample_entry_child_boxes(Mp4TrackKind::Video, codec_fourcc, payload)?;
    for atom in AtomIter::new(child_boxes) {
        match atom.kind {
            kind if kind == *b"avcC" => return pixel_format_from_avc_decoder_config(atom.payload),
            kind if kind == *b"hvcC" => return pixel_format_from_hevc_decoder_config(atom.payload),
            _ => {}
        }
    }
    None
}

fn parse_video_sample_entry_dynamic_range(
    codec_fourcc: [u8; 4],
    payload: &[u8],
) -> Mp4DynamicRange {
    let mut range = if matches!(&codec_fourcc, b"dvh1" | b"dvhe") {
        Mp4DynamicRange::DolbyVision
    } else {
        Mp4DynamicRange::Unknown
    };
    let Some(child_boxes) = sample_entry_child_boxes(Mp4TrackKind::Video, codec_fourcc, payload)
    else {
        return range;
    };
    for atom in AtomIter::new(child_boxes) {
        match atom.kind {
            kind if kind == *b"dvcC" || kind == *b"dvvC" => return Mp4DynamicRange::DolbyVision,
            kind if kind == *b"colr" && range == Mp4DynamicRange::Unknown => {
                range = dynamic_range_from_colr(atom.payload);
            }
            _ => {}
        }
    }
    range
}

fn dynamic_range_from_colr(payload: &[u8]) -> Mp4DynamicRange {
    if payload.len() < 10 {
        return Mp4DynamicRange::Unknown;
    }
    let color_type = &payload[0..4];
    if color_type != b"nclx" && color_type != b"nclc" {
        return Mp4DynamicRange::Unknown;
    }
    match read_u16(&payload[6..8]) {
        Some(16) => Mp4DynamicRange::Hdr10,
        Some(18) => Mp4DynamicRange::Hlg,
        _ => Mp4DynamicRange::Sdr,
    }
}

fn parse_hdlr(payload: &[u8]) -> HandlerInfo {
    if payload.len() < 12 {
        return HandlerInfo::default();
    }
    let kind = fourcc_to_string(&payload[8..12]);
    let name = payload.get(24..).and_then(parse_mp4_string);
    HandlerInfo { kind, name }
}

fn parse_chpl(payload: &[u8]) -> Vec<Mp4Chapter> {
    if payload.len() < 5 {
        return Vec::new();
    }
    let version = payload[0];
    let mut offset = 4_usize;
    if version != 0 {
        offset = offset.saturating_add(4);
    }
    let Some(chapter_count) = payload.get(offset).copied() else {
        return Vec::new();
    };
    offset += 1;

    let mut chapters = Vec::with_capacity(chapter_count as usize);
    for _ in 0..chapter_count {
        if offset + 9 > payload.len() {
            return Vec::new();
        }
        let Some(start_units) = read_u64(&payload[offset..offset + 8]) else {
            return Vec::new();
        };
        offset += 8;
        let title_len = payload[offset] as usize;
        offset += 1;
        if offset + title_len > payload.len() {
            return Vec::new();
        }
        let title = std::str::from_utf8(&payload[offset..offset + title_len])
            .ok()
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        offset += title_len;
        let index = chapters.len();
        chapters.push(Mp4Chapter {
            id: format!("ch{index}"),
            start_ms: start_units / 10_000,
            end_ms: None,
            title,
            language: None,
        });
    }

    for idx in 0..chapters.len().saturating_sub(1) {
        chapters[idx].end_ms = Some(chapters[idx + 1].start_ms);
    }
    chapters
}

fn parse_mdhd_duration_ms(payload: &[u8]) -> Option<u64> {
    let version = *payload.first()?;
    if version == 1 {
        if payload.len() < 32 {
            return None;
        }
        let timescale = read_u32(&payload[20..24])?;
        let duration = read_u64(&payload[24..32])?;
        duration_to_ms(duration, timescale)
    } else {
        if payload.len() < 20 {
            return None;
        }
        let timescale = read_u32(&payload[12..16])?;
        let duration = read_u32(&payload[16..20])? as u64;
        duration_to_ms(duration, timescale)
    }
}

fn parse_mdhd_language(payload: &[u8]) -> Option<String> {
    let version = *payload.first()?;
    let language_offset = if version == 1 { 32 } else { 20 };
    if payload.len() < language_offset + 2 {
        return None;
    }
    decode_iso_639_2(read_u16(&payload[language_offset..language_offset + 2])?)
}

fn decode_iso_639_2(bits: u16) -> Option<String> {
    if bits == 0 || bits == 0x55c4 {
        return None;
    }
    let mut out = String::with_capacity(3);
    for shift in [10, 5, 0] {
        let value = ((bits >> shift) & 0x1f) as u8;
        if value == 0 || value > 26 {
            return None;
        }
        out.push((b'a' + value - 1) as char);
    }
    Some(out)
}

fn parse_tkhd(payload: &[u8]) -> Option<TkhdInfo> {
    Some(TkhdInfo {
        enabled: tkhd_enabled(payload)?,
        size: parse_tkhd_size(payload),
    })
}

fn tkhd_enabled(payload: &[u8]) -> Option<bool> {
    if payload.len() < 4 {
        return None;
    }
    Some((payload[3] & 0x01) != 0)
}

fn parse_tkhd_size(payload: &[u8]) -> Option<(u32, u32)> {
    let version = *payload.first()?;
    let (width_offset, height_offset) = if version == 1 { (88, 92) } else { (76, 80) };
    if payload.len() < height_offset + 4 {
        return None;
    }
    let width = fixed_16_16_to_u32(read_u32(&payload[width_offset..width_offset + 4])?);
    let height = fixed_16_16_to_u32(read_u32(&payload[height_offset..height_offset + 4])?);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn parse_udta_title(payload: &[u8]) -> Option<String> {
    for atom in AtomIter::new(payload) {
        match atom.kind {
            kind if kind == *b"name" => {
                if let Some(title) = parse_mp4_string(atom.payload) {
                    return Some(title);
                }
            }
            kind if kind == *b"meta" => {
                let meta_payload = atom.payload.get(4..).unwrap_or(atom.payload);
                if let Some(title) = parse_udta_title(meta_payload) {
                    return Some(title);
                }
            }
            kind if kind == *b"ilst" => {
                if let Some(title) = parse_ilst_title(atom.payload) {
                    return Some(title);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_ilst_title(payload: &[u8]) -> Option<String> {
    for atom in AtomIter::new(payload) {
        if atom.kind != [0xa9, b'n', b'a', b'm'] {
            continue;
        }
        for child in AtomIter::new(atom.payload) {
            if child.kind == *b"data"
                && let Some(title_payload) = child.payload.get(8..)
                && let Some(title) = parse_mp4_string(title_payload)
            {
                return Some(title);
            }
        }
    }
    None
}

fn parse_mp4_string(payload: &[u8]) -> Option<String> {
    let mut bytes = payload;
    if let Some((&len, rest)) = payload.split_first()
        && usize::from(len) == rest.len()
    {
        bytes = rest;
    }
    let bytes = bytes
        .split(|byte| *byte == 0)
        .next()
        .unwrap_or_default()
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .collect::<Vec<_>>();
    let text = String::from_utf8(bytes).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn fixed_16_16_to_u32(value: u32) -> u32 {
    (value >> 16) + u32::from((value & 0xffff) >= 0x8000)
}

fn handler_to_track_kind(handler: Option<&str>) -> Mp4TrackKind {
    match handler {
        Some("vide") => Mp4TrackKind::Video,
        Some("soun") => Mp4TrackKind::Audio,
        Some("text" | "sbtl" | "subt") => Mp4TrackKind::Subtitle,
        _ => Mp4TrackKind::Unknown,
    }
}

fn mp4_track_kind_name(kind: Mp4TrackKind) -> &'static str {
    match kind {
        Mp4TrackKind::Video => "video",
        Mp4TrackKind::Audio => "audio",
        Mp4TrackKind::Subtitle => "subtitle",
        Mp4TrackKind::Unknown => "unknown",
    }
}

fn sample_entry_codec(fourcc: &[u8; 4], kind: Mp4TrackKind) -> String {
    match fourcc {
        b"avc1" | b"avc3" => "h264".to_string(),
        b"hvc1" | b"hev1" => "hevc".to_string(),
        b"dvh1" | b"dvhe" => "hevc".to_string(),
        b"av01" => "av1".to_string(),
        b"vp09" => "vp9".to_string(),
        b"mp4a" if kind == Mp4TrackKind::Audio => "aac".to_string(),
        b"ac-3" => "ac3".to_string(),
        b"ec-3" => "eac3".to_string(),
        b"alac" => "alac".to_string(),
        b"fLaC" => "flac".to_string(),
        b"Opus" => "opus".to_string(),
        b"tx3g" | b"text" => "mov_text".to_string(),
        b"wvtt" => "webvtt".to_string(),
        _ => fourcc_to_string(fourcc).unwrap_or_else(|| "unknown".to_string()),
    }
}

fn sample_entry_codec_from_config(
    fourcc: &[u8; 4],
    kind: Mp4TrackKind,
    config: Option<&SampleEntryCodecConfig>,
) -> String {
    match (
        fourcc,
        kind,
        config.and_then(|config| config.codec_string.as_deref()),
    ) {
        (b"mp4a", Mp4TrackKind::Audio, Some(codec_string))
            if codec_string.starts_with("mp4a.40.") =>
        {
            "aac".to_string()
        }
        (b"mp4a", Mp4TrackKind::Audio, Some("mp4a.a9" | "mp4a.ac")) => "dts".to_string(),
        (b"mp4a", Mp4TrackKind::Audio, Some(codec_string)) => codec_string.to_string(),
        _ => sample_entry_codec(fourcc, kind),
    }
}

fn is_video_sample_entry(fourcc: &[u8; 4]) -> bool {
    matches!(
        fourcc,
        b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" | b"av01" | b"vp09" | b"mp4v"
    )
}

fn is_audio_sample_entry(fourcc: &[u8; 4]) -> bool {
    matches!(
        fourcc,
        b"mp4a" | b"ac-3" | b"ec-3" | b"alac" | b"fLaC" | b"Opus" | b".mp3"
    )
}

fn parse_mvhd_duration_ms(payload: &[u8]) -> Option<u64> {
    let version = *payload.first()?;
    if version == 1 {
        if payload.len() < 32 {
            return None;
        }
        let timescale = read_u32(&payload[20..24])?;
        let duration = read_u64(&payload[24..32])?;
        duration_to_ms(duration, timescale)
    } else {
        if payload.len() < 20 {
            return None;
        }
        let timescale = read_u32(&payload[12..16])?;
        let duration = read_u32(&payload[16..20])? as u64;
        duration_to_ms(duration, timescale)
    }
}

fn duration_to_ms(duration: u64, timescale: u32) -> Option<u64> {
    if timescale == 0 {
        return None;
    }
    Some(duration.saturating_mul(1000) / u64::from(timescale))
}

fn fourcc_to_string(bytes: &[u8]) -> Option<String> {
    if bytes.len() != 4 || !bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        return None;
    }
    Some(String::from_utf8_lossy(bytes).trim().to_string())
}

fn hex_string(bytes: Vec<u8>) -> String {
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
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn reordered_frames_extend_both_packet_and_sample_table_chunks() {
        let table = SampleTable {
            sample_sizes: vec![1; 8],
            sample_durations: vec![40; 8],
            composition_offsets: vec![0, 80, -40, -40, 0, 80, -40, -40],
            keyframes: vec![true, false, false, false, true, false, false, false],
            chunk_offsets: vec![0],
            sample_to_chunk: vec![SampleToChunk {
                first_chunk: 1,
                samples_per_chunk: 8,
            }],
        };
        let scale = TimeScale {
            units_per_second: 1000,
        };
        let direct = table.chunk_plan("v0", scale, 160);
        let indexed = plan_track_chunks("v0", &table.into_packets(scale), 160);
        assert_eq!(direct, indexed);
        assert_eq!(direct.chunks.len(), 2);
        for chunk in direct.chunks {
            assert_eq!(chunk.duration.as_millis(), 160);
        }
    }

    #[test]
    fn chunk_bandwidth_uses_sample_bytes_and_normalized_segment_duration() {
        let table = SampleTable {
            sample_sizes: vec![1_000_000, 500_000, 1_000_000],
            sample_durations: vec![],
            composition_offsets: vec![],
            keyframes: vec![],
            chunk_offsets: vec![],
            sample_to_chunk: vec![],
        };
        let plan = ChunkPlan {
            track_ids: vec!["v0".into()],
            chunks: vec![
                NativeChunk {
                    index: 0,
                    start: TimePoint::millis(0),
                    duration: TimeDelta::millis(750),
                    packet_range: PacketRange { start: 0, end: 2 },
                    key_aligned: true,
                },
                NativeChunk {
                    index: 1,
                    start: TimePoint::millis(1_000),
                    duration: TimeDelta::millis(500),
                    packet_range: PacketRange { start: 2, end: 3 },
                    key_aligned: true,
                },
            ],
        };
        assert_eq!(table.peak_chunk_bitrate(&plan), Some(16_000_000));
        assert_eq!(
            table.peak_chunk_bitrate(&ChunkPlan {
                track_ids: vec![],
                chunks: vec![]
            }),
            None
        );
    }

    proptest! {
        #[test]
        fn arbitrary_mp4_bytes_do_not_panic(bytes in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = looks_like_mp4(&bytes);
            let _ = sniff_mp4_brand(&bytes);
            let _ = parse_basic_metadata(&bytes);
            let _ = parse_chunk_plan(&bytes, None, 4_000);
            let _ = parse_codec_config(&bytes, None);
        }
    }

    #[test]
    fn malformed_optional_tables_do_not_turn_into_sync_or_zero_timing() {
        let table = [
            atom(
                b"stsz",
                &full_box_payload(&[&4_u32.to_be_bytes(), &1_u32.to_be_bytes()]),
            ),
            atom(
                b"stts",
                &full_box_payload(&[
                    &1_u32.to_be_bytes(),
                    &1_u32.to_be_bytes(),
                    &40_u32.to_be_bytes(),
                ]),
            ),
            atom(
                b"stco",
                &full_box_payload(&[&1_u32.to_be_bytes(), &128_u32.to_be_bytes()]),
            ),
            atom(
                b"stsc",
                &full_box_payload(&[
                    &1_u32.to_be_bytes(),
                    &1_u32.to_be_bytes(),
                    &1_u32.to_be_bytes(),
                    &1_u32.to_be_bytes(),
                ]),
            ),
        ]
        .concat();
        assert!(parse_sample_table(&table).is_some());
        for name in [b"ctts", b"stss"] {
            let mut malformed = table.clone();
            malformed.extend(atom(name, &[0; 4]));
            assert!(parse_sample_table(&malformed).is_none());
        }
        assert!(
            parse_stss(
                &full_box_payload(&[&1_u32.to_be_bytes(), &2_u32.to_be_bytes()]),
                1,
                ParseLimits::default()
            )
            .is_none()
        );
    }

    #[test]
    fn rejects_fixed_size_stsz_count_above_sample_limit_before_allocation() {
        let limits = ParseLimits {
            max_samples_per_track: 16,
            ..ParseLimits::default()
        };
        let payload = full_box_payload(&[&4_u32.to_be_bytes(), &u32::MAX.to_be_bytes()]);

        assert!(parse_stsz(&payload, limits).is_none());
    }

    #[test]
    fn rejects_variable_stsz_count_larger_than_payload_geometry() {
        let limits = ParseLimits::default();
        let payload = full_box_payload(&[
            &0_u32.to_be_bytes(),
            &u32::MAX.to_be_bytes(),
            &1_u32.to_be_bytes(),
        ]);

        assert!(parse_stsz(&payload, limits).is_none());
        assert!(parse_stsz_totals(&payload, limits).is_none());
    }

    #[test]
    fn rejects_sample_table_entry_count_larger_than_payload_geometry() {
        let limits = ParseLimits::default();
        let stsc = full_box_payload(&[
            &u32::MAX.to_be_bytes(),
            &1_u32.to_be_bytes(),
            &1_u32.to_be_bytes(),
            &1_u32.to_be_bytes(),
        ]);
        let stco = full_box_payload(&[&u32::MAX.to_be_bytes(), &128_u32.to_be_bytes()]);
        let co64 = full_box_payload(&[&u32::MAX.to_be_bytes(), &128_u64.to_be_bytes()]);
        let stss = full_box_payload(&[&u32::MAX.to_be_bytes(), &1_u32.to_be_bytes()]);

        assert!(parse_stsc(&stsc, limits).is_none());
        assert!(parse_stco(&stco, limits).is_none());
        assert!(parse_co64(&co64, limits).is_none());
        assert!(parse_stss(&stss, 8, limits).is_none());
    }

    #[test]
    fn rejects_rle_timing_runs_that_exceed_sample_count() {
        let limits = ParseLimits::default();
        let stts = full_box_payload(&[
            &1_u32.to_be_bytes(),
            &u32::MAX.to_be_bytes(),
            &40_u32.to_be_bytes(),
        ]);
        let ctts = full_box_payload(&[
            &1_u32.to_be_bytes(),
            &u32::MAX.to_be_bytes(),
            &40_u32.to_be_bytes(),
        ]);

        assert!(parse_stts(&stts, 8, limits).is_none());
        assert!(parse_ctts(&ctts, 8, limits).is_none());
    }

    #[test]
    fn single_track_edit_preserves_source_media_origin_and_visible_duration() {
        let mut header = [0; 20];
        header[12..16].copy_from_slice(&90_000_u32.to_be_bytes());
        let movie = atom(b"mvhd", &header);
        let mut edit = full_box_payload(&[
            &1_u32.to_be_bytes(),
            &900_000_u32.to_be_bytes(),
            &256_i32.to_be_bytes(),
            &0x0001_0000_u32.to_be_bytes(),
        ]);
        let track = atom(b"edts", &atom(b"elst", &edit));
        assert_eq!(single_track_edit(&track, &movie), Some((256, 10_000)));
        edit[12..16].copy_from_slice(&(-1_i32).to_be_bytes());
        let empty_edit = atom(b"edts", &atom(b"elst", &edit));
        assert_eq!(single_track_edit(&empty_edit, &movie), None);

        let mut version_one = full_box_payload(&[
            &1_u32.to_be_bytes(),
            &900_000_u64.to_be_bytes(),
            &9_000_i64.to_be_bytes(),
            &0x0001_0000_u32.to_be_bytes(),
        ]);
        version_one[0] = 1;
        let track = atom(b"edts", &atom(b"elst", &version_one));
        assert_eq!(single_track_edit(&track, &movie), Some((9_000, 10_000)));
    }

    #[test]
    fn atom_iter_rejects_oversized_extended_atom_without_overflow() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1_u32.to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());

        assert!(AtomIter::new(&bytes).next().is_none());
    }

    #[test]
    fn detects_ftyp() {
        let mut head = vec![0_u8; 16];
        head[4..8].copy_from_slice(b"ftyp");
        head[8..12].copy_from_slice(b"isom");
        assert!(looks_like_mp4(&head));
        assert_eq!(sniff_mp4_brand(&head), ContainerKind::Mp4);
    }

    #[test]
    fn detects_mov_brand() {
        let mut head = vec![0_u8; 16];
        head[4..8].copy_from_slice(b"ftyp");
        head[8..12].copy_from_slice(b"qt  ");
        assert_eq!(sniff_mp4_brand(&head), ContainerKind::Mov);
    }

    #[test]
    fn parses_mvhd_duration() {
        let mut data = ftyp();

        let mut mvhd_payload = vec![0_u8; 20];
        mvhd_payload[12..16].copy_from_slice(&1000_u32.to_be_bytes());
        mvhd_payload[16..20].copy_from_slice(&12_345_u32.to_be_bytes());

        let mvhd_size = 8 + mvhd_payload.len() as u32;
        let moov_size = 8 + mvhd_size;
        data.extend_from_slice(&moov_size.to_be_bytes());
        data.extend_from_slice(b"moov");
        data.extend_from_slice(&mvhd_size.to_be_bytes());
        data.extend_from_slice(b"mvhd");
        data.extend_from_slice(&mvhd_payload);

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.major_brand.as_deref(), Some("isom"));
        assert_eq!(meta.duration_ms, Some(12_345));
    }

    #[test]
    fn parses_video_and_audio_tracks() {
        let mut data = ftyp();
        let moov = atom(
            b"moov",
            &[
                trak(b"vide", b"avc1", Some((1920, 1080)), None, 3000, 1000),
                trak(b"soun", b"mp4a", None, Some((2, 48000)), 144000, 48000),
            ]
            .concat(),
        );
        data.extend_from_slice(&moov);

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 2);
        assert_eq!(meta.tracks[0].kind, Mp4TrackKind::Video);
        assert_eq!(meta.tracks[0].codec, "h264");
        assert_eq!(meta.tracks[0].width, Some(1920));
        assert_eq!(meta.tracks[0].height, Some(1080));
        assert_eq!(meta.tracks[0].duration_ms, Some(3000));
        assert_eq!(meta.tracks[1].kind, Mp4TrackKind::Audio);
        assert_eq!(meta.tracks[1].codec, "aac");
        assert_eq!(meta.tracks[1].channels, Some(2));
        assert_eq!(meta.tracks[1].sample_rate, Some(48000));
    }

    #[test]
    fn parses_mp4_track_language_from_mdhd() {
        let mut data = ftyp();
        let moov = atom(
            b"moov",
            &atom(
                b"trak",
                &[
                    tkhd(None),
                    atom(
                        b"mdia",
                        &[
                            mdhd_with_language(48_000, 144_000, "eng"),
                            hdlr(b"soun"),
                            atom(
                                b"minf",
                                &atom(b"stbl", &stsd(b"mp4a", None, Some((2, 48_000)))),
                            ),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            ),
        );
        data.extend_from_slice(&moov);

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].language.as_deref(), Some("eng"));
    }

    #[test]
    fn parses_mp4_track_title_and_default_flag() {
        let mut data = ftyp();
        let moov = atom(
            b"moov",
            &atom(
                b"trak",
                &[
                    tkhd_with_enabled(true, None),
                    atom(
                        b"mdia",
                        &[
                            mdhd_with_language(48_000, 144_000, "eng"),
                            hdlr_with_name(b"soun", "SoundHandler"),
                            atom(
                                b"minf",
                                &atom(b"stbl", &stsd(b"mp4a", None, Some((6, 48_000)))),
                            ),
                        ]
                        .concat(),
                    ),
                    atom(b"udta", &atom(b"name", b"English 5.1")),
                ]
                .concat(),
            ),
        );
        data.extend_from_slice(&moov);

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].title.as_deref(), Some("English 5.1"));
        assert!(meta.tracks[0].default);
        assert!(!meta.tracks[0].forced);
    }

    #[test]
    fn derives_mp4_video_frame_rate_from_sample_timing() {
        let mut data = ftyp();
        let moov = atom(
            b"moov",
            &trak_with_samples(
                b"vide",
                b"avc1",
                &[10, 10, 10, 10],
                &[1000, 1000, 1000, 1000],
                &[1],
                &[128],
                &[(1, 4)],
            ),
        );
        data.extend_from_slice(&moov);

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].frame_rate, Some(1.0));
        assert_eq!(meta.tracks[0].bitrate_bps, Some(80));
    }

    #[test]
    fn detects_mp4_hdr_transfer_from_colr() {
        let mut data = ftyp();
        let sample_entry_payload =
            video_sample_entry_payload(Some((1920, 1080)), &colr_nclx(9, 16, 9, false));
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(b"vide", b"hvc1", sample_entry_payload, 1000, 1000),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].dynamic_range, Mp4DynamicRange::Hdr10);
    }

    #[test]
    fn detects_mp4_dolby_vision_before_transfer_classification() {
        let mut data = ftyp();
        let sample_entry_payload = video_sample_entry_payload(
            Some((1920, 1080)),
            &[colr_nclx(9, 18, 9, false), atom(b"dvcC", &[1, 0, 0, 0])].concat(),
        );
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(b"vide", b"hvc1", sample_entry_payload, 1000, 1000),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].dynamic_range, Mp4DynamicRange::DolbyVision);
    }

    #[test]
    fn derives_mp4_pixel_format_from_avc_config() {
        let mut data = ftyp();
        let avcc = atom(
            b"avcC",
            &[
                1, 110, 0, 31, 0xff, 0xe1, 0, 1, 0x67, 1, 0, 1, 0x68, 0xfd, 0xfa, 0xfa,
            ],
        );
        let sample_entry_payload = video_sample_entry_payload(Some((1920, 1080)), &avcc);
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(b"vide", b"avc1", sample_entry_payload, 1000, 1000),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].pixel_format.as_deref(), Some("yuv420-10bit"));
    }

    #[test]
    fn cumulative_index_budget_counts_all_tracks_but_only_peak_scratch() {
        let mut payload = vec![0; 12];
        payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        payload[8..12].copy_from_slice(&100u32.to_be_bytes());
        let table = atom(b"stsz", &payload);
        let mut metadata = table.clone();
        metadata.extend_from_slice(&table);
        let required = 24 + 200 * std::mem::size_of::<PacketRef>() + 100 * 48;
        let mut limits = ParseLimits {
            max_index_bytes: required,
            ..ParseLimits::default()
        };
        assert!(validate_metadata_budget(&metadata, limits).is_ok());
        limits.max_index_bytes -= 1;
        assert!(validate_metadata_budget(&metadata, limits).is_err());
    }

    #[test]
    fn index_budget_does_not_charge_unselected_third_track() {
        let mut payload = vec![0; 12];
        payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        payload[8..12].copy_from_slice(&100u32.to_be_bytes());
        let table = atom(b"stsz", &payload);
        let mut metadata = table.clone();
        metadata.extend_from_slice(&table);
        metadata.extend_from_slice(&table);
        let required = 36 + 200 * std::mem::size_of::<PacketRef>() + 100 * 48;
        let limits = ParseLimits {
            max_index_bytes: required,
            ..ParseLimits::default()
        };
        assert!(validate_metadata_budget(&metadata, limits).is_ok());
    }

    #[test]
    fn oversized_unselected_track_does_not_reject_other_tracks() {
        let mut oversized = vec![0; 12];
        oversized[4..8].copy_from_slice(&1u32.to_be_bytes());
        oversized[8..12].copy_from_slice(&2_000_001u32.to_be_bytes());
        let mut playable = vec![0; 12];
        playable[4..8].copy_from_slice(&1u32.to_be_bytes());
        playable[8..12].copy_from_slice(&100u32.to_be_bytes());
        let mut metadata = atom(b"stsz", &oversized);
        metadata.extend_from_slice(&atom(b"stsz", &playable));
        let limits = ParseLimits {
            max_index_bytes: 24 + 100 * std::mem::size_of::<PacketRef>() + 100 * 48,
            ..ParseLimits::default()
        };
        assert!(validate_metadata_budget(&metadata, limits).is_ok());
        assert!(parse_stsz(&oversized, limits).is_none());
        assert_eq!(parse_stsz(&playable, limits).unwrap().len(), 100);
    }

    #[test]
    fn derives_mp4_pixel_format_from_hevc_config() {
        let mut data = ftyp();
        let mut hvcc = vec![
            1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 120, 0xf0, 0, 0xfc, 0xfd, 0xfa, 0xfa, 0, 0, 3, 0,
        ];
        hvcc[22] = 0;
        let sample_entry_payload =
            video_sample_entry_payload(Some((1920, 1080)), &atom(b"hvcC", &hvcc));
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(b"vide", b"hvc1", sample_entry_payload, 1000, 1000),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert_eq!(meta.tracks[0].pixel_format.as_deref(), Some("yuv420-10bit"));
    }

    #[test]
    fn detects_mp4_eac3_atmos_from_dec3_extension_type_a() {
        let mut data = ftyp();
        let sample_entry_payload =
            audio_sample_entry_payload(6, 48_000, &atom(b"dec3", &dec3_with_extension_type_a()));
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(b"soun", b"ec-3", sample_entry_payload, 1000, 1000),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks.len(), 1);
        assert!(meta.tracks[0].atmos);
        let config = parse_codec_config(&data, Some("a0")).unwrap();
        assert_eq!(config.config_box.as_deref(), Some("dec3"));
        assert_eq!(config.codec_string.as_deref(), Some("ec-3"));
        assert_eq!(
            config.description_hex,
            Some(hex_string(dec3_with_extension_type_a()))
        );
    }

    #[test]
    fn parses_mp4_chpl_chapters() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(
            b"moov",
            &chpl(&[(0, "Opening"), (90_000, "Scene 2")]),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.chapters.len(), 2);
        assert_eq!(meta.chapters[0].id, "ch0");
        assert_eq!(meta.chapters[0].start_ms, 0);
        assert_eq!(meta.chapters[0].end_ms, Some(90_000));
        assert_eq!(meta.chapters[0].title.as_deref(), Some("Opening"));
        assert_eq!(meta.chapters[1].start_ms, 90_000);
        assert_eq!(meta.chapters[1].end_ms, None);
        assert_eq!(meta.chapters[1].title.as_deref(), Some("Scene 2"));
    }

    #[test]
    fn parses_nested_nero_chapters_without_overwriting_a_valid_direct_table() {
        let nested = atom(b"udta", &chpl(&[(0, "Opening Credits"), (90_000, "Main")]));
        let mut data = ftyp();
        data.extend(atom(b"moov", &nested));
        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.chapters.len(), 2);
        assert_eq!(meta.chapters[0].title.as_deref(), Some("Opening Credits"));
        assert_eq!(meta.chapters[0].end_ms, Some(90_000));
        let mut body = chpl(&[(0, "Intro"), (60_000, "Episode")]);
        body.extend(nested);
        let mut direct = ftyp();
        direct.extend(atom(b"moov", &body));
        assert_eq!(
            parse_basic_metadata(&direct).chapters[0].title.as_deref(),
            Some("Intro")
        );
    }

    #[test]
    fn parses_mp4_packet_index_from_sample_tables() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(b"free", &[0_u8; 128]));
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_samples(
                b"vide",
                b"avc1",
                &[100, 110, 120, 130, 140],
                &[40, 40, 40, 40, 40],
                &[1, 3, 5],
                &[200, 520],
                &[(1, 2), (2, 3)],
            ),
        ));

        let index = parse_packet_index(&data);
        assert_eq!(index.tracks.len(), 1);
        let track = &index.tracks[0];
        assert_eq!(track.track_id, "v0");
        assert_eq!(track.kind, Mp4TrackKind::Video);
        assert_eq!(track.packets.len(), 5);
        assert_eq!(track.packets[0].source_offset, 200);
        assert_eq!(track.packets[1].source_offset, 300);
        assert_eq!(track.packets[2].source_offset, 520);
        assert_eq!(track.packets[3].source_offset, 640);
        assert_eq!(track.packets[4].source_offset, 770);
        assert_eq!(track.packets[0].pts.units, 0);
        assert_eq!(track.packets[2].pts.units, 80);
        assert!(track.packets[0].keyframe);
        assert!(!track.packets[1].keyframe);
        assert!(track.packets[2].keyframe);
    }

    #[test]
    fn applies_mp4_composition_offsets_to_packet_pts() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_samples_and_ctts(
                b"vide",
                b"avc1",
                &[100, 100, 100, 100],
                &[40, 40, 40, 40],
                &[1],
                &[200],
                &[(1, 4)],
                Some(&[80, 0, 40, 40]),
            ),
        ));

        let index = parse_packet_index(&data);
        let packets = &index.tracks[0].packets;
        assert_eq!(packets[0].dts.units, 0);
        assert_eq!(packets[0].pts.units, 80);
        assert_eq!(packets[1].dts.units, 40);
        assert_eq!(packets[1].pts.units, 40);
        assert_eq!(packets[2].dts.units, 80);
        assert_eq!(packets[2].pts.units, 120);
    }

    #[test]
    fn normalizes_negative_mp4_composition_offsets_across_whole_track() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_samples_and_signed_ctts(
                b"vide",
                b"avc1",
                &[100, 100, 100],
                &[40, 40, 40],
                &[1],
                &[200],
                &[(1, 3)],
                &[-40, 0, 40],
            ),
        ));

        let index = parse_packet_index(&data);
        let packets = &index.tracks[0].packets;
        assert_eq!(packets[0].pts.units, 0);
        assert_eq!(packets[0].dts.units, 40);
        assert_eq!(packets[1].pts.units, 80);
        assert_eq!(packets[1].dts.units, 80);
        assert_eq!(packets[2].pts.units, 160);
        assert_eq!(packets[2].dts.units, 120);
    }

    #[test]
    fn plans_mp4_chunks_directly_from_sample_tables() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_samples(
                b"vide",
                b"avc1",
                &[100, 110, 120, 130, 140],
                &[1000, 1000, 1000, 1000, 1000],
                &[1, 3, 5],
                &[200, 520],
                &[(1, 2), (2, 3)],
            ),
        ));

        let plan = parse_chunk_plan(&data, None, 2_000).unwrap();
        assert_eq!(plan.track_ids, vec!["v0"]);
        assert_eq!(plan.chunks.len(), 3);
        assert_eq!(
            plan.chunks[0].packet_range,
            PacketRange { start: 0, end: 2 }
        );
        assert_eq!(
            plan.chunks[1].packet_range,
            PacketRange { start: 2, end: 4 }
        );
        assert_eq!(
            plan.chunks[2].packet_range,
            PacketRange { start: 4, end: 5 }
        );
    }

    #[test]
    fn extracts_mp4_chunk_payload_from_sample_offsets() {
        let mut data = ftyp();
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_samples(
                b"vide",
                b"avc1",
                &[4, 3, 2],
                &[1000, 1000, 1000],
                &[1, 3],
                &[700, 900],
                &[(1, 2), (2, 1)],
            ),
        ));
        data.resize(1_000, 0);
        data[700..704].copy_from_slice(b"aaaa");
        data[704..707].copy_from_slice(b"bbb");
        data[900..902].copy_from_slice(b"cc");

        let (manifest, payload) = extract_chunk(&data, None, 2_000, 0).unwrap();
        assert_eq!(manifest.track_id, "v0");
        assert_eq!(manifest.packet_count, 2);
        assert_eq!(manifest.byte_count, 7);
        assert_eq!(manifest.samples.len(), 2);
        assert_eq!(manifest.samples[0].payload_offset, 0);
        assert_eq!(manifest.samples[0].byte_count, 4);
        assert_eq!(manifest.samples[1].payload_offset, 4);
        assert_eq!(manifest.samples[1].byte_count, 3);
        assert_eq!(payload, b"aaaabbb");
    }

    #[test]
    fn extracts_h264_codec_config_from_avcc() {
        let mut data = ftyp();
        let avcc = atom(b"avcC", &[1, 0x64, 0x00, 0x1f, 0xff, 0xe1, 0, 0]);
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(
                b"vide",
                b"avc1",
                video_sample_entry_payload(Some((1920, 1080)), &avcc),
                3000,
                1000,
            ),
        ));

        let config = parse_codec_config(&data, None).unwrap();
        assert_eq!(config.track_id, "v0");
        assert_eq!(config.track_kind, "video");
        assert_eq!(config.codec, "h264");
        assert_eq!(config.sample_entry, "avc1");
        assert_eq!(config.config_box.as_deref(), Some("avcC"));
        assert_eq!(config.codec_string.as_deref(), Some("avc1.64001F"));
        assert_eq!(config.nalu_length_size, Some(4));
        assert_eq!(config.description_hex.as_deref(), Some("0164001fffe10000"));
    }

    #[test]
    fn formats_hevc_tier_and_full_level_from_hvcc() {
        let mut config = vec![0_u8; 23];
        config[1] = 0x22; // Main 10 profile, high tier.
        config[2..6].copy_from_slice(&0x2000_0000_u32.to_be_bytes());
        config[12] = 153; // Level 5.1; the high bit must not be discarded.

        assert_eq!(
            hevc_codec_string(&config, b"hvc1").as_deref(),
            Some("hvc1.2.4.H153")
        );
        config[6] = 0xb0;
        config[8] = 0x01;
        assert_eq!(
            hevc_codec_string(&config, b"hvc1").as_deref(),
            Some("hvc1.2.4.H153.B0.00.01")
        );
        assert_eq!(
            hevc_codec_string(&config, b"hev1").as_deref(),
            Some("hev1.2.4.H153.B0.00.01")
        );
    }

    #[test]
    fn maximum_frame_rate_uses_shortest_sample_timing_not_vfr_average() {
        let mut timing = vec![0; 4];
        timing.extend_from_slice(&2_u32.to_be_bytes());
        timing.extend_from_slice(&10_u32.to_be_bytes());
        timing.extend_from_slice(&1000_u32.to_be_bytes());
        timing.extend_from_slice(&2_u32.to_be_bytes());
        timing.extend_from_slice(&500_u32.to_be_bytes());
        assert_eq!(maximum_frame_rate_from_stts(1000, &timing), Some(2.0));
        assert_eq!(maximum_frame_rate_from_stts(0, &timing), None);
        assert_eq!(
            maximum_frame_rate_from_stts(1000, &timing[..timing.len() - 1]),
            None
        );
        timing[20..24].copy_from_slice(&0_u32.to_be_bytes());
        assert_eq!(maximum_frame_rate_from_stts(1000, &timing), None);
        assert_eq!(maximum_frame_rate_from_stts(1000, &[0; 8]), None);
    }

    #[test]
    fn dolby_vision_source_entries_keep_matching_codec_and_profile_range() {
        for (fourcc, config_box) in [(b"dvh1", b"dvcC"), (b"dvhe", b"dvvC")] {
            let mut dolby = vec![0; 24];
            dolby[0] = 1;
            dolby[2] = 5 << 1;
            dolby[3] = (6 << 3) | 5; // Profile5, level6, RPU and base layer.
            let children = [
                atom(b"hvcC", &[0; 23]),
                atom(config_box, &dolby),
                colr_nclx(2, 2, 2, false),
            ]
            .concat();
            let mut data = ftyp();
            data.extend_from_slice(&atom(
                b"moov",
                &trak_with_sample_entry_payload(
                    b"vide",
                    fourcc,
                    video_sample_entry_payload(Some((3840, 2160)), &children),
                    1000,
                    1000,
                ),
            ));
            let config = parse_codec_config(&data, Some("v0")).unwrap();
            assert_eq!(
                config.codec_string,
                Some(format!("{}.05.06", std::str::from_utf8(fourcc).unwrap()))
            );
            assert_eq!(
                config.source_video_sample_entry.unwrap().video_range(),
                Some("PQ")
            );
        }
    }

    #[test]
    fn repairs_only_validated_profile5_metadata_and_preserves_packet_addresses() {
        use dolby_vision::rpu::{dovi_rpu::DoviRpu, generate::GenerateConfig};
        let nal = DoviRpu::profile5_config(&GenerateConfig::default())
            .unwrap()
            .write_hevc_unspec62_nalu()
            .unwrap();
        let packet = [(nal.len() as u32).to_be_bytes().as_slice(), &nal].concat();
        let mut hvcc = vec![0; 23];
        hvcc[0] = 1;
        hvcc[1] = 0x22;
        hvcc[16] = 1;
        hvcc[17] = 2;
        hvcc[18] = 2;
        hvcc[21] = 3;
        let payload = video_sample_entry_payload(
            Some((3840, 1608)),
            &[
                atom(b"hvcC", &hvcc),
                atom(b"btrt", &[0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]),
            ]
            .concat(),
        );
        let tables = [
            stsd_with_entry_payload(b"hvc1", &payload),
            stts(&[40, 40]),
            stsz(&[packet.len() as u32; 2]),
            stsc(&[(1, 2)]),
            stco(&[1000]),
        ]
        .concat();
        let trak = atom(
            b"trak",
            &atom(
                b"mdia",
                &[
                    mdhd(1000, 80),
                    hdlr(b"vide"),
                    atom(b"minf", &atom(b"stbl", &tables)),
                ]
                .concat(),
            ),
        );
        let metadata = [ftyp(), atom(b"moov", &trak)].concat();
        let index = parse_packet_track(&metadata, Some("v0")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.mp4");
        let header = dir.path().join("header.mp4");
        let mut file_bytes = metadata.clone();
        file_bytes.extend(atom(b"free", &vec![0; 992 - metadata.len() - 8]));
        file_bytes.extend(atom(b"mdat", &[packet.clone(), packet.clone()].concat()));
        std::fs::write(&source, &file_bytes).unwrap();
        let plan = dolby_recovery::prepare_overlay(&source, &header).unwrap();
        assert_eq!(plan["repaired"], true);
        assert_eq!(plan["sourceLength"].as_u64(), Some(file_bytes.len() as u64));
        assert_eq!(
            parse_codec_config(&std::fs::read(&header).unwrap(), Some("v0"))
                .unwrap()
                .codec_string
                .as_deref(),
            Some("dvh1.05.06")
        );
        assert!(dolby_recovery::prepare_overlay(&source, &source).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), file_bytes);

        let repaired = dolby_recovery::recover(
            &metadata,
            |_, size| {
                assert_eq!(size, packet.len());
                Ok(packet.clone())
            },
            &crate::WorkControl::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parse_packet_track(&repaired, Some("v0")).unwrap(), index);
        assert_eq!(
            parse_basic_metadata(&repaired).tracks[0].dynamic_range,
            Mp4DynamicRange::DolbyVision
        );
        let config = parse_codec_config(&repaired, Some("v0")).unwrap();
        assert_eq!(config.codec_string.as_deref(), Some("dvh1.05.06"));
        assert_eq!(
            config.source_video_sample_entry.unwrap().video_range(),
            Some("PQ")
        );
        assert!(
            dolby_recovery::recover(
                &repaired,
                |_, _| panic!("already-authored descriptions must not read packets"),
                &crate::WorkControl::default()
            )
            .unwrap()
            .is_none()
        );
        let mut corrupt = packet.clone();
        let end = corrupt.len() - 3;
        corrupt[end] ^= 1;
        assert!(
            dolby_recovery::recover(
                &metadata,
                |_, _| Ok(corrupt.clone()),
                &crate::WorkControl::default()
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn dolby_vision_config_requires_profile_and_level_bytes() {
        for dolby in [vec![], vec![1, 0, 10], vec![1, 0, 0, 0]] {
            let payload = video_sample_entry_payload(Some((3840, 2160)), &atom(b"dvcC", &dolby));
            assert_eq!(dolby_vision_profile_level(*b"dvh1", &payload), None);
            let source = Mp4SourceVideoSampleEntry {
                codec_fourcc: *b"dvh1",
                payload,
            };
            assert_eq!(source.video_range(), None);
        }
    }

    #[test]
    fn extracts_aac_codec_config_from_esds() {
        let mut data = ftyp();
        let esds = atom(
            b"esds",
            &[
                [0, 0, 0, 0].as_slice(),
                &es_descriptor(&decoder_config_descriptor(&decoder_specific_descriptor(&[
                    0x12, 0x10,
                ]))),
            ]
            .concat(),
        );
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(
                b"soun",
                b"mp4a",
                audio_sample_entry_payload(2, 48000, &esds),
                3000,
                1000,
            ),
        ));

        let config = parse_codec_config(&data, Some("a0")).unwrap();
        assert_eq!(config.track_id, "a0");
        assert_eq!(config.track_kind, "audio");
        assert_eq!(config.codec, "aac");
        assert_eq!(config.sample_entry, "mp4a");
        assert_eq!(config.config_box.as_deref(), Some("esds"));
        assert_eq!(config.codec_string.as_deref(), Some("mp4a.40.2"));
        assert_eq!(config.nalu_length_size, None);
        assert_eq!(config.description_hex.as_deref(), Some("1210"));
    }

    #[test]
    fn does_not_label_non_aac_mp4a_as_aac() {
        let mut data = ftyp();
        let esds = atom(
            b"esds",
            &[
                [0, 0, 0, 0].as_slice(),
                &es_descriptor(&object_type_descriptor(
                    0xa9,
                    &decoder_specific_descriptor(&[0x02]),
                )),
            ]
            .concat(),
        );
        data.extend_from_slice(&atom(
            b"moov",
            &trak_with_sample_entry_payload(
                b"soun",
                b"mp4a",
                audio_sample_entry_payload(6, 48000, &esds),
                3000,
                1000,
            ),
        ));

        let meta = parse_basic_metadata(&data);
        assert_eq!(meta.tracks[0].codec, "dts");

        let config = parse_codec_config(&data, Some("a0")).unwrap();
        assert_eq!(config.codec, "dts");
        assert_eq!(config.codec_string.as_deref(), Some("mp4a.a9"));
    }

    fn ftyp() -> Vec<u8> {
        atom(
            b"ftyp",
            &[
                b"isom".as_slice(),
                &0_u32.to_be_bytes(),
                b"isom".as_slice(),
                b"mp42".as_slice(),
            ]
            .concat(),
        )
    }

    fn full_box_payload(parts: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 0];
        for part in parts {
            out.extend_from_slice(part);
        }
        out
    }

    fn trak(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        size: Option<(u32, u32)>,
        audio: Option<(u16, u32)>,
        duration: u32,
        timescale: u32,
    ) -> Vec<u8> {
        atom(
            b"trak",
            &[
                tkhd(size),
                mdia(handler, sample_entry, size, audio, duration, timescale),
            ]
            .concat(),
        )
    }

    fn tkhd(size: Option<(u32, u32)>) -> Vec<u8> {
        tkhd_with_enabled(false, size)
    }

    fn tkhd_with_enabled(enabled: bool, size: Option<(u32, u32)>) -> Vec<u8> {
        let mut payload = vec![0_u8; 84];
        if enabled {
            payload[3] = 1;
        }
        if let Some((w, h)) = size {
            payload[76..80].copy_from_slice(&(w << 16).to_be_bytes());
            payload[80..84].copy_from_slice(&(h << 16).to_be_bytes());
        }
        atom(b"tkhd", &payload)
    }

    fn mdia(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        size: Option<(u32, u32)>,
        audio: Option<(u16, u32)>,
        duration: u32,
        timescale: u32,
    ) -> Vec<u8> {
        atom(
            b"mdia",
            &[
                mdhd(timescale, duration),
                hdlr(handler),
                atom(b"minf", &atom(b"stbl", &stsd(sample_entry, size, audio))),
            ]
            .concat(),
        )
    }

    fn trak_with_samples(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        sample_sizes: &[u32],
        sample_durations: &[u32],
        sync_samples: &[u32],
        chunk_offsets: &[u32],
        sample_to_chunk: &[(u32, u32)],
    ) -> Vec<u8> {
        trak_with_samples_and_ctts(
            handler,
            sample_entry,
            sample_sizes,
            sample_durations,
            sync_samples,
            chunk_offsets,
            sample_to_chunk,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn trak_with_samples_and_ctts(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        sample_sizes: &[u32],
        sample_durations: &[u32],
        sync_samples: &[u32],
        chunk_offsets: &[u32],
        sample_to_chunk: &[(u32, u32)],
        composition_offsets: Option<&[u32]>,
    ) -> Vec<u8> {
        let mut sample_table = vec![
            stsd(sample_entry, Some((1920, 1080)), None),
            stts(sample_durations),
            stss(sync_samples),
            stsc(sample_to_chunk),
            stsz(sample_sizes),
            stco(chunk_offsets),
        ];
        if let Some(offsets) = composition_offsets {
            sample_table.push(ctts(offsets));
        }

        atom(
            b"trak",
            &[
                tkhd(Some((1920, 1080))),
                atom(
                    b"mdia",
                    &[
                        mdhd(1000, sample_durations.iter().sum()),
                        hdlr(handler),
                        atom(b"minf", &atom(b"stbl", &sample_table.concat())),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn trak_with_samples_and_signed_ctts(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        sample_sizes: &[u32],
        sample_durations: &[u32],
        sync_samples: &[u32],
        chunk_offsets: &[u32],
        sample_to_chunk: &[(u32, u32)],
        composition_offsets: &[i32],
    ) -> Vec<u8> {
        let sample_table = [
            stsd(sample_entry, Some((1920, 1080)), None),
            stts(sample_durations),
            stss(sync_samples),
            stsc(sample_to_chunk),
            stsz(sample_sizes),
            stco(chunk_offsets),
            ctts_signed(composition_offsets),
        ];

        atom(
            b"trak",
            &[
                tkhd(Some((1920, 1080))),
                atom(
                    b"mdia",
                    &[
                        mdhd(1000, sample_durations.iter().copied().sum()),
                        hdlr(handler),
                        atom(b"minf", &atom(b"stbl", &sample_table.concat())),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        )
    }

    fn trak_with_sample_entry_payload(
        handler: &[u8; 4],
        sample_entry: &[u8; 4],
        sample_entry_payload: Vec<u8>,
        duration: u32,
        timescale: u32,
    ) -> Vec<u8> {
        atom(
            b"trak",
            &[
                tkhd(Some((1920, 1080))),
                atom(
                    b"mdia",
                    &[
                        mdhd(timescale, duration),
                        hdlr(handler),
                        atom(
                            b"minf",
                            &atom(
                                b"stbl",
                                &stsd_with_entry_payload(sample_entry, &sample_entry_payload),
                            ),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        )
    }

    fn mdhd(timescale: u32, duration: u32) -> Vec<u8> {
        mdhd_with_language(timescale, duration, "und")
    }

    fn mdhd_with_language(timescale: u32, duration: u32, language: &str) -> Vec<u8> {
        let mut payload = vec![0_u8; 20];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        payload.extend_from_slice(&encode_iso_639_2(language).to_be_bytes());
        payload.extend_from_slice(&0_u16.to_be_bytes());
        atom(b"mdhd", &payload)
    }

    fn chpl(chapters: &[(u64, &str)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.push(chapters.len() as u8);
        for (start_ms, title) in chapters {
            payload.extend_from_slice(&start_ms.saturating_mul(10_000).to_be_bytes());
            payload.push(title.len() as u8);
            payload.extend_from_slice(title.as_bytes());
        }
        atom(b"chpl", &payload)
    }

    fn encode_iso_639_2(language: &str) -> u16 {
        language
            .bytes()
            .take(3)
            .fold(0_u16, |bits, byte| (bits << 5) | u16::from(byte - b'a' + 1))
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0_u8; 12];
        payload[8..12].copy_from_slice(handler);
        atom(b"hdlr", &payload)
    }

    fn hdlr_with_name(handler: &[u8; 4], name: &str) -> Vec<u8> {
        let mut payload = vec![0_u8; 24];
        payload[8..12].copy_from_slice(handler);
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
        atom(b"hdlr", &payload)
    }

    fn stsd(
        sample_entry: &[u8; 4],
        size: Option<(u32, u32)>,
        audio: Option<(u16, u32)>,
    ) -> Vec<u8> {
        let entry = sample_entry_atom(sample_entry, size, audio);
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&1_u32.to_be_bytes());
        payload.extend_from_slice(&entry);
        atom(b"stsd", &payload)
    }

    fn stsd_with_entry_payload(sample_entry: &[u8; 4], entry_payload: &[u8]) -> Vec<u8> {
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

    fn ctts(sample_offsets: &[u32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0, 0, 0, 0]);
        payload.extend_from_slice(&(sample_offsets.len() as u32).to_be_bytes());
        for offset in sample_offsets {
            payload.extend_from_slice(&1_u32.to_be_bytes());
            payload.extend_from_slice(&offset.to_be_bytes());
        }
        atom(b"ctts", &payload)
    }

    fn ctts_signed(sample_offsets: &[i32]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[1, 0, 0, 0]);
        payload.extend_from_slice(&(sample_offsets.len() as u32).to_be_bytes());
        for offset in sample_offsets {
            payload.extend_from_slice(&1_u32.to_be_bytes());
            payload.extend_from_slice(&offset.to_be_bytes());
        }
        atom(b"ctts", &payload)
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

    fn colr_nclx(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"nclx");
        payload.extend_from_slice(&primaries.to_be_bytes());
        payload.extend_from_slice(&transfer.to_be_bytes());
        payload.extend_from_slice(&matrix.to_be_bytes());
        payload.push(if full_range { 0x80 } else { 0 });
        atom(b"colr", &payload)
    }

    fn dec3_with_extension_type_a() -> Vec<u8> {
        let mut bits = TestBitWriter::default();
        bits.write(0, 13);
        bits.write(0, 3);
        bits.write(0x10078, 19); // E-AC-3 bitstream ID and 5.1 coding mode.
        bits.write(0, 4);
        bits.write(0, 1);
        bits.write(0, 7);
        bits.write(1, 1);
        bits.write(16, 8);
        bits.finish()
    }

    #[derive(Default)]
    struct TestBitWriter {
        bytes: Vec<u8>,
        bit_len: usize,
    }

    impl TestBitWriter {
        fn write(&mut self, value: u32, bit_count: usize) {
            for idx in (0..bit_count).rev() {
                if self.bit_len.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> idx) & 1) as u8;
                let byte = self.bytes.last_mut().expect("byte exists after push");
                *byte |= bit << (7 - (self.bit_len % 8));
                self.bit_len += 1;
            }
        }

        fn finish(self) -> Vec<u8> {
            self.bytes
        }
    }

    fn sample_entry_atom(
        fourcc: &[u8; 4],
        size: Option<(u32, u32)>,
        audio: Option<(u16, u32)>,
    ) -> Vec<u8> {
        let mut payload = vec![0_u8; 28];
        if let Some((w, h)) = size {
            payload[24..26].copy_from_slice(&(w as u16).to_be_bytes());
            payload[26..28].copy_from_slice(&(h as u16).to_be_bytes());
        }
        if let Some((channels, sample_rate)) = audio {
            payload[16..18].copy_from_slice(&channels.to_be_bytes());
            payload[24..28].copy_from_slice(&(sample_rate << 16).to_be_bytes());
        }
        atom(fourcc, &payload)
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
        object_type_descriptor(0x40, nested)
    }

    fn object_type_descriptor(object_type: u8, nested: &[u8]) -> Vec<u8> {
        descriptor(
            0x04,
            &[
                [object_type, 0x15].as_slice(),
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
