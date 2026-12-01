# Local speaker identification

`home-speaker` runs the English 16 kHz ERes2Net model from 3D-Speaker through the same sherpa-onnx CPU runtime as recognition. It normalizes enrollment embeddings and stores one centroid per speaker. Each match must clear both a cosine threshold and a margin over the runner-up. Silence, short input, and ambiguous matches leave the voice unassigned. [3D-Speaker](https://github.com/modelscope/3D-Speaker) · [Sherpa ONNX model release](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-recongition-models)

## Enroll two speakers

From the repository root, verify the model and build the Windows enrollment tool. Use the same `SHERPA_ONNX_LIB_DIR` as the voice build.

```powershell
./crates/speaker/scripts/Setup-Speaker.ps1
cargo build --locked --release -p home-speaker --bin speaker-enroll
./target/release/speaker-enroll.exe --user owner .local/owner-one.wav .local/owner-two.wav .local/owner-three.wav
./target/release/speaker-enroll.exe --user partner .local/partner-one.wav .local/partner-two.wav .local/partner-three.wav
```

Supply two to eight mono 16 kHz WAV files per user. Each should contain a different sentence with at least 1.5 seconds of speech, up to 15 seconds per file. Use the microphone and speaking distance you expect in the room. Rerunning enrollment replaces that user's profile. The default profile file is `.local/speaker-profiles.json` and stores local voice embeddings. Keep that file and the source recordings private. Profiles are tied to the exact model SHA-256 and the core reads them on startup. Voice matching assigns conversation and memory. A replay or synthetic impersonation can match an enrolled voice.

## Reproduce the speaker fixture test

The fixture script uses Windows SAPI and requires distinct installed male and female voices. It enrolls the fixture profiles in `.local/phase4-fixtures/profiles.json` so they stay separate from household enrollment.

```powershell
./crates/speaker/scripts/New-SpeakerFixtures.ps1 -Enroll
cargo test --locked --release -p home-speaker --test windows_fixtures -- --ignored
$f = '.local/phase4-fixtures'
cargo run --locked --release -p home-speaker --example measure_speaker -- `
  --profiles "$f/profiles.json" --speech-ms 800 --runs 20 `
  "$f/alice-wake-command.wav" "$f/bob-wake-command.wav"
```

The report measures CPU embedding and matching on a single inference thread after warm-up. On the Windows development PC, ERes2Net identified 12/12 test utterances from the two enrolled synthetic voices with 800 ms from first signal. Two out-of-enrollment public clips were rejected. Across 20 runs per clip, p95 compute times ranged from 19.2 to 21.4 ms. The fixture thresholds were 0.48 cosine and 0.15 minimum margin. Household recognition accuracy depends on enrollment and room audio.
