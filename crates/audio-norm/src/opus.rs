use std::fs::File;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::time::Duration;

use anlg_audio_utils::Source;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_OPUS, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia_adapter_libopus::OpusDecoder;

const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

// Symphonia (and therefore rodio) ships no Opus decoder, so Ogg/WebM Opus files such as
// WhatsApp voice notes are demuxed here and decoded with libopus instead.
pub(crate) struct OpusSource {
    format: Box<dyn FormatReader>,
    decoder: OpusDecoder,
    track_id: u32,
    channels: NonZeroU16,
    sample_rate: NonZeroU32,
    total_duration: Option<Duration>,
    buffer: Vec<f32>,
    position: usize,
}

impl OpusSource {
    pub(crate) fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let stream = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
            hint.with_extension(extension);
        }

        let format = symphonia::default::get_probe()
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
            .ok()?
            .format;
        let track = format
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)?;
        let mut params = track.codec_params.clone();
        // The WebM demuxer only reports a channel layout, and may report the encoder's input
        // rate. Opus always decodes at 48 kHz, which is also the unit of its pre-skip.
        if params.channels.is_none() {
            params.channels = params.channel_layout.map(|layout| layout.into_channels());
        }
        params.sample_rate = Some(OPUS_SAMPLE_RATE_HZ);

        let channels = u16::try_from(params.channels?.count()).ok()?;
        let total_duration = params
            .time_base
            .zip(params.n_frames)
            .map(|(time_base, frames)| {
                let time = time_base.calc_time(frames);
                Duration::from_secs(time.seconds) + Duration::from_secs_f64(time.frac)
            });

        Some(Self {
            decoder: OpusDecoder::try_new(&params, &DecoderOptions::default()).ok()?,
            track_id: track.id,
            channels: NonZeroU16::new(channels)?,
            sample_rate: NonZeroU32::new(OPUS_SAMPLE_RATE_HZ)?,
            total_duration,
            format,
            buffer: Vec::new(),
            position: 0,
        })
    }

    fn decode_next_packet(&mut self) -> bool {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(_) => return false,
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    if decoded.frames() == 0 {
                        continue;
                    }
                    let mut samples =
                        SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
                    samples.copy_interleaved_ref(decoded);
                    self.buffer.clear();
                    self.buffer.extend_from_slice(samples.samples());
                    self.position = 0;
                    if !self.buffer.is_empty() {
                        return true;
                    }
                }
                // A corrupt packet should not end the whole import, matching rodio's decoders.
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(_) => return false,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_opus_decodes_without_pre_skip_or_end_padding() {
        let source = OpusSource::open(Path::new(anlg_data::english_1::AUDIO_OPUS_PATH)).unwrap();

        // ffmpeg decodes this mono fixture to 8,375,313 samples at 48 kHz.
        assert_eq!(source.count(), 8_375_313);
    }

    #[test]
    fn webm_opus_decodes_at_48_khz_using_channel_layout() {
        let source = OpusSource::open(Path::new(anlg_data::english_1::AUDIO_WEBM_PATH)).unwrap();
        assert_eq!(u32::from(source.sample_rate()), OPUS_SAMPLE_RATE_HZ);
        assert_eq!(u16::from(source.channels()), 1);
        assert!(source.count() > 0);
    }

    #[test]
    fn ogg_opus_with_120_ms_packets_decodes_every_packet() {
        // Three seconds of a 440 Hz tone, encoded by ffmpeg with `-frame_duration 120`. It spans
        // several Ogg pages, which the demuxer needs to find the end padding.
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/opus-120ms-packets.ogg"
        );
        let source = OpusSource::open(Path::new(path)).unwrap();

        // ffmpeg decodes this fixture to 144,000 samples at 48 kHz.
        assert_eq!(source.count(), 144_000);
    }
}
