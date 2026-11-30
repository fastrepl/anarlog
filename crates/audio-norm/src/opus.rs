use std::ffi::c_int;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anlg_audio_utils::Source;
use symphonia::core::codecs::{CODEC_TYPE_OPUS, CodecParameters};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, Packet};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadBytes, SeekBuffered};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::Error;

const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
const OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL: usize = OPUS_SAMPLE_RATE_HZ as usize * 120 / 1000;
const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";
const OGG_PAGE_MAGIC: &[u8; 4] = b"OggS";
const EBML_HEADER_MAGIC: &[u8; 4] = b"\x1A\x45\xDF\xA3";
const OGG_PAGE_HEADER_LEN: usize = 27;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpusContainer {
    Ogg,
    Matroska,
    Other,
}

pub(crate) enum OpusOpen {
    Opened(OpusSource),
    NotOpus,
    Error(Error),
}

// Symphonia (and therefore rodio) ships no Opus decoder, so Ogg/WebM Opus files such as
// WhatsApp voice notes and 5.1 WebM soundtracks are demuxed here and decoded with libopus.
pub(crate) struct OpusSource {
    format: Option<Box<dyn FormatReader>>,
    container: OpusContainer,
    decoder: OpusMultistreamDecoder,
    track_id: u32,
    channels: NonZeroU16,
    sample_rate: NonZeroU32,
    total_duration: Option<Duration>,
    buffer: Vec<f32>,
    position: usize,
    error: Arc<Mutex<Option<Error>>>,
}

impl OpusSource {
    pub(crate) fn open(path: &Path) -> OpusOpen {
        let ProbedFormat { format, container } = match probe_format(path) {
            Ok(Some(probed)) => probed,
            Ok(None) => return OpusOpen::NotOpus,
            Err(error) => return OpusOpen::Error(error),
        };
        let Some(track) = format
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)
        else {
            return OpusOpen::NotOpus;
        };

        let track_id = track.id;
        let total_duration = duration_from_params(&track.codec_params);
        let head = match parse_opus_head(&track.codec_params) {
            Ok(head) => head,
            Err(error) => return OpusOpen::Error(error),
        };
        let decoder = match OpusMultistreamDecoder::new(&head) {
            Ok(decoder) => decoder,
            Err(error) => return OpusOpen::Error(error),
        };
        let Some(channels) = NonZeroU16::new(u16::from(head.channels)) else {
            return OpusOpen::Error(Error::Opus("Opus track declared zero channels".to_string()));
        };

        OpusOpen::Opened(Self {
            format: Some(format),
            container,
            decoder,
            track_id,
            channels,
            sample_rate: NonZeroU32::new(OPUS_SAMPLE_RATE_HZ).expect("non-zero Opus sample rate"),
            total_duration,
            buffer: Vec::new(),
            position: 0,
            error: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn error_slot(&self) -> Arc<Mutex<Option<Error>>> {
        self.error.clone()
    }

    fn record_error(&self, error: Error) {
        let mut slot = self.error.lock().expect("opus error lock");
        if slot.is_none() {
            *slot = Some(error);
        }
    }

    fn reset_stream(&mut self) -> Result<(), Error> {
        let Some(format) = self.format.as_ref() else {
            return Err(Error::Opus("Opus stream closed unexpectedly".to_string()));
        };
        let track = format
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)
            .ok_or_else(|| {
                Error::Opus("chained Ogg link does not contain an Opus track".to_string())
            })?;
        let head = parse_opus_head(&track.codec_params)?;
        let new_channels = NonZeroU16::new(u16::from(head.channels)).ok_or_else(|| {
            Error::Opus("chained Ogg Opus link declared zero channels".to_string())
        })?;
        if new_channels != self.channels {
            return Err(Error::Opus(format!(
                "chained Ogg Opus link changed channel count from {} to {}",
                self.channels, new_channels
            )));
        }

        self.decoder = OpusMultistreamDecoder::new(&head)?;
        self.track_id = track.id;
        Ok(())
    }

    fn decode_next_packet(&mut self) -> bool {
        loop {
            let Some(format) = self.format.as_mut() else {
                return false;
            };
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    // Symphonia's Ogg and Matroska demuxers use UnexpectedEof for both clean
                    // end-of-stream and truncated framing/headers; verify container boundaries
                    // so truncated files fail instead of committing prefix audio.
                    if let Some(format) = self.format.take() {
                        let mut stream = format.into_inner();
                        let validation = match self.container {
                            OpusContainer::Ogg => inspect_ogg_pages(&mut stream).map(|_| ()),
                            OpusContainer::Matroska => {
                                if stream
                                    .byte_len()
                                    .is_some_and(|file_len| stream.pos() < file_len)
                                {
                                    Err(Error::Opus(format!(
                                        "Matroska Opus stream ended unexpectedly before EOF: {err}"
                                    )))
                                } else {
                                    inspect_matroska_elements(&mut stream)
                                }
                            }
                            OpusContainer::Other => Ok(()),
                        };
                        if let Err(err) = validation {
                            self.record_error(err);
                        }
                    }
                    return false;
                }
                Err(SymphoniaError::ResetRequired) => {
                    if let Err(err) = self.reset_stream() {
                        self.record_error(err);
                        return false;
                    }
                    continue;
                }
                Err(err) => {
                    self.record_error(Error::Opus(format!("Opus stream read failed: {err}")));
                    return false;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode_packet(&packet, &mut self.buffer) {
                Ok(()) => {
                    self.position = 0;
                    if !self.buffer.is_empty() {
                        return true;
                    }
                }
                // A corrupt packet should not end the whole import, matching rodio's decoders.
                Err(DecodePacketError::CorruptPacket) => continue,
                Err(DecodePacketError::Fatal(err)) => {
                    self.record_error(err);
                    return false;
                }
            }
        }
    }
}

impl Iterator for OpusSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.position >= self.buffer.len() && !self.decode_next_packet() {
            return None;
        }

        let sample = self.buffer[self.position];
        self.position += 1;
        Some(sample)
    }
}

impl Source for OpusSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZeroU16 {
        self.channels
    }

    fn sample_rate(&self) -> NonZeroU32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }
}

pub(crate) fn probe_duration(path: &Path) -> Option<Duration> {
    let ProbedFormat { format, container } = probe_format(path).ok()??;
    // Matroska/WebM populates track n_frames from segment Info.Duration (the
    // container/video timeline), which can exceed the Opus audio track length.
    if container != OpusContainer::Ogg {
        return None;
    }
    let duration = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)
        .and_then(|track| duration_from_params(&track.codec_params))?;
    // Symphonia's Ogg probe only measures the first physical link; chained Ogg
    // streams defer to the decoded audio duration instead of under-reporting.
    let mut stream = format.into_inner();
    let framing = inspect_ogg_pages(&mut stream).ok()?;
    if framing.chained {
        return None;
    }
    Some(duration)
}

fn sniff_container(file: &mut File) -> Result<OpusContainer, Error> {
    let mut magic = [0u8; 4];
    let read = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    if read == 4 {
        if &magic == OGG_PAGE_MAGIC {
            return Ok(OpusContainer::Ogg);
        }
        if &magic == EBML_HEADER_MAGIC {
            return Ok(OpusContainer::Matroska);
        }
    }
    Ok(OpusContainer::Other)
}

struct OggStreamFraming {
    chained: bool,
}

fn inspect_ogg_pages(stream: &mut MediaSourceStream) -> Result<OggStreamFraming, Error> {
    let Some(file_len) = stream.byte_len() else {
        return Err(Error::Opus(
            "cannot verify Ogg Opus stream length".to_string(),
        ));
    };
    stream
        .seek(SeekFrom::Start(0))
        .map_err(|err| Error::Opus(format!("failed to verify Ogg Opus stream: {err}")))?;

    let mut offset = 0u64;
    let mut header = [0u8; OGG_PAGE_HEADER_LEN];
    let mut segments = [0u8; 255];
    let mut saw_page = false;
    let mut saw_non_bos = false;
    let mut saw_eos = false;
    let mut chained = false;
    let mut last_page_eos = false;

    while offset < file_len {
        let remaining = file_len - offset;
        if remaining < OGG_PAGE_HEADER_LEN as u64 {
            return Err(Error::Opus("truncated Ogg Opus page header".to_string()));
        }
        stream
            .read_exact(&mut header)
            .map_err(|err| Error::Opus(format!("truncated Ogg Opus page header: {err}")))?;
        if &header[..4] != OGG_PAGE_MAGIC || header[4] != 0 || (header[5] & 0xf8) != 0 {
            return Err(Error::Opus(
                "truncated or malformed Ogg Opus page".to_string(),
            ));
        }
        let flags = header[5];
        let is_bos = (flags & 0x02) != 0;
        let is_eos = (flags & 0x04) != 0;
        if is_bos {
            if saw_non_bos || saw_eos {
                chained = true;
            }
        } else {
            saw_non_bos = true;
        }
        if is_eos {
            saw_eos = true;
        }
        let n_segments = usize::from(header[26]);
        let header_and_segments = (OGG_PAGE_HEADER_LEN + n_segments) as u64;
        if remaining < header_and_segments {
            return Err(Error::Opus(
                "truncated Ogg Opus page segment table".to_string(),
            ));
        }
        stream
            .read_exact(&mut segments[..n_segments])
            .map_err(|err| Error::Opus(format!("truncated Ogg Opus page segment table: {err}")))?;
        let body_len: u64 = segments[..n_segments]
            .iter()
            .map(|&seg| u64::from(seg))
            .sum();
        let page_len = header_and_segments + body_len;
        if remaining < page_len {
            return Err(Error::Opus("truncated Ogg Opus page body".to_string()));
        }
        if body_len > 0 {
            stream
                .ignore_bytes(body_len)
                .map_err(|err| Error::Opus(format!("truncated Ogg Opus page body: {err}")))?;
        }
        saw_page = true;
        last_page_eos = is_eos;
        offset += page_len;
    }

    if !saw_page || !last_page_eos {
        return Err(Error::Opus(
            "truncated Ogg Opus stream (missing end-of-stream page)".to_string(),
        ));
    }

    Ok(OggStreamFraming { chained })
}

const EBML_ID_EBML: u32 = u32::from_be_bytes(*EBML_HEADER_MAGIC);
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_SEEK_HEAD: u32 = 0x114D_9B74;
const EBML_ID_INFO: u32 = 0x1549_A966;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_BLOCK_GROUP: u32 = 0xA0;
const EBML_ID_BLOCK: u32 = 0xA1;
const EBML_ID_SIMPLE_BLOCK: u32 = 0xA3;
const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_CUES: u32 = 0x1C53_BB6B;
const EBML_ID_ATTACHMENTS: u32 = 0x1941_A469;
const EBML_ID_CHAPTERS: u32 = 0x1043_A770;
const EBML_ID_TAGS: u32 = 0x1254_C367;
const EBML_ID_VOID: u32 = 0xEC;
const EBML_ID_CRC32: u32 = 0xBF;
const MIN_MATROSKA_BLOCK_LEN: u64 = 4;

fn is_matroska_level1_leaf_id(id: u32) -> bool {
    matches!(
        id,
        EBML_ID_SEEK_HEAD
            | EBML_ID_INFO
            | EBML_ID_TRACKS
            | EBML_ID_CUES
            | EBML_ID_ATTACHMENTS
            | EBML_ID_CHAPTERS
            | EBML_ID_TAGS
    )
}

fn read_ebml_id(stream: &mut MediaSourceStream, remaining: u64) -> Result<(u32, u64), Error> {
    if remaining == 0 {
        return Err(Error::Opus("truncated Matroska element ID".to_string()));
    }
    let first = stream
        .read_byte()
        .map_err(|err| Error::Opus(format!("truncated Matroska element ID: {err}")))?;
    let extra_bytes = first.leading_zeros() as usize;
    if extra_bytes > 3 {
        return Err(Error::Opus("invalid Matroska EBML element ID".to_string()));
    }
    let width = (extra_bytes + 1) as u64;
    if remaining < width {
        return Err(Error::Opus("truncated Matroska element ID".to_string()));
    }

    let mut id = u32::from(first);
    for _ in 0..extra_bytes {
        let byte = stream
            .read_byte()
            .map_err(|err| Error::Opus(format!("truncated Matroska element ID: {err}")))?;
        id = (id << 8) | u32::from(byte);
    }

    let data_mask = (1u32 << (7 * (extra_bytes + 1))) - 1;
    if (id & data_mask) == data_mask {
        return Err(Error::Opus("invalid Matroska EBML element ID".to_string()));
    }

    Ok((id, width))
}

fn read_ebml_size(
    stream: &mut MediaSourceStream,
    remaining: u64,
) -> Result<(Option<u64>, u64), Error> {
    if remaining == 0 {
        return Err(Error::Opus("truncated Matroska element size".to_string()));
    }
    let first = stream
        .read_byte()
        .map_err(|err| Error::Opus(format!("truncated Matroska element size: {err}")))?;
    if first == 0 {
        return Err(Error::Opus("invalid Matroska element size".to_string()));
    }
    let extra_bytes = first.leading_zeros() as usize;
    let width = (extra_bytes + 1) as u64;
    if remaining < width {
        return Err(Error::Opus("truncated Matroska element size".to_string()));
    }

    let mut value = u64::from(first ^ (1u8 << (7 - extra_bytes)));
    for _ in 0..extra_bytes {
        let byte = stream
            .read_byte()
            .map_err(|err| Error::Opus(format!("truncated Matroska element size: {err}")))?;
        value = (value << 8) | u64::from(byte);
    }

    let all_ones = (1u64 << (7 * (extra_bytes + 1))) - 1;
    let size = if value == all_ones { None } else { Some(value) };
    Ok((size, width))
}

fn skip_matroska_payload(
    stream: &mut MediaSourceStream,
    offset: u64,
    len: u64,
    limit: u64,
    file_len: u64,
) -> Result<u64, Error> {
    if len > limit - offset {
        return Err(Error::Opus(
            "truncated Matroska element payload".to_string(),
        ));
    }
    let next_offset = offset + len;
    if len > 0 && next_offset < file_len {
        if len <= stream.unread_buffer_len() as u64 {
            stream.seek_buffered(next_offset);
        } else {
            stream.seek(SeekFrom::Start(next_offset)).map_err(|err| {
                Error::Opus(format!("failed to verify Matroska Opus stream: {err}"))
            })?;
        }
    }
    Ok(next_offset)
}

fn inspect_matroska_block_group(
    stream: &mut MediaSourceStream,
    mut offset: u64,
    group_end: u64,
    file_len: u64,
) -> Result<u64, Error> {
    if offset == group_end {
        return Err(Error::Opus("empty Matroska BlockGroup".to_string()));
    }

    while offset < group_end {
        let (child_id, id_len) = read_ebml_id(stream, group_end - offset)?;
        offset += id_len;
        let (child_size, size_len) = read_ebml_size(stream, group_end - offset)?;
        offset += size_len;
        let Some(child_len) = child_size else {
            return Err(Error::Opus(
                "Matroska BlockGroup child cannot have unknown size".to_string(),
            ));
        };
        if child_id == EBML_ID_BLOCK && child_len < MIN_MATROSKA_BLOCK_LEN {
            return Err(Error::Opus("truncated Matroska Block header".to_string()));
        }
        offset = skip_matroska_payload(stream, offset, child_len, group_end, file_len)?;
    }

    Ok(offset)
}

fn inspect_matroska_elements(stream: &mut MediaSourceStream) -> Result<(), Error> {
    let Some(file_len) = stream.byte_len() else {
        return Err(Error::Opus(
            "cannot verify Matroska Opus stream length".to_string(),
        ));
    };
    stream
        .seek(SeekFrom::Start(0))
        .map_err(|err| Error::Opus(format!("failed to verify Matroska Opus stream: {err}")))?;

    let mut offset = 0u64;
    let mut in_segment = false;
    let mut in_cluster = false;
    let mut segment_end: Option<u64> = None;
    let mut cluster_end: Option<u64> = None;
    let mut saw_ebml = false;
    let mut saw_segment = false;

    while offset < file_len {
        if cluster_end == Some(offset) {
            cluster_end = None;
            in_cluster = false;
        }
        if segment_end == Some(offset) {
            cluster_end = None;
            in_cluster = false;
            in_segment = false;
            segment_end = None;
        }

        let limit = cluster_end.or(segment_end).unwrap_or(file_len);
        let (id, id_len) = read_ebml_id(stream, limit - offset)?;
        offset += id_len;
        let (size, size_len) = read_ebml_size(stream, limit - offset)?;
        offset += size_len;

        match id {
            EBML_ID_EBML => {
                if cluster_end.is_some() || segment_end.is_some() {
                    return Err(Error::Opus(
                        "truncated Matroska container before EBML header".to_string(),
                    ));
                }
                in_cluster = false;
                in_segment = false;
                let Some(len) = size else {
                    return Err(Error::Opus(
                        "Matroska EBML header cannot have unknown size".to_string(),
                    ));
                };
                offset = skip_matroska_payload(stream, offset, len, file_len, file_len)?;
                saw_ebml = true;
            }
            EBML_ID_SEGMENT => {
                if cluster_end.is_some() || segment_end.is_some() {
                    return Err(Error::Opus(
                        "truncated Matroska container before Segment".to_string(),
                    ));
                }
                in_cluster = false;
                in_segment = true;
                saw_segment = true;
                segment_end = match size {
                    Some(len) => {
                        if len > file_len - offset {
                            return Err(Error::Opus("truncated Matroska Segment".to_string()));
                        }
                        Some(offset + len)
                    }
                    None => None,
                };
            }
            EBML_ID_CLUSTER => {
                if !in_segment || cluster_end.is_some() {
                    return Err(Error::Opus(
                        "unexpected Matroska Cluster boundary".to_string(),
                    ));
                }
                in_cluster = true;
                let seg_limit = segment_end.unwrap_or(file_len);
                cluster_end = match size {
                    Some(len) => {
                        if len > seg_limit - offset {
                            return Err(Error::Opus("truncated Matroska Cluster".to_string()));
                        }
                        Some(offset + len)
                    }
                    None => None,
                };
            }
            EBML_ID_BLOCK_GROUP if in_cluster => {
                let Some(len) = size else {
                    return Err(Error::Opus(
                        "Matroska BlockGroup cannot have unknown size".to_string(),
                    ));
                };
                if len > limit - offset {
                    return Err(Error::Opus("truncated Matroska BlockGroup".to_string()));
                }
                offset = inspect_matroska_block_group(stream, offset, offset + len, file_len)?;
            }
            EBML_ID_SIMPLE_BLOCK if in_cluster => {
                let Some(len) = size else {
                    return Err(Error::Opus(
                        "Matroska non-container element cannot have unknown size".to_string(),
                    ));
                };
                if len < MIN_MATROSKA_BLOCK_LEN {
                    return Err(Error::Opus(
                        "truncated Matroska SimpleBlock header".to_string(),
                    ));
                }
                offset = skip_matroska_payload(stream, offset, len, limit, file_len)?;
            }
            id if is_matroska_level1_leaf_id(id) => {
                if !in_segment || cluster_end.is_some() {
                    return Err(Error::Opus(
                        "unexpected Matroska top-level element boundary".to_string(),
                    ));
                }
                in_cluster = false;
                let Some(len) = size else {
                    return Err(Error::Opus(
                        "Matroska non-container element cannot have unknown size".to_string(),
                    ));
                };
                let seg_limit = segment_end.unwrap_or(file_len);
                offset = skip_matroska_payload(stream, offset, len, seg_limit, file_len)?;
            }
            _ => {
                if !in_segment && !matches!(id, EBML_ID_VOID | EBML_ID_CRC32) {
                    return Err(Error::Opus(
                        "unexpected Matroska root-level element".to_string(),
                    ));
                }
                let Some(len) = size else {
                    return Err(Error::Opus(
                        "Matroska non-container element cannot have unknown size".to_string(),
                    ));
                };
                offset = skip_matroska_payload(stream, offset, len, limit, file_len)?;
            }
        }
    }

    if !saw_ebml || !saw_segment {
        return Err(Error::Opus(
            "truncated Matroska Opus stream (missing Segment)".to_string(),
        ));
    }

    Ok(())
}

struct ProbedFormat {
    format: Box<dyn FormatReader>,
    container: OpusContainer,
}

fn probe_format(path: &Path) -> Result<Option<ProbedFormat>, Error> {
    let mut file = File::open(path)?;
    let container = sniff_container(&mut file)?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }

    Ok(symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            // Gapless mode makes the Ogg demuxer mark the encoder's end padding for trimming.
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .ok()
        .map(|probed| ProbedFormat {
            format: probed.format,
            container,
        }))
}

fn duration_from_params(params: &CodecParameters) -> Option<Duration> {
    params
        .time_base
        .zip(params.n_frames)
        .map(|(time_base, frames)| {
            let time = time_base.calc_time(frames);
            Duration::from_secs(time.seconds) + Duration::from_secs_f64(time.frac)
        })
}

struct OpusHead {
    channels: u8,
    pre_skip: usize,
    output_gain: i16,
    stream_count: u8,
    coupled_count: u8,
    mapping: Vec<u8>,
}

fn parse_opus_head(params: &CodecParameters) -> Result<OpusHead, Error> {
    let Some(extra) = params.extra_data.as_deref() else {
        let channel_count = params
            .channels
            .or_else(|| params.channel_layout.map(|layout| layout.into_channels()))
            .map(|channels| channels.count())
            .ok_or_else(|| Error::Opus("Opus track is missing channel metadata".to_string()))?;
        return match channel_count {
            1 => Ok(OpusHead {
                channels: 1,
                pre_skip: 0,
                output_gain: 0,
                stream_count: 1,
                coupled_count: 0,
                mapping: vec![0],
            }),
            2 => Ok(OpusHead {
                channels: 2,
                pre_skip: 0,
                output_gain: 0,
                stream_count: 1,
                coupled_count: 1,
                mapping: vec![0, 1],
            }),
            count => Err(Error::Opus(format!(
                "Opus track with {count} channels is missing OpusHead channel mapping"
            ))),
        };
    };

    if extra.len() < 19 || &extra[..8] != OPUS_HEAD_MAGIC {
        return Err(Error::Opus(
            "invalid or truncated OpusHead identification header".to_string(),
        ));
    }
    if extra[8] > 0x0f {
        return Err(Error::Opus(format!(
            "unsupported Opus encapsulation version {}",
            extra[8]
        )));
    }
    let channels = extra[9];
    if channels == 0 {
        return Err(Error::Opus("OpusHead declared zero channels".to_string()));
    }
    let pre_skip = usize::from(u16::from_le_bytes([extra[10], extra[11]]));
    let output_gain = i16::from_le_bytes([extra[16], extra[17]]);
    let mapping_family = extra[18];

    match mapping_family {
        0 => match channels {
            1 => Ok(OpusHead {
                channels: 1,
                pre_skip,
                output_gain,
                stream_count: 1,
                coupled_count: 0,
                mapping: vec![0],
            }),
            2 => Ok(OpusHead {
                channels: 2,
                pre_skip,
                output_gain,
                stream_count: 1,
                coupled_count: 1,
                mapping: vec![0, 1],
            }),
            count => Err(Error::Opus(format!(
                "Opus mapping family 0 only supports 1 or 2 channels, got {count}"
            ))),
        },
        1 | 255 => {
            if mapping_family == 1 && channels > 8 {
                return Err(Error::Opus(format!(
                    "Opus Vorbis mapping family only supports up to 8 channels, got {channels}"
                )));
            }
            let expected_len = 21 + usize::from(channels);
            if extra.len() < expected_len {
                return Err(Error::Opus(
                    "truncated OpusHead multistream channel mapping table".to_string(),
                ));
            }
            let stream_count = extra[19];
            let coupled_count = extra[20];
            let decoded_channels = u16::from(stream_count) + u16::from(coupled_count);
            if stream_count == 0 || coupled_count > stream_count || decoded_channels > 255 {
                return Err(Error::Opus(format!(
                    "invalid Opus multistream layout ({stream_count} streams, {coupled_count} coupled)"
                )));
            }
            let max_decoded_channel = decoded_channels as u8;
            let mapping = extra[21..expected_len].to_vec();
            if mapping
                .iter()
                .any(|&index| index != 255 && index >= max_decoded_channel)
            {
                return Err(Error::Opus(
                    "OpusHead channel mapping references an out-of-range stream".to_string(),
                ));
            }
            Ok(OpusHead {
                channels,
                pre_skip,
                output_gain,
                stream_count,
                coupled_count,
                mapping,
            })
        }
        other => Err(Error::Opus(format!(
            "unsupported Opus channel mapping family {other}"
        ))),
    }
}

enum DecodePacketError {
    CorruptPacket,
    Fatal(Error),
}

struct OpusMultistreamDecoder {
    ptr: *mut opusic_sys::OpusMSDecoder,
    channels: usize,
    pcm: Vec<f32>,
    pre_skip: usize,
    output_gain: f32,
}

unsafe impl Send for OpusMultistreamDecoder {}

impl Drop for OpusMultistreamDecoder {
    fn drop(&mut self) {
        unsafe {
            opusic_sys::opus_multistream_decoder_destroy(self.ptr);
        }
    }
}

impl OpusMultistreamDecoder {
    fn new(head: &OpusHead) -> Result<Self, Error> {
        let mut error: c_int = 0;
        let ptr = unsafe {
            opusic_sys::opus_multistream_decoder_create(
                OPUS_SAMPLE_RATE_HZ as i32,
                c_int::from(head.channels),
                c_int::from(head.stream_count),
                c_int::from(head.coupled_count),
                head.mapping.as_ptr(),
                &mut error,
            )
        };
        if error != opusic_sys::OPUS_OK || ptr.is_null() {
            return Err(Error::Opus(format!(
                "libopus multistream decoder init failed ({error})"
            )));
        }

        let channels = usize::from(head.channels);
        let output_gain = if head.output_gain == 0 {
            1.0
        } else {
            10.0_f64.powf(f64::from(head.output_gain) / (20.0 * 256.0)) as f32
        };

        Ok(Self {
            ptr,
            channels,
            pcm: vec![0.0; OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL * channels],
            pre_skip: head.pre_skip,
            output_gain,
        })
    }

    fn decode_packet(
        &mut self,
        packet: &Packet,
        out: &mut Vec<f32>,
    ) -> Result<(), DecodePacketError> {
        if packet.data.is_empty() {
            out.clear();
            return Ok(());
        }
        let data_len =
            i32::try_from(packet.data.len()).map_err(|_| DecodePacketError::CorruptPacket)?;
        let decoded = unsafe {
            opusic_sys::opus_multistream_decode_float(
                self.ptr,
                packet.data.as_ptr(),
                data_len,
                self.pcm.as_mut_ptr(),
                OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL as c_int,
                0,
            )
        };
        if decoded < 0 {
            return if decoded == opusic_sys::OPUS_INVALID_PACKET {
                Err(DecodePacketError::CorruptPacket)
            } else {
                Err(DecodePacketError::Fatal(Error::Opus(format!(
                    "libopus decode failed ({decoded})"
                ))))
            };
        }

        let decoded_frames = decoded as usize;
        let packet_trim_start = packet.trim_start() as usize;
        let remaining_after_packet_trim = decoded_frames.saturating_sub(packet_trim_start);
        let pre_skip_trim = self.pre_skip.min(remaining_after_packet_trim);
        self.pre_skip -= pre_skip_trim;

        let start_frame = packet_trim_start.saturating_add(pre_skip_trim);
        let end_frame = decoded_frames.saturating_sub(packet.trim_end() as usize);
        out.clear();
        if start_frame >= end_frame {
            return Ok(());
        }

        let samples = &self.pcm[start_frame * self.channels..end_frame * self.channels];
        if (self.output_gain - 1.0).abs() < f32::EPSILON {
            out.extend_from_slice(samples);
        } else {
            out.extend(samples.iter().map(|&sample| sample * self.output_gain));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use assert_fs::TempDir;

    use super::*;
    use crate::{TARGET_SAMPLE_RATE_HZ, normalize_file};

    fn open_opus(path: &Path) -> OpusSource {
        match OpusSource::open(path) {
            OpusOpen::Opened(source) => source,
            OpusOpen::NotOpus => {
                panic!("expected OpusSource::open to recognize {}", path.display())
            }
            OpusOpen::Error(err) => {
                panic!("unexpected Opus open error for {}: {err}", path.display())
            }
        }
    }

    fn ogg_crc(page: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &byte in page {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                if crc & 0x8000_0000 != 0 {
                    crc = (crc << 1) ^ 0x04c1_1db7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    /// Rewrites the serial number on every Ogg page and refreshes each page's CRC-32 so two
    /// valid streams can be concatenated into a spec-compliant chained Ogg file.
    fn rewrite_ogg_serial(bytes: &[u8], new_serial: u32) -> Vec<u8> {
        let mut out = bytes.to_vec();
        let mut offset = 0usize;
        while offset + 27 <= out.len() {
            assert_eq!(&out[offset..offset + 4], b"OggS");
            let segment_count = usize::from(out[offset + 26]);
            let header_len = 27 + segment_count;
            let body_len: usize = out[offset + 27..offset + header_len]
                .iter()
                .map(|&segment| usize::from(segment))
                .sum();
            let page_end = offset + header_len + body_len;

            out[offset + 14..offset + 18].copy_from_slice(&new_serial.to_le_bytes());
            out[offset + 22..offset + 26].fill(0);
            let crc = ogg_crc(&out[offset..page_end]);
            out[offset + 22..offset + 26].copy_from_slice(&crc.to_le_bytes());

            offset = page_end;
        }
        assert_eq!(offset, out.len());
        out
    }

    #[test]
    fn ogg_opus_decodes_without_pre_skip_or_end_padding() {
        let source = open_opus(Path::new(anlg_data::english_1::AUDIO_OPUS_PATH));
        let error_slot = source.error_slot();

        // ffmpeg decodes this mono fixture to 8,375,313 samples at 48 kHz.
        assert_eq!(source.count(), 8_375_313);
        assert!(error_slot.lock().unwrap().is_none());
    }

    #[test]
    fn webm_opus_decodes_at_48_khz_using_channel_layout() {
        let source = open_opus(Path::new(anlg_data::english_1::AUDIO_WEBM_PATH));
        let error_slot = source.error_slot();
        assert_eq!(u32::from(source.sample_rate()), OPUS_SAMPLE_RATE_HZ);
        assert_eq!(u16::from(source.channels()), 1);
        assert!(source.count() > 0);
        assert!(error_slot.lock().unwrap().is_none());
    }

    #[test]
    fn ogg_opus_with_120_ms_packets_decodes_every_packet() {
        // Three seconds of a 440 Hz tone, encoded by ffmpeg with `-frame_duration 120`. It spans
        // several Ogg pages, which the demuxer needs to find the end padding.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        );
        let source = open_opus(Path::new(path));
        let error_slot = source.error_slot();

        // ffmpeg decodes this fixture to 144,000 samples at 48 kHz.
        assert_eq!(source.count(), 144_000);
        assert!(error_slot.lock().unwrap().is_none());
    }

    #[test]
    fn chained_ogg_opus_decodes_every_link_without_truncation() {
        let fixture = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        ));
        let link_1 = std::fs::read(fixture).unwrap();
        let link_2 = rewrite_ogg_serial(&link_1, 0x1234_5678);

        let temp = TempDir::new().unwrap();
        let chained_path = temp.path().join("chained.opus");
        let mut combined = Vec::with_capacity(link_1.len() + link_2.len());
        combined.extend_from_slice(&link_1);
        combined.extend_from_slice(&link_2);
        std::fs::write(&chained_path, combined).unwrap();

        let source = open_opus(&chained_path);
        let error_slot = source.error_slot();
        assert_eq!(source.count(), 288_000);
        assert!(error_slot.lock().unwrap().is_none());

        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");
        normalize_file(
            &chained_path,
            &tmp_path,
            &target_path,
            None,
            None::<fn(f64)>,
        )
        .unwrap();

        let decoded = rodio::Decoder::try_from(File::open(&target_path).unwrap()).unwrap();
        let rate = u32::from(decoded.sample_rate());
        let samples = decoded.count();
        assert_eq!(rate, TARGET_SAMPLE_RATE_HZ);
        let expected_samples = TARGET_SAMPLE_RATE_HZ as usize * 6;
        let ratio = samples as f64 / expected_samples as f64;
        assert!(
            (ratio - 1.0).abs() < 0.05,
            "expected ~{expected_samples} samples for 6 s chained Opus, got {samples}"
        );
    }

    #[test]
    fn incompatible_chained_ogg_link_fails_import_without_committing_partial_mp3() {
        let link_1 = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        ))
        .unwrap();
        // Second link is Ogg Vorbis rather than Opus, so stream reset cannot continue decoding.
        let link_2 = rewrite_ogg_serial(
            &std::fs::read(anlg_data::english_1::AUDIO_OGG_PATH).unwrap(),
            0x2345_6789,
        );

        let temp = TempDir::new().unwrap();
        let chained_path = temp.path().join("incompatible-chained.ogg");
        let mut combined = Vec::with_capacity(link_1.len() + link_2.len());
        combined.extend_from_slice(&link_1);
        combined.extend_from_slice(&link_2);
        std::fs::write(&chained_path, combined).unwrap();

        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");
        let error = normalize_file(
            &chained_path,
            &tmp_path,
            &target_path,
            None,
            None::<fn(f64)>,
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::Opus(_)),
            "expected explicit Opus error, got {error:?}"
        );
        assert!(
            !target_path.exists(),
            "partial MP3 must not be committed on chained link failure"
        );
        assert!(!tmp_path.exists(), "temporary MP3 must be cleaned up");
    }

    #[test]
    fn surround_5_1_webm_opus_imports_and_downmixes_to_mono_mp3() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ));
        let source = open_opus(path);
        let error_slot = source.error_slot();
        assert_eq!(u16::from(source.channels()), 6);
        assert_eq!(u32::from(source.sample_rate()), OPUS_SAMPLE_RATE_HZ);
        assert!(source.count() > 0);
        assert!(error_slot.lock().unwrap().is_none());

        let temp = TempDir::new().unwrap();
        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");
        normalize_file(path, &tmp_path, &target_path, None, None::<fn(f64)>).unwrap();

        let decoded = rodio::Decoder::try_from(File::open(&target_path).unwrap()).unwrap();
        assert_eq!(u16::from(decoded.channels()), 1);
        assert_eq!(u32::from(decoded.sample_rate()), TARGET_SAMPLE_RATE_HZ);
        assert!(decoded.count() > 0);
    }

    #[test]
    fn unsupported_opus_mapping_family_returns_explicit_opus_error() {
        let mut bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ))
        .unwrap();
        let header_pos = bytes
            .windows(OPUS_HEAD_MAGIC.len())
            .position(|window| window == OPUS_HEAD_MAGIC)
            .expect("WebM fixture should embed an OpusHead CodecPrivate");
        // Set channel mapping family (byte 18 of OpusHead) to ambisonics family 2.
        bytes[header_pos + 18] = 2;

        let temp = TempDir::new().unwrap();
        let bad_path = temp.path().join("ambisonics.webm");
        std::fs::write(&bad_path, bytes).unwrap();

        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");
        let error =
            normalize_file(&bad_path, &tmp_path, &target_path, None, None::<fn(f64)>).unwrap_err();
        assert!(
            matches!(error, Error::Opus(_)),
            "expected explicit Opus error for unsupported mapping family, got {error:?}"
        );
        assert!(!target_path.exists());
    }

    #[test]
    fn truncated_ogg_opus_page_fails_normalization_without_committing_partial_mp3() {
        let mut bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        ))
        .unwrap();
        // Chop the final audio page inside its declared body so earlier pages decode before EOF.
        bytes.truncate(bytes.len() - 64);

        let temp = TempDir::new().unwrap();
        let truncated_path = temp.path().join("truncated.opus");
        std::fs::write(&truncated_path, bytes).unwrap();

        let tmp_path = temp.path().join("tmp.mp3");
        let target_path = temp.path().join("target.mp3");
        let error = normalize_file(
            &truncated_path,
            &tmp_path,
            &target_path,
            None,
            None::<fn(f64)>,
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::Opus(_)),
            "expected explicit Opus truncation error, got {error:?}"
        );
        assert!(
            !target_path.exists(),
            "partial MP3 must not be committed on truncated Ogg page"
        );
        assert!(!tmp_path.exists(), "temporary MP3 must be cleaned up");
    }

    #[test]
    fn probe_duration_defers_chained_ogg_and_webm_with_longer_container_duration() {
        let single_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        ));
        let single_duration = probe_duration(single_path).expect("single-link Ogg duration");
        assert!(
            (2_900..=3_100).contains(&single_duration.as_millis()),
            "expected ~3000ms for single-link Ogg Opus, got {}ms",
            single_duration.as_millis()
        );

        let temp = TempDir::new().unwrap();
        let link_1 = std::fs::read(single_path).unwrap();
        let link_2 = rewrite_ogg_serial(&link_1, 0x3456_789a);
        let chained_path = temp.path().join("chained.opus");
        let mut combined = Vec::with_capacity(link_1.len() + link_2.len());
        combined.extend_from_slice(&link_1);
        combined.extend_from_slice(&link_2);
        std::fs::write(&chained_path, combined).unwrap();
        assert_eq!(
            probe_duration(&chained_path),
            None,
            "chained Ogg must defer to decoded audio duration instead of first-link duration"
        );

        let mut webm_bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ))
        .unwrap();
        // Patch Matroska Info.Duration (EBML element 0x4489, 8-byte f64) to 60s while audio is ~0.5s.
        let duration_pos = webm_bytes
            .windows(3)
            .position(|window| window == [0x44, 0x89, 0x88])
            .expect("WebM fixture should contain an 8-byte Info.Duration element");
        webm_bytes[duration_pos + 3..duration_pos + 11]
            .copy_from_slice(&60_000.0_f64.to_be_bytes());
        let webm_path = temp.path().join("longer-video.webm");
        std::fs::write(&webm_path, webm_bytes).unwrap();
        assert_eq!(
            probe_duration(&webm_path),
            None,
            "WebM must defer to decoded audio duration instead of container Info.Duration"
        );
    }

    fn read_slice_ebml_id(bytes: &[u8], offset: usize) -> (u32, usize) {
        let first = bytes[offset];
        let extra = first.leading_zeros() as usize;
        assert!(extra <= 3);
        let mut id = u32::from(first);
        for i in 1..=extra {
            id = (id << 8) | u32::from(bytes[offset + i]);
        }
        (id, extra + 1)
    }

    fn read_slice_ebml_size(bytes: &[u8], offset: usize) -> (u64, usize) {
        let first = bytes[offset];
        assert_ne!(first, 0);
        let extra = first.leading_zeros() as usize;
        let mut size = u64::from(first ^ (1u8 << (7 - extra)));
        for i in 1..=extra {
            size = (size << 8) | u64::from(bytes[offset + i]);
        }
        (size, extra + 1)
    }

    fn build_unknown_length_streaming_webm(bytes: &[u8]) -> (Vec<u8>, usize) {
        let mut out = Vec::new();
        let mut pos = 0;

        let (ebml_id, id_len) = read_slice_ebml_id(bytes, pos);
        assert_eq!(ebml_id, EBML_ID_EBML);
        let (ebml_size, size_len) = read_slice_ebml_size(bytes, pos + id_len);
        let ebml_end = pos + id_len + size_len + ebml_size as usize;
        out.extend_from_slice(&bytes[pos..ebml_end]);
        pos = ebml_end;

        let (seg_id, id_len) = read_slice_ebml_id(bytes, pos);
        assert_eq!(seg_id, EBML_ID_SEGMENT);
        let (seg_size, size_len) = read_slice_ebml_size(bytes, pos + id_len);
        let seg_end = pos + id_len + size_len + seg_size as usize;
        pos += id_len + size_len;

        // 8-byte RFC 8794 unknown-size Segment header.
        out.extend_from_slice(&EBML_ID_SEGMENT.to_be_bytes());
        out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        let mut last_simple_block_offset = None;
        while pos < seg_end {
            let el_start = pos;
            let (id, id_len) = read_slice_ebml_id(bytes, pos);
            let (size, size_len) = read_slice_ebml_size(bytes, pos + id_len);
            let data_start = pos + id_len + size_len;
            let el_end = data_start + size as usize;
            match id {
                EBML_ID_INFO | EBML_ID_TRACKS => {
                    out.extend_from_slice(&bytes[el_start..el_end]);
                }
                EBML_ID_CLUSTER => {
                    // 1-byte RFC 8794 unknown-size Cluster header.
                    out.extend_from_slice(&EBML_ID_CLUSTER.to_be_bytes());
                    out.push(0xFF);

                    let mut cpos = data_start;
                    while cpos < el_end {
                        let child_start = cpos;
                        let (cid, cid_len) = read_slice_ebml_id(bytes, cpos);
                        let (csize, csize_len) = read_slice_ebml_size(bytes, cpos + cid_len);
                        let child_end = cpos + cid_len + csize_len + csize as usize;
                        if cid == 0xA3 {
                            last_simple_block_offset = Some(out.len());
                        }
                        out.extend_from_slice(&bytes[child_start..child_end]);
                        cpos = child_end;
                    }
                }
                _ => {}
            }
            pos = el_end;
        }

        (
            out,
            last_simple_block_offset.expect("WebM fixture should contain SimpleBlock elements"),
        )
    }

    fn encode_ebml_vint_size(len: usize) -> Vec<u8> {
        if len < 0x7F {
            vec![0x80 | len as u8]
        } else if len < 0x3FFF {
            vec![0x40 | (len >> 8) as u8, len as u8]
        } else if len < 0x1F_FFFF {
            vec![0x20 | (len >> 16) as u8, (len >> 8) as u8, len as u8]
        } else {
            vec![
                0x10 | (len >> 24) as u8,
                (len >> 16) as u8,
                (len >> 8) as u8,
                len as u8,
            ]
        }
    }

    fn assert_opus_normalization_fails_cleanly(temp: &TempDir, label: &str, bytes: &[u8]) {
        let path = temp.path().join(format!("{label}.webm"));
        std::fs::write(&path, bytes).unwrap();
        let tmp_path = temp.path().join(format!("{label}.tmp.mp3"));
        let target_path = temp.path().join(format!("{label}.mp3"));
        let error =
            normalize_file(&path, &tmp_path, &target_path, None, None::<fn(f64)>).unwrap_err();
        assert!(
            matches!(error, Error::Opus(_)),
            "{label}: expected explicit Opus truncation error, got {error:?}"
        );
        assert!(
            !target_path.exists(),
            "{label}: partial MP3 must not be committed"
        );
        assert!(
            !tmp_path.exists(),
            "{label}: temporary MP3 must be cleaned up"
        );
    }

    #[test]
    fn truncated_webm_element_header_fails_while_unknown_length_streaming_webm_normalizes() {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ))
        .unwrap();
        let (streaming_bytes, last_simple_block_offset) =
            build_unknown_length_streaming_webm(&fixture);
        assert_eq!(
            streaming_bytes[last_simple_block_offset],
            EBML_ID_SIMPLE_BLOCK as u8
        );

        let temp = TempDir::new().unwrap();

        // Valid unknown-length Segment/Cluster ending cleanly on an element boundary normalizes.
        let streaming_path = temp.path().join("streaming.webm");
        std::fs::write(&streaming_path, &streaming_bytes).unwrap();
        let tmp_ok = temp.path().join("streaming.tmp.mp3");
        let target_ok = temp.path().join("streaming.mp3");
        normalize_file(&streaming_path, &tmp_ok, &target_ok, None, None::<fn(f64)>).unwrap();
        let decoded = rodio::Decoder::try_from(File::open(&target_ok).unwrap()).unwrap();
        assert_eq!(u32::from(decoded.sample_rate()), TARGET_SAMPLE_RATE_HZ);
        assert!(decoded.count() > 0);

        // Truncated right after SimpleBlock tag (0xA3), before its size VINT begins,
        // and truncated mid-VINT size must both fail without committing a partial MP3.
        let truncated_after_tag = streaming_bytes[..last_simple_block_offset + 1].to_vec();
        let mut truncated_mid_size = streaming_bytes[..last_simple_block_offset].to_vec();
        truncated_mid_size.extend_from_slice(&[EBML_ID_SIMPLE_BLOCK as u8, 0x40]);

        for (label, bytes) in [
            ("truncated-after-tag", truncated_after_tag),
            ("truncated-mid-size", truncated_mid_size),
        ] {
            assert_opus_normalization_fails_cleanly(&temp, label, &bytes);
        }
    }

    #[test]
    fn short_webm_simple_block_before_trailing_blocks_fails_without_committing_partial_mp3() {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ))
        .unwrap();
        let (streaming_bytes, last_simple_block_offset) =
            build_unknown_length_streaming_webm(&fixture);
        assert_eq!(
            streaming_bytes[last_simple_block_offset],
            EBML_ID_SIMPLE_BLOCK as u8
        );

        // Insert a 1-byte SimpleBlock (track number only, missing timestamp and flags) before
        // the trailing valid SimpleBlock so Symphonia returns UnexpectedEof with unread bytes left.
        let mut mid_file_short_block = Vec::with_capacity(streaming_bytes.len() + 3);
        mid_file_short_block.extend_from_slice(&streaming_bytes[..last_simple_block_offset]);
        mid_file_short_block.extend_from_slice(&[EBML_ID_SIMPLE_BLOCK as u8, 0x81, 0x81]);
        mid_file_short_block.extend_from_slice(&streaming_bytes[last_simple_block_offset..]);

        let temp = TempDir::new().unwrap();
        assert_opus_normalization_fails_cleanly(
            &temp,
            "short-simple-block-mid-stream",
            &mid_file_short_block,
        );
    }

    #[test]
    fn truncated_webm_block_group_child_fails_while_complete_block_group_normalizes() {
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-5.1.webm"
        ))
        .unwrap();
        let (streaming_bytes, last_simple_block_offset) =
            build_unknown_length_streaming_webm(&fixture);
        let (block_id, id_len) = read_slice_ebml_id(&streaming_bytes, last_simple_block_offset);
        assert_eq!(block_id, EBML_ID_SIMPLE_BLOCK);
        let (block_len, size_len) =
            read_slice_ebml_size(&streaming_bytes, last_simple_block_offset + id_len);
        let payload_start = last_simple_block_offset + id_len + size_len;
        let mut block_payload =
            streaming_bytes[payload_start..payload_start + block_len as usize].to_vec();
        let track_vint_len = block_payload[0].leading_zeros() as usize + 1;
        // Clear SimpleBlock-only flags (keyframe/discardable) to form a Matroska Block payload.
        block_payload[track_vint_len + 2] &= 0x06;

        let mut group_children = Vec::new();
        group_children.push(EBML_ID_BLOCK as u8);
        group_children.extend_from_slice(&encode_ebml_vint_size(block_payload.len()));
        group_children.extend_from_slice(&block_payload);
        // Include a DiscardPadding (0x75A2) sibling child so multi-child BlockGroups stay valid.
        group_children.extend_from_slice(&[0x75, 0xA2, 0x81, 0x00]);

        let mut valid_block_group_bytes = streaming_bytes[..last_simple_block_offset].to_vec();
        valid_block_group_bytes.push(EBML_ID_BLOCK_GROUP as u8);
        valid_block_group_bytes.extend_from_slice(&encode_ebml_vint_size(group_children.len()));
        valid_block_group_bytes.extend_from_slice(&group_children);

        let temp = TempDir::new().unwrap();
        let valid_path = temp.path().join("valid-block-group.webm");
        std::fs::write(&valid_path, &valid_block_group_bytes).unwrap();
        let tmp_ok = temp.path().join("valid-block-group.tmp.mp3");
        let target_ok = temp.path().join("valid-block-group.mp3");
        normalize_file(&valid_path, &tmp_ok, &target_ok, None, None::<fn(f64)>).unwrap();
        let decoded = rodio::Decoder::try_from(File::open(&target_ok).unwrap()).unwrap();
        assert_eq!(u32::from(decoded.sample_rate()), TARGET_SAMPLE_RATE_HZ);
        assert!(decoded.count() > 0);

        // Ending in a BlockGroup whose payload stops after the Block ID (0xA1) with no size VINT
        // must fail normalization even though the outer BlockGroup length fits the file.
        let mut truncated_block_group = streaming_bytes[..last_simple_block_offset].to_vec();
        truncated_block_group.extend_from_slice(&[
            EBML_ID_BLOCK_GROUP as u8,
            0x81,
            EBML_ID_BLOCK as u8,
        ]);
        assert_opus_normalization_fails_cleanly(
            &temp,
            "truncated-block-group-child",
            &truncated_block_group,
        );
    }
}
