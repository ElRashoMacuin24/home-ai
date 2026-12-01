//! Saved agent identities. A profile selects a model and supplies persona text.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const STORE_NAME: &str = "agent-profiles.json";
const STORE_VERSION: u32 = 1;
const MAX_PROFILES: usize = 6;
const MAX_NAME_BYTES: usize = 64;
const MAX_PERSONALITY_BYTES: usize = 2048;
const MAX_MODEL_BYTES: usize = 96;
const MAX_VOICE_PATH_BYTES: usize = 4096;
const MAX_VOICE_GOAL_BYTES: usize = 2048;
const MAX_STORE_BYTES: u64 = 384 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub personality: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_reference: Option<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct Profiles {
    path: PathBuf,
    models: Arc<HashSet<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    profiles: Vec<Profile>,
}

impl Profiles {
    pub(crate) fn beside_settings(
        settings_file: &Path,
        model_ids: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self> {
        ensure!(
            settings_file.file_name().is_some(),
            "Choose a local assistant settings file before saving agent profiles."
        );
        Self::open(&settings_file.with_file_name(STORE_NAME), model_ids)
    }

    pub(crate) fn open(
        path: &Path,
        model_ids: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self> {
        let file = path
            .file_name()
            .context("Choose a local agent profile file.")?;
        ensure!(
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json")),
            "Choose a local JSON file for agent profiles."
        );
        let parent = containing_directory(path);
        fs::create_dir_all(parent).context("Prepare the assistant settings folder.")?;
        let parent = fs::canonicalize(parent).context("Resolve the assistant settings folder.")?;
        let store = Self {
            path: parent.join(file),
            models: Arc::new(
                model_ids
                    .into_iter()
                    .map(|id| id.as_ref().to_owned())
                    .collect(),
            ),
        };
        store.load()?;
        Ok(store)
    }

    pub(crate) fn list(&self) -> Result<Vec<Profile>> {
        let mut profiles = self.load()?.profiles;
        profiles.sort_by_cached_key(|profile| name_key(&profile.name));
        Ok(profiles)
    }

    pub(crate) fn get(&self, name_or_id: &str) -> Result<Option<Profile>> {
        let mut profiles = self.load()?.profiles;
        if let Some(index) = profiles.iter().position(|profile| profile.id == name_or_id) {
            return Ok(Some(profiles.swap_remove(index)));
        }
        let name = name_key(name_or_id);
        Ok(profiles
            .into_iter()
            .find(|profile| name_key(&profile.name) == name))
    }

    pub(crate) fn validate_new(&self, profile: &Profile) -> Result<()> {
        ensure!(
            profile.id.is_empty() && profile.voice_reference.is_none(),
            "A proposed new agent needs a new identity and the default voice."
        );
        let profile = self.normalized_profile(profile.clone())?;
        self.load()?.validate_name_and_capacity(&profile)
    }

    pub(crate) fn save(&self, profile: Profile) -> Result<Profile> {
        let mut profile = self.normalized_profile(profile)?;
        if let Some(reference) = &profile.voice_reference {
            profile.voice_reference = Some(validate_voice_reference(reference)?);
        }
        let _lock = lock_profile_file(&self.path.with_extension("lock"))?;
        let mut manifest = self.load()?;
        manifest.validate_name_and_capacity(&profile)?;
        if profile.id.is_empty() {
            profile.id = Uuid::new_v4().simple().to_string();
            manifest.profiles.push(profile.clone());
        } else {
            let existing = manifest
                .profiles
                .iter_mut()
                .find(|saved| saved.id == profile.id)
                .context("The agent being edited no longer exists.")?;
            *existing = profile.clone();
        }
        self.persist(&manifest)?;
        Ok(profile)
    }

    fn normalized_profile(&self, mut profile: Profile) -> Result<Profile> {
        profile.name = normalized_name(&profile.name)?;
        profile.personality = profile.personality.replace("\r\n", "\n").trim().to_owned();
        validate_fields(&profile)?;
        ensure!(
            self.models.contains(&profile.model_id),
            "Choose a model from the assistant's configured model list."
        );
        Ok(profile)
    }

    fn load(&self) -> Result<Manifest> {
        let file = match open_regular(&self.path, false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Manifest {
                    version: STORE_VERSION,
                    profiles: Vec::new(),
                });
            }
            Err(error) => return Err(error).context("Open the saved agent profiles."),
        };
        let mut data = Vec::new();
        file.take(MAX_STORE_BYTES + 1)
            .read_to_end(&mut data)
            .context("Read the saved agent profiles.")?;
        ensure!(
            data.len() as u64 <= MAX_STORE_BYTES,
            "The saved agent profile file exceeds its size limit."
        );
        let manifest: Manifest =
            serde_json::from_slice(&data).context("Read the agent profile file format.")?;
        ensure!(
            manifest.version == STORE_VERSION && manifest.profiles.len() <= MAX_PROFILES,
            "The saved agent profile format or count is unsupported."
        );
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for profile in &manifest.profiles {
            validate_fields(profile)?;
            ensure!(
                valid_id(&profile.id)
                    && ids.insert(profile.id.as_str())
                    && names.insert(name_key(&profile.name)),
                "The agent profile file contains an invalid or duplicate identity."
            );
        }
        // Preserve profiles whose model was removed from the local catalog.
        // A new selection must use a currently configured model.
        Ok(manifest)
    }

    fn persist(&self, manifest: &Manifest) -> Result<()> {
        let mut draft = NamedTempFile::new_in(containing_directory(&self.path))
            .context("Prepare a temporary agent profile file.")?;
        serde_json::to_writer_pretty(&mut draft, manifest).context("Write agent profiles.")?;
        draft.write_all(b"\n")?;
        draft
            .as_file()
            .sync_all()
            .context("Save agent profile data.")?;
        draft
            .persist(&self.path)
            .map_err(|error| error.error)
            .context("Replace the agent profile file atomically.")?;
        Ok(())
    }
}

impl Manifest {
    fn validate_name_and_capacity(&self, profile: &Profile) -> Result<()> {
        let name = name_key(&profile.name);
        ensure!(
            self.profiles
                .iter()
                .all(|saved| saved.id == profile.id || name_key(&saved.name) != name),
            "An agent with that name already exists."
        );
        ensure!(
            !profile.id.is_empty() || self.profiles.len() < MAX_PROFILES,
            "At most {MAX_PROFILES} custom agents can be saved."
        );
        Ok(())
    }
}

fn containing_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn open_regular(path: &Path, create: bool) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !regular_file(&metadata) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The agent profile file must be a regular file.",
            ));
        }
        Ok(_) => {}
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(create)
        .create(create)
        .truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if regular_file(&file.metadata()?) {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The agent profile file must be a regular file.",
        ))
    }
}

fn regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && !linked_path(metadata)
}

fn linked_path(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}

fn lock_profile_file(path: &Path) -> Result<File> {
    let lock = open_regular(path, true).context("Open the agent profile lock.")?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(TryLockError::WouldBlock) => bail!("Another agent profile save is still running."),
            Err(TryLockError::Error(error)) => {
                return Err(error).context("Lock the agent profiles while saving.")
            }
        }
    }
}

fn normalized_name(name: &str) -> Result<String> {
    ensure!(
        name.len() <= MAX_NAME_BYTES
            && name
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '\'' | '’'))
            && name.chars().any(char::is_alphanumeric),
        "Use a short agent name containing letters, numbers, spaces, hyphens or apostrophes."
    );
    Ok(name.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('’', "'")
        .to_lowercase()
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_fields(profile: &Profile) -> Result<()> {
    ensure!(
        normalized_name(&profile.name)? == profile.name
            && (profile.id.is_empty() || valid_id(&profile.id)),
        "The agent profile identity is invalid."
    );
    ensure!(
        !profile.personality.is_empty()
            && profile.personality.len() <= MAX_PERSONALITY_BYTES
            && profile
                .personality
                .chars()
                .all(|ch| ch == '\n' || visible_text(ch)),
        "Write a personality description of up to {MAX_PERSONALITY_BYTES} bytes."
    );
    ensure!(
        (1..=MAX_MODEL_BYTES).contains(&profile.model_id.len())
            && profile
                .model_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "Choose an agent model with a valid model identifier."
    );
    if let Some(reference) = &profile.voice_reference {
        validate_voice_path_syntax(reference)?;
    }
    Ok(())
}

pub(crate) fn validate_voice_reference(path: &Path) -> Result<PathBuf> {
    validate_voice_path_syntax(path)?;
    require_local_voice_drive(path)?;
    check_voice_file_components(path)?;
    let canonical = fs::canonicalize(path).context("Resolve the agent's local WAV file.")?;
    validate_voice_path_syntax(&canonical)?;
    require_local_voice_drive(&canonical)?;
    check_voice_file_components(&canonical)?;
    home_tts::inspect_reference_audio(&canonical)?;
    Ok(canonical)
}

fn validate_voice_path_syntax(path: &Path) -> Result<()> {
    let text = path
        .to_str()
        .context("Choose an absolute local WAV file.")?;
    ensure!(
        text.len() <= MAX_VOICE_PATH_BYTES
            && text.chars().all(visible_text)
            && path.is_absolute()
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
            && path.components().all(|part| match part {
                Component::Prefix(_) | Component::RootDir => true,
                Component::Normal(name) => local_component(name),
                Component::CurDir | Component::ParentDir => false,
            }),
        "Choose an absolute local WAV file."
    );
    #[cfg(windows)]
    voice_disk_letter(path)?;
    #[cfg(not(windows))]
    ensure!(
        !text.starts_with("//"),
        "Choose a WAV file on a local disk."
    );
    Ok(())
}

#[cfg(windows)]
fn local_component(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if name.ends_with([' ', '.']) || name.contains([':', '<', '>', '|', '?', '*', '"', '/', '\\']) {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[cfg(not(windows))]
fn local_component(_: &std::ffi::OsStr) -> bool {
    true
}

#[cfg(windows)]
fn voice_disk_letter(path: &Path) -> Result<u8> {
    use std::path::Prefix;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        bail!("Choose a WAV file on a local disk.");
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Ok(letter),
        _ => bail!("Choose a WAV file on a local disk."),
    }
}

#[cfg(windows)]
fn require_local_voice_drive(path: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = [
        u16::from(voice_disk_letter(path)?),
        b':' as u16,
        b'\\' as u16,
        0,
    ];
    // GetDriveTypeW receives a terminated disk root; it does not open the
    // user-supplied WAV. Reject network drives before looking up any path.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    ensure!(
        matches!(kind, 2 | 3 | 5 | 6),
        "Choose a WAV file on a local disk."
    );
    Ok(())
}

#[cfg(not(windows))]
fn require_local_voice_drive(_: &Path) -> Result<()> {
    Ok(())
}

fn check_voice_file_components(path: &Path) -> Result<()> {
    let ancestors: Vec<_> = path
        .ancestors()
        .filter(|ancestor| ancestor.has_root())
        .collect();
    // Walk from the drive root so a junction or link is rejected before
    // looking at any file or directory below it.
    for component in ancestors.into_iter().rev() {
        let metadata =
            fs::symlink_metadata(component).context("Read the agent's local WAV path.")?;
        ensure!(
            !linked_path(&metadata)
                && if component == path {
                    metadata.is_file()
                } else {
                    metadata.is_dir()
                },
            "Choose a regular WAV on a local path without links or junctions."
        );
    }
    Ok(())
}

fn visible_text(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum VoiceCommand<'a> {
    Use(&'a str),
    DefaultAssistant,
    MakeManager(&'a str),
    Add(&'a str),
    AddAll,
    Remove(&'a str),
    Clear,
    List,
    ManagerChooses(&'a str),
}

pub(crate) fn parse_voice(text: &str) -> Option<VoiceCommand<'_>> {
    let text = text.trim().trim_end_matches(['.', '!', '?']).trim_end();
    let text = strip_prefix(text, "please ").unwrap_or(text);
    if text.eq_ignore_ascii_case("list agents") {
        return Some(VoiceCommand::List);
    }
    if [
        "add all agents to the project",
        "add all agents to the projec",
        "add all agents",
        "include every agent",
    ]
    .iter()
    .any(|phrase| text.eq_ignore_ascii_case(phrase))
    {
        return Some(VoiceCommand::AddAll);
    }
    if text.eq_ignore_ascii_case("clear project agents") {
        return Some(VoiceCommand::Clear);
    }
    if text.eq_ignore_ascii_case("use default assistant")
        || text.eq_ignore_ascii_case("use the default assistant")
    {
        return Some(VoiceCommand::DefaultAssistant);
    }
    if let Some(goal) = [
        "let the project manager choose agents for ",
        "let the manager pick the team for ",
    ]
    .into_iter()
    .find_map(|prefix| strip_prefix(text, prefix))
    {
        let goal = goal.trim();
        return (!goal.is_empty()
            && goal.len() <= MAX_VOICE_GOAL_BYTES
            && goal.chars().all(visible_text))
        .then_some(VoiceCommand::ManagerChooses(goal));
    }
    // The live recognizer sometimes splits "agent" into "age and".
    if let Some(name) = ["use agent ", "use age and ", "switch assistant to "]
        .into_iter()
        .find_map(|prefix| strip_prefix(text, prefix))
    {
        return voice_name(name).map(VoiceCommand::Use);
    }
    if let Some(name) = ["make agent ", "make age and ", "make "]
        .into_iter()
        .find_map(|prefix| strip_prefix(text, prefix))
    {
        return [" the project manager", " project manager"]
            .into_iter()
            .find_map(|end| strip_suffix(name, end))
            .and_then(voice_name)
            .map(VoiceCommand::MakeManager);
    }
    if let Some(name) = ["add agent ", "add age and "]
        .into_iter()
        .find_map(|prefix| strip_prefix(text, prefix))
    {
        return strip_suffix(name, " to the project")
            .and_then(voice_name)
            .map(VoiceCommand::Add);
    }
    if let Some(name) = strip_prefix(text, "remove agent ") {
        return strip_suffix(name, " from the project")
            .and_then(voice_name)
            .map(VoiceCommand::Remove);
    }
    None
}

fn voice_name(name: &str) -> Option<&str> {
    let name = name.trim();
    normalized_name(name).ok().map(|_| name)
}

fn strip_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (first, remainder) = text.split_at_checked(prefix.len())?;
    first.eq_ignore_ascii_case(prefix).then_some(remainder)
}

fn strip_suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let (first, remainder) = text.split_at_checked(text.len().checked_sub(suffix.len())?)?;
    remainder.eq_ignore_ascii_case(suffix).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> Profile {
        Profile {
            id: String::new(),
            name: name.into(),
            personality: "Thoughtful and concise.".into(),
            model_id: "qwen-fast".into(),
            voice_reference: None,
        }
    }

    #[test]
    fn saves_and_reloads_profiles_by_name_or_stable_id() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let settings = temp
            .path()
            .join("private-settings")
            .join("assistant-settings.json");
        let store = Profiles::beside_settings(&settings, ["qwen-fast", "inkling"])?;
        let store_file = settings.with_file_name(STORE_NAME);
        assert!(!store_file.exists());
        let proposed = profile("  Nova   Prime ");
        store.validate_new(&proposed)?;
        assert!(!store_file.exists());
        let saved = store.save(proposed)?;
        assert_eq!(saved.name, "Nova Prime");
        assert!(valid_id(&saved.id));
        let from_disk = Profiles::beside_settings(&settings, ["qwen-fast", "inkling"])?;
        assert_eq!(from_disk.get("NOVA  PRIME")?.as_ref(), Some(&saved));
        let mut edit = saved.clone();
        edit.name = "Nova".into();
        edit.personality = "Clear and analytical.".into();
        edit.model_id = "inkling".into();
        assert_eq!(store.save(edit.clone())?, edit);
        assert_eq!(from_disk.get(&saved.id)?.as_ref(), Some(&edit));
        assert_eq!(from_disk.get("Nova Prime")?, None);
        assert_eq!(from_disk.list()?, vec![edit.clone()]);
        let after_catalog_change = Profiles::beside_settings(&settings, ["qwen-fast"])?;
        assert_eq!(after_catalog_change.get("Nova")?, Some(edit));
        assert!(!settings.exists());
        Ok(())
    }

    #[test]
    fn accepts_preexisting_profiles_without_a_custom_voice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let old_store = br#"{
            "version": 1,
            "profiles": [{
                "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "name": "Nova",
                "personality": "Considerate.",
                "model_id": "qwen-fast"
            }]
        }"#;
        fs::write(&path, old_store)?;
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let saved = store.get("Nova")?.context("saved profile")?;
        assert_eq!(saved.voice_reference, None);
        assert!(serde_json::to_value(saved)?
            .get("voice_reference")
            .is_none());
        Ok(())
    }

    #[test]
    fn persists_a_valid_local_wav_and_revalidates_it_at_use() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let wave = temp.path().join("Nova sample.wav");
        let mut writer = hound::WavWriter::create(
            &wave,
            hound::WavSpec {
                channels: 1,
                sample_rate: 8_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?;
        for i in 0..8_000 {
            writer.write_sample(if i % 8 < 4 { 1200_i16 } else { -1200_i16 })?;
        }
        writer.finalize()?;
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let mut proposed = profile("Nova");
        proposed.voice_reference = Some(wave.clone());
        assert!(store.validate_new(&proposed).is_err());
        let saved = store.save(proposed)?;
        let canonical = fs::canonicalize(&wave)?;
        assert_eq!(saved.voice_reference.as_deref(), Some(canonical.as_path()));
        assert_eq!(validate_voice_reference(&canonical)?, canonical);
        assert_eq!(store.get("Nova")?, Some(saved.clone()));

        fs::remove_file(&wave)?;
        assert_eq!(store.get("Nova")?, Some(saved.clone()));
        assert!(validate_voice_reference(&canonical).is_err());
        assert!(store.save(saved.clone()).is_err());
        let mut reset = saved;
        reset.voice_reference = None;
        assert_eq!(store.save(reset.clone())?, reset);
        Ok(())
    }

    #[test]
    fn rejects_invalid_wave_data_without_overwriting_a_profile() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let wave = temp.path().join("invalid.wav");
        fs::write(&wave, b"this is not audio")?;
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let mut saved = store.save(profile("Nova"))?;
        let before = fs::read(&path)?;
        saved.voice_reference = Some(wave);
        assert!(store.save(saved).is_err());
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_network_device_and_relative_voice_paths_before_file_access() {
        for invalid in [
            r"\\server\share\reference.wav",
            r"\\?\UNC\server\share\reference.wav",
            r"\\.\C:\reference.wav",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\reference.wav",
            r"C:\audio\..\reference.wav",
            r"C:\audio\NUL.wav",
            r"C:\audio\COM¹.wav",
            r"C:\audio\other.wav:reference.wav",
            r"C:reference.wav",
            r"\audio\reference.wav",
            r"reference.wav",
            r"https://example.com/reference.wav",
        ] {
            assert!(
                validate_voice_path_syntax(Path::new(invalid)).is_err(),
                "{invalid}"
            );
        }
        assert!(validate_voice_path_syntax(Path::new(r"C:\audio\reference.wav")).is_ok());
        assert!(validate_voice_path_syntax(Path::new(r"\\?\C:\audio\reference.wav")).is_ok());
    }

    #[test]
    fn rejects_bad_and_duplicate_proposals_without_replacing_the_saved_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let saved = store.save(profile("O’Neil"))?;
        let before = fs::read(&path)?;
        assert!(store.validate_new(&saved).is_err());
        assert!(store.validate_new(&profile("o'neil")).is_err());
        assert!(store.save(profile("O'NEIL")).is_err());
        assert!(store.save(profile("../Other Project")).is_err());
        let mut unknown = profile("Nova");
        unknown.model_id = "unconfigured-model".into();
        assert!(store.validate_new(&unknown).is_err());
        let mut bad_personality = profile("Nova");
        bad_personality.personality = "normal text\u{202e}hidden".into();
        assert!(store.save(bad_personality).is_err());
        let mut stale = profile("Nova");
        stale.id = "a".repeat(32);
        assert!(store.save(stale).is_err());
        assert_eq!(fs::read(path)?, before);
        assert_eq!(store.list()?, vec![saved]);
        Ok(())
    }

    #[test]
    fn independent_handles_serialize_writes_and_enforce_the_project_roster_capacity() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let writers: Vec<_> = (0..MAX_PROFILES)
            .map(|_| Profiles::open(&path, ["qwen-fast"]))
            .collect::<Result<_>>()?;
        let jobs: Vec<_> = writers
            .into_iter()
            .enumerate()
            .map(|(index, writer)| {
                thread::spawn(move || writer.save(profile(&format!("Agent {index}"))))
            })
            .collect();
        for job in jobs {
            job.join().unwrap()?;
        }
        let profiles = store.list()?;
        assert_eq!(profiles.len(), MAX_PROFILES);
        assert_eq!(
            profiles
                .iter()
                .map(|profile| &profile.id)
                .collect::<HashSet<_>>()
                .len(),
            MAX_PROFILES
        );
        assert!(store.validate_new(&profile("Overflow")).is_err());
        assert!(store.save(profile("Overflow")).is_err());
        let mut edited = profiles[0].clone();
        edited.personality = "Still editable at capacity.".into();
        assert_eq!(store.save(edited.clone())?, edited);
        Ok(())
    }

    #[test]
    fn never_overwrites_an_unrecognized_profile_manifest() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join(STORE_NAME);
        let store = Profiles::open(&path, ["qwen-fast"])?;
        let future_format = br#"{"version":90,"profiles":[]}"#;
        fs::write(&path, future_format)?;
        assert!(Profiles::open(&path, ["qwen-fast"]).is_err());
        assert!(store.save(profile("Nova")).is_err());
        assert_eq!(fs::read(path)?, future_format);
        Ok(())
    }

    #[test]
    fn parses_anchored_voice_roster_commands_with_named_targets() {
        assert_eq!(
            parse_voice("Use agent Nova Prime."),
            Some(VoiceCommand::Use("Nova Prime"))
        );
        assert_eq!(
            parse_voice("Please use age and number one"),
            Some(VoiceCommand::Use("number one"))
        );
        assert_eq!(
            parse_voice("Add all agents to the projec"),
            Some(VoiceCommand::AddAll)
        );
        assert_eq!(
            parse_voice("use the default assistant"),
            Some(VoiceCommand::DefaultAssistant)
        );
        assert_eq!(
            parse_voice("Make agent O’Neil project manager"),
            Some(VoiceCommand::MakeManager("O’Neil"))
        );
        assert_eq!(
            parse_voice("make agent Nova the project manager"),
            Some(VoiceCommand::MakeManager("Nova"))
        );
        assert_eq!(
            parse_voice("Add agent Nova to the project"),
            Some(VoiceCommand::Add("Nova"))
        );
        assert_eq!(
            parse_voice("Add agent All to the project"),
            Some(VoiceCommand::Add("All"))
        );
        assert_eq!(
            parse_voice("ADD ALL AGENTS TO THE PROJECT!"),
            Some(VoiceCommand::AddAll)
        );
        assert_eq!(
            parse_voice("Remove agent Nova from the project"),
            Some(VoiceCommand::Remove("Nova"))
        );
        assert_eq!(
            parse_voice("Clear project agents"),
            Some(VoiceCommand::Clear)
        );
        assert_eq!(parse_voice("please list agents"), Some(VoiceCommand::List));
        assert_eq!(
            parse_voice(
                "Let the project manager choose agents for investigating the Cargo failure."
            ),
            Some(VoiceCommand::ManagerChooses(
                "investigating the Cargo failure"
            ))
        );
        for invalid in [
            "Should I use agent Nova?",
            "Use agents",
            "Use agent ../Nova",
            "Use agent",
            "Make agent Nova",
            "Add agent Nova",
            "Add all agents to the project and delete the files",
            "Remove agent Nova from the records",
            "Let the project manager choose agents for",
            "Clear project agents after I leave",
            "Create agent Nova",
        ] {
            assert_eq!(parse_voice(invalid), None, "{invalid}");
        }
    }
}
