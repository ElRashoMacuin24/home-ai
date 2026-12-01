use std::path::Path;

use anyhow::{Context, Result};
use home_speaker::{
    read_wave, Identifier, DEFAULT_MIN_MARGIN, DEFAULT_MODEL, DEFAULT_THRESHOLD, SAMPLE_RATE,
};

#[test]
#[ignore = "requires Setup-Speaker.ps1 and New-SpeakerFixtures.ps1 -Enroll"]
fn identifies_two_synthetic_voices_on_unseen_phrases_at_800_ms() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixtures = root.join(".local/phase4-fixtures");
    let identifier = Identifier::open(
        &root.join(DEFAULT_MODEL),
        &fixtures.join("profiles.json"),
        DEFAULT_THRESHOLD,
        DEFAULT_MIN_MARGIN,
    )?;
    assert_eq!(identifier.users().collect::<Vec<_>>(), ["alice", "bob"]);
    for user in ["alice", "bob"] {
        for phrase in [
            "wake",
            "wake-command",
            "ask",
            "remember",
            "recall",
            "interruption",
        ] {
            let path = fixtures.join(format!("{user}-{phrase}.wav"));
            let samples = read_wave(&path)?;
            let onset = samples
                .iter()
                .position(|sample| sample.abs() >= 0.004)
                .context("fixture is silent")?;
            let end = samples.len().min(onset + SAMPLE_RATE as usize * 8 / 10);
            let result = identifier.identify(&samples[onset..end])?;
            assert_eq!(
                result.user.as_deref(),
                Some(user),
                "{}: {result:?}",
                path.display()
            );
        }
    }
    assert!(identifier
        .identify(&[0.0; SAMPLE_RATE as usize])?
        .user
        .is_none());
    Ok(())
}
