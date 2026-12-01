//! Small, deterministic desktop controls for explicit assistant commands.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use url::{Host, Url};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum App {
    Calculator,
    Notepad,
    FileExplorer,
    Settings,
    Edge,
    Chrome,
}

impl App {
    fn name(self) -> &'static str {
        match self {
            Self::Calculator => "Calculator",
            Self::Notepad => "Notepad",
            Self::FileExplorer => "File Explorer",
            Self::Settings => "Settings",
            Self::Edge => "Microsoft Edge",
            Self::Chrome => "Google Chrome",
        }
    }

    #[cfg(windows)]
    fn target(self) -> &'static str {
        match self {
            Self::Calculator => "calc.exe",
            Self::Notepad => "notepad.exe",
            Self::FileExplorer => "explorer.exe",
            Self::Settings => "ms-settings:",
            Self::Edge => "msedge.exe",
            Self::Chrome => unreachable!("Chrome uses its own executable launcher"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    Open(App),
    Navigate(Url),
    InvalidAddress,
    VolumeUp,
    VolumeDown,
    ToggleMute,
    PlayPause,
    Minimize,
    Help,
    UnknownApp,
}

#[derive(Clone, Copy)]
pub(crate) enum Access {
    Live,
    Preview,
    Disabled,
}

const HELP: &str = "Try open Calculator, open Notepad, open File Explorer, open Settings, or open Edge. Say open Chrome, or go to example dot com to open a website in Chrome. You can also say volume up, volume down, toggle volume mute, play or pause media, or minimize the active window.";

pub(crate) fn parse(text: &str) -> Option<Action> {
    let original = text.trim();
    let lower = original.to_ascii_lowercase();
    let mut text = lower.as_str();
    for prefix in ["please ", "can you ", "please "] {
        text = text.strip_prefix(prefix).unwrap_or(text);
    }
    let original = &original[lower.len() - text.len()..];
    let sentence = text.trim_end_matches(['.', '?', '!']).trim_end();
    let (text, original) = if let Some(politeness) = sentence.strip_suffix(" please") {
        (politeness, &original[..politeness.len()])
    } else {
        (text, original)
    };
    let exact = text.trim_end_matches(['.', '?', '!']).trim_end();

    if let Some(address) = navigation_destination(text) {
        // Ordinary conversation such as “go to the store” is not a browser action.
        if looks_like_address(address) {
            return Some(navigate(&original[text.len() - address.len()..]));
        }
        return None;
    }

    Some(match exact {
        "what apps can you open" | "computer controls" | "list apps" => Action::Help,
        "volume up" | "turn up the volume" | "increase volume" => Action::VolumeUp,
        "volume down" | "turn down the volume" | "decrease volume" => Action::VolumeDown,
        "toggle mute" | "toggle volume mute" => Action::ToggleMute,
        "play or pause media" | "toggle media playback" | "play pause" => Action::PlayPause,
        "minimize the active window" | "minimize this window" => Action::Minimize,
        _ => {
            let target = text
                .strip_prefix("open up ")
                .or_else(|| text.strip_prefix("open "))
                .or_else(|| text.strip_prefix("launch "))?;
            let target = target.strip_prefix("the ").unwrap_or(target);
            if let Some((app, request)) = target.split_once(" and ") {
                if is_chrome(app) {
                    if let Some(address) = navigation_destination(request) {
                        return Some(navigate(&original[text.len() - address.len()..]));
                    }
                }
            }
            Action::Open(match target.trim_end_matches(['.', '?', '!']).trim_end() {
                "calculator" | "calc" => App::Calculator,
                "notepad" | "note pad" => App::Notepad,
                "file explorer" | "explorer" => App::FileExplorer,
                "settings" | "windows settings" => App::Settings,
                "edge" | "microsoft edge" | "browser" | "web browser" => App::Edge,
                name if is_chrome(name) => App::Chrome,
                _ => return Some(Action::UnknownApp),
            })
        }
    })
}

fn is_chrome(name: &str) -> bool {
    matches!(
        name,
        "chrome" | "google chrome" | "chrome browser" | "google chrome browser"
    )
}

fn navigation_destination(text: &str) -> Option<&str> {
    ["go to ", "navigate to ", "visit "]
        .into_iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .map(|address| address.strip_prefix("the website ").unwrap_or(address))
}

fn looks_like_address(address: &str) -> bool {
    address.contains("://")
        || address.contains(" dot ")
        || address.contains(" period ")
        || address.starts_with("http colon slash slash ")
        || address.starts_with("https colon slash slash ")
        || address.starts_with("localhost")
        || address.starts_with('[')
        || (!address.contains(char::is_whitespace)
            && address.trim_end_matches(['.', '?', '!']).contains('.'))
}

fn navigate(address: &str) -> Action {
    web_url(address).map_or(Action::InvalidAddress, Action::Navigate)
}

fn web_url(address: &str) -> Option<Url> {
    let address = address.trim();
    if address.is_empty()
        || address.len() > 2048
        || address
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | '"' | '<' | '>'))
    {
        return None;
    }
    let address = spoken_address(address)?;
    let explicit_scheme = address
        .split_once("://")
        .filter(|(prefix, _)| !prefix.contains(['/', '?', '#']));
    let authority = explicit_scheme.map_or(address.as_str(), |(_, address)| address);
    let host_port = authority.split(['/', '?', '#']).next()?;
    if host_port.is_empty() || host_port.contains('@') {
        return None;
    }
    let allow_single_label = explicit_scheme.is_some();
    let address = if allow_single_label {
        address
    } else {
        format!("https://{address}")
    };
    let url = Url::parse(&address).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    match url.host()? {
        Host::Domain(host)
            if allow_single_label
                || host == "localhost"
                || host.trim_end_matches('.').contains('.') => {}
        Host::Ipv4(_) | Host::Ipv6(_) => {}
        Host::Domain(_) => return None,
    }
    Some(url)
}

fn spoken_address(address: &str) -> Option<String> {
    if !address.contains(char::is_whitespace) {
        return Some(address.into());
    }
    let mut result = String::with_capacity(address.len());
    let mut previous_text = false;
    for token in address.trim_end_matches(['.', '?', '!']).split_whitespace() {
        let separator = match token.to_ascii_lowercase().as_str() {
            "dot" | "period" => '.',
            "slash" => '/',
            "colon" => ':',
            "dash" | "hyphen" => '-',
            "underscore" => '_',
            _ if previous_text => return None,
            _ => {
                result.push_str(token);
                previous_text = true;
                continue;
            }
        };
        result.push(separator);
        previous_text = false;
    }
    Some(result)
}

impl Action {
    pub(crate) fn requires_internet(&self) -> bool {
        matches!(
            self,
            Self::Open(App::Chrome | App::Edge) | Self::Navigate(_)
        )
    }

    pub(crate) fn approval_instruction(&self) -> Option<String> {
        match self {
            Self::Help | Self::UnknownApp | Self::InvalidAddress => None,
            Self::Open(app) => Some(format!("Open {} on this PC", app.name())),
            Self::Navigate(url) => Some(format!("Open in Google Chrome: {url}")),
            other => Some(other.label().into()),
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Open(app) => app.name(),
            Self::Navigate(_) | Self::InvalidAddress => "Open website in Chrome",
            Self::VolumeUp => "Volume up",
            Self::VolumeDown => "Volume down",
            Self::ToggleMute => "Toggle mute",
            Self::PlayPause => "Play or pause",
            Self::Minimize => "Minimize window",
            Self::Help | Self::UnknownApp => "Computer controls",
        }
    }

    fn reply(&self) -> String {
        match self {
            Self::Open(app) => format!("Opening {}.", app.name()),
            Self::Navigate(url) => format!(
                "Opening {} in Google Chrome.",
                url.host_str().unwrap_or("the website")
            ),
            Self::InvalidAddress => "Please give me a web address, like example dot com.".into(),
            Self::VolumeUp => "Volume up.".into(),
            Self::VolumeDown => "Volume down.".into(),
            Self::ToggleMute => "Toggled volume mute.".into(),
            Self::PlayPause => "Sent play or pause.".into(),
            Self::Minimize => "Minimized the active window.".into(),
            Self::Help | Self::UnknownApp => HELP.into(),
        }
    }

    pub(crate) fn run(self, access: Access) -> Result<Value> {
        let (status, speech) = match (&self, access) {
            (Self::Help | Self::UnknownApp, _) => ("available", self.reply()),
            (Self::InvalidAddress, _) => ("invalid_address", self.reply()),
            (_, Access::Disabled) => (
                "disabled",
                "Computer controls are disabled for this session.".into(),
            ),
            (Self::Navigate(url), Access::Preview) => (
                "preview",
                format!(
                    "I would open {} in Google Chrome.",
                    url.host_str().unwrap_or("the website")
                ),
            ),
            (_, Access::Preview) => (
                "preview",
                format!("In a live session, I would use {}.", self.label()),
            ),
            (_, Access::Live) => {
                if self.requires_internet() {
                    crate::internet::permit()?;
                }
                execute(&self)?;
                ("executed", self.reply())
            }
        };
        let mut receipt = json!({"action":self.label(), "status":status, "summary":speech});
        if let Self::Navigate(url) = self {
            receipt["url"] = json!(url.as_str());
        }
        Ok(receipt)
    }
}

pub(crate) async fn run_manual(command: String) -> Result<()> {
    let action = parse(&command).context("say “computer controls” to list supported actions")?;
    let result = tokio::task::spawn_blocking(move || action.run(Access::Live)).await??;
    crate::print_json(&result)
}

#[cfg(not(windows))]
fn execute(_action: &Action) -> Result<()> {
    anyhow::bail!("desktop controls require a local Windows session")
}

#[cfg(windows)]
fn execute(action: &Action) -> Result<()> {
    use windows::*;
    match action {
        Action::Open(App::Chrome) => launch_chrome(None),
        Action::Open(app) => open(app.target()),
        Action::Navigate(url) => launch_chrome(Some(url)),
        Action::VolumeUp => press(0xAF),
        Action::VolumeDown => press(0xAE),
        Action::ToggleMute => press(0xAD),
        Action::PlayPause => press(0xB3),
        Action::Minimize => minimize(),
        Action::Help | Action::UnknownApp | Action::InvalidAddress => {
            unreachable!("informational actions have no side effects")
        }
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{ensure, Context, Result};
    use std::{ffi::c_void, path::PathBuf, process::Command, ptr::null};
    use url::Url;

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyInput {
        key: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        x: i32,
        y: i32,
        data: u32,
        flags: u32,
        time: u32,
        extra: usize,
    }

    #[repr(C)]
    union InputValue {
        key: KeyInput,
        mouse: MouseInput,
    }

    #[repr(C)]
    struct Input {
        kind: u32,
        value: InputValue,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            owner: Handle,
            verb: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> Handle;
    }

    #[link(name = "user32")]
    extern "system" {
        fn SendInput(count: u32, input: *const Input, bytes: i32) -> u32;
        fn GetForegroundWindow() -> Handle;
        fn ShowWindowAsync(window: Handle, command: i32) -> i32;
    }

    pub(super) fn open(target: &str) -> Result<()> {
        let mut target: Vec<u16> = target.encode_utf16().collect();
        target.push(0);
        // Only the compiled app table supplies this path. No shell interprets user text.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                null(),
                target.as_ptr(),
                null(),
                null(),
                1,
            )
        } as isize;
        ensure!(
            result > 32,
            "Windows could not open the application (shell code {result})"
        );
        Ok(())
    }

    pub(super) fn launch_chrome(destination: Option<&Url>) -> Result<()> {
        chrome_command(destination)?
            .spawn()
            .context("Windows could not start Google Chrome")?;
        Ok(())
    }

    pub(super) fn chrome_command(destination: Option<&Url>) -> Result<Command> {
        let exe = [
            "ProgramW6432",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "LOCALAPPDATA",
        ]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| root.join(r"Google\Chrome\Application\chrome.exe"))
        .find(|path| path.is_file())
        .context("Google Chrome was not found in its usual Windows installation folders")?;
        let mut command = Command::new(exe);
        if let Some(url) = destination {
            // The validated web address is one literal argument to Chrome.
            command.arg(url.as_str());
        }
        Ok(command)
    }

    pub(super) fn press(key: u16) -> Result<()> {
        let input = |flags| Input {
            kind: 1,
            value: InputValue {
                key: KeyInput {
                    key,
                    scan: 0,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        };
        let events = [input(0), input(2)];
        let size = std::mem::size_of::<Input>() as i32;
        let sent = unsafe { SendInput(2, events.as_ptr(), size) };
        if sent == 1 {
            // Release a key that was accepted before Windows refused its pair.
            let _ = unsafe { SendInput(1, &events[1], size) };
        }
        ensure!(sent == 2, "Windows did not accept the media key");
        Ok(())
    }

    pub(super) fn minimize() -> Result<()> {
        let window = unsafe { GetForegroundWindow() };
        ensure!(!window.is_null(), "there is no active window to minimize");
        ensure!(
            unsafe { ShowWindowAsync(window, 6) } != 0,
            "Windows did not accept minimize"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_desktop_commands_do_not_take_arguments_or_collide_with_timers() -> Result<()> {
        assert_eq!(
            parse("Please open Calculator!"),
            Some(Action::Open(App::Calculator))
        );
        assert_eq!(
            parse("Can you open the browser?"),
            Some(Action::Open(App::Edge))
        );
        assert_eq!(parse("open Notepad and run this"), Some(Action::UnknownApp));
        assert_eq!(
            parse("open notepad.exe C:\\test.txt"),
            Some(Action::UnknownApp)
        );
        assert_eq!(parse("start a five minute timer"), None);
        assert_eq!(
            Action::Open(App::Notepad).run(Access::Preview)?["status"],
            "preview"
        );
        assert_eq!(
            Action::VolumeUp.run(Access::Disabled)?["status"],
            "disabled"
        );
        Ok(())
    }

    #[test]
    fn chrome_commands_choose_browser_and_keep_the_destination_intact() {
        assert_eq!(parse("Open Chrome"), Some(Action::Open(App::Chrome)));
        assert_eq!(parse("Could you explain Chrome browser settings?"), None);
        assert_eq!(parse("go to the store"), None);
        for (request, expected) in [
            ("Go to example dot com.", "https://example.com/"),
            (
                "Can you open Google Chrome and go to https://example.com/CaseSensitive?Foo=Bar please?",
                "https://example.com/CaseSensitive?Foo=Bar",
            ),
            (
                "Please launch Chrome and navigate to HTTP colon slash slash localhost colon 8080 slash Example",
                "http://localhost:8080/Example",
            ),
            (
                "go to example.com/Forward?next=https://other.test/A",
                "https://example.com/Forward?next=https://other.test/A",
            ),
        ] {
            assert_eq!(parse(request), Some(Action::Navigate(Url::parse(expected).unwrap())));
        }
    }

    #[test]
    fn browser_rejects_other_protocols_credentials_and_extra_arguments() {
        for destination in [
            "file:///C:/app.ini",
            "javascript:alert(1)",
            "https://secret@example.com",
            "https://@example.com",
            "https:///example.com",
            "https://example.com --guest",
            "example.com\\path",
            "example.com/\" --guest",
        ] {
            let request = format!("open Chrome and go to {destination}");
            assert_eq!(parse(&request), Some(Action::InvalidAddress));
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires installed Chrome and a loopback listener"]
    fn chrome_navigates_to_loopback_in_an_isolated_profile() -> Result<()> {
        use std::{
            ffi::OsString,
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            process::Child,
            thread::sleep,
            time::{Duration, Instant},
        };

        struct OwnedChrome(Child);
        impl Drop for OwnedChrome {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let profile = tempfile::Builder::new()
            .prefix("home-ai-chrome-")
            .tempdir()?;
        let mut profile_arg = OsString::from("--user-data-dir=");
        profile_arg.push(profile.path());
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = format!(
            "http://{}/ChromeSmoke?value=KeepCase",
            listener.local_addr()?
        );
        let Some(Action::Navigate(url)) = parse(&format!("open Chrome and go to {address}")) else {
            anyhow::bail!("Chrome smoke-test address failed to parse");
        };
        let mut chrome = OwnedChrome(
            windows::chrome_command(Some(&url))?
                .arg(profile_arg)
                .args([
                    "--headless=new",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--no-proxy-server",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-sync",
                    "--disable-extensions",
                    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
                ])
                .spawn()?,
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(status) = chrome.0.try_wait()? {
                anyhow::bail!("Chrome exited early during loopback navigation ({status})");
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).is_ok()
                        && line == "GET /ChromeSmoke?value=KeepCase HTTP/1.1\r\n"
                    {
                        stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                        )?;
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("Chrome did not request the expected local path before the deadline")
    }
}
