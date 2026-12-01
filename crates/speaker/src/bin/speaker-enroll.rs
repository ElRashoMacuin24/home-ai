use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
#[command(about = "Enroll a local speaker from two to eight mono 16 kHz WAV recordings")]
struct Options {
    #[arg(long, default_value = home_speaker::DEFAULT_MODEL)]
    model: PathBuf,
    #[arg(long, default_value = home_speaker::DEFAULT_PROFILES)]
    profiles: PathBuf,
    #[arg(long)]
    user: String,
    #[arg(required = true, num_args = 2..=8)]
    clips: Vec<PathBuf>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    home_speaker::enroll(
        &options.model,
        &options.profiles,
        &options.user,
        &options.clips,
    )?;
    println!(
        "Enrolled {} from {} recordings in {}",
        options.user,
        options.clips.len(),
        options.profiles.display()
    );
    Ok(())
}
