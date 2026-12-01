use crate::{phonemizer::Phonemizer, reference, wire::*, TtsConfig, TtsError, TtsFamily};
use sherpa_onnx::{
    GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKittenModelConfig,
    OfflineTtsKokoroModelConfig, OfflineTtsModelConfig, OfflineTtsPocketModelConfig,
    OfflineTtsSupertonicModelConfig, OfflineTtsVitsModelConfig,
};
use std::{
    io::{self, BufReader, Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{self, SyncSender},
        Arc,
    },
    thread,
};

#[derive(Default)]
struct Control {
    canceled_through: AtomicU64,
    closed: AtomicBool,
}

impl Control {
    fn canceled(&self, id: u64) -> bool {
        self.closed.load(Relaxed) || self.canceled_through.load(Relaxed) >= id
    }
}

struct Job {
    id: u64,
    text: String,
}

/// Serve framed requests over stdin and write mono f32 PCM to stdout.
pub fn run_worker() -> Result<(), TtsError> {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Relaxed) {
        return Err(TtsError::Protocol(
            "only one TTS worker may run per process",
        ));
    }
    let mut input = BufReader::new(io::stdin());
    let (setup, payload) = read_frame(&mut input)?;
    if setup.kind != INIT || setup.id != 0 {
        return Err(TtsError::Protocol("expected worker configuration"));
    }
    let config: TtsConfig = serde_json::from_slice(&payload)?;
    let (engine, mut phonemizer, generation) =
        match load_generation(&config).and_then(|generation| {
            let engine = load_model(&config)?;
            let phonemizer = match config.family {
                TtsFamily::Kitten | TtsFamily::Kokoro | TtsFamily::Piper => {
                    let language = engine.lang();
                    let language = if language.is_empty() {
                        "en-us"
                    } else {
                        &language
                    };
                    Some(Phonemizer::load(&config.phonemizer_dir, language)?)
                }
                TtsFamily::Pocket | TtsFamily::Supertonic => None,
            };
            Ok((engine, phonemizer, generation))
        }) {
            Ok(engines) => engines,
            Err(error) => {
                send(FAILURE, 0, error.to_string().as_bytes())?;
                return Err(error);
            }
        };
    let sample_rate = u32::try_from(engine.sample_rate())
        .map_err(|_| TtsError::Protocol("model reported a negative sample rate"))?;
    send(READY, 0, &sample_rate.to_le_bytes())?;

    let control = Arc::new(Control::default());
    let (jobs, queue) = mpsc::sync_channel(1);
    let input_control = Arc::clone(&control);
    thread::spawn(move || {
        let result = read_requests(&mut input, jobs, &input_control);
        input_control.closed.store(true, Relaxed);
        if let Err(error) = result {
            if !matches!(&error, TtsError::Io(io) if io.kind() == io::ErrorKind::UnexpectedEof) {
                eprintln!("{error}");
            }
        }
    });

    while let Ok(job) = queue.recv() {
        speak(
            &engine,
            phonemizer.as_mut(),
            &generation,
            &control,
            job,
            sample_rate,
            config.trim_leading_silence,
        )?;
    }
    Ok(())
}

fn load_generation(config: &TtsConfig) -> Result<GenerationConfig, TtsError> {
    let mut generation = GenerationConfig {
        sid: config.speaker_id,
        speed: config.speed,
        num_steps: config.steps,
        ..GenerationConfig::default()
    };
    match (config.family, config.reference_audio.as_deref()) {
        (TtsFamily::Pocket, Some(path)) => {
            let clip = reference::load(path)?;
            generation.reference_audio = Some(clip.samples);
            generation.reference_sample_rate = clip.info.sample_rate_hz as i32;
            generation.extra = Some(
                [(
                    "max_reference_audio_len".into(),
                    serde_json::json!(f64::from(reference::MAX_REFERENCE_SECONDS)),
                )]
                .into(),
            );
        }
        (TtsFamily::Pocket, None) => {
            return Err(TtsError::Worker(
                "Pocket requires a local reference_audio WAV".into(),
            ));
        }
        (_, Some(_)) => {
            return Err(TtsError::Worker(
                "reference_audio requires the Pocket TTS family".into(),
            ));
        }
        (_, None) => {}
    }
    Ok(generation)
}

fn load_model(config: &TtsConfig) -> Result<OfflineTts, TtsError> {
    if config.threads < 1 || config.steps < 1 || !config.speed.is_finite() || config.speed <= 0.0 {
        return Err(TtsError::Worker(
            "threads, steps, and speed must be positive".into(),
        ));
    }
    let path_to = |name| {
        let path = config.model_dir.join(name);
        if !path.is_file() {
            return Err(TtsError::Worker(format!(
                "missing model file {}",
                path.display()
            )));
        }
        Ok(Some(path.to_string_lossy().into_owned()))
    };
    let mut model_config = OfflineTtsModelConfig {
        num_threads: config.threads,
        provider: Some("cpu".into()),
        ..OfflineTtsModelConfig::default()
    };
    match config.family {
        TtsFamily::Kitten => {
            model_config.kitten = OfflineTtsKittenModelConfig {
                model: path_to("model.int8.onnx")?,
                voices: path_to("voices.bin")?,
                tokens: path_to("tokens.txt")?,
                ..OfflineTtsKittenModelConfig::default()
            };
        }
        TtsFamily::Kokoro => {
            model_config.kokoro = OfflineTtsKokoroModelConfig {
                model: path_to("model.int8.onnx")?,
                voices: path_to("voices.bin")?,
                tokens: path_to("tokens.txt")?,
                ..OfflineTtsKokoroModelConfig::default()
            };
        }
        TtsFamily::Piper => {
            let model_file = config
                .model_file
                .as_deref()
                .ok_or_else(|| TtsError::Worker("Piper requires a model_file setting".into()))?;
            model_config.vits = OfflineTtsVitsModelConfig {
                model: path_to(model_file)?,
                tokens: path_to("tokens.txt")?,
                ..OfflineTtsVitsModelConfig::default()
            };
        }
        TtsFamily::Pocket => {
            model_config.pocket = OfflineTtsPocketModelConfig {
                lm_flow: path_to("lm_flow.int8.onnx")?,
                lm_main: path_to("lm_main.int8.onnx")?,
                encoder: path_to("encoder.onnx")?,
                decoder: path_to("decoder.int8.onnx")?,
                text_conditioner: path_to("text_conditioner.onnx")?,
                vocab_json: path_to("vocab.json")?,
                token_scores_json: path_to("token_scores.json")?,
                // A worker serves one immutable voice profile.
                voice_embedding_cache_capacity: 1,
            };
        }
        TtsFamily::Supertonic => {
            model_config.supertonic = OfflineTtsSupertonicModelConfig {
                duration_predictor: path_to("duration_predictor.int8.onnx")?,
                text_encoder: path_to("text_encoder.int8.onnx")?,
                vector_estimator: path_to("vector_estimator.int8.onnx")?,
                vocoder: path_to("vocoder.int8.onnx")?,
                tts_json: path_to("tts.json")?,
                unicode_indexer: path_to("unicode_indexer.bin")?,
                voice_style: path_to("voice.bin")?,
            };
        }
    }
    let engine = OfflineTts::create(&OfflineTtsConfig {
        model: model_config,
        max_num_sentences: 1,
        ..OfflineTtsConfig::default()
    })
    .ok_or_else(|| TtsError::Worker("sherpa-onnx could not initialize synthesis".into()))?;
    let speakers = engine.num_speakers().max(1);
    if !(0..speakers).contains(&config.speaker_id) {
        return Err(TtsError::Worker(format!(
            "speaker ID {} is outside the model's {} speakers",
            config.speaker_id, speakers
        )));
    }
    Ok(engine)
}

fn speak(
    engine: &OfflineTts,
    phonemizer: Option<&mut Phonemizer>,
    generation: &GenerationConfig,
    control: &Arc<Control>,
    job: Job,
    sample_rate: u32,
    trim: bool,
) -> Result<(), TtsError> {
    let id = job.id;
    if control.canceled(id) {
        return send(DONE, id, &[]);
    }
    let phonemized = match phonemizer {
        Some(phonemizer) => match phonemizer.phonemes(&job.text) {
            Ok(phonemes) if !phonemes.is_empty() => Some(GenerationConfig {
                phoneme_codepoints: Some(phonemes),
                ..generation.clone()
            }),
            Ok(_) => return send(FAILURE, id, b"phonemizer returned no spoken text"),
            Err(error) => return send(FAILURE, id, error.to_string().as_bytes()),
        },
        None => None,
    };

    let emitted_pcm = Arc::new(AtomicBool::new(false));
    let callback_flag = Arc::clone(&emitted_pcm);
    let mut output = PcmOutput::new(id, Arc::clone(control), sample_rate, trim);
    let callback = move |samples: &[f32], _: f32| {
        let keep_going = output.write(samples).unwrap_or(false);
        if output.written != 0 {
            callback_flag.store(true, Relaxed);
        }
        keep_going
    };
    let (text, generation) = match &phonemized {
        Some(generation) => ("", generation),
        None => (job.text.as_str(), generation),
    };
    let result = engine.generate_with_config(text, generation, Some(callback));
    if !control.canceled(id) && !emitted_pcm.load(Relaxed) {
        // Kitten batches a phrase and returns its PCM directly in sherpa-onnx
        // 2.0.1. Emit that phrase as frames for immediate pipelined playback.
        let Some(audio) = result.filter(|audio| !audio.samples().is_empty()) else {
            return send(FAILURE, id, b"model generated no PCM for the supplied text");
        };
        let mut output = PcmOutput::new(id, Arc::clone(control), sample_rate, trim);
        let complete = output.write(audio.samples())?;
        if complete && output.written == 0 {
            return send(
                FAILURE,
                id,
                b"model generated no audible PCM for the supplied text",
            );
        }
    }
    send(DONE, id, &[])
}

const ONSET_PEAK: f32 = 0.0018;
const PRE_ROLL_MS: u32 = 20;
const FADE_MS: u32 = 3;

struct PcmOutput {
    id: u64,
    control: Arc<Control>,
    pending_onset: Option<Vec<f32>>,
    pre_roll: usize,
    fade: usize,
    written: usize,
}

impl PcmOutput {
    fn new(id: u64, control: Arc<Control>, sample_rate: u32, trim: bool) -> Self {
        let pre_roll = (sample_rate * PRE_ROLL_MS / 1000) as usize;
        Self {
            id,
            control,
            pending_onset: trim.then(|| Vec::with_capacity(pre_roll)),
            pre_roll,
            fade: if trim {
                (sample_rate * FADE_MS / 1000) as usize
            } else {
                0
            },
            written: 0,
        }
    }

    fn write(&mut self, mut samples: &[f32]) -> Result<bool, TtsError> {
        if self.control.canceled(self.id) {
            return Ok(false);
        }
        if let Some(pending) = &mut self.pending_onset {
            let Some(onset) = samples.iter().position(|sample| sample.abs() >= ONSET_PEAK) else {
                retain_pre_roll(pending, samples, self.pre_roll);
                return Ok(true);
            };
            let past = self.pending_onset.take().expect("waiting for voice onset");
            let past_frames = self.pre_roll.saturating_sub(onset).min(past.len());
            if !self.write_frames(&past[past.len() - past_frames..])? {
                return Ok(false);
            }
            samples = &samples[onset.saturating_sub(self.pre_roll)..];
        }
        self.write_frames(samples)
    }

    fn write_frames(&mut self, samples: &[f32]) -> Result<bool, TtsError> {
        let mut bytes = [0; FRAME_SAMPLES * 4];
        let mut output = io::stdout().lock();
        for frame in samples.chunks(FRAME_SAMPLES) {
            if self.control.canceled(self.id) {
                return Ok(false);
            }
            let (encoded, _) = bytes.as_chunks_mut::<4>();
            for (i, (&sample, encoded)) in frame.iter().zip(encoded).enumerate() {
                let position = self.written + i;
                let sample = if position < self.fade {
                    sample * position as f32 / self.fade as f32
                } else {
                    sample
                };
                *encoded = sample.to_le_bytes();
            }
            write_frame(&mut output, PCM, self.id, &bytes[..frame.len() * 4])?;
            self.written += frame.len();
        }
        Ok(true)
    }
}

fn retain_pre_roll(pending: &mut Vec<f32>, samples: &[f32], pre_roll: usize) {
    if samples.len() >= pre_roll {
        pending.clear();
        pending.extend_from_slice(&samples[samples.len() - pre_roll..]);
    } else {
        let excess = (pending.len() + samples.len()).saturating_sub(pre_roll);
        pending.drain(..excess);
        pending.extend_from_slice(samples);
    }
}

fn read_requests(
    input: &mut impl Read,
    jobs: SyncSender<Job>,
    control: &Control,
) -> Result<(), TtsError> {
    let mut latest_job = 0;
    loop {
        let (header, payload) = read_frame(input)?;
        match header.kind {
            SPEAK if header.id > latest_job && (1..=MAX_TEXT).contains(&payload.len()) => {
                let text = String::from_utf8(payload).map_err(|_| TtsError::InvalidText)?;
                if text.contains('\0') || text.trim().is_empty() {
                    return Err(TtsError::InvalidText);
                }
                latest_job = header.id;
                if jobs
                    .send(Job {
                        id: header.id,
                        text,
                    })
                    .is_err()
                {
                    return Ok(());
                }
            }
            CANCEL if header.id == latest_job && header.id != 0 && payload.is_empty() => {
                control.canceled_through.store(header.id, Relaxed);
            }
            _ => {
                return Err(TtsError::Protocol(
                    "invalid synthesis or cancellation request",
                ))
            }
        }
    }
}

fn read_frame(input: &mut impl Read) -> Result<(Header, Vec<u8>), TtsError> {
    let mut bytes = [0; HEADER_SIZE];
    input.read_exact(&mut bytes)?;
    let header = Header::decode(bytes)?;
    let mut payload = vec![0; header.len];
    input.read_exact(&mut payload)?;
    Ok((header, payload))
}

fn send(kind: u8, id: u64, payload: &[u8]) -> Result<(), TtsError> {
    write_frame(&mut io::stdout().lock(), kind, id, payload)
}

fn write_frame(output: &mut impl Write, kind: u8, id: u64, payload: &[u8]) -> Result<(), TtsError> {
    output.write_all(&Header::encode(kind, id, payload.len())?)?;
    output.write_all(payload)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::retain_pre_roll;

    #[test]
    fn pre_roll_preserves_the_last_samples_across_callbacks() {
        let mut pending = vec![1.0, 2.0, 3.0];
        retain_pre_roll(&mut pending, &[4.0, 5.0], 4);
        assert_eq!(pending, [2.0, 3.0, 4.0, 5.0]);
        retain_pre_roll(&mut pending, &[6.0, 7.0, 8.0, 9.0, 10.0], 4);
        assert_eq!(pending, [7.0, 8.0, 9.0, 10.0]);
    }
}
