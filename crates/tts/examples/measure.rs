use home_tts::{TtsClient, TtsConfig, TtsFamily};
use serde::Serialize;
use std::{error::Error, path::PathBuf, time::Instant};

const PHRASES: &[&str] = &[
    "Your timer is ready.",
    "Try setting a timer for ten minutes before you start.",
    "The easiest way to begin is to clear the counter and put things where they belong.",
];

#[derive(Serialize)]
struct Sample {
    text: &'static str,
    first_pcm_ms: f64,
    synthesis_ms: f64,
    duration_ms: f64,
    real_time_factor: f64,
    samples: usize,
    leading_silence_ms: Option<f64>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let worker = PathBuf::from(args.next().ok_or("provide the TTS worker path")?);
    let model_dir = PathBuf::from(args.next().ok_or("provide the model directory")?);
    let family = match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("kitten") => TtsFamily::Kitten,
        Some("kokoro") => TtsFamily::Kokoro,
        Some("piper") => TtsFamily::Piper,
        Some("pocket") => TtsFamily::Pocket,
        Some("supertonic") => TtsFamily::Supertonic,
        _ => {
            return Err(
                "provide the model family (kitten, kokoro, piper, pocket, or supertonic)".into(),
            )
        }
    };
    let steps = args
        .next()
        .map(|arg| arg.to_string_lossy().parse())
        .transpose()?
        .unwrap_or(5);
    let threads = args
        .next()
        .map(|arg| arg.to_string_lossy().parse())
        .transpose()?
        .unwrap_or(2);
    let trim_leading_silence = args.next().is_none_or(|option| option != "raw");
    let wav_dir = args.next().map(PathBuf::from);
    let reference_audio = args.next().map(PathBuf::from);
    let model_file = if matches!(family, TtsFamily::Piper) {
        let directory = model_dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("invalid model directory name")?;
        let model = directory
            .strip_prefix("vits-piper-")
            .ok_or("expected a vits-piper-<voice> directory")?;
        let model = model.strip_suffix("-int8").unwrap_or(model);
        Some(format!("{model}.onnx"))
    } else {
        None
    };
    let config = TtsConfig {
        model_dir,
        model_file,
        family,
        speaker_id: 0,
        reference_audio,
        threads,
        speed: 1.0,
        steps,
        phonemizer_dir: PathBuf::from(".local/piper-phonemize"),
        trim_leading_silence,
    };
    let client = TtsClient::spawn(&worker, &config).await?;
    let cold = measure(&client, PHRASES[0]).await?;
    let mut rows = Vec::new();
    for phrase in PHRASES.iter().cycle().take(15) {
        rows.push(measure(&client, phrase).await?);
    }
    let mut first_pcm_ms: Vec<_> = rows.iter().map(|row| row.first_pcm_ms).collect();
    first_pcm_ms.sort_by(f64::total_cmp);
    let rank = |p: usize| first_pcm_ms[(first_pcm_ms.len() * p).div_ceil(100) - 1];
    let mut cancel = client.synthesize(PHRASES[2])?;
    cancel.next_chunk().await?.ok_or("no PCM in canceled job")?;
    drop(cancel);
    let next_after_cancel = measure(&client, PHRASES[0]).await?;
    if let Some(dir) = wav_dir {
        std::fs::create_dir_all(&dir)?;
        for (index, text) in PHRASES.iter().enumerate() {
            let mut pcm = Vec::new();
            let mut stream = client.synthesize(text)?;
            while let Some(chunk) = stream.next_chunk().await? {
                pcm.extend(chunk);
            }
            let path = dir.join(format!("{index}.wav"));
            if !sherpa_onnx::write(
                &path.to_string_lossy(),
                &pcm,
                client.sample_rate_hz() as i32,
            ) {
                return Err(format!("could not write {}", path.display()).into());
            }
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "sample_rate_hz": client.sample_rate_hz(),
            "model": config.model_dir,
            "trim_leading_silence": config.trim_leading_silence,
            "cold": cold,
            "first_pcm_ms_p50": rank(50),
            "first_pcm_ms_p95": rank(95),
            "warm": rows,
            "next_after_cancel": next_after_cancel,
        }))?
    );
    Ok(())
}

async fn measure(client: &TtsClient, text: &'static str) -> Result<Sample, Box<dyn Error>> {
    let started = Instant::now();
    let mut stream = client.synthesize(text)?;
    let first = stream.next_chunk().await?.ok_or("worker returned no PCM")?;
    let first_pcm_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut audible_start = first.iter().position(|sample| sample.abs() >= 0.0018);
    let mut samples = first.len();
    while let Some(chunk) = stream.next_chunk().await? {
        if audible_start.is_none() {
            audible_start = chunk
                .iter()
                .position(|sample| sample.abs() >= 0.0018)
                .map(|position| samples + position);
        }
        samples += chunk.len();
    }
    let synthesis_ms = started.elapsed().as_secs_f64() * 1000.0;
    let duration_ms = samples as f64 / f64::from(client.sample_rate_hz()) * 1000.0;
    Ok(Sample {
        text,
        first_pcm_ms,
        synthesis_ms,
        duration_ms,
        real_time_factor: synthesis_ms / duration_ms,
        samples,
        leading_silence_ms: audible_start
            .map(|frames| frames as f64 / f64::from(client.sample_rate_hz()) * 1000.0),
    })
}
