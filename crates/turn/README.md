# Local turn models

The wake detector defaults to “Hello Home” and runs locally on one CPU thread using Sherpa-ONNX's English 3.3M GigaSpeech keyword spotter. Use one to six English words with at least three letters total. Capitalization and repeated spaces are ignored. The detector tokenizes the selected phrase when it opens. After half a second of very quiet input, it clears old speech and pauses inference until the signal rises. Recognition works best with a distinctive multiword phrase. [Sherpa-ONNX English keyword spotter](https://k2-fsa.github.io/sherpa/onnx/kws/pretrained_models/index.html)

The Smart Turn v3.2 CPU checkpoint analyzes the most recent eight seconds of cleaned speech. It uses a Rust Whisper-compatible log-mel front end and returns the probability that the turn is complete. Schedule inference near a VAD pause on a worker. Use silence as a fallback and discard decisions if speech resumes. The weights use the BSD 2-Clause License. [Smart Turn checkpoint](https://huggingface.co/pipecat-ai/smart-turn-v3) · [Reference feature extraction](https://github.com/pipecat-ai/pipecat/blob/main/src/pipecat/audio/turn/smart_turn/_whisper_features.py)

Run from the workspace root. Use the Windows Sherpa ONNX library installed by `Setup-Voice.ps1`.

```powershell
./crates/turn/scripts/Setup-Turn.ps1
./crates/turn/scripts/New-TurnFixtures.ps1
$env:SHERPA_ONNX_LIB_DIR = (Resolve-Path '.local/sherpa-onnx-v2.0.1-win-x64-static-MD-Release-lib/lib').Path
cargo run --locked --release -p home-turn --example bench_turn
cargo test --locked --release -p home-turn --test models -- --ignored
```

For a satellite, copy `.local/models/turn/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` into its configured wake model directory. The setup script extracts about 5.2 MiB of model weights and token files.

The benchmark reports sample-clock detection times for two positive and two negative local synthetic clips. It also reports endpoint scores for complete and unfinished utterances with 64 ms and 200 ms pauses. The custom wake test checks two configured phrases, unrelated speech, and irregular audio frame sizes. Model work timings exclude microphone and device buffering.
