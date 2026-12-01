use home_turn::{SmartTurn, WakeWord, DEFAULT_WAKE_PHRASE, SAMPLE_RATE_HZ};
use std::{
    error::Error,
    path::{Path, PathBuf},
    time::Instant,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const FRAME_SAMPLES: usize = SAMPLE_RATE_HZ / 100;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let models = PathBuf::from(args.next().unwrap_or_else(|| ".local/models/turn".into()));
    let fixtures = PathBuf::from(args.next().unwrap_or_else(|| ".local/turn-fixtures".into()));
    let mut wake = WakeWord::open(&models, DEFAULT_WAKE_PHRASE)?;
    let mut turn = SmartTurn::open(&models.join("smart-turn-v3.2-cpu.onnx"))?;
    let mut wake_times = Vec::new();
    let mut wake_correct = 0;
    for (file, positive) in [
        ("wake-1", true),
        ("wake-2", true),
        ("other-1", false),
        ("other-2", false),
    ] {
        let samples = waveform(&fixtures, file)?;
        let speech_end = active_end(&samples);
        let silence = [0.0; FRAME_SAMPLES];
        wake.reset();
        let mut found = None;
        for frame in std::iter::repeat_n(silence.as_slice(), 50)
            .chain(samples.chunks(FRAME_SAMPLES))
            .chain(std::iter::repeat_n(silence.as_slice(), 50))
        {
            let before = wake.processed_samples();
            let started = Instant::now();
            let event = wake.push(frame)?;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if wake.processed_samples() != before {
                wake_times.push(elapsed_ms);
            }
            if found.is_none() {
                found = event;
            }
        }
        wake_correct += usize::from(found.is_some() == positive);
        let hit = found.as_ref().map_or_else(
            || "none".to_owned(),
            |event| {
                let offset =
                    event.processed_samples as i64 - (50 * FRAME_SAMPLES + speech_end) as i64;
                format!(
                    "{:+.1} ms from fixture speech end",
                    offset as f64 * 1000.0 / SAMPLE_RATE_HZ as f64
                )
            },
        );
        println!("wake {file:12} expected={positive:<5} detection={hit}");
    }
    println!("wake fixture decisions {wake_correct}/4");
    if !wake_times.is_empty() {
        println!(
            "wake inference step p50/p95 {:.2}/{:.2} ms",
            percentile(&mut wake_times, 50),
            percentile(&mut wake_times, 95)
        );
    }

    let mut turn_times = Vec::new();
    for pause_ms in [64, 200] {
        let mut correct = 0;
        for file in [
            "complete-1",
            "complete-2",
            "complete-3",
            "incomplete-1",
            "incomplete-2",
            "incomplete-3",
        ] {
            let mut samples = waveform(&fixtures, file)?;
            samples.resize(active_end(&samples) + pause_ms * SAMPLE_RATE_HZ / 1000, 0.0);
            let mut score = 0.0;
            for _ in 0..5 {
                let started = Instant::now();
                score = turn.predict(&samples)?;
                turn_times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            let expected = file.starts_with("complete");
            correct += usize::from((score > SmartTurn::COMPLETE_THRESHOLD) == expected);
            println!(
                "turn pause={pause_ms:3} ms {file:14} expected={expected:<5} complete={score:.3}"
            );
        }
        println!("turn fixture decisions {correct}/6 at pause {pause_ms} ms");
    }
    println!(
        "Smart Turn CPU inference including features p50/p95 {:.2}/{:.2} ms",
        percentile(&mut turn_times, 50),
        percentile(&mut turn_times, 95)
    );
    Ok(())
}

fn waveform(path: &Path, file: &str) -> Result<Vec<f32>> {
    let mut wav = hound::WavReader::open(path.join(format!("{file}.wav")))?;
    let spec = wav.spec();
    if spec.channels != 1
        || spec.sample_rate as usize != SAMPLE_RATE_HZ
        || spec.bits_per_sample != 16
    {
        return Err(format!("fixture {file} must be mono PCM16 at 16 kHz").into());
    }
    Ok(wav
        .samples::<i16>()
        .map(|sample| sample.map(|value| f32::from(value) / 32_768.0))
        .collect::<std::result::Result<_, _>>()?)
}

fn active_end(samples: &[f32]) -> usize {
    samples
        .iter()
        .rposition(|sample| sample.abs() > 0.004)
        .map_or(0, |index| index + 1)
}

fn percentile(samples: &mut [f64], percent: usize) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[(samples.len() * percent).div_ceil(100) - 1]
}
