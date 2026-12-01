use crate::{
    config::{Config, VoiceConfig},
    print_json,
};
use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};
use home_audio::{CaptureStream, StreamingResampler};
use home_tts::{inspect_reference_audio, TtsClient, TtsConfig, TtsFamily};
use serde_json::json;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const VOICES: &str = ".local/voices";
const POCKET_MODEL: &str = ".local/models/sherpa-onnx-pocket-tts-int8-2026-01-26";
const REFERENCE_RATE: u32 = 24_000;

#[derive(Args, Default)]
pub(crate) struct VoiceSelection {
    /// Use this local WAV as the voice reference for this run.
    #[arg(long, global = true, conflicts_with = "stock_voice")]
    voice_reference: Option<PathBuf>,
    /// Use the configured voice and skip any saved reference clip.
    #[arg(long, global = true)]
    stock_voice: bool,
}

#[derive(Subcommand)]
pub(crate) enum VoiceProfileCommand {
    /// List personalities and their saved voice references.
    List,
    /// Record an explicit, short microphone sample as a local mono WAV.
    Record {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u64).range(2..=15))]
        seconds: u64,
        #[arg(long)]
        input_id: Option<String>,
    },
    /// Save a reference clip to the selected personality.
    Enroll {
        reference: PathBuf,
        #[arg(long)]
        replace: bool,
    },
    /// Synthesize a sample with the selected voice and save it to a new WAV.
    Preview {
        text: String,
        #[arg(long)]
        output: PathBuf,
    },
}

impl VoiceSelection {
    pub(crate) fn apply(&self, config: &mut Config) -> Result<()> {
        if self.stock_voice {
            return Ok(());
        }
        let saved = config
            .active_profile()
            .map(|profile| saved_reference(&profile.id));
        let reference = self
            .voice_reference
            .as_deref()
            .or_else(|| saved.as_deref().filter(|path| path.exists()));
        if let Some(reference) = reference {
            let voice = config
                .voice
                .as_mut()
                .context("voice configuration is missing")?;
            inspect_reference_audio(reference)
                .with_context(|| format!("read voice reference {}", reference.display()))?;
            voice.tts = with_reference(&voice.tts, reference.to_owned())?;
        }
        Ok(())
    }
}

pub(crate) fn with_reference(base: &TtsConfig, reference: PathBuf) -> Result<TtsConfig> {
    let mut voice = base.clone();
    if !matches!(voice.family, TtsFamily::Pocket) {
        voice.model_dir = POCKET_MODEL.into();
        voice.model_file = None;
        voice.speaker_id = 0;
        voice.family = TtsFamily::Pocket;
    }
    ensure!(
        voice.model_dir.is_dir(),
        "Install the PocketTTS voice model at {} before choosing a reference.",
        voice.model_dir.display()
    );
    voice.reference_audio = Some(reference);
    Ok(voice)
}

pub(crate) async fn run(
    config_path: &Path,
    profile: Option<&str>,
    voice: VoiceSelection,
    command: VoiceProfileCommand,
) -> Result<()> {
    if let VoiceProfileCommand::Record {
        output,
        seconds,
        input_id,
    } = command
    {
        return record(&output, seconds, input_id.as_deref()).await;
    }
    let mut config = Config::load_with_profile(config_path, profile)?;
    match command {
        VoiceProfileCommand::List => {
            let available = config.profiles().iter().map(|profile| {
                let reference = saved_reference(&profile.id);
                json!({"id":profile.id,"name":profile.name,"personality":profile.personality,"enrolled_reference": reference.is_file().then_some(reference)})
            }).collect::<Vec<_>>();
            print_json(
                &json!({"active":config.active_profile().map(|profile| &profile.id), "profiles":available}),
            )
        }
        VoiceProfileCommand::Enroll { reference, replace } => {
            let profile = config
                .active_profile()
                .context("choose a profile with --profile before enrolling a reference")?;
            let output = saved_reference(&profile.id);
            let mut temporary = output_file(&output, replace)?;
            let mut source = fs::File::open(&reference)
                .with_context(|| format!("read {}", reference.display()))?;
            const CAP: u64 = 8 * 1024 * 1024;
            let copied = io::copy(&mut source.by_ref().take(CAP + 1), temporary.as_file_mut())?;
            ensure!(copied <= CAP, "voice reference exceeds 8 MiB");
            let metadata = inspect_reference_audio(temporary.path())?;
            finish_file(temporary, &output, replace)?;
            print_json(&json!({"profile":profile.id,"reference":output,"audio":metadata}))
        }
        VoiceProfileCommand::Preview { text, output } => {
            voice.apply(&mut config)?;
            preview(&config, &text, &output).await
        }
        VoiceProfileCommand::Record { .. } => unreachable!("handled before opening configuration"),
    }
}

fn saved_reference(profile: &str) -> PathBuf {
    Path::new(VOICES).join(format!("{profile}.wav"))
}

pub(super) fn worker_path(voice: &VoiceConfig) -> Result<PathBuf> {
    if let Some(path) = &voice.tts_worker {
        return Ok(path.clone());
    }
    Ok(std::env::current_exe()?
        .with_file_name(format!("home-tts-worker{}", std::env::consts::EXE_SUFFIX)))
}

fn output_file(output: &Path, replace: bool) -> Result<NamedTempFile> {
    ensure!(
        output
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav")),
        "choose a .wav output path"
    );
    ensure!(
        replace || !output.exists(),
        "{} already exists",
        output.display()
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    Ok(NamedTempFile::new_in(parent)?)
}

fn finish_file(temporary: NamedTempFile, output: &Path, replace: bool) -> Result<()> {
    temporary.as_file().sync_all()?;
    if replace {
        temporary.persist(output)?;
    } else {
        temporary.persist_noclobber(output)?;
    }
    Ok(())
}

fn wav_writer(
    file: &NamedTempFile,
    rate: u32,
) -> Result<hound::WavWriter<io::BufWriter<fs::File>>> {
    Ok(hound::WavWriter::new(
        io::BufWriter::new(file.reopen()?),
        hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?)
}

fn write_samples(
    writer: &mut hound::WavWriter<io::BufWriter<fs::File>>,
    samples: &[f32],
) -> Result<()> {
    for &sample in samples {
        writer.write_sample((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)?;
    }
    Ok(())
}

async fn record(output: &Path, seconds: u64, input_id: Option<&str>) -> Result<()> {
    let temporary = output_file(output, false)?;
    let queue = Duration::from_millis(500);
    let mut input = match input_id {
        Some(id) => CaptureStream::open_device(id, queue)?,
        None => CaptureStream::open_default(queue)?,
    };
    let rate = input.format().sample_rate_hz;
    let expected = rate as usize * seconds as usize;
    let mut converter = StreamingResampler::new(rate, REFERENCE_RATE)?;
    let mut buffer = vec![0.0; (rate / 10) as usize];
    let mut samples = Vec::with_capacity(REFERENCE_RATE as usize * seconds as usize);
    eprintln!("Recording for {seconds} seconds. Speak now.");
    input.start()?;
    tokio::time::timeout(Duration::from_secs(seconds + 3), async {
        let mut received = 0;
        while received < expected {
            input.check_backend_error()?;
            let remaining = buffer.len().min(expected - received);
            let count = input.read(&mut buffer[..remaining]);
            converter.push(&buffer[..count], |chunk| samples.extend_from_slice(chunk))?;
            received += count;
            if received < expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("microphone did not deliver enough frames")??;
    ensure!(
        input.stats().unfilled_frames == 0,
        "microphone dropped frames; try recording again"
    );
    drop(input);
    converter.finish(|chunk| samples.extend_from_slice(chunk))?;
    let mut writer = wav_writer(&temporary, REFERENCE_RATE)?;
    write_samples(&mut writer, &samples)?;
    writer.finalize()?;
    let audio = inspect_reference_audio(temporary.path())?;
    finish_file(temporary, output, false)?;
    print_json(&json!({"output":output,"audio":audio}))
}

async fn preview(config: &Config, text: &str, output: &Path) -> Result<()> {
    let temporary = output_file(output, false)?;
    let voice = config
        .voice
        .as_ref()
        .context("voice configuration is missing")?;
    let tts = TtsClient::spawn(&worker_path(voice)?, &voice.tts).await?;
    let rate = tts.sample_rate_hz();
    let mut writer = wav_writer(&temporary, rate)?;
    let started = Instant::now();
    let (first, count) = tokio::time::timeout(Duration::from_secs(60), async {
        let mut stream = tts.synthesize(text)?;
        let mut first = None;
        let mut count = 0;
        while let Some(samples) = stream.next_chunk().await? {
            first.get_or_insert_with(|| started.elapsed().as_secs_f64() * 1_000.0);
            count += samples.len();
            ensure!(
                count <= rate as usize * 90,
                "preview exceeded 90 seconds of audio"
            );
            write_samples(&mut writer, &samples)?;
        }
        Ok::<_, anyhow::Error>((first.context("synthesis produced no audio")?, count))
    })
    .await
    .context("voice preview timed out")??;
    writer.finalize()?;
    finish_file(temporary, output, false)?;
    print_json(&json!({
        "output":output, "profile":config.active_profile().map(|profile| &profile.id), "voice":voice.tts.family,
        "sample_rate_hz":rate, "duration_ms": count as f64 / f64::from(rate) * 1_000.0,
        "first_pcm_ms":first, "elapsed_ms":started.elapsed().as_secs_f64()*1_000.0
    }))
}
