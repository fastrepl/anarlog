use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use hound::{SampleFormat, WavSpec, WavWriter};
use vorbis_rs::VorbisDecoder;

use crate::Error;

#[derive(Clone, Copy)]
enum DecodeMode {
    Source,
    Mono,
}

pub fn decode_vorbis_to_wav_file(
    ogg_path: impl AsRef<Path>,
    wav_path: impl AsRef<Path>,
) -> Result<(), Error> {
    decode_vorbis_to_wav_file_with_mode(ogg_path, wav_path, DecodeMode::Source)
}

pub fn decode_vorbis_to_mono_wav_file(
    ogg_path: impl AsRef<Path>,
    wav_path: impl AsRef<Path>,
) -> Result<(), Error> {
    decode_vorbis_to_wav_file_with_mode(ogg_path, wav_path, DecodeMode::Mono)
}

pub fn ogg_has_identical_channels(ogg_path: impl AsRef<Path>) -> Result<bool, Error> {
    const MAX_FRAMES_TO_CHECK: usize = 1000;
    const EPSILON: f32 = 1e-6;

    let ogg_reader = BufReader::new(File::open(ogg_path)?);
    let mut decoder = VorbisDecoder::new(ogg_reader)?;

    if decoder.channels().get() != 2 {
        return Ok(true);
    }

    let mut frames_checked = 0;
    while let Some(block) = decoder.decode_audio_block()? {
        let samples = block.samples();
        if samples.len() < 2 {
            continue;
        }

        let left = &samples[0];
        let right = &samples[1];
        let frame_count = left.len().min(right.len());

        for i in 0..frame_count {
            if (left[i] - right[i]).abs() > EPSILON {
                return Ok(false);
            }
            frames_checked += 1;
            if frames_checked >= MAX_FRAMES_TO_CHECK {
                return Ok(true);
            }
        }
    }

    Ok(true)
}

fn decode_vorbis_to_wav_file_with_mode(
    ogg_path: impl AsRef<Path>,
    wav_path: impl AsRef<Path>,
    mode: DecodeMode,
) -> Result<(), Error> {
    let ogg_reader = BufReader::new(File::open(ogg_path)?);
    let mut decoder = VorbisDecoder::new(ogg_reader)?;

    let wav_spec = WavSpec {
        channels: match mode {
            DecodeMode::Source => decoder.channels().get() as u16,
            DecodeMode::Mono => 1,
        },
        sample_rate: decoder.sampling_frequency().get(),
        bits_per_sample: 32,
        sample_format: SampleFormat::Float,
    };

    let mut writer = WavWriter::create(wav_path, wav_spec)?;

    while let Some(block) = decoder.decode_audio_block()? {
        let samples = block.samples();
        if samples.is_empty() {
            continue;
        }

        let frame_count = samples[0].len();
        for (index, channel) in samples.iter().enumerate() {
            if channel.len() != frame_count {
                return Err(Error::ChannelDataLengthMismatch { channel: index });
            }
        }

        match mode {
            DecodeMode::Source => {
                for frame in 0..frame_count {
                    for channel in samples.iter() {
                        writer.write_sample(channel[frame])?;
                    }
                }
            }
            DecodeMode::Mono => {
                let channel_count = samples.len() as f32;
                for frame in 0..frame_count {
                    let sum: f32 = samples.iter().map(|channel| channel[frame]).sum();
                    writer.write_sample(sum / channel_count)?;
                }
            }
        }
    }

    writer.flush()?;
    writer.finalize()?;
    Ok(())
}
