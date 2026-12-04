//! The canceller across simulated rooms, speaker delays and loudspeaker distortion, scored
//! against committed baselines so a change that makes any case worse fails here.
//!
//! Rooms come from `data/echo_matrix/generate_rirs.py`. After an intended change in quality,
//! rewrite the baselines with `UPDATE_AEC_BASELINE=1 cargo test -p audio-actual echo::tests::matrix`
//! and commit them with the change.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use super::{AEC_LATENCY, IN_RATE, capture, converted, db, noise, power, seconds, silence, speech};

const ROOMS: [&str; 3] = ["laptop_office", "meeting_room", "reverberant_hall"];
/// How far the call track leads its echo: none, the built-in speakers' 48 ms, a late route.
const DELAYS_MS: [usize; 3] = [0, 48, 250];
const SPEAKERS: [Speaker; 2] = [Speaker::Clean, Speaker::Overdriven];

/// Allowed drop below a baseline before a case fails. Run-to-run noise is zero on one machine;
/// the margins absorb ONNX Runtime's small differences between CPUs.
const ERLE_MARGIN_DB: f32 = 3.0;
const SI_SDR_MARGIN_DB: f32 = 1.5;

#[derive(Clone, Copy, Debug)]
enum Speaker {
    /// A small speaker: no bass, otherwise linear.
    Clean,
    /// Driven into clipping and a sigmoid nonlinearity, as the AEC Challenge simulates.
    Overdriven,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Scores {
    /// Echo return loss enhancement while only the call talks, after convergence.
    erle_db: f32,
    /// Scale-invariant SDR of the processed microphone against the person's clean speech, alone.
    near_si_sdr_db: f32,
    /// The same while both talk, with the call's echo as the interference.
    double_talk_si_sdr_db: f32,
}

struct Signals {
    far: Vec<f32>,
    near: Vec<f32>,
    floor: Vec<f32>,
}

#[test]
fn echo_cancellation_holds_its_baselines_across_rooms_delays_and_speakers() {
    // The call alone for 8 s, so a late route has locked before ERLE is measured from 5 s; the
    // person alone from 8.5 s; then both from 12 s.
    let mut far = speech(anlg_data::english_1::AUDIO_PATH, 15, 16, -20.0);
    silence(&mut far, 8.0, 12.0);
    let mut near = speech(anlg_data::english_2::AUDIO_PATH, 7, 16, -26.0);
    silence(&mut near, 0.0, 8.5);
    let floor = noise(far.len(), -70.0);
    let signals = Signals { far, near, floor };

    let cases: Vec<(String, &str, usize, Speaker)> = ROOMS
        .iter()
        .flat_map(|&room| {
            DELAYS_MS.iter().flat_map(move |&delay| {
                SPEAKERS
                    .iter()
                    .map(move |&speaker| (case_name(room, delay, speaker), room, delay, speaker))
            })
        })
        .collect();
    let scores: BTreeMap<String, Scores> = std::thread::scope(|scope| {
        let runs: Vec<_> = cases
            .iter()
            .map(|(name, room, delay, speaker)| {
                let signals = &signals;
                scope.spawn(move || (name.clone(), score(signals, room, *delay, *speaker)))
            })
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/echo_matrix/baseline.json");
    if std::env::var_os("UPDATE_AEC_BASELINE").is_some() {
        let rounded: BTreeMap<_, _> = scores
            .iter()
            .map(|(name, s)| {
                let round = |x: f32| (x * 10.0).round() / 10.0;
                let scores = Scores {
                    erle_db: round(s.erle_db),
                    near_si_sdr_db: round(s.near_si_sdr_db),
                    double_talk_si_sdr_db: round(s.double_talk_si_sdr_db),
                };
                (name.clone(), scores)
            })
            .collect();
        let json = serde_json::to_string_pretty(&rounded).unwrap();
        std::fs::write(&path, json + "\n").unwrap();
        return;
    }
    let baseline: BTreeMap<String, Scores> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    let mut failures = Vec::new();
    if baseline.keys().ne(scores.keys()) {
        failures.push("the baseline lists different cases than the matrix runs".to_string());
    }
    let mut table = String::from("case: ERLE / near SI-SDR / double-talk SI-SDR (baseline)\n");
    for (name, now) in &scores {
        let Some(then) = baseline.get(name) else {
            continue;
        };
        table += &format!(
            "{name}: {:.1} ({:.1}) / {:.1} ({:.1}) / {:.1} ({:.1})\n",
            now.erle_db,
            then.erle_db,
            now.near_si_sdr_db,
            then.near_si_sdr_db,
            now.double_talk_si_sdr_db,
            then.double_talk_si_sdr_db,
        );
        for (metric, now, then, margin) in [
            ("ERLE", now.erle_db, then.erle_db, ERLE_MARGIN_DB),
            (
                "near SI-SDR",
                now.near_si_sdr_db,
                then.near_si_sdr_db,
                SI_SDR_MARGIN_DB,
            ),
            (
                "double-talk SI-SDR",
                now.double_talk_si_sdr_db,
                then.double_talk_si_sdr_db,
                SI_SDR_MARGIN_DB,
            ),
        ] {
            if !now.is_finite() || now < then - margin {
                failures.push(format!(
                    "{name}: {metric} {now:.1} dB, baseline {then:.1} dB"
                ));
            }
        }
    }
    let base = &scores[&case_name("laptop_office", 48, Speaker::Clean)];
    if base.erle_db < 20.0 {
        failures.push(format!(
            "built-in speakers in a small room: ERLE {:.1} dB, floor 20 dB",
            base.erle_db
        ));
    }
    assert!(failures.is_empty(), "{}\n\n{table}", failures.join("\n"));
}

fn case_name(room: &str, delay_ms: usize, speaker: Speaker) -> String {
    format!("{room}/{delay_ms}ms/{speaker:?}").to_lowercase()
}

fn score(signals: &Signals, room: &str, delay_ms: usize, speaker: Speaker) -> Scores {
    let echo = echo(&signals.far, &room_response(room), delay_ms, speaker);
    let mic: Vec<f32> = (0..signals.far.len())
        .map(|n| echo[n] + signals.near[n] + signals.floor[n])
        .collect();
    let run = capture(&mic, &signals.far, "raw", Arc::new(AtomicBool::new(true)));
    assert!(
        run.mic.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
        "{room} {delay_ms} ms {speaker:?}: the processed microphone is not finite or clips"
    );
    let near = converted(&signals.near);

    let far_only = |s: &[f32], lag| power(seconds(s, 5.0, 8.0, lag));
    let near_only = |s: &[f32], lag| seconds(s, 9.0, 12.0, lag).to_vec();
    let both = |s: &[f32], lag| seconds(s, 13.0, 15.9, lag).to_vec();
    Scores {
        erle_db: db(far_only(&run.raw, 0) / far_only(&run.mic, AEC_LATENCY)),
        near_si_sdr_db: si_sdr(&near_only(&run.mic, AEC_LATENCY), &near_only(&near, 0)),
        double_talk_si_sdr_db: si_sdr(&both(&run.mic, AEC_LATENCY), &both(&near, 0)),
    }
}

fn room_response(room: &str) -> Vec<f32> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data/echo_matrix/rirs")
        .join(format!("{room}.wav"));
    let mut reader = hound::WavReader::open(path).unwrap();
    assert_eq!(reader.spec().sample_rate as usize, IN_RATE);
    reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / 32_768.0)
        .collect()
}

/// The call through a loudspeaker with no bass, the room, and `delay_ms` of route latency,
/// 12.8 dB below the call as on the built-in speakers.
fn echo(far: &[f32], room: &[f32], delay_ms: usize, speaker: Speaker) -> Vec<f32> {
    let alpha = 1.0 / (1.0 + 2.0 * std::f32::consts::PI * 250.0 / IN_RATE as f32);
    let (mut previous_in, mut previous_out) = (0.0, 0.0);
    let peak = far.iter().fold(0.0f32, |max, s| max.max(s.abs()));
    let driven: Vec<f32> = far
        .iter()
        .map(|&x| {
            previous_out = alpha * (previous_out + x - previous_in);
            previous_in = x;
            match speaker {
                Speaker::Clean => previous_out,
                Speaker::Overdriven => {
                    let clipped = (previous_out / peak).clamp(-0.8, 0.8);
                    let b = 1.5 * clipped - 0.3 * clipped * clipped;
                    let a = if b > 0.0 { 4.0 } else { 0.5 };
                    peak * 4.0 * (2.0 / (1.0 + (-a * b).exp()) - 1.0)
                }
            }
        })
        .collect();
    let delay = delay_ms * IN_RATE / 1_000;
    let mut echo = vec![0.0; far.len()];
    echo[delay..].copy_from_slice(&convolve(&driven, room)[..far.len() - delay]);
    let gain = (power(far) / power(&echo)).sqrt() * 10f32.powf(-12.8 / 20.0);
    echo.iter().map(|s| s * gain).collect()
}

fn convolve(signal: &[f32], response: &[f32]) -> Vec<f32> {
    let len = (signal.len() + response.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let (forward, inverse) = (planner.plan_fft_forward(len), planner.plan_fft_inverse(len));
    let spectrum = |samples: &[f32]| {
        let mut input = forward.make_input_vec();
        input[..samples.len()].copy_from_slice(samples);
        let mut output = forward.make_output_vec();
        forward.process(&mut input, &mut output).unwrap();
        output
    };
    let mut product: Vec<_> = spectrum(signal)
        .iter()
        .zip(spectrum(response))
        .map(|(a, b)| a * b)
        .collect();
    product[0].im = 0.0;
    product.last_mut().unwrap().im = 0.0;
    let mut output = inverse.make_output_vec();
    inverse.process(&mut product, &mut output).unwrap();
    output.truncate(signal.len());
    output.iter().map(|s| s / len as f32).collect()
}

/// Scale-invariant signal-to-distortion ratio (Le Roux et al., 2019).
fn si_sdr(estimate: &[f32], reference: &[f32]) -> f32 {
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
    let scale = dot(estimate, reference) / dot(reference, reference);
    let target: Vec<f32> = reference.iter().map(|s| s * scale).collect();
    let distortion: Vec<f32> = estimate.iter().zip(&target).map(|(e, t)| e - t).collect();
    db(power(&target) / power(&distortion))
}
