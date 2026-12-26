mod common;

use std::time::Duration;

use common::{Case, TestResult, decode_mp3_bytes, write_fixture_wav};
use mp3::{encode_mono_segments, encode_segments};
use tempfile::tempdir;

#[test]
fn splits_stereo_audio_into_mono_segments() -> TestResult {
    let dir = tempdir()?;
    let source = dir.path().join("source.wav");
    let case = Case {
        channels: 2,
        frames: 16_000 * 5,
        sample_rate: 16_000,
    };
    write_fixture_wav(&source, case)?;

    let segments = encode_mono_segments(&source, dir.path(), Duration::from_secs(2))?;

    assert_eq!(segments.len(), 3, "5s of audio in 2s segments");
    for segment in &segments {
        let (spec, samples) = decode_mp3_bytes(&std::fs::read(segment)?)?;
        assert_eq!(spec.channels, 1, "segments are downmixed to mono");
        assert_eq!(spec.sample_rate, case.sample_rate);
        assert!(!samples.is_empty(), "segment decoded to no audio");
    }

    Ok(())
}

#[test]
fn every_segment_keeps_its_audio_up_to_the_boundary() -> TestResult {
    const RATE: usize = 16_000;
    let segment = RATE * 2;
    let frames = segment * 2 + RATE * 3 / 4;
    let burst = RATE * 80 / 1_000;
    let energy = |samples: &[f32]| samples.iter().map(|sample| sample * sample).sum::<f32>();
    let source: Vec<f32> = (0..frames)
        .map(|frame| {
            let position = frame % segment;
            let audible =
                position < burst || position >= segment - burst || frame >= frames - burst;
            (frame as f32 * 0.4).sin() * 0.5 * f32::from(u8::from(audible))
        })
        .collect();

    for channels in [1, 2] {
        let dir = tempdir()?;
        let path = dir.path().join("source.wav");
        let spec = hound::WavSpec {
            channels,
            sample_rate: RATE as u32,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&path, spec)?;
        for sample in &source {
            for _ in 0..channels {
                writer.write_sample(*sample)?;
            }
        }
        writer.finalize()?;

        let segments = encode_segments(&path, dir.path(), Duration::from_secs(2), channels)?;
        assert_eq!(segments.len(), 3);
        for (path, wanted) in segments.iter().zip(source.chunks(segment)) {
            let (_, samples) = decode_mp3_bytes(&std::fs::read(path)?)?;
            for channel in 0..usize::from(channels) {
                let heard: Vec<f32> = samples
                    .iter()
                    .skip(channel)
                    .step_by(channels.into())
                    .copied()
                    .collect();
                let added = heard.len() - wanted.len();
                assert!(added < RATE * 3 / 20, "{added} extra samples");
                let middle = heard.len() / 2;
                for (part, heard, wanted) in [
                    ("start", &heard[..middle], &wanted[..burst]),
                    ("end", &heard[middle..], &wanted[wanted.len() - burst..]),
                ] {
                    let kept = energy(heard) / energy(wanted);
                    assert!(
                        (0.8..1.2).contains(&kept),
                        "{path:?} channel {channel} {part}: {kept} was kept"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn keeps_short_audio_in_a_single_segment() -> TestResult {
    let dir = tempdir()?;
    let source = dir.path().join("source.wav");
    write_fixture_wav(
        &source,
        Case {
            channels: 1,
            frames: 16_000,
            sample_rate: 16_000,
        },
    )?;

    let segments = encode_mono_segments(&source, dir.path(), Duration::from_secs(600))?;

    assert_eq!(segments.len(), 1);
    Ok(())
}
