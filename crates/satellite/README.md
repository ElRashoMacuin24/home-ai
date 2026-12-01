# Raspberry Pi satellite

The Pi handles the microphone, echo cancellation, wake phrase, local wake cue, and playback interruption. The main PC handles recognition, the assistant models, and speech synthesis. A headless satellite needs no desktop session or graphics runtime.

On a Pi running [64-bit Raspberry Pi OS](https://www.raspberrypi.com/documentation/computers/os.html), install stable Rust and the Linux build dependencies, then build the audio-only binary from the repository root.

```bash
sudo apt install build-essential pkg-config libasound2-dev ca-certificates
cargo build --release --locked -p home-satellite --no-default-features
```

The build uses the [CPAL ALSA backend](https://github.com/RustAudio/cpal#linux-build-dependencies) and sherpa-onnx's pinned Linux AArch64 static libraries. The sherpa build script downloads its matching archive if `SHERPA_ONNX_LIB_DIR` is unset. Leave any Windows sherpa library path unset on the Pi.

Copy the core's `server-cert.der` and this room's token, along with `.local/models/silero-vad.onnx` and the English keyword model directory from `.local/models/turn/`. Use “Hello Home” or set the same custom phrase on the core and satellite. Keep the private core key on the PC.

```bash
./target/release/home-satellite probe
./target/release/home-satellite live --headless --core 192.168.1.20:8765 \
    --room kitchen --cert .local/rooms/server-cert.der --token .local/rooms/kitchen.token
```

Use the actual LAN address of the core and its provisioned room name. If necessary, pass `--input-id` and `--output-id` using the IDs reported by `probe`. Use a wired link and a local USB audio device for the first room test. The runtime plays the wake cue at the satellite and stops local playback on barge-in while updating the core.

For a Pi connected to a screen, build with the default display feature under a graphical session and use `--fullscreen` instead of `--headless`.

```bash
cargo build --release --locked -p home-satellite
./target/release/home-satellite live --fullscreen --core 192.168.1.20:8765 \
    --room kitchen --cert .local/rooms/server-cert.der --token .local/rooms/kitchen.token
```

Say “Move to the kitchen screen” from your current authenticated room to move the session to this satellite. Its screen and audio take over after the current room stops playback.

If you copied your assistant settings JSON from the PC, pass it with `--assistant-settings .local/assistant-settings.json`. An explicit `--wake-phrase 'Hey Nimbus'` overrides the copied phrase. Restart the room process after editing its settings and use the same phrase on the core.

The audio-only build excludes the window and GPU dependency tree. It keeps the 10 ms audio frames and the existing wake and interruption thresholds. It queues PCM so Opus encoding can run outside capture, and the sender yields after eight packets to keep buffered wake audio from delaying local audio work. It also skips display peak scanning in headless mode. The Windows playback-loopback replay is a separate test path. Measure wake, first audio, and interruption on the physical Pi before drawing conclusions about room latency.

## Start the Pi satellite at boot

Run the service installer on a Pi with systemd 247 or later. Use the satellite installation directory, a stable core IP and port, and the exact ALSA identifiers from `home-satellite probe`. The service starts under the selected local account with access to the audio devices before desktop login. The installer stores the core's public certificate and this room's token under `/etc/home-ai-satellite` and gives the service read-only access to them. [systemd credentials](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#Credentials)

```bash
sudo bash scripts/Install-PiSatelliteService.sh \
    --user "$USER" --directory "$HOME/.local/share/home-ai-satellite" \
    --core 192.168.1.20:8765 --room kitchen \
    --cert "$HOME/server-cert.der" --token "$HOME/kitchen.token" \
    --input-id 'alsa:hw:CARD=SoloCast,DEV=0' \
    --output-id 'alsa:hw:CARD=Headphones,DEV=0'
systemctl status home-ai-satellite.service
journalctl -u home-ai-satellite.service -b
```

Rerun the installer to change the room settings. Omit both credential options to retain the installed pair. Set `--wake-phrase` to match the core when using a custom wake phrase, and pass `--cues` to load custom wake cue settings. After the connection closes, the system service starts a new satellite process in five seconds and retries until the core becomes reachable again.

## Measure a live room

Add `--timing-report .local/kitchen-timing.json` to `live` and stop it with Ctrl+C to write the report. Use a different filename in each room. The report contains timestamps and room, session, and turn IDs. `wake_cue_first_audio` measures from detector match to the first estimated audible cue sample. Match `reply_first_audio` against your spoken request’s turn ID in the core log to measure TTFA. `handoff_destination_first_audio` measures destination receipt to the first estimated sample in that room. `handoff_source_ready` measures the source drain acknowledgement. `barge_stop_requested` measures speech onset to a local stop request.

For a two-room trial, start a named project near the first satellite. While a worker is speaking, wake from the destination, then interrupt a later announcement there. Ask to replay the worker’s report and confirm it uses the same voice. With both enrolled users active, try different memory facts and report requests in each room. Compare results by session ID. Use an acoustic recording to measure when a speaker actually falls silent. To measure the gap between rooms, record both outputs on one clock.
