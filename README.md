# Home AI

Home AI is a local-first voice assistant and coding workspace. Talk to it at your PC or from a Raspberry Pi in another room. It can carry a reply between rooms, remember a fact for one person or the household, and pause when you speak over it. The native display shows the conversation, voice state, and work awaiting approval. See [STATUS.md](STATUS.md) for measured results and limits.

## Coding with the swarm

| Task | What Home AI provides |
| --- | --- |
| Set up a workspace | Select, trust, lock, and revoke a project from the display or by voice. |
| Explore the project | Browse numbered source files, search for literal text, and approve file reads. Root `AGENTS.md` provides project conventions for edit proposals. |
| Plan and review | Assign a manager and specialists from different local models. Follow their progress, cancel the job, or read its report. |
| Edit and recover | Review a single diff across a batch of files. The assistant checks the original contents again before applying it and rolls back partial writes. Review an inverse diff to undo the latest uncommitted batch of changes to existing files. |
| Test and repair | Review isolated Cargo or Python test commands. A failed Cargo test can lead to a proposed fix and a separately approved rerun. |
| Publish | Review a local commit, a new GitHub feature branch, and a draft pull request. Review the final diff and checks before marking the PR ready and before merging. Each step has its own voice approval. |

### Why use it

- Work hands-free. Start a job, review it on screen, and approve specific actions by voice while continuing a conversation.
- Keep source review and inference on the PC. The swarm sends source to local model endpoints, runs supported tests without network access, and shows the destination before publishing.
- Pick a model for each role. A fast local model can handle conversation while the manager and specialists work on a longer task.
- Use the same assistant around the house. Room satellites relay audio to the core, and the Windows display shows the current work and reviews.

The project workflow supports bounded source edits, isolated Rust and Python tests, and GitHub draft publishing. The approval state and active swarm live in the running assistant session.

## Open Home AI

On Windows, search **Home AI** in Start or open `target/release/Home AI.exe` after installing from source. With the Rust and Windows build prerequisites below, the installer can set up the project and create the launcher in one command.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\Install-HomeAI.ps1 -Setup
```

The launcher honors `config/local.json`, reuses the installed models and preferences, and records startup errors in `.local/assistant-launch/launcher.log`.

### Linux and the AMD AI Halo

Extract the release source or clone the repository. Install stable Rust, a C/C++ compiler, `pkg-config`, Python 3, and the ALSA development library. Use a local `llama-server` build for Vulkan or ROCm and select the GGUF files to use. The installer builds a Linux x86-64 release and installs it in a user-local directory.

```bash
bash scripts/Install-Linux.sh --build --fetch-voice-models \
  --llama-server /path/to/llama-server --fast-model /path/to/fast.gguf \
  --deep-model /path/to/deep.gguf
```

Open **Home AI** from the app menu. Use `~/.local/bin/home-ai probe` to check audio, or `~/.local/bin/home-ai voice --headless` to run without a window. Use `--models /path/to/models --fetch-voice-models` during installation to reuse a compatible speech-model directory and fetch the native Piper companion only. The deep GGUF is optional. The launcher can also use a compatible model server already running on loopback. Install the ALSA runtime library on a minimal system and use a working Wayland or X11 session for the window.

Start with a Vulkan `llama-server` build on Strix Halo. Run `llama-server --list-devices` to confirm it sees the AMD GPU. A ROCm build uses the same installer inputs when the Halo’s GPU, Linux distribution, and kernel meet AMD’s support requirements. [llama.cpp Linux builds](https://github.com/ggml-org/llama.cpp/releases) · [AMD ROCm compatibility](https://rocm.docs.amd.com/projects/radeon-ryzen/en/latest/)

Linux supports local speech, custom voices, model routing, and the room core and satellite. Windows desktop actions, the native trusted-folder approval workflow, and isolated project test execution still require Windows.

## Run on the Windows RTX 5090

Install the stable `x86_64-pc-windows-msvc` Rust toolchain with `rustfmt` and `clippy`, and the Visual Studio C++ build tools with a Windows SDK. The pinned inference release uses CUDA 13.5. `nvidia-smi` shows the CUDA version supported by your driver. Setup verifies public assets under `.local`. The CUDA runtime and fast model download is about 2.44 GB, and the deep model adds 18.56 GB.

Run these commands from this directory in PowerShell.

```powershell
rustup component add rustfmt clippy
./scripts/Setup-Phase2.ps1
./scripts/Start-Assistant.ps1
```

The launcher starts the local fast and deep models as needed, then opens the assistant window. If the models are already running, it reuses them. Closing the display stops the assistant and the models it started.

When the assistant is ready, say “Hello Home,” then ask a question. The face reacts to wake and speech, and a short cue plays outside quiet hours. Follow-ups keep the session awake through replies and for 30 seconds after the latest activity. Try “Remember that my bicycle lock is blue,” “What do you remember about my bicycle lock?” or “Remind me in five minutes to check the soup.” Speak over a reply to interrupt it.

For a timed terminal test, use `./scripts/Start-Assistant.ps1 -Headless -Seconds 30`. Use `-AlwaysListen` to bypass wake detection or copy endpoint IDs from `./target/release/home-ai.exe probe` into `-InputId` and `-OutputId`. If PowerShell blocks script execution, use `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\Start-Assistant.ps1`.

The microphone stays open while `voice` is running. Audio is processed locally and discarded after use. Recognition begins when the session is awake. The ignored `.local/turns.jsonl` stores transcripts, prompts, responses, spoken prefixes, tool outcomes, and timings. Memory and pending reminders live in local databases. Both CUDA servers bind to loopback and run offline. The speech worker runs locally as a child process.

Copy `config/default.json` to `config/local.json` and pass `--config config/local.json` to change the voice gain, model endpoints, memory profile, or log location. The `phase2.user` setting selects the private memory and reminder profile. “Remember for the household” saves shared memory. Set `phase2.speculation` to `false` for a timing comparison. Set `phase2` to `null` to run the single-model Phase 1 loop. Set `$env:RUST_LOG = 'info'` for tracing on stderr.

`audio-check` opens the selected endpoints for a short diagnostic and submits a quiet test tone. It computes aggregate input levels and discards captured samples. For development and diagnostics in a fresh PowerShell window, use the installed sherpa-onnx static library.

```powershell
$env:SHERPA_ONNX_LIB_DIR = (Resolve-Path '.local/sherpa-onnx-v2.0.1-win-x64-static-MD-Release-lib/lib').Path
./scripts/Test-Workspace.ps1
./target/release/home-ai.exe audio-check --seconds 3
./target/release/home-ai.exe text 'Give me one quick way to organize a kitchen drawer.'
./target/release/home-ai.exe hud
./target/release/home-ai.exe replay
```

## Personalities and cloned voices

Home AI is composed and practical, Mira explains things patiently, and Atlas keeps answers brief and direct. Choose a profile when starting the assistant. “Hello Home” is the default wake phrase for all three.

When upgrading a checkout with older local settings, set `assistant_profile` to `"home"` in its local config or select another profile. Run the turn-model setup and select “Hello Home” in Settings if a wake phrase was saved. Update the room satellites to the same phrase and copy the English keyword model directory to each room before restarting them.

```powershell
./target/release/home-ai.exe voices list
./scripts/Start-Assistant.ps1 -Profile mira
```

Each profile can have its own local voice reference. Install the PocketTTS weights once, then record or import a short mono WAV of clear speech. The reference and synthesis stay on the PC. This is separate from enrolling a household member for speaker recognition. [PocketTTS model documentation](https://k2-fsa.github.io/sherpa/onnx/tts/pocket.html)

```powershell
./crates/tts/scripts/Setup-Tts.ps1 -VoiceCloning
./target/release/home-ai.exe voices record --seconds 8 --output .local/mira-reference.wav
./target/release/home-ai.exe --profile mira voices enroll .local/mira-reference.wav
./target/release/home-ai.exe --profile mira voices preview 'Hello. What can we work on today?' --output .local/mira-preview.wav
./scripts/Start-Assistant.ps1 -Profile mira
```

Use 1–15 seconds of mono WAV audio sampled at 8–48 kHz. Enrolling saves a reference under `.local/voices/` and leaves the original file intact. Use `--replace` to replace the selected profile’s clip, `-VoiceReference PATH` for a one-run preview on the live assistant, or `-StockVoice` to skip its saved clip. A custom `assistant_profiles` configuration entry can define an `id`, `name`, `personality`, and optional `tts` settings. Set `assistant_profile` to pick the default. Use a restart to change profiles.

## Assistant settings and desktop controls

Click **Settings** or press **F2** to edit the active profile’s name, the household wake phrase, and the model for deep replies. Click **Save** and wait for **Applied**. The name and wake detector update in the open window. With the standard launcher, selecting a deep model loads it in the background while fast replies keep working. A model change waits for active in-app swarm projects. Saved settings also carry over to the next launch.

Install the optional English wake model once before setting a custom phrase.

```powershell
./crates/turn/scripts/Setup-Turn.ps1
```

Try “Hey Mira” or “Hello Atlas.” Wake the assistant, then say “Open Chrome and go to example dot com.” The Permissions panel shows the destination and asks for approval before opening Chrome. Other controls include opening Calculator, Notepad, File Explorer, Settings, and Edge, as well as changing volume, toggling media playback, and minimizing a window. Say “computer controls” to hear the list. Set `phase2.desktop_control` to `false` to switch off the voice controls.

```powershell
./target/release/home-ai.exe computer 'open Calculator'
```

## Internet access and web research

Open **Settings** (F2) and switch **Internet access** on. It defaults to Off, takes effect immediately, and saves independently of the other settings. Off cancels the desktop assistant’s web research and GitHub traffic and blocks new browser launches and web navigation through the assistant. Local models, memory, room connections, and isolated project tests remain available. The switch controls the assistant’s requests. Windows, browsers already open, and bridges started in separate processes have their own network access. A separately launched messaging bridge requires Internet access enabled in its saved configuration at startup.

Say “Deep research how lithium-ion batteries store energy” or “Search the web for the history of the James Webb Space Telescope.” The assistant gathers public sources and asks the selected local model to pick relevant evidence. Spoken excerpts carry source numbers and are checked against the retrieved text. The display shows the source count, and the local interaction log records the titles and URLs. Search sends the spoken query to the provider. Set `BRAVE_SEARCH_API_KEY` in the assistant’s launch environment for general web search. Without a key, searches use Wikipedia. [Brave Search API](https://api-dashboard.search.brave.com/documentation/guides/authentication) · [MediaWiki search API](https://www.mediawiki.org/wiki/API:Search)

## Custom agents

Open **Agents** (F5) and choose **New agent**. Save a unique name, a personality, and a local model. You can keep up to six agents and edit them from the same panel. For a custom speaking voice, put the full path to a local mono WAV in **Voice WAV**. Use 1–15 seconds of clear speech and keep the file in place. Leave the field blank to use the assistant’s default voice. Install the PocketTTS model with `./crates/tts/scripts/Setup-Tts.ps1 -VoiceCloning`. To record a WAV, use `./target/release/home-ai.exe voices record --seconds 8 --output .local/cedar.wav`.

- Say “Use agent Cedar” to switch the speaking assistant and “Use default assistant” to switch back. “List agents” gives each agent a number you can use, such as “Use agent number one.” The named model must be running locally. Agent selection takes effect after the model and custom voice are ready.
- Say “Make agent Cedar project manager,” “Add agent Maple to the project,” or “Add all agents to the project.” Then say “Start a swarm project to” and the goal. Say “List agents,” “Remove agent Maple from the project,” or “Clear project agents” to manage the next roster.
- Say “Let the project manager choose agents for” followed by a goal. The manager can recommend saved agents and at most one new agent. **Permissions** shows the exact assignment, model, and personality. A new voice code is required before creating the profile or starting the workers. A new agent uses the default voice until you assign a WAV.

## Trusted project folders and voice approvals

Say “Show permissions,” click **Permissions**, or press **F4**. To set up a project by voice, say “Trust project Garden at C colon backslash Projects backslash Garden,” using the full path to your own existing folder. In the panel, enter a name and use **Browse** to pick the folder, then select **Trust folder**.

The panel opens for an approval and shows the exact action. Say “Approve request” and read the four separated digits on screen, or select **Approve once**. The assistant also accepts unambiguous spoken groups such as “eighty-nine fifteen” for 8 9 1 5. Say “Deny request” or select **Deny** to cancel. The code stays on the local screen and expires after 75 seconds for most actions. If the assistant has gone to sleep, wake it before saying the approval phrase. An interactive headless terminal displays the code in the console.

- Say “Project folders” to hear your saved names and “Use project Garden” to select one. An approved folder stays trusted between launches. Each new session starts locked.
- Say “Read project file notes dot txt” or “Read project file src slash config dot rust” for a short excerpt. After a successful swarm project, say “Save the swarm report as report dot md” to create a report directly inside the selected folder. Both actions need an approval of their own. Files use UTF-8, with a 256 KiB limit. New reports use `.md` or `.txt`, and existing files stay intact.
- Say “Lock permissions” to clear the selection and any pending request. Say “Forget project Garden” to remove that folder's trust. Both controls are also available in the panel.

Project file access and approval decisions are local to the Windows assistant. Network rooms use the separate, default-empty desktop speaker allowlist in `phase2.desktop_control_users`. The terminal `computer` command remains an explicit direct operator command.

### Edit files and run tests with the swarm

Select a trusted folder and say “Project files.” The assistant lists the exact project paths with numbers. Say “Change files three and four to set both constants to five,” using the numbers from your list. “Project files page two” lists the next eight paths. You can also say a path using “slash” and “dot,” spell a name with words such as “alpha” and “bravo,” or enter the exact path in the Swarm panel.

Say “Search project for retry” to review a literal source search in **Permissions**. After approval, the assistant reads up to three matching paths and line numbers and keeps them in the scrollable review pane. Put project conventions in a root `AGENTS.md`. When proposing changes, the swarm uses up to the first 4 KiB for relevant conventions and checks that the reviewed guidance still matches before applying the edit.

The selected local specialists and manager review up to four explicitly selected UTF-8 files, up to 8 KiB each and 12 KiB total. **Permissions** opens with one diff across the batch. Scroll or press **Page Down** to inspect the full preview and say “Approve request” followed by the four digits. Edit approval lasts three minutes. A change to any original file invalidates the whole review. A write error rolls back changes already made in the batch. Parent directories must already exist.

Say “Undo last project edit” to review the inverse diff for the latest uncommitted batch that edited existing files in the active session. Approve the inverse to restore those files together. The assistant checks the current contents again before writing.

Say “Run Cargo tests” to review `cargo.exe test --offline --locked` and approve it with a separate code. Cargo compiles and runs in a Windows AppContainer using a read-only copy of the project sources and disposable build output. Use a root `Cargo.toml` and `Cargo.lock` with the installed stable x64 MSVC Rust toolchain, Visual C++ Build Tools, and Windows SDK. The isolated run supports standard-library projects and dependencies contained inside the trusted project, with a 90-second execution limit.

When Cargo reports a compiler error or failed assertion that identifies a repairable Rust source file, the swarm uses the diagnostic and the approved source snapshot to prepare a fix. Review the diff in **Permissions** and approve it with a fresh code. After applying the fix, the assistant opens a second prompt for the exact Cargo rerun command and waits for another code. Say “Deny request” at either prompt to stop the workflow. A denied rerun leaves any previously approved edit in place. If the project changes between these steps, start a new Cargo run. The Swarm panel keeps the failure output available while the repair is in progress.

For a trusted folder at the root of a Git for Windows checkout, passing Cargo tests can open a separate review for a local Git commit. **Permissions** shows the branch, Git author, commit message, and complete final diff. Say “Approve request” followed by the new code to commit. The commit covers the swarm edits you approved in the current workspace selection and that were included in the passing Cargo snapshot. Git checks the parent commit, index, and reviewed contents again at approval. A denied commit leaves the approved working files available. Use a named branch with no staged changes and configure a Git author name and email for the repository or in your user Git configuration.

With a GitHub HTTPS `origin` and a signed-in GitHub CLI, the assistant can then offer to push the reviewed commit to a new `swarm/` feature branch. Review the GitHub account, repository, source commit, and new branch in **Permissions** and approve the push by voice. The commit must directly follow the GitHub default branch tip. After the push, a new review shows the draft PR destination, branches, exact title, and body. Approve the draft with its separate voice code. The **Swarm** panel shows the PR URL. If you stop after a review, say “Publish swarm changes” to resume in the same trusted workspace session. A denied draft leaves the pushed branch available.

With Internet access on and the trusted checkout at the pull request’s exact commit, approve a passing Cargo run in the current session. Say “Mark pull request one ready,” using the PR number. **Permissions** shows the GitHub account and repository, head and base, local Cargo result, GitHub checks, and complete reviewed diff. Say “Approve request” and the displayed code to mark it ready. Then say “Merge pull request one” to fetch a fresh review and approve it with a different code. Merge requires a ready, mergeable PR, successful checks and Actions runs for the current head, and the repository’s permission to create a merge commit. A queued or running Actions workflow blocks a merge even if its job check has yet to appear. The **Swarm** panel shows the PR URL and the verified merge commit.

For a failed Cargo check in GitHub Actions, use the trusted checkout at the failing `swarm/` branch tip and say “Fix checks for pull request one,” using its actual number. The swarm reads the failed job and uses its Rust diagnostics to propose a source edit. Review and approve the repair diff, the local Cargo run, and the local commit separately. The final voice approval advances the same feature branch to the tested repair commit and starts new CI through `pull_request` branch updates. The repository's workflow needs to run on those updates. Say “Rerun checks for pull request one” to resume a declined or expired branch-update review in the same session. Merge for a repaired feature history requires a successful matching Actions run on the latest commit.

Say “Run project tests” for Python standard-library `unittest`. Python tests use bundled CPython 3.12.14, a read-only snapshot, and a 30-second execution limit. Both runners use network isolation and show their results in **Swarm**. To install just the Python runtime, use `uv` from the checkout.

```powershell
$env:UV_PYTHON_INSTALL_DIR = Join-Path (Get-Location).Path '.local/python'
uv python install 3.12.14
```

## Local models and swarm projects

The deep-reply selector offers Qwen3 fast, Qwen3 deep, and Inkling 2 Mini. Routine voice replies and tool routing keep using the fast tier. Ask for a comparison or trade-offs to hear the selected deep model. You can also use the launcher’s `-Model` switch for one session. It loads the selected deep model alongside the fast tier. The optional Inkling setup includes a separate llama.cpp CUDA runtime and the 16.53 GB AD-Q4_K model. [Atomic Chat’s Inkling guide](https://atomic.chat/blog/guides/how-to-run-inkling-2-mini-uncensored-locally)

```powershell
./crates/llm/scripts/Setup-Inkling.ps1
./target/release/home-ai.exe models
./scripts/Start-Assistant.ps1 -Model inkling
```

Open **Swarm** or press **F3**, pick the manager and one or two specialist models, and click **Use for voice**. Then say “Start a swarm project to plan an indoor seed-starting station.” The manager assigns work to the specialists and combines their results. You can keep asking ordinary questions while the project runs. Brief progress and completion updates speak between turns, and you can interrupt them like any other voice reply.

When you start a named swarm project by voice on the desktop, each worker announces its progress and a short result in its own voice. The manager speaks the combined summary in the manager’s voice. The assistant keeps its own voice for your questions. If you interrupt a report, say “Read agent Maple report” to hear the saved result again in Maple’s voice. The full project report remains available in **Swarm**.

Say “swarm status,” “read the swarm report,” “continue the swarm report,” or “cancel the swarm.” Without a saved roster, voice uses the active deep model as manager and assigns work to Qwen Fast and the active deep model. When Qwen Fast is the only selected model, it fills both roles. Open **F3** during a voice-started project to see the manager and specialist models, track progress, cancel the project, or read the finished report. Typed and spoken projects share one project at a time in the desktop session. Use **New project** to return to the typed form.

Choose models with servers that are running. For an Inkling and Qwen3 fast project, leave the Inkling launcher window open while using the panel or the command below in another PowerShell window. Use a single deep model at a time on the 5090 for this setup. The command-line workflow accepts up to six named specialists and an optional JSON report.

```powershell
./target/release/home-ai.exe swarm --manager inkling --worker checklist=qwen-fast `
    --worker reviewer=inkling --report .local/seed-station.json `
    'Plan an indoor seed-starting station. Ask checklist for materials and reviewer for risks.'
```

With the Qwen Fast and Inkling servers running, `pwsh -NoProfile -File scripts/Test-VoiceSwarm.ps1` checks spoken progress, a separate question during the project, and a final report from both models.

## Discord and Telegram

Run the messaging bridge alongside the assistant or network core while its fast model is available. It answers text requests with the configured local assistant profile. Put the allowed Discord channel and user IDs or Telegram chat and user IDs in `.local/message-settings.json`. Include either service or both.

```json
{
  "discord": { "channel_id": "123456789012345678", "user_ids": ["234567890123456789"] },
  "telegram": { "chat_id": 345678901, "user_ids": [345678901] }
}
```

Set `HOME_AI_DISCORD_TOKEN` or `HOME_AI_TELEGRAM_TOKEN` in the bridge's shell. In PowerShell 7, set the variable with `Read-Host -MaskInput` to keep the token out of shell history. For Discord, give the bot permission to view the configured channel, read history, and reply in it. Start a message by mentioning the bot. In Telegram, use `/ask` in a direct chat or `/ask@your_bot` in a group, followed by your request. A dedicated Telegram bot lets the bridge own its update polling. [Discord bot guide](https://docs.discord.com/developers/quick-start/getting-started) · [Telegram bot setup](https://core.telegram.org/bots/features#botfather)

```powershell
./target/release/home-ai.exe messages --settings .local/message-settings.json
```

The bridge replies in the chat that received the request. It uses a separate text interaction from the microphone session and reads no household voice history.

## Display and style gallery

The default console uses an ivory nameplate, walnut-colored rails, a segmented amber face, and graphite readouts. The upper-left plate shows the assistant’s name. The room appears in Conversation, beside the transcript and reply. Tool and model activity, active timers, and per-stage timings have their own readouts. For a clean grid or a cooler CRT palette, pass `voice --preset clean` or `voice --preset cyan`. The other presets are `amber`, `green`, and `low-power`.

```powershell
./target/release/style-gallery.exe --demo
./target/release/style-gallery.exe --demo --handoff
./target/release/face-display.exe --demo --state speaking --theme amber --frames 300 `
    --report '.local/face-render.json' --screenshot '.local/face-amber.png'
```

In the gallery, use 1–7 for face states, `[` and `]` for presets, and the arrow keys or effect sliders for CRT strength. `W` flashes the wake indicator, `H` transfers the face between the two demo windows, Space skips the boot animation, and Esc closes the display. `--demo` supplies example telemetry so the gallery can run without the speech stack.

For a timed handoff that saves both room screenshots, run the gallery with `--handoff --handoff-at-ms 210 --duration-ms 1100 --state speaking --screenshot .local/gallery.png`. Room B is saved as `.local/gallery-room-b.png`.

Pass `voice --theme config/my-theme.json` or `style-gallery --theme-file config/my-theme.json` for a room theme that reloads when you save. A partial file can set the theme name, colors, `grid` or `wide` font, CRT effects, and sound. For example, `{"name":"Office","effects":{"curvature":0.15},"sound":{"palette":"cyan","gain":0.10}}`.

The wake cue uses the lower of the theme gain and `voice.cues.volume`. Set the config volume to zero to mute it. Quiet hours default to 22:00–07:00 Windows local time. Set `voice.cues.quiet_hours` to `null` for a cue at any time. The visual wake indicator remains active during quiet hours.

## Network rooms and two users

The core runs both model tiers on the Windows 5090. Each satellite runs its own microphone, echo cancellation, wake detection, interruption, speakers, and native face. The core assigns a session using an enrolled voice. Enroll one or two household members using the [local speaker setup](crates/speaker/README.md).

On a room satellite, say “Move to the kitchen screen” to move your session and the animated face to that connected room. The core waits for the old room's audio to stop, then moves to the destination. The destination needs to be connected and available. A Windows machine can run the same satellite program as a room endpoint. Use `--fullscreen` on a satellite with a dedicated display, or the audio-only build on a Pi without a screen. Wake cues and playback interruption happen on the satellite. [Raspberry Pi setup](crates/satellite/README.md)

Start the models in separate PowerShell windows, with eight fast slots and two deep slots for isolated replies, tool planners, and specialists.

```powershell
./crates/llm/scripts/Start-Cuda.ps1 -Slots 8
./crates/llm/scripts/Start-Cuda.ps1 -Port 8081 -Slots 2 -ModelPath '.local/models/Qwen3-30B-A3B-Q4_K_M.gguf'
```

Provision a core certificate and individual room tokens once, then start the core.

```powershell
./target/release/home-ai.exe provision-rooms --directory .local/rooms kitchen study hall
./target/release/home-ai.exe network-core --credentials .local/rooms kitchen study hall
```

The core binds to `127.0.0.1:8765` by default. For a room machine on your LAN, bind `--listen` to the core's LAN address and port. Keep `server-key.der` on the core. Copy `server-cert.der` and the matching room's `.token` to the satellite, along with `home-satellite.exe`, `.local/models/silero-vad.onnx`, and the wake model files from `.local/models/turn`.

```powershell
./target/release/home-satellite.exe probe
./target/release/home-satellite.exe live --core 127.0.0.1:8765 --room kitchen `
    --cert .local/rooms/server-cert.der --token .local/rooms/kitchen.token
```

Use the core's LAN address for `--core` on a room machine. Select local devices with `--input-id` and `--output-id` from the satellite probe. Say “Hello Home” in the destination room to move your session there. The destination verifies the voice and the source acknowledges playback cutoff before the same reply resumes. A second enrolled person can keep speaking in a different room. Follow-up speech is checked against the active user before the core uses their conversation or private memory. Voice matching assigns sessions and can be fooled by recordings or impersonation.

Room sessions use the agents and voice references saved on the core. Say “Make agent Cedar project manager,” “Add agent Maple to the project,” then “Start a swarm project to” and your goal. Each enrolled user has their own selections and projects. After moving rooms or interrupting, say “Read agent Maple report” to replay your saved result in Maple’s voice. You can also say “Play agent number two report,” using the number from “List agents.” Start the models assigned to these agents on the core before the run.

For the Windows two-room swarm replay, start Qwen Fast on port 8080 with eight slots and Inkling on port 8082 with two slots. Run `./scripts/Test-RoomSwarm.ps1` with the enrolled Alice and Bob clips, the Cedar, Maple, and Willow profiles, and two quiet WASAPI outputs. Use `-AgentProfiles` to point to the profile manifest. For a physical room with its own microphone and speaker, use the [Raspberry Pi setup and live timing report](crates/satellite/README.md#measure-a-live-room).

Sensors can publish occupancy by updating a JSON file passed to `--presence-file`. Use `{"occupied":true,"confidence":255}` for a positive observation. Occupancy is a room signal. Voice identification authorizes session moves.

## Measure

Stop `voice` before benchmarking and leave both CUDA servers running. Use a quiet reply output endpoint. Other apps playing through that endpoint are part of the Windows loopback signal.

```powershell
./target/release/home-ai.exe bench-llm --runs 20 --max-p95-ttft-ms 300 --report '.local/llm-bench.json'
```

The default benchmark feeds test speech into the voice front end at real-time cadence. It synthesizes the test utterances locally before measurement. Use `-Utterance` and `-Interruption` for local mono WAV files. The optional `-UseSonar` run routes the test utterances through the Sonar virtual render endpoint and reads the paired WASAPI microphone. `-OutputId` selects an independent reply endpoint.

To reproduce the Windows device baseline, generate the fixed local fixtures and select the physical Arctis headset for the reply.

```powershell
./scripts/New-VoiceFixtures.ps1
$devices = (./target/release/home-ai.exe probe | ConvertFrom-Json).audio.devices
$headphones = ($devices.outputs | Where-Object name -like 'Headphones*Arctis Nova Pro*' | Select-Object -First 1).id
./scripts/Test-VoiceLatency.ps1 -Runs 10 -UseSonar -OutputId $headphones `
    -Utterance '.local/voice-fixtures/question.wav' `
    -Interruption '.local/voice-fixtures/interruption.wav' `
    -Display -Report '.local/phase3-voice-bench.json' `
    -RenderReport '.local/phase3-voice-render.json'
./scripts/Test-Phase2.ps1 -OutputId $headphones
```

To measure wake feedback, generate the wake fixtures and replay the wake phrase through the same microphone route. The lab run temporarily enables the audible cue regardless of local quiet hours.

```powershell
./crates/turn/scripts/New-TurnFixtures.ps1
./scripts/Test-WakeLatency.ps1 -UseSonar -OutputId $headphones -Display `
    -Report '.local/phase3-wake-bench.json' -RenderReport '.local/phase3-wake-render.json'
```

Wake audio timing comes from the digital loopback. Visual timing ends when the frame containing the wake indicator is submitted to the window surface. Render reports include CPU and GPU timings and frame pacing. See [STATUS.md](STATUS.md) for the measurement boundaries and sample counts.

Omit `-OutputId` to measure the default Windows output. Run `./scripts/Test-VoiceLatency.ps1 -Runs 3` for the generated-speech, in-memory smoke test.

`Test-Phase2.ps1` checks wake, retained speech across a pause, recall, calculation and clock tools, two specialists, a deep reply, and timer delivery. It replays synthetic WAVs with temporary memory and reminders. `home-ai voice-replay --wake <clips>` can replay other local fixtures with the same isolation.

The benchmark measures reply onset and interruption silence using a separate WASAPI loopback capture of the reply output. The timings end at the Windows digital audio endpoint. A physical microphone and speaker would add their own acoustic path. The gate checks TTFA p50 ≤ 700 ms, p95 ≤ 1,000 ms, and worst interruption-to-silence ≤ 100 ms. Each iteration measures the initial reply and the follow-up after interruption. The default report is `.local/voice-bench.json`.

`bench-llm` compares fresh prefill against prefix reuse on one llama.cpp slot. Its default report `.local/llm-bench.json` contains the raw samples, server token counts, generation rate, and nearest-rank p50/p95. TTFT runs from request dispatch to the first nonempty text delta at the Rust client. The benchmark verifies cache hits and the PowerShell gate checks cached p95.

The component benchmarks measure recognition against public speech fixtures and time the local synthesis worker. Run them from a PowerShell window with `SHERPA_ONNX_LIB_DIR` set as above.

```powershell
$voice = (Get-Content -Raw 'config/default.json' | ConvertFrom-Json).voice
cargo run --locked --release -p home-stt --example bench_stream -- $voice.stt_dir $voice.stt_threads
cargo run --locked --release -p home-tts --example measure -- ./target/release/home-tts-worker.exe $voice.tts.model_dir $voice.tts.family 5 $voice.tts.threads
cargo run --locked --release -p home-turn --example bench_turn
cargo run --locked --release -p home-harness --example measure_harness -- http://127.0.0.1:8080 1 specialists
```

The voice loop shows the latest stage timings and rolling p50/p95 in the display and terminal. The `hud` command reads the latest 100 stored turns and reports stage durations in microseconds. Unobserved stages appear as `null`.

The network regression uses two synthetic Windows voices, three authenticated satellite processes, and three independent WASAPI loopback endpoints. Start the model servers with the network slot counts above.

```powershell
./crates/speaker/scripts/Setup-Speaker.ps1
./crates/speaker/scripts/New-SpeakerFixtures.ps1 -Enroll
./scripts/Test-Phase4.ps1 -Runs 3
```

The runner selects the Sonar Chat, Media, and Gaming endpoints by default. Use `-RoomAOutputId`, `-RoomBOutputId`, and `-RoomCOutputId` for a different set of distinct outputs. The report includes TTFA, barge-in, and source-to-destination handoff timings. [Measured results](STATUS.md)

With the same room fixtures and fast model running, `pwsh -NoProfile -File scripts/Test-RoomScreen.ps1` checks the explicit Kitchen move, destination-only audio, and private memory continuity across two loopback satellites.

## Local model evaluation and computer diagnostics

Phase 5 adds local log datasets, CUDA LoRA and speculative-draft training, held-out evaluation gates, model rollback, and a bounded experimental repair path. The measured candidates and their acceptance decisions are recorded in `STATUS.md`. [Training commands](crates/trainer/README.md)

Use `home-ai agent` to plan and record read-only machine inventory. Run explicit commands and file operations on configured local, SSH, and WSL machines with `home-ai machine`. Review recorded lab evidence with `home-ai security teach`. [Machine inventory and evidence](crates/exploration/README.md)

`home-ai diagnostics` provides local HTTP recording, browser capture summaries, and foreground Windows controls. [Standalone diagnostics](crates/exploration/README.md#standalone-diagnostics)

Set `phase2.native_agent` to `{"database":".local/exploration.redb","task":"<native-task-id>"}` to read its status by voice and show a machine-agent card. Say “agent status,” “pause agent,” “resume agent,” or “cancel agent.” The runner receives these requests, and `home-ai agent run` continues an inactive runner. Voice sessions honor the verified user’s task ownership. Local voice turns also feed the evidence graph through the log worker.

## Workspace

| Path | Responsibility |
|---|---|
| `src` | CLI, config, streaming voice loop, session history, and benchmarks |
| `crates/llm` | Backend contract, llama.cpp streaming client, NVIDIA probe, Windows CUDA setup |
| `crates/proto` | Bounded, versioned frames with room, session, and turn identifiers |
| `crates/telemetry` | Turn timestamps, correlated spans, rolling summaries, JSONL storage |
| `crates/audio` | WASAPI device streams, resampling, echo cancellation, and Silero voice detection |
| `crates/stt` | Streaming English Zipformer recognition via sherpa-onnx |
| `crates/tts` | Local streaming speech worker and its client |
| `crates/harness` | Tier routing, tool validation, and concurrent specialists |
| `crates/memory` | Persistent private and household facts and bounded retrieval |
| `crates/proactive` | Durable user and room reminder scheduling |
| `crates/turn` | Local wake word and semantic endpoint models |
| `crates/rooms` | Authenticated room links, Opus packets, wake arbitration, and presence |
| `crates/satellite` | Native room audio, local feedback, and hardware replay |
| `crates/speaker` | Local speaker enrollment and voice matching |
| `crates/evals` | Hash-bound datasets, held-out quality checks, and latency gates |
| `crates/trainer` | Local CUDA training engine, model registry, promotion, and rollback |
| `crates/exploration` | Evidence graphs, machine execution, and lessons |
| `crates/ui` | Custom text grid, vector primitives, widgets, themes, and GPU CRT effects |
| `crates/face` | Native animated face, style gallery, two-window handoff, and rendering metrics |
| `crates/cues` | Procedural cue palettes, volume, and quiet hours |

Pinned inference references are the [llama.cpp b12308 release](https://github.com/ggml-org/llama.cpp/releases/tag/b12308), [native server API](https://github.com/ggml-org/llama.cpp/blob/b12308/tools/server/README.md), [Qwen3-1.7B](https://huggingface.co/Qwen/Qwen3-1.7B-GGUF), and [Qwen3-30B-A3B](https://huggingface.co/Qwen/Qwen3-30B-A3B-GGUF). [Wake and semantic endpoint models](crates/turn/README.md)
