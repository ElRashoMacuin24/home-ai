# Room transport

The core provisions a TLS certificate, its private key, and a separate 32-byte token for each room. A satellite receives the DER certificate and its own token as files. The core keeps the private key. Satellites trust the copied certificate for the logical TLS name `home-ai.local` and connect to the configured IP and port. The name is part of certificate verification and requires no DNS lookup.

The transport uses TLS 1.3 over TCP with Nagle disabled. After TLS, the client authenticates its room using the token. Both peers enforce the authenticated room address on every bounded `home-proto` frame. Per-connection codec state streams 10 ms mono Opus packets from 16 kHz PCM. Sample indices and progress use the protocol's 48 kHz clock, so a packet spans 480 wire samples.

Wake candidates compete within a short collection window for each verified user. The loudest level wins, followed by earliest receipt at the core and then lexical room ID for a tie. Receipt time is from the core's monotonic clock. A late duplicate with a wake receipt within 350 ms of the accepted one cannot move the session again. Different users can own different connected rooms simultaneously. The session ID survives a transfer, release, or room disconnect while the core is running.

Presence reports carry occupancy and confidence from a room integration. The core coordinates a handoff using the same session ID. The source acknowledges its playback cutoff before the destination resumes.

```powershell
cargo test --locked --offline -p home-rooms -p home-proto
```

The tests exercise TLS authentication, rejection of incorrect credentials, a cancelled read in the middle of a frame, address validation, an Opus round trip, and deterministic room arbitration.
