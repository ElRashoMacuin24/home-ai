use std::{path::PathBuf, time::Instant};

use anyhow::{Context, Result};
use clap::Parser;
use home_speaker::{read_wave, Identifier, SAMPLE_RATE};
use serde::Serialize;

#[derive(Parser)]
#[command(about = "Identify each local WAV and measure CPU embedding and matching latency")]
struct Options {
    #[arg(long, default_value = home_speaker::DEFAULT_MODEL)]
    model: PathBuf,
    #[arg(long, default_value = home_speaker::DEFAULT_PROFILES)]
    profiles: PathBuf,
    #[arg(long, default_value_t = home_speaker::DEFAULT_THRESHOLD)]
    threshold: f32,
    #[arg(long, default_value_t = home_speaker::DEFAULT_MIN_MARGIN)]
    min_margin: f32,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
    runs: u16,
    /// Evaluate at most this much audio from the first signal sample.
    #[arg(long, value_parser = clap::value_parser!(u16).range(500..=15_000))]
    speech_ms: Option<u16>,
    #[arg(required = true)]
    clips: Vec<PathBuf>,
}

#[derive(Serialize)]
struct ResultRow {
    clip: PathBuf,
    input_ms: f64,
    user: Option<String>,
    score: f32,
    margin: f32,
    inference_p50_ms: f64,
    inference_p95_ms: f64,
    inference_max_ms: f64,
}

fn main() -> Result<()> {
    let options = Options::parse();
    let identifier = Identifier::open(
        &options.model,
        &options.profiles,
        options.threshold,
        options.min_margin,
    )?;
    let mut results = Vec::new();
    for clip in options.clips {
        let samples = read_wave(&clip)?;
        let audio = if let Some(ms) = options.speech_ms {
            let onset = samples
                .iter()
                .position(|sample| sample.abs() >= 0.004)
                .context("no speech onset")?;
            let end = samples
                .len()
                .min(onset + usize::from(ms) * SAMPLE_RATE as usize / 1000);
            &samples[onset..end]
        } else {
            &samples
        };
        let result = identifier.identify(audio)?;
        let mut elapsed = Vec::with_capacity(usize::from(options.runs));
        for _ in 0..options.runs {
            let now = Instant::now();
            let measured = identifier.identify(audio)?;
            elapsed.push(now.elapsed().as_secs_f64() * 1000.0);
            anyhow::ensure!(
                measured.user == result.user,
                "speaker result changed during the repeated test"
            );
        }
        elapsed.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| elapsed[(elapsed.len() * p).div_ceil(100) - 1];
        results.push(ResultRow {
            clip,
            input_ms: audio.len() as f64 * 1000.0 / f64::from(SAMPLE_RATE),
            user: result.user,
            score: result.score,
            margin: result.margin,
            inference_p50_ms: percentile(50),
            inference_p95_ms: percentile(95),
            inference_max_ms: percentile(100),
        });
    }
    println!("{}", serde_json::to_string_pretty(&results)?);
    Ok(())
}
