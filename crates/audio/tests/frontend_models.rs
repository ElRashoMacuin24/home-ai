use home_audio::{SpeechFrontEnd, SPEECH_FRAME_SAMPLES, SPEECH_SAMPLE_RATE};
use sherpa_onnx::Wave;
use std::{path::Path, time::Instant};

#[test]
#[ignore = "requires the local Silero model and the streaming ASR test WAV"]
fn silero_detects_real_speech_and_closes_the_turn() {
    let models = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/models");
    let mut frontend = SpeechFrontEnd::new(&models.join("silero-vad.onnx"), 0.35, 96).unwrap();
    let path = models.join("stt-zipformer-en-20m/test_wavs/0.wav");
    let wave = Wave::read(path.to_str().unwrap()).unwrap();
    assert_eq!(wave.sample_rate(), SPEECH_SAMPLE_RATE as i32);

    let silence = [0.0; SPEECH_FRAME_SAMPLES];
    let mut cleaned = [0.0; SPEECH_FRAME_SAMPLES];
    for _ in 0..100 {
        frontend.render(&silence).unwrap();
        let activity = frontend.process(&silence, &mut cleaned).unwrap();
        assert!(!activity.speaking);
    }

    let mut starts = 0;
    let mut ends = 0;
    let blocks = wave.samples().len().div_ceil(SPEECH_FRAME_SAMPLES);
    let begin = Instant::now();
    for (index, samples) in wave
        .samples()
        .chunks(SPEECH_FRAME_SAMPLES)
        .chain(std::iter::repeat_n(silence.as_slice(), 100))
        .enumerate()
    {
        let mut mic = [0.0; SPEECH_FRAME_SAMPLES];
        mic[..samples.len()].copy_from_slice(samples);
        frontend.render(&silence).unwrap();
        let activity = frontend.process(&mic, &mut cleaned).unwrap();
        if activity.started {
            starts += 1;
            eprintln!("Silero speech start detected at {} ms", (index + 1) * 10);
        }
        if activity.ended {
            ends += 1;
            eprintln!(
                "Silero speech end detected at {} ms, {} samples after its segment end",
                (index + 1) * 10,
                activity.trailing_silence_samples
            );
            assert!(activity.trailing_silence_samples >= 96 * 16);
        }
    }
    let elapsed = begin.elapsed();
    eprintln!(
        "AEC3 and Silero processed {} ms of audio in {:.2} ms on CPU",
        (blocks + 100) * 10,
        elapsed.as_secs_f64() * 1_000.0
    );
    assert!(starts > 0);
    assert_eq!(starts, ends);
}

#[test]
#[ignore = "requires the local Silero model and both streaming ASR test WAVs"]
fn echo_only_does_not_trigger_after_adaptation_and_near_speech_does() {
    let models = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/models");
    let mut frontend = SpeechFrontEnd::new(&models.join("silero-vad.onnx"), 0.35, 96).unwrap();
    let read = |file: &str| {
        let wave = Wave::read(models.join(file).to_str().unwrap()).unwrap();
        assert_eq!(wave.sample_rate(), SPEECH_SAMPLE_RATE as i32);
        wave
    };
    let far = read("stt-zipformer-en-20m/test_wavs/0.wav");
    let near = read("stt-zipformer-en-20m/test_wavs/1.wav");
    let far_samples = far.samples();
    let mut render = [0.0; SPEECH_FRAME_SAMPLES];
    let mut mic = [0.0; SPEECH_FRAME_SAMPLES];
    let mut cleaned = [0.0; SPEECH_FRAME_SAMPLES];
    let near_start = 6 * SPEECH_SAMPLE_RATE as usize;
    let mut echo_starts = 0;
    let mut near_starts = 0;
    let mut echo_in = 0.0;
    let mut echo_out = 0.0;
    for base in (0..near_start + near.samples().len()).step_by(SPEECH_FRAME_SAMPLES) {
        for i in 0..SPEECH_FRAME_SAMPLES {
            let position = base + i;
            render[i] = far_samples[position % far_samples.len()];
            mic[i] = position.checked_sub(421).map_or(0.0, |_| {
                0.45 * far_samples[(position - 400) % far_samples.len()]
                    + 0.12 * far_samples[(position - 421) % far_samples.len()]
            });
            if position >= near_start {
                mic[i] += near
                    .samples()
                    .get(position - near_start)
                    .copied()
                    .unwrap_or(0.0);
            }
        }
        frontend.render(&render).unwrap();
        let activity = frontend.process(&mic, &mut cleaned).unwrap();
        if (SPEECH_SAMPLE_RATE as usize..near_start).contains(&base) {
            echo_in += mic.iter().map(|sample| sample * sample).sum::<f32>();
            echo_out += cleaned.iter().map(|sample| sample * sample).sum::<f32>();
            echo_starts += usize::from(activity.started);
        }
        if base >= near_start {
            near_starts += usize::from(activity.started);
        }
    }
    let reduction = 10.0 * (echo_in / echo_out).log10();
    eprintln!("AEC3 attenuation on public speech echo after the first second: {reduction:.2} dB; echo-only starts: {echo_starts}; overlapping near-end starts: {near_starts}");
    assert!(reduction > 10.0);
    assert_eq!(echo_starts, 0);
    assert!(near_starts > 0);
}

#[test]
#[ignore = "requires the local Silero model and the streaming ASR test WAV"]
fn detects_speech_over_background_noise() {
    let models = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.local/models");
    let mut frontend = SpeechFrontEnd::new(&models.join("silero-vad.onnx"), 0.35, 96).unwrap();
    let path = models.join("stt-zipformer-en-20m/test_wavs/0.wav");
    let wave = Wave::read(path.to_str().unwrap()).unwrap();
    assert_eq!(wave.sample_rate(), SPEECH_SAMPLE_RATE as i32);

    let silence = [0.0; SPEECH_FRAME_SAMPLES];
    let mut cleaned = [0.0; SPEECH_FRAME_SAMPLES];
    let mut seed = 98u32;
    let mut noise = 0.0;
    let mut starts = 0;
    let mut ends = 0;
    let noise_only_blocks = 200;
    let waveform = std::iter::repeat_n(silence.as_slice(), noise_only_blocks)
        .chain(wave.samples().chunks(SPEECH_FRAME_SAMPLES))
        .chain(std::iter::repeat_n(silence.as_slice(), 100));
    for (index, samples) in waveform.enumerate() {
        let mut mic = [0.0; SPEECH_FRAME_SAMPLES];
        for (offset, sample) in mic.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let white = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
            noise = 0.7 * noise + 0.3 * white;
            *sample = samples.get(offset).copied().unwrap_or(0.0) + 0.04 * noise;
        }
        frontend.render(&silence).unwrap();
        let activity = frontend.process(&mic, &mut cleaned).unwrap();
        if index < noise_only_blocks {
            assert!(!activity.speaking);
        }
        starts += usize::from(activity.started);
        ends += usize::from(activity.ended);
    }
    eprintln!("Silero detected {starts} speech segment(s) over noise, with no false onset in two seconds of noise alone");
    assert!(starts > 0);
    assert_eq!(starts, ends);
}
