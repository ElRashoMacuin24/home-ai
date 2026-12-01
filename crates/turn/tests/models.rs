use home_turn::{validate_wake_phrase, SmartTurn, WakeWord, DEFAULT_WAKE_PHRASE};
use std::path::{Path, PathBuf};

#[test]
#[ignore = "requires Setup-Turn.ps1 and New-TurnFixtures.ps1"]
fn native_models_separate_wake_and_pause_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let models = root.join(".local/models/turn");
    let mut wake = WakeWord::open(&models, DEFAULT_WAKE_PHRASE).unwrap();
    let mut turn = SmartTurn::open(&models.join("smart-turn-v3.2-cpu.onnx")).unwrap();
    let fixture = |name: &str| pcm(root.join(".local/turn-fixtures").join(name));
    let phrase = fixture("wake-1.wav");

    let positive = wake_event(&mut wake, &phrase, 160).expect("wake phrase should activate");
    assert_eq!(positive.phrase, DEFAULT_WAKE_PHRASE.to_ascii_lowercase());
    wake.reset();
    let irregular = wake_event(&mut wake, &phrase, 257).expect("irregular blocks should activate");
    assert_eq!(positive, irregular);
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("wake-2.wav"), 160).is_some());
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("wake-command.wav"), 160).is_some());
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("other-2.wav"), 160).is_none());

    let complete = turn.predict(&fixture("complete-1.wav")).unwrap();
    let incomplete = turn.predict(&fixture("incomplete-1.wav")).unwrap();
    assert!(complete > SmartTurn::COMPLETE_THRESHOLD);
    assert!(incomplete < SmartTurn::COMPLETE_THRESHOLD);
}

#[test]
#[ignore = "requires Setup-Turn.ps1 and New-TurnFixtures.ps1"]
fn custom_english_wake_phrase_uses_the_selected_keyword() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let models = root.join(".local/models/turn");
    let fixture = |name: &str| pcm(root.join(".local/turn-fixtures").join(name));
    validate_wake_phrase(&models, "  Hey  Mira ").unwrap();
    assert!(validate_wake_phrase(&models, "hey mira / ECHO").is_err());
    let mut wake = WakeWord::open(&models, "Hey Mira").unwrap();
    let clip = fixture("custom-wake-mira.wav");
    let event = wake_event(&mut wake, &clip, 160).expect("Hey Mira should wake");
    assert_eq!(event.phrase, "hey mira");
    wake.reset();
    assert_eq!(Some(event.clone()), wake_event(&mut wake, &clip, 257));
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("custom-wake-command.wav"), 160).is_some());
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("custom-wake-negative.wav"), 160).is_none());
    wake.reset();
    assert!(wake_event(&mut wake, &fixture("custom-wake-atlas.wav"), 160).is_none());
    wake.reset();
    let command = fixture("custom-wake-command.wav");
    assert!(command
        .chunks(160)
        .find_map(|samples| wake.push(samples).unwrap())
        .is_some());
    wake.reset();
    let mut without_wake = fixture("custom-wake-negative.wav");
    without_wake.resize(without_wake.len().div_ceil(160) * 160 + 10_400, 0.0);
    assert!(without_wake
        .chunks(160)
        .all(|samples| wake.push(samples).unwrap().is_none()));
    assert!(command
        .chunks(160)
        .find_map(|samples| wake.push(samples).unwrap())
        .is_some());
    let mut atlas = WakeWord::open(&models, "Hello Atlas").unwrap();
    let alternate = wake_event(&mut atlas, &fixture("custom-wake-atlas.wav"), 160)
        .expect("the new wake phrase should be used");
    assert_eq!(alternate.phrase, "hello atlas");
    println!("Custom wake positive 16 kHz sample positions with 500 ms leading padding: Mira {}, Atlas {}", event.processed_samples, alternate.processed_samples);
}

fn wake_event(wake: &mut WakeWord, waveform: &[f32], block: usize) -> Option<home_turn::WakeMatch> {
    let mut padded = vec![0.0; 8_000];
    padded.extend_from_slice(waveform);
    padded.resize(padded.len() + 8_000, 0.0);
    padded
        .chunks(block)
        .find_map(|samples| wake.push(samples).unwrap())
}

fn pcm(path: PathBuf) -> Vec<f32> {
    let mut wav = hound::WavReader::open(path).unwrap();
    assert_eq!(wav.spec().sample_rate, 16_000);
    assert_eq!(wav.spec().channels, 1);
    wav.samples::<i16>()
        .map(|sample| f32::from(sample.unwrap()) / 32_768.0)
        .collect()
}
