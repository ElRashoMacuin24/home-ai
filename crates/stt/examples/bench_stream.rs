use home_stt::{Recognizer, DEFAULT_MODEL_DIR, SAMPLE_RATE_HZ};
use sherpa_onnx::Wave;
use std::{error::Error, fs, path::Path, time::Instant};

const CHUNK: usize = SAMPLE_RATE_HZ as usize / 50;
const RUNS: usize = 10;
const FIXTURES: &str = ".local/models/stt-zipformer-en-20m/test_wavs";

fn main() -> Result<(), Box<dyn Error>> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_MODEL_DIR.into());
    let threads = std::env::args()
        .nth(2)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(1);
    let fixture_dir = std::env::args().nth(3).unwrap_or_else(|| FIXTURES.into());
    let references = fs::read_to_string(Path::new(&fixture_dir).join("trans.txt"))?;

    let started = Instant::now();
    let recognizer = Recognizer::open(Path::new(&model), threads)?;
    println!(
        "Model ready in {:.1} ms on {threads} CPU thread(s)",
        started.elapsed().as_secs_f64() * 1000.0
    );

    for name in ["0.wav", "1.wav"] {
        let reference = references
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .ok_or("missing reference transcript")?;
        let wav_path = format!("{fixture_dir}/{name}");
        let wave = Wave::read(&wav_path).ok_or_else(|| format!("could not read {wav_path}"))?;
        if wave.sample_rate() != SAMPLE_RATE_HZ as i32 {
            return Err("benchmark WAV must be 16 kHz".into());
        }
        decode(&recognizer, wave.samples())?; // Warm the ONNX sessions.
        let mut runs = (0..RUNS)
            .map(|_| decode(&recognizer, wave.samples()))
            .collect::<Result<Vec<_>, _>>()?;
        let first = runs[0].first_partial_ms.ok_or("no streaming hypothesis")?;
        let transcript = runs[0].transcript.clone();
        let duration = wave.samples().len() as f64 / f64::from(SAMPLE_RATE_HZ);
        let reference_words = words(reference);
        let errors = distance(&reference_words, &words(&transcript));
        let wer = errors as f64 / reference_words.len() as f64;
        runs.sort_by(|a, b| a.work_ms.total_cmp(&b.work_ms));
        let p50 = runs[RUNS / 2 - 1].work_ms;
        let p95 = runs[(RUNS * 95).div_ceil(100) - 1].work_ms;
        let worst_step = runs.iter().map(|r| r.max_push_ms).fold(0.0, f64::max);
        let worst_finish = runs.iter().map(|r| r.finish_ms).fold(0.0, f64::max);
        println!("{name} {duration:.3} s | {errors}/{} word errors ({:.1}%) | first partial at {first} ms of audio | p50/p95 CPU wall {p50:.2}/{p95:.2} ms | p50 real-time factor {:.4} | max push/finish {worst_step:.2}/{worst_finish:.2} ms", reference_words.len(), wer * 100.0, p50 / 1000.0 / duration);
        println!("{transcript}");
    }
    Ok(())
}

struct Run {
    first_partial_ms: Option<usize>,
    transcript: String,
    work_ms: f64,
    max_push_ms: f64,
    finish_ms: f64,
}

fn decode(recognizer: &Recognizer, samples: &[f32]) -> Result<Run, Box<dyn Error>> {
    let started = Instant::now();
    let mut stream = recognizer.stream();
    let mut first_partial_ms = None;
    let mut max_push_ms: f64 = 0.0;
    let mut fed = 0;
    for chunk in samples.chunks(CHUNK) {
        fed += chunk.len();
        let push = Instant::now();
        let partial = recognizer.push(&mut stream, chunk)?;
        max_push_ms = max_push_ms.max(push.elapsed().as_secs_f64() * 1000.0);
        if partial.is_some_and(|text| !text.is_empty()) {
            first_partial_ms.get_or_insert(fed * 1000 / SAMPLE_RATE_HZ as usize);
        }
    }
    let finish = Instant::now();
    let transcript = recognizer.finish(stream)?;
    Ok(Run {
        first_partial_ms,
        transcript,
        work_ms: started.elapsed().as_secs_f64() * 1000.0,
        max_push_ms,
        finish_ms: finish.elapsed().as_secs_f64() * 1000.0,
    })
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| word.to_ascii_uppercase())
        .collect()
}

fn distance(reference: &[String], hypothesis: &[String]) -> usize {
    let mut previous: Vec<_> = (0..=hypothesis.len()).collect();
    let mut row = vec![0; previous.len()];
    for (i, expected) in reference.iter().enumerate() {
        row[0] = i + 1;
        for (j, observed) in hypothesis.iter().enumerate() {
            let cost = usize::from(expected != observed);
            row[j + 1] = (previous[j] + cost).min((previous[j + 1] + 1).min(row[j] + 1));
        }
        std::mem::swap(&mut previous, &mut row);
    }
    previous[hypothesis.len()]
}
