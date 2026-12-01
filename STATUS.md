# Status · November 30, 2026

## v0.1.0 source release

The Windows workspace passed 278 tests with 11 ignored, along with formatting and strict Clippy. Two opt-in local model tests separately verified “Hello Home” with two synthetic speakers, a combined wake-and-command clip, unrelated speech, and a custom phrase. The machine planner accepts only exact read-only inventory commands.

The satellite now initializes its network and wake detector and prepares audio before starting device callbacks. This addresses the startup output tap overflow observed during the earlier Windows reconnect. The Windows audio-only tests passed. The updated satellite has yet to be exercised on the physical Pi after a reboot.

The Windows installer builds and checks a double-clickable launcher. Linux installer checks used a WSL fixture for setup, reinstall, launcher argument forwarding, and model process cleanup. A fresh native build and the AMD Halo's audio, display, and GPU remain to be verified. Installers obtain model files separately.

## Phase 0 complete

- The native Windows Rust workspace builds, streams real text from llama.cpp through the `Backend` trait, and records completed, failed, and interrupted turns as versioned local JSONL. The CLI can validate and replay those records and report stage timings, p50/p95, and histograms for the last 100 turns.
- The device probe enumerates NVIDIA GPU and VRAM and WASAPI input and output endpoints. The room protocol has bounded versioned framing, binary Opus payloads, presence events, and room, session, and turn identifiers. Phase 4 uses this framing on the network room link.
- The CUDA setup pins and verifies the runtime, DLLs, and GGUF. The workspace check and LLM latency gate run from PowerShell. [Run instructions](README.md)
- Formatting, strict Clippy, and all 21 tests passed on Windows. The latency gate also returned a failure for a deliberately sub-millisecond limit.

## RTX 5090 baseline

Release build with Rust 1.99.0 on Windows x64, NVIDIA driver 621.14, llama.cpp b12308 / CUDA 13.5, and the official Qwen3-1.7B Q8_0 GGUF. llama.cpp offloaded 29/29 layers and reported 1,743.77 MiB of model buffers, 448 MiB of KV cache, and 56.01 MiB of compute buffers on CUDA. The probe reported 32,607 MiB of total VRAM.

| Mode | Client TTFT p50 | Client TTFT p95 | Generation p50 | Prefill processed / reused |
|---|---:|---:|---:|---:|
| Uncached | 8.75 ms | 9.98 ms | 455.47 tokens/s | 69 / 0 tokens |
| Prefix reused | 6.04 ms | 6.51 ms | 453.19 tokens/s | 15 / 54 tokens |

Each mode has 20 samples after warm-up. Each cached request follows a different prompt with the same prefix. The server used one 4,096-token slot, global prompt cache disabled, flash attention enabled, temperature zero, and verbosity 4 with output redirected to a local file. TTFT covers dispatch through the first nonempty text delta at the Rust client. Generation rate comes from server decode metrics. The 300 ms cached p95 gate passed. Full samples are in the local `.local/llm-bench.json` report.

## Phase 1 complete

- `voice` runs WASAPI capture, streaming resampling, AEC3, Silero VAD, streaming English Zipformer, the local CUDA LLM, and the local Ryan synthesis worker. Capture and playback callbacks use bounded preallocated rings. AEC3 uses PCM from the actual output callback as its render reference.
- Sustained near-end energy holds playback while Silero confirms speech. A confirmed interruption drops the generation stream, cancels synthesis, and discards queued output. The next turn can reuse slot 0 and the rendered conversation history. The history keeps only completed chunks that reached the playback timeline before the interruption.
- The front end preserves 350 ms of pre-roll. With negligible measured playback leakage, recognition can use raw onset samples to retain leading consonants that AEC3 briefly attenuates. VAD uses AEC3-cleaned audio throughout.
- The terminal shows partial transcripts and rolling p50/p95 stage times. The log writer records the transcript, prompt, generated text, rendered prefix, outcome, and timing marks locally.
- The native release build, formatting, strict Clippy, 31 workspace tests, and three model-backed audio fixture tests passed on Windows.

### RTX 5090 voice benchmark

Ten iterations using two fixed synthetic WAVs routed through the Sonar virtual render-to-microphone path. The reply used the physical Arctis Nova Pro WASAPI output, with a separate digital loopback observing the first and last signal samples. Qwen3-1.7B ran with 29/29 layers on CUDA. The speech models ran on CPU. Each iteration measured first audio for both turns and one overlapping interruption.

| Metric | p50 | p95 | Worst | Target |
|---|---:|---:|---:|---|
| TTFA, 20 turns | 232.3 ms | 261.5 ms | 272.7 ms | ≤700 ms p50, ≤1,000 ms p95 |
| Interruption onset to silence, 10 runs | 50.5 ms | 61.4 ms | 61.4 ms | ≤100 ms worst |
| Estimated end of speech to commitment | 141.5 ms | 143.6 ms | 147.1 ms | ≤200 ms |
| Commitment to final transcript | 10.3 ms | 10.8 ms | 11.3 ms | Near zero added delay |
| LLM request to first token | 7.8 ms | 10.1 ms | 12.3 ms | ≤300 ms |
| TTS request to first PCM | 38.7 ms | 50.3 ms | 50.7 ms | ≤150 ms |

The main gate passed. All 10 interruption clips were transcribed in full and each follow-up answered correctly and reused 48 cached prompt tokens. The same fixed clips passed on the default Sonar output in three iterations, with TTFA p95 of 262.8 ms and worst interruption of 58.6 ms. A separate three-iteration smoke test with generated speech injected in memory and the default Sonar output measured 102.7 ms worst interruption, 2.7 ms over budget. Reports are in `.local/voice-bench.json`, `.local/voice-bench-sonar.json`, and `.local/voice-bench-default.json`. [Reproduction commands](README.md#measure)

### Component checks

- General English Zipformer made one word error across 66 words on two public fixtures. The smaller 20M candidate made six. On two CPU threads, the general model emitted its first partial after 1.06 s of input on both clips and took at most 13.49 ms to finalize across 20 runs.
- AEC3 reduced simulated delayed speech echo by 45.59 dB after adaptation. Silero produced zero speech starts on the echo-only interval and detected the overlapping near-end speech. A separate noise fixture produced zero speech starts during two seconds of noise alone.
- The local Ryan low FP32 synthesis worker reached first PCM in 44.4 ms p50 and 69.2 ms p95 over 15 warm requests on four CPU threads. The short cold request took 23.4 ms. Ryan INT8 took 355.6 ms p50 and 571.0 ms p95 at four threads. Supertonic INT8 at one step generated speech the recognizer could not reliably transcribe, so the shipped voice uses Ryan FP32.

## Phase 2 complete

- Rust routing sends direct questions to Qwen3-1.7B and deep questions to Qwen3-30B-A3B. The fast server reserves separate slots for replies, the planner, and two parallel specialists. The holding phrase can play while local tools and specialists run. Calculator and clock calls use strict schemas. Timer and reminder writes require explicit, committed speech.
- Personal and household memory persists in redb. Retrieval starts asynchronously alongside direct generation, and relevant results can enter a follow-up prompt. Explicit recall reads back the saved text. A scope compacts from 129 entries to 96, favoring repeated and recent facts. With 240 synthetic notes, 300 lookups took 0.134 ms p50 and 0.163 ms p95.
- Due reminders speak in the configured room while idle. Playback acknowledgement removes the reminder from the durable queue. Interruption defers it for 20 seconds. Restart, routing, owner-bound cancellation, and deferral have automated coverage.
- The original wake detector gated recognition. Smart Turn v3.2 evaluates the first 64 ms pause on a CPU worker. The voice loop requires at least 128 ms of low speech probability before an early commitment and has a 384 ms silence fallback. Speculative direct replies reuse a buffered completion only after the exact final prompt matches. A resumed or revised utterance drops the draft and its connection.

### RTX 5090 tier comparison

Twelve warmed generation probes per model and seven raw model tool-call fixtures. The dense and MoE candidates ran one at a time alongside the fast tier.

| Model | TTFT p50 / p95 | Decode p50 | Exact raw tool fixtures |
|---|---:|---:|---:|
| Qwen3-1.7B Q8_0 | 8.35 / 9.92 ms | 474.51 tokens/s | 6/7 |
| Qwen3-8B Q8_0 | 13.35 / 14.65 ms | 161.79 tokens/s | 6/7 |
| Qwen3-30B-A3B Q4_K_M | 19.42 / 20.53 ms | 333.47 tokens/s | 5/7 |

The MoE decoded 2.06× as fast as the dense candidate, so it is the deep tier. Both selected models were fully CUDA-offloaded. Their model, KV, and compute buffers totaled about 21,588 MiB. Board-wide use with Windows and both models active was 24,433 MiB. The Rust router matched 24/24 curated fixtures at 0.6 µs p95. The shipped tool layer checks supported spoken arithmetic against the model output and can supply a requested clock call. [Dense candidate](https://huggingface.co/Qwen/Qwen3-8B-GGUF) · [MoE candidate](https://huggingface.co/Qwen/Qwen3-30B-A3B-GGUF)

### Turn model checks

The local wake model triggered on both positive fixtures and stayed silent on both negatives. Wake inference took 1.03 ms p95 per 80 ms block. Smart Turn classified all six synthetic and all six public English examples correctly at a 64 ms appended pause, with 35.4 ms p95 CPU inference and feature extraction on the synthetic set. [Model setup and fixture commands](crates/turn/README.md)

The integrated acceptance replay detected wake once, estimated 38.0 ms from detection to the first cue sample, saved and recalled the same fact, returned 84 and the current local time, collected both specialist notes, kept the paused utterance in one turn, and spoke a due timer. The release build, strict Clippy, 45 workspace tests, and four model-backed tests passed. The live Windows microphone opened and shut down cleanly. `.local/phase2-replay-final.json` contains the replay record.

### Phase 2 voice latency

Fixed local WAVs passed through the Sonar virtual microphone route, with replies measured by a separate WASAPI loopback on the physical Arctis endpoint. TTFA measures the first audible reply, which can be the holding phrase for a tool or deep turn. Acoustic room timing remains unmeasured.

| Scenario | TTFA p50 / p95 | Worst interruption | Samples |
|---|---:|---:|---:|
| Direct reply and tool follow-up | 200.4 / 233.1 ms | 62.0 ms | 20 turns, 10 interruptions |
| Deep reply and tool follow-up | 197.8 / 306.8 ms | 43.8 ms | 6 turns, 3 interruptions |
| Target | ≤700 / ≤1,000 ms | ≤100 ms | |

Both gates passed. In the direct/tool run, estimated speech end to commitment was 143.3 ms p95, model TTFT was 15.1 ms p95, and TTS first PCM was 30.8 ms p95. Eleven turns logged a speculative start and cancellation, with zero draft reuses at the default settings. A separate replay with a 640 ms fallback and a 0.99 semantic threshold reused a matching draft. This verified reuse without establishing a latency gain at the default settings. Reports are in `.local/phase2-voice-bench.json`, `.local/phase2-deep-bench.json`, and `.local/phase2-spec-accept.json`.

## Phase 3 complete

- `voice` opens the native Home Signal display by default. Idle, attentive, listening, thinking, speaking, alert, and sleeping states follow the local voice loop. The scope and speaking animation use live PCM amplitude. Transcript, streamed reply, model and tool activity, and the latest and rolling stage timings come from the running engine.
- The shared toolkit draws a custom glyph grid, vector art, terminal cards, and widgets. The GPU CRT stack has adjustable scanlines, bloom, curvature, vignette, flicker, persistence, noise, fringing, and roll. Amber, green, cyan, clean, and low-power presets are available. Theme files hot-reload, and alerts use reduced effects. The gallery runs independently of the voice models.
- Wake detection publishes the visual indicator immediately and queues a short precomputed cue when sound is enabled. The audio cue respects the theme and user gain, local 22:00–07:00 quiet hours, and speech already in progress. The calculator, local clock, timers, and due reminders can populate the live card. [Run and gallery controls](README.md#display-and-style-gallery)
- The two-window gallery demo transfers the gaze and active face through a burst of static. It uses a shared 16 ms update interval. The tested transfer drew 67 frames on each window with zero skipped and a 16.54 ms p95 submit interval. The captured source window showed sleeping while the destination showed speaking. [Gallery controls](README.md#display-and-style-gallery)

### RTX 5090 render performance

Native Vulkan FIFO surfaces at 1280×800 on the 360 Hz monitor, with both CUDA model tiers resident. CPU time starts after acquiring the surface image and ends at present submission. GPU times are hardware timestamps around the render commands. Present intervals are CPU submission intervals. One 360 Hz refresh interval is 2.778 ms.

| Scene | Presented frames | CPU render p50 / p95 | GPU render p50 / p95 | Present interval p50 / p95 |
|---|---:|---:|---:|---:|
| Clean preview | 180 | 0.107 / 0.156 ms | 0.013 / 0.014 ms | 2.778 / 2.879 ms |
| Amber CRT preview | 300 | 0.113 / 0.171 ms | 0.030 / 0.031 ms | 2.779 / 2.882 ms |
| Amber with streaming voice | 26,193 | 0.100 / 0.157 ms | 0.030 / 0.031 ms | 2.777 / 2.842 ms |

The live window reported zero skipped surface frames. The rolling render statistics retain up to 4,096 recent samples. JSON reports and screenshots are under `.local/phase3/`.

### RTX 5090 voice and display latency

Ten fixed WAV pairs through the Sonar virtual WASAPI microphone, with independent digital loopback on the Arctis Nova Pro output. Both model tiers were resident and the Amber CRT display was open. TTFA includes both replies per pair and can start with a tool acknowledgement. Speech-to-display starts at the backdated Silero onset estimate and ends at submission of the first listening frame.

| Metric | p50 | p95 | Worst | Target |
|---|---:|---:|---:|---|
| TTFA, 20 turns | 202.9 ms | 242.3 ms | 244.7 ms | ≤700 ms p50, ≤1,000 ms p95 |
| Interruption onset to silence, 10 runs | 42.6 ms | 43.1 ms | 43.1 ms | ≤100 ms worst |
| Speech onset estimate to listening frame, 20 events | 39.6 ms | 43.8 ms | 44.0 ms | ≤50 ms worst |
| Wake match to first cue sample, 10 events | 24.9 ms | 33.6 ms | 33.6 ms | ≤50 ms worst |
| Wake match to indicator frame, 10 events | 1.7 ms | 2.7 ms | 2.7 ms | ≤50 ms worst |

The voice and wake gates passed. Estimated speech end to commitment was 139.0 ms p95, model TTFT was 12.2 ms p95, and TTS first PCM was 31.6 ms p95. Phase 2's comparable direct/tool TTFA was 200.4 / 233.1 ms p50/p95. The synthetic wake fixture for the original detector triggered before the final above-threshold input sample in all ten wake runs. The audible cue also started before that sample by 26.9–46.9 ms. The test measures digital endpoint timing and frame submission. Acoustic output and monitor scanout remain unmeasured. [Reproduction commands](README.md#measure)

The release build, formatting, strict Clippy, 51 workspace tests, Phase 2 voice replay, and the opt-in Vulkan readback test passed. The readback verified the custom glyphs, phosphor persistence, and static effect. A normal `voice` launch opened the microphone and display and exited on its timer. A muted wake replay still presented the indicator in 2.0 ms and recorded the wake without adding an audio latency sample.

## Phase 4 complete

- `network-core` accepts authenticated native `home-satellite` processes. The room link carries 10 ms Opus audio and state over TLS 1.3 with a pinned core certificate and an individual room token. Each satellite runs local WASAPI, AEC3, VAD, wake feedback, playback cutoff, and the native face. Occupancy observations enter through `Presence` messages and a JSON file adapter. [Deployment](README.md#network-rooms-and-two-users)
- The core verifies the voice from the captured speech segment. Competing wake detections for the same speaker are ranked by level, then server receipt time. Two enrolled users can occupy different rooms concurrently. Each gets separate conversation state, model slots, memory scope, and reminder ownership. The household scope is available for explicitly shared facts.
- A verified wake in another room preserves the user's session and reply turn. The source stops, reports the last played audio, and confirms cutoff before the destination receives the remaining PCM. A missing confirmation cancels the old reply. The face marks the handoff on both displays.
- On this Windows PC, local ERes2Net identified 12/12 held-out utterances from two enrolled synthetic voices at 800 ms of speech and rejected two unenrolled public clips. Across 20 warm inferences per clip, CPU p95 ranged from 19.2 to 21.4 ms. The tested cosine floor was 0.48 and the runner-up margin was 0.15. [Enrollment and fixture test](crates/speaker/README.md)

### RTX 5090 network voice benchmark

Three native satellite processes connected to the core over loopback TLS on the 5090 PC. Paced synthetic WAVs went through each satellite's local AEC3, VAD, wake detector, and Opus path. Sonar Chat, Media, and Gaming supplied three independent WASAPI render loopbacks. Both CUDA models were resident with eight fast slots and two deep slots at 4,096 tokens per slot. Board-wide VRAM use was 26,658 of 32,607 MiB during the run.

| Measurement | Samples | p50 | p95 | Worst |
|---|---:|---:|---:|---:|
| TTFA from end of input speech to first reply audio | 27 | 211.6 ms | 268.4 ms | 279.3 ms |
| Barge-in from interruption onset to silence | 5 | 45.7 ms | 51.2 ms | 51.2 ms |
| Handoff from last source audio to first destination audio | 3 | 71.4 ms | 77.6 ms | 77.6 ms |
| Source handoff message received to first destination audio | 3 | 96.2 ms | 100.5 ms | 100.5 ms |
| Core request to confirmed source cutoff | 3 | 56.0 ms | 56.6 ms | 56.6 ms |
| Destination wake match to first resumed audio | 3 | 228.0 ms | 290.7 ms | 290.7 ms |

The ≤700 ms p50 and ≤1,000 ms p95 TTFA gates and the ≤100 ms worst-case barge-in gate passed. One additional scheduled interruption landed in a natural pause. Its cancellation was verified and logged separately. The two input captures overlapped by 2.304 s per run, and their reply windows overlapped by 6.80–6.99 s. Each run elected one of the two rooms that heard Alice's wake, kept Bob's session distinct, and moved Alice's reply to the destination with its original turn and session IDs. The old room stayed silent for a follow-up stimulus. Both users recalled only their own saved bicycle facts in all three final trials.

An earlier calibration clipped “bicycle” at the end of a recall query. The final fixtures place that term before the end of the sentence. These measurements cover digital audio and three processes on one PC. Raw samples and calibration logs are in `.local/phase4/`. [Reproduction](README.md#measure)

The Windows release build, formatting, strict Clippy, and 60 workspace tests passed. A native satellite opened WASAPI and its Vulkan display on the RTX 5090 and authenticated to the live core. A separate single-room regression with the native display measured 222.3 ms TTFA p95 and 42.8 ms worst barge-in.

## Phase 5 implemented

- `home-ai evals` builds immutable datasets from versioned local logs, with base/input/output hashes, stable turn IDs, session/content-grouped splits, deduplication, and recorded exclusions. Completed spoken responses supply voice targets. Interrupted prefixes, errors, tool outcomes, and corrections remain separate evidence. Private memory sessions and retrieved facts are excluded from shared training.
- The Rust `home-trainer` commands invoke a pinned, offline PyTorch 2.7.1/CUDA 12.8 worker on the RTX 5090. LoRA adapters export to GGUF. Draft training fine-tunes Qwen3-0.6B on the target responses and exports a merged Q8 model. Candidate manifests bind the dataset, source model revision, runtime, code, and every output artifact. [Training commands](crates/trainer/README.md)
- Promotion compares tool JSON, arithmetic, spoken style, coding, regression checks, first-token latency, and decode throughput against the active baseline. The registry uses a process lock and atomic replacement, verifies artifact hashes again at promotion and launch, and retains the prior deployment for rollback. Failed candidates keep their evidence.
- The registered launcher carries the gate's exact prompt and draft profile. It can restore the previous deployment after validation failure or an unexpected server exit, with an expected-active check to protect concurrent promotions. Atomic pointer rollback, stale rollback rejection, and concurrent staging have regression tests.
- The experimental surgery path binds a known failure to a last-layer query-projection edit of at most 8,192 entries and a relative norm cap of 0.10. The original, edited, and restored slices and their hashes are retained. It requires the actual bound repair and the general quality gate before promotion.

### Training corpus and candidate results

The final build reads 395 local records, including 24 explicitly synthetic calibration turns produced by the local model. It retains 39 training rows and four held-out rows across 34 content/session groups. It excludes 108 interrupted records, four failures, ten empty targets, 65 truncated/performance probes, and 77 private-scope records, and deduplicates 88 targets. This corpus exercises the training infrastructure. The independent quality suite has 15 deterministic cases, each repeated three times.

| Candidate | Quality checks passed | TTFT p95 | Median decode | Gate result |
|---|---:|---:|---:|---|
| Existing Qwen3-1.7B Q8 baseline | 33/45 | 14.64 ms | 389.6 tok/s | Reference |
| LoRA, 40 steps | 30/45 | 12.60 ms | 353.9 tok/s | Rejected for tool regression |
| Trained draft, width 8 hybrid | 30/45 | 16.71 ms | 181.7 tok/s | Rejected for quality, latency, and throughput |
| Compact-prompt baseline | 30/45 | 9.46 ms | 426.8 tok/s | Compression ablation |
| Compact-prompt LoRA, 40 steps | 30/45 | 13.71 ms | 362.2 tok/s | Rejected for latency/throughput |
| Bounded surgery, 40 steps | 33/45 | 9.08 ms | 413.8 tok/s | Rejected for failed repair |

The original baseline passed all tool, style, and regression fixtures and one of three arithmetic and Rust-expression fixtures. LoRA lost a tool fixture. The trained draft also lost a tool fixture and differed from the target's greedy output. The experimental arithmetic repair still returned `24` for `9 + 7 * 3`, whose expected answer is `30`, in all three bound retests. Its general-suite speed difference did not qualify it as a successful repair. No learned artifact has been promoted from these trials.

The clean LoRA loop took 8.22 s with 1,605,632 trainable parameters and 4.29 GB peak allocated CUDA memory. Draft training took 5.91 s with 1,146,880 trainable parameters and 1.87 GB peak allocation. On the four teacher-forced held-out rows, draft response NLL improved from 1.700 to 1.407 and next-token accuracy from 53.9% to 55.3%. Compact LoRA's held-out NLL improved from 0.740 to 0.578 while the independent latency gate failed. LoRA's original-prompt NLL increased from 0.218 to 0.253. These small-corpus losses and the independent generation checks measure different behavior.

Disabling the adapters reproduced the teacher-forced base predictions. Sparse backup restoration reproduced the original tensor hash. Saved FP32 factors and the F16 GGUF adapter have separate numeric precision boundaries. Reports, manifests, rejected candidates, and the raw development retests are under `.local/phase5/`.

The local Qwen3-30B adviser also inspected the bound development failure, model configuration, and real query-projection slice statistics. Its proposal, raw advice, and evidence hashes were preserved. A proposal-bound verification run reproduced the original backup exactly and matched the saved FP32 patch factors exactly. Its F16 adapter reconstruction differed by at most 1.59×10⁻⁶. The development loss remained unchanged. A separate end-to-end `Improve-Local.ps1` run exercised proposal verification, training, exported-model evaluation, actual repair retest, gate rejection, and evidence-graph recording while leaving the active pointer on `baseline`.

### Speculative generation sweep

The speculative decoding sweep used sequential, isolated llama.cpp processes, four fixed voice/reasoning/code/copy prompts, three repeats, and a 128-token budget. It measured native draft acceptance counters, exact output hashes, speed, latency, and VRAM.

| Configuration | TTFT p95 | Decode p50 | Accepted draft tokens |
|---|---:|---:|---:|
| Target only | 10.49 ms | 474.7 tok/s | — |
| Prompt lookup | 14.14 ms | 464.4 tok/s | 0 |
| Untrained draft, width 8 | 25.43 ms | 282.5 tok/s | 70.3% |
| Trained draft, width 8 | 16.10 ms | 251.9 tok/s | 71.3% |

All configurations matched 12/12 outputs in that four-prompt sweep. The broader independent quality suite found the trained draft regression shown above. The trained draft stayed slower than target-only decoding. The full sweep includes widths 2, 4, and 8 in `.local/phase5/speculation-final.json`.

### Evidence lessons

Importing 276 local turns produced 276 tasks and 304 intent and evidence records in 386 ms. The local tutor was updated to require an exact evidence quote, check the source, and fall back to a recorded observation when model output could not be verified.

### Voice regression with registry and graph enabled

The native voice loop passed three fixed WAV pairs through the Sonar microphone route to an independent Arctis output loopback. TTFA was 202.8 ms p50 and 232.4 ms p95 over six turns, with 43.3 ms worst barge-in. One three-satellite, two-user network trial passed both private recalls, wake arbitration, and same-turn handoff. Its nine TTFA samples measured 213.5 ms p50 and 258.8 ms p95. Both overlapping interruptions stopped within 47.5 ms, and the source-to-destination audible handoff gap was 71.0 ms. The active model registry and off-audio-thread evidence journal were enabled in both regressions. Reports are `.local/phase5/voice-regression.json` and `network-regression.json`.

The release build, formatting, strict Clippy, all 84 Rust tests, and four CPU training-runtime tests passed. All new PowerShell scripts parsed successfully. The normal `home-ai` training, evaluation, and security entry points were exercised. The registered launcher started the real baseline on a separate port, the application verified its model/profile and completed a request, and that smoke-test server was closed afterward.

### Native machine-agent revision

The primary path is now `home-ai agent`, `home-ai machine`, and `home-ai lab`. The native agent uses a schema-constrained local planner, dependency-aware parallel workers, durable task budgets, command decisions, hashed receipts, quote-checked findings, and exact-command retests. Atomic status mirrors and control inboxes let voice and a second CLI inspect, pause, resume, or cancel while the runner owns the graph database. Voice shows a machine-agent status card. Local, POSIX SSH, Windows SSH, and WSL use the same machine contract; local command cancellation terminates its process tree. Kali provisioning is optional and uses actual WSL operations, with hash-checked imports and exports to new paths.

Real Qwen3-30B-A3B-Q4_K_M planning on the RTX 5090 passed three fresh inventory trials. Each completed hostname, account, and OS-version commands in two planning rounds. End-to-end times were 1,441.3, 1,286.5, and 1,055.3 ms. A separate local HTTP training-server task completed in 2,086.4 ms over three rounds, with two HEAD commands and one exact-quote Server-header finding. Its retest reproduced the observation in 21.8 ms. Completion is explicitly labelled `planner_concluded_from_receipts`; it is not an independent verification of an arbitrary task goal. Reports are `.local/native-agent/structured-summary.json`, `http-structured.json`, and `http-structured-retest.json`.

A separate CLI process paused an active 30-second command and the runner stopped in 218.0 ms, including request-process startup and polling. Native task-status speech was replayed over the established Sonar-to-Arctis WASAPI route: six turns measured 196.9 ms TTFA p50, 284.2 ms p95, and 56.9 ms worst interruption-to-silence, passing the existing 700/1,000/100 ms targets. Two of three status utterances reached the native task tool; the first was mistranscribed as “the age and status.” These are digital-route measurements, not room-acoustic measurements. Reports are `.local/native-agent/control-timing.json` and `voice-status-regression.json`.

The local Security+ tutor explained the actual HTTP receipt with a valid quote and no validation errors: first token 159.0 ms, total 508.0 ms. Planner proposals are excluded from teaching evidence, and the native task's declared scope accompanies its actual receipts. An earlier unconstrained planner executed the inventory commands but exhausted its budget after repeatedly emitting invalid completion reports; that failed run remains in `inventory-final.json`. Structured decoding, explicit completion examples, and preserved validation feedback resolved the three repeat trials. These small fixtures establish the tested paths, not broad penetration-testing quality.

Final release builds, formatting, strict workspace Clippy, and all 112 Rust tests passed. Tests cover real local commands, literal and Unicode argv/file handling, bounded output, timeout and descendant cleanup, ownership, graph evidence, approvals, live controls, parallel/dependent work, budgets, schema transport, fabricated quotes, receipt tampering, prompt boundaries, retest reservation, and Windows PowerShell UTF-8 JSON. WSL reported no registered Linux distributions at the time of those tests.

### Browser, HTTP, and desktop diagnostics

The Chrome/Edge extension captures method, status, and elapsed time for one user-selected loopback `/health` tab. A disposable Edge profile recorded a real reload at 2.6 ms and exported one observation. The release CLI read that export and omitted the original address and port. Offline HAR summaries also omit credentials, bodies, and raw URLs. The browser and HAR evidence is in `.local/desktop-diagnostics/browser-live.json` and `browser-live-summary.json`.

The standalone HTTP recorder forwarded two requests to one fixed localhost health endpoint. GET and HEAD returned 200. A query request returned 400 and a credential-bearing request returned 403. The JSONL report contained outcome, status, elapsed time and byte count. The Windows desktop CLI inspected and captured a dedicated 340 × 200 window, then delivered one click to its button. Those actions and BMP verification took 119.4 ms. The recorder and controls are independent of the task planner. See `.local/desktop-diagnostics/health.jsonl` and `fixture-9889486781.json`.

The 5090 completed three read-only Windows inventory commands in two planning rounds and 1,426.9 ms. The release machine CLI also completed an exact UTF-8 file round trip on Windows. The initial Kali install requested a Windows restart. The subsequent install and guest tests are recorded below.

Release builds, formatting, strict Clippy, all 119 Rust tests, and browser extension JavaScript syntax checks passed. The new browser and proxy paths cover loopback health traffic. The desktop path covers explicit foreground capture and single-click control on Windows.

### Kali guest verification after restart

The official Kali Linux Rolling image registered and booted as WSL 2. `lab verify --linux-user nobody` verified Kali identity, kernel `6.18.58.1-microsoft-standard-WSL2`, effective UID 65534, and an exact UTF-8 file round trip with cleanup in 13.39 s. A separate `machine exec` run also returned UID 65534. The test used the guest's existing `nobody` account. Interactive personal account setup is separate.

The Qwen3-30B planner on the RTX 5090 proposed one `uname -r` command, waited for approval, and reported the observed kernel from the successful guest receipt. It completed in two planning rounds. The initial proposal took 423 ms, and execution plus the final summary took 11.44 s after approval, including the 11.11 s cold guest command. In the original three-command inventory trial all three approved reads succeeded, but the planner proposed duplicates twice and the task was cancelled.

Reports are under `.local/desktop-diagnostics/`, including `kali-verify-after-restart.json`, `kali-machine-exec.json`, `kali-readonly-smoke-timing.json`, `kali-agent-timing.json`, and `kali-status-verified.json`. These checks exercised the Windows 5090 host and direct Kali WSL 2 transport. The SSH test is recorded below.

### Successful command repeat prevention

The planner rejects a new proposal that repeats the same machine, exact arguments, and working directory of a command with a successful receipt in the current task. It points the model to the original receipt before creating any new approval or execution record. It rejects the whole proposal so dependency indices retain their meaning. Failed and timed-out commands remain eligible for retry. Explicit finding retests still use their separate path.

The unchanged full Kali inventory finished in three planning rounds on the 5090. After the initial approvals, `uname -r`, `id -u`, and `cat /etc/os-release` each executed exactly once as `nobody`. The model generated one duplicate proposal. The guard rejected it automatically, and the next round returned a completed summary with the observed WSL 2 kernel, UID 65534, and Kali Rolling identity. No further approvals or manual resumes were needed. The first proposal took 845 ms, and completion after initial approval took 12.51 s, including the 11.1 s cold guest command. Receipts and raw planner responses are in `.local/desktop-diagnostics/kali-dedup-e158f76ad3/timing.json`.

The release build, formatting, strict Clippy, and all 120 workspace tests passed. The regression test forces a repeat with a different timeout and a dependent action, then checks that only the original command executes and that the agent completes from its receipt.

### Two-round Kali inventory

The model now chooses a `continue` or `complete` response before it can generate command arguments. A `complete` response accepts a summary and findings. It has no command field. The planner asks the model to compare the goal with successful receipts before choosing to continue. The existing duplicate guard and evidence checks remain in place.

The unchanged full Kali inventory on the RTX 5090 finished in exactly two rounds with zero rejected proposals. The raw responses contain one `continue` with `uname -r`, `id -u`, and `cat /etc/os-release`, then one `complete` with the observed WSL 2 kernel, UID 65534, and Kali Rolling identity. All three guest commands ran once as `nobody`. The first plan took 966 ms. The task completed in 12.72 s after the initial approvals, including about 12.13 s for cold guest startup and its first commands. No subsequent approval or manual resume was needed. The report and raw responses are in `.local/desktop-diagnostics/kali-decision-da606bc44c/timing.json`.

Release build, formatting, strict Clippy, and all 120 workspace tests passed. The planner contract tests cover both choices after a successful receipt and reject a response that includes commands in the completion branch or includes both branches.

### Two-round Kali inventory over SSH

The RTX 5090 planner ran the same read-only Kali inventory through Home AI's SSH transport. Windows OpenSSH authenticated over WSL's loopback forwarding with a disposable SSH key and strict host-key verification. Kali's SSH log recorded three authenticated sessions, each restricted to the corresponding inventory command. `uname -r`, `id -u`, and `cat /etc/os-release` each ran once and exited successfully as the non-root test account (UID 999).

The raw planner responses show exactly two rounds with zero rejected proposals. The first proposed the three reads. The second returned `complete` with the observed kernel, UID, and Kali Rolling 2026.2 identity. The first plan took 713 ms, and the run completed in 2.25 s after the initial approvals without another approval or resume. Individual SSH commands took 183–266 ms with the guest already running.

Verified removal of the temporary guest account, loopback listener, Windows SSH key pair, and host-key pin. Reports are `.local/desktop-diagnostics/kali-ssh-df2f36bcf5/timing.json`, `sshd.log`, and `fixture-cleanup-verified.txt`. This run exercised the Windows-to-Kali WSL 2 SSH path on the same PC.

The check is now reusable through `pwsh -NoProfile -File .\scripts\Test-KaliSshInventory.ps1`. It validates the two raw planner responses, three successful receipts, three authenticated SSH sessions, and the observed inventory values. It runs cleanup even when verification fails, and cleanup must pass before the test reports success. The guest helper permits only the exact three inventory commands and handles PAM processes that can briefly outlive the SSH session.

The reusable script passed on the RTX 5090 with exactly two planning rounds, zero rejected proposals, and three authenticated sessions. The initial plan took 730 ms. Completion took 950 ms after the initial approvals. The script verified removal of the guest account, listener, identity files, and host-key pin. See `.local/kali-ssh-regression/7584abffbf/timing.json`, `sshd.log`, and `fixture-cleanup.txt`.

### Integrated launch, personalities, and local voice cloning

`Start-Assistant.ps1` launches the voice app and starts any missing stock CUDA model tier. It stops only the model processes it starts. The voice loop runs on its own Windows thread for both headless and display modes. The launch smoke test reached `Mira ready` with a cloned voice after correcting a headless stack overflow. Three built-in profiles identified themselves correctly in live 5090 replies. Profiles can pair custom speaking instructions with a dedicated voice.

The `voices` commands list profiles, record a local reference, enroll a clip for one profile, and synthesize a WAV preview. PocketTTS runs locally in the existing speech worker and uses the same cancellation path as Piper. The optional 98 MB model is pinned by SHA-256. A synthetic Sonar feed recorded an exact five-second 24 kHz mono WAV. In an isolated enrollment test, only Mira acquired a saved reference, and its next preview used PocketTTS. A two-voice synthetic comparison placed each output closer to its own reference than to the other. This confirms reference conditioning on those fixtures. Personal voice similarity and listener preference still need household samples.

On the 5090 host, the stock profile reached first audio at 212 ms p50 and 256 ms p95, with a 43 ms worst interruption. Cloned Mira reached 388 ms p50 and 681 ms p95, with a 53 ms worst interruption. Each run measured six turns and three interruptions on the Sonar-to-Arctis digital WASAPI route. Both met the 700/1,000/100 ms gates. The stock run also rendered the named face on the 5090, with 0.168 ms p95 CPU render time and 2.81 ms p95 voice-state-to-present time. The Phase 2 replay passed wake and its negative control, memory recall, tools, deep replies, speculative cancellation, and proactive reminders.

Release builds, formatting, strict workspace Clippy, and all 123 workspace tests passed. Reports are under `.local/assistant-checks/`, including `acceptance-summary.json`, `assistant-capabilities.json`, the stock and Mira latency reports and the stock render report, and `pocket-regression/summary.json`.

### Assistant settings, desktop actions, local models, and swarm

The native Settings panel saves the active profile’s name, the household wake phrase, and the deep model. The launcher applies saved selections on the next start. The one-thread English keyword model was introduced for custom phrases. A Windows desktop intent handles app launch, volume, mute, media toggle, and minimize. A single “Hey Mira, open Calculator” replay recognized the custom wake, routed the complete command, and reported the Calculator action. The estimated wake cue took 38 ms from detection, and the spoken confirmation began 265 ms after the end of speech. The live Windows action also opened a Calculator window.

The 16.53 GB Inkling AD-Q4_K GGUF was installed and verified by SHA-256. The launcher uses the side-by-side llama.cpp b12600 CUDA runtime for Inkling and keeps Qwen Fast available for routine replies. The native Swarm panel and CLI let the user choose the manager and each specialist model. The manager validates assignments against the selected roster, runs up to three text specialists concurrently, and combines their results in one report.

The same seed-starting project ran on the RTX 5090 with Qwen Fast and Inkling specialists. Both requests finished with both workers and the final report present, and zero worker errors. With Inkling as manager the run took 13.57 s, including 268 ms to the planner’s first token. With Qwen Fast as manager it took 6.88 s, including 35 ms to the planner’s first token. The Qwen manager produced a shorter report. Reports are under `.local/inkling-smoke/`.

The live window saved a test name, wake phrase, and model selection. On restart the launcher displayed “Mira Desk ready” with “Hey Mira” and started and stopped its own Inkling process. The native Swarm panel completed a project with Inkling as manager and Qwen Fast as a worker. A deep voice comparison spoke a holding phrase after 221 ms and reached the first substantive Inkling token after 822 ms, both measured from the end of input speech. Inkling finished that response in 73 of 96 tokens.

The headless satellite build removes the face and GPU dependency tree. It encodes microphone audio and wake pre-roll in the network sender and preserves packet order. Local playback interruption stays on the satellite. Three audio-only satellite processes passed the Windows Opus/TLS loopback replay. Across nine replies, first audio took 223 ms p50 and 282 ms p95. Two interruptions took up to 43 ms, and one room handoff had an 81 ms audio gap. Both private recalls passed. Physical Raspberry Pi timing remains to be measured. See `.local/inkling-smoke/headless-network.json`.

The fixed-WAV fast voice gate on the dedicated Sonar Chat route passed. Across six replies and three interruptions, first audio took 199 ms p50 and 227 ms p95, with a 50 ms worst interruption. The native display had 0.199 ms p95 CPU render time and 2.68 ms p95 voice-state-to-present time. A separate trial with newly generated clips on the Arctis output peaked at 159 ms interruption, above the 100 ms target. The fixed-WAV attempt on that output had a signal before the input timestamp and produced no valid timing report. See `.local/inkling-smoke/fixed-chat-latency.json`, `chat-render.json`, and `fast-latency.json`.

Release builds, formatting, strict workspace and audio-only Clippy checks, 139 workspace tests, and both native wake model fixture tests passed.

### Voice swarm, Chrome navigation, and live settings

A spoken project starts a background swarm with one manager and up to two specialists selected through **F3 · Use for voice**. Progress waits for an idle voice turn, and completed reports can be read in parts. In the native window, the roster saved with Inkling as manager and Qwen Fast and Inkling as specialists.

On the RTX 5090, the synthetic voice replay acknowledged the project 240 ms after the end of speech. Both model workers succeeded, and the complete project took 19.89 s. While it ran, the assistant described its status, answered the independent calculation and clock request with 210 ms to first audio, and spoke an automatic progress update before the final report announcement. The replay also exercised the recognizer’s “projected” rendering of “project to.” The reusable regression is `scripts/Test-VoiceSwarm.ps1`. See `.local/voice-swarm-20261126-072654-a2889912122c4fac9dfe860a079fb483/summary.json` and `replay.json`.

The voice replay converted “Open Chrome and go to example dot com” to `https://example.com/` and selected the concrete Chrome navigation action. The production Chrome launcher made an HTTP request to the exact expected loopback path and query using a disposable browser profile. The speech replay used preview access.

The existing Windows window changed from the default profile to Mira Lab, switched its wake detector to “Hey Mira,” and loaded Inkling from a Qwen Fast starting selection. The Settings panel confirmed all three changes without a restart. The owned Inkling CUDA server became ready in 16.7 s with two inference slots. The fast model stays available during managed deep model loading, and deep model changes wait for active in-app projects. Test settings and Chrome replay evidence are under `.local/live-voice-check/`.

The regular Windows PowerShell launcher also started the stock Qwen configuration, reached the ready state with the saved name and wake phrase, and closed all its inference listeners at exit. Formatting, strict workspace Clippy, all 147 workspace tests, and the isolated Chrome launch test passed.

### Shared projects, room screens, and messaging

The native Swarm panel and the local voice session share one current project. The panel shows the manager and worker models during progress and keeps the finished report available while the session is open. Typed projects are available through spoken status and report requests. Cancellation targets the exact displayed project ID, and network sessions keep separate projects for their verified users.

On the RTX 5090, the native `Test-VoiceSwarm.ps1 -Display` replay tracked one project ID from the spoken start through progress and completion. Both Qwen Fast and Inkling workers succeeded. The assistant answered a separate calculation and clock question before delivering the final report. The project used 19.78 s of wall-clock model work. The display showed both specialists finished and the manager writing the report. A separate run observed a foreground status request interrupting an automatic stage update, with 42.8 ms from barge-in to estimated silence. See `.local/voice-swarm-20261127-065747-802b7f33054b41e780a45760c2d63b02/`.

Connected room satellites can take over the face and audio after an authenticated spoken room command. An explicit transfer checks for an available target and waits for source cutoff before moving the same verified session. The default satellite build can fill a dedicated screen with `--fullscreen`, and the headless build remains available for audio-only Pi rooms.

The two-satellite Windows loopback replay moved an enrolled speaker from Room A to Kitchen after “Switch to the kitchen screen.” The confirmation played only in Kitchen, and follow-up speech recalled the private fact saved in Room A under the same session. Handoff control took 29.1 ms, first destination audio followed cutover by 118.2 ms, and the end of the spoken command preceded first destination audio by 274.6 ms. The source room was playing an earlier reply when the move command began. That reply took 234.0 ms to fall silent from the command's onset in this fixture. The test removed both temporary room tokens and the core key. See `.local/phase4/room-screen-2c2b1a9d491d465c8c47f0b47f75b65f/summary.json`. Physical Pi hardware remains to be tested.

Discord and Telegram can reply to approved users in a configured channel or chat using the local fast model. Mock service tests exercised authorization, initial history skipping, one model reply, and delivery to the original destination for both providers. Live provider delivery still needs the household's bot tokens and chat IDs.

Formatting, strict workspace Clippy, all 158 workspace tests, and the audio-only satellite test passed.

### Trusted project folders and spoken approvals

The Windows assistant starts with project access locked. **Permissions** or **F4** opens the panel, which can browse for a folder, display its full path, select a trusted workspace, and revoke trust. The corresponding voice commands cover setup, selection, review, locking, and revocation. A trust decision persists across launches. Selecting a workspace applies to the current session.

Local voice requests to trust a folder, read a project file, save a swarm report, or control the desktop go through the same one-time approval flow. The exact action and four-digit code appear on screen. The assistant accepts a spoken matching code or a click on **Approve once**. The approval expires after 75 seconds and is cleared by denial or locking. File access uses Windows handles scoped to the selected folder. Supported operations are bounded text reads and creation of new text or Markdown reports in the folder itself. The native file layer rejects traversal, reparse points, and hard-linked files. Permission replies and codes stay out of the interaction log and model conversation history.

The live RTX 5090 smoke test used synthetic speech through the Sonar virtual microphone. It opened the panel by voice, trusted a disposable folder from the spoken path, accepted the on-screen code by voice, denied a Calculator launch, and revoked the folder by voice. The six successful permission turns reached first audio in 190.3–228.1 ms after the end of speech. The group included a 228.1 ms spoken approval reply. A second run confirmed that “Lock permissions” cleared a new Calculator request and reached first audio in 211.7 ms. The tests left no Calculator process, revoked the disposable folder, and kept the approval code out of the normal logs.

Formatting, strict workspace Clippy, and 177 workspace tests passed. Eight opt-in tests were skipped by the default suite. The regressions cover restart locking, stale and incorrect approvals, expiration, denial, revocation, folder identity, and preservation of existing files. The Windows mock messaging listeners now reset accepted sockets to blocking mode before reading requests. Project permissions are local to the Windows assistant. Network satellites keep their separate desktop speaker allowlist.

### Swarm edits and isolated project tests

The swarm reads an explicitly named UTF-8 source file inside the selected trusted folder. Local specialists suggest changes and the manager returns a bounded exact replacement. Permissions shows the full scrollable diff and asks for a fresh spoken or on-screen approval. The file is checked again before writing, and a changed file or workspace invalidates the proposal. A denied edit leaves the file intact.

“Run project tests” proposes a separate exact command. The current runner supports standard-library Python `unittest`, including conventional `tests/` folders. It uses the bundled interpreter and a read-only copy of approved Python sources in a Windows AppContainer, with a 30-second process limit, bounded output, and no network or child-process access. The Swarm panel shows exit results and test output.

The live RTX 5090 run used Qwen Fast for the manager and specialist and synthetic speech through Sonar. A rejected diff left the original hash unchanged. On the successful run, the typed edit request produced a one-line `RESULT = 4` to `RESULT = 5` diff. The fixture still had its original bytes at review. Spoken approval applied the exact new bytes in `calc.py`. A spoken test request opened the exact command, and a fresh spoken approval ran it. The Swarm panel showed one passing test and the assistant spoke the result. First audio for the edit and test approval replies took 209.5 ms and 206.1 ms. The recognizer misheard the synthetic filename, so the successful edit started from a typed path.

The Windows release build, formatting, strict workspace Clippy, and 188 workspace tests passed. Both opt-in AppContainer checks passed on the 5090 host. The isolation check ran five assertions covering local imports, denial of project writes, denial of a private host-file read, denial of a network connection, and denial of child processes. The discovery check covered root and conventional test directories and caught a deliberately failing assertion.

### Multi-file voice edits and isolated Cargo tests

“Project files” reads numbered paths from the active trusted folder. Numbers refer to the last catalog for that folder and stay consistent across its pages. A workspace change clears those numbers. Explicit filenames support spoken separators and spelling. The swarm can coordinate changes across up to four selected files and presents one complete, scrollable diff. It verifies every original before writing and rolls back earlier changes if a later file cannot be written.

“Run Cargo tests” has its own approval and shows `cargo.exe test --offline --locked` before execution. The Windows runner stages a read-only Rust source snapshot and the installed stable MSVC toolchain with the linker and SDK files needed for tests. The compiler and test programs run in a network-isolated AppContainer with disposable build output. Supported projects have a root manifest and lockfile and use the standard library or dependencies inside the trusted project.

The RTX 5090 smoke test used Qwen Fast and synthetic speech through Sonar. Spoken trust setup selected the fixture. “Project files” listed `src/alpha.rs` and `src/beta.rs` as files three and four. The spoken edit request produced both changes in one diff, and byte checks confirmed that neither file changed before approval. The first spoken code applied the exact two-file diff. “Run Cargo tests” displayed the fixed command with a different code. After the second spoken approval, Cargo built the fixture in 0.87 s and the coordinated-values test passed. The edit and test approval replies reached first audio in 234.8 ms and 206.3 ms. The run used no typed paths or approval codes.

The release build, formatting, strict workspace Clippy, and 195 workspace tests passed. Three opt-in Windows runner tests also passed. They covered Cargo compilation and execution, denial of source writes and access to private host files or loopback, and the existing Python isolation and discovery behavior. The file regression forced a late conflict and confirmed rollback preserved the competing file. Live logs and the verified fixture are under `.local/swarm-cargo-check/`.

### Voice-approved Cargo repairs

After an approved Cargo run reports an actionable compiler error or failed assertion, the swarm uses bounded diagnostics and eligible Rust files from that exact tested snapshot to propose a repair. It shows the diff in Permissions and waits for a fresh approval. After the repair is approved and applied, it stages the exact offline, locked Cargo command for a separate rerun approval. The Swarm panel retains the failed test output during review. Changes to the workspace or tested files invalidate the repair or rerun. The workflow stops if the same source snapshot fails again.

The live RTX 5090 test used Qwen Fast and synthetic speech through Sonar. The first spoken Cargo approval ran the disposable fixture, whose `returns_five` integration test failed with actual value 4 and expected value 5. The swarm automatically proposed a one-line `src/lib.rs` fix. All four files matched their original bytes until the spoken diff approval. After that approval, the source matched the exact reviewed change and the manifest, lockfile, and integration test matched their originals. The assistant prepared `cargo.exe test --offline --locked` for another spoken approval. The rerun then reported one passing test and zero failures in Swarm. Some synthetic codes needed a replay. The fixture and logs are under `.local/swarm-repair-check/`.

Formatting, strict workspace Clippy, the release build, 203 workspace tests, and three opt-in Windows isolation tests passed. Regressions cover path selection and diagnostic bounds, sparse repair diffs, stale snapshots, and distinct approvals for the fix and rerun.

### Voice-approved Git commits after Cargo passes

After Cargo passes in a trusted Git for Windows checkout, Permissions can show the current branch, configured Git author, exact commit message, and complete diff of the approved swarm changes. The local commit requires a new spoken one-time code. The assistant checks the reviewed branch, parent, clean index, and tested files again before committing. It preserves unrelated working files and skips Git hooks and filters. This workflow uses a regular checkout on a named branch, with tested file bytes matching either the approved changes or Git HEAD.

The approval display separates the four digits. The recognizer also accepts grouped spoken numbers such as “eighty-nine fifteen,” polite wording, and common digit homophones. An incomplete approval gets a short retry prompt. The action still requires the matching code and the explicit approval phrase.

The live RTX 5090 smoke test used Qwen Fast and synthetic speech through the Sonar virtual microphone. The initial Cargo run failed, the approved repair changed `src/lib.rs` from 4 to 5, and a separate approval ran `cargo.exe test --offline --locked` again. The rerun reported one passing test and zero failures. The Git review showed the exact diff and the message “Fix failing Cargo tests,” with the original HEAD and an empty staged diff still in place. The separate spoken commit code worked on its first attempt. The earlier Cargo rerun code took one replay, which succeeded when spoken digit by digit. The verified fixture commit `b92e433` contains only `src/lib.rs`, with the reviewed message, original parent, and a clean working tree. The commit approval reply reached first audio in 785.9 ms. Logs and the fixture are under `.local/swarm-commit-check/`.

The release build, formatting, strict workspace Clippy, and 208 workspace tests passed. The suite includes three native Git regressions covering exact commit contents, preservation of unrelated files, hook suppression, and refusal of staged changes or stale test inputs. The three opt-in Windows isolation tests also passed.

### Voice-approved GitHub feature branches and draft pull requests

A local swarm commit based directly on the GitHub default branch can continue to a push review. Permissions shows the authenticated GitHub account, repository and visibility, exact commit, base, and new `swarm/` feature branch. A separate voice code authorizes creation of that branch. Git can create only the reviewed branch at the reviewed commit. After the push, Permissions shows the draft pull request destination, head, base, title, and body and waits for another voice code. Swarm keeps the local commit and test output and reports the resulting PR URL. “Publish swarm changes” resumes the next step within the active trusted workspace session.

The Cargo rerun retry came from the streaming decoder dropping the end of the last spoken digit. Confirmation-shaped utterances now get 350 ms of additional zero-valued decoder input at finalization. This supplies more right context without extending microphone capture. With the original audio cutoff, offline replays of the earlier phrase recovered the exact code in 42 of 42 trials across frame offsets, usable input gains, and echo settings, up from 0 of 42. Median and p95 padded decoder finalization were 21.6 ms and 24.2 ms. “Approve request” and the exact four digits still control approval.

The live RTX 5090 test used Qwen Fast and synthetic speech through Sonar. The assistant repaired the failing Cargo fixture, accepted the grouped rerun code on the first attempt, passed the test, and made the separately approved local commit `8f3f115`. The rerun approval reached first audio in 221.6 ms. “Publish swarm changes” correctly reported that publishing requires a GitHub HTTPS origin for the disposable checkout. Logs and fixture files are under `.local/swarm-publish-check/`.

A disposable bare Git remote confirmed that only the exact reviewed commit reached the fresh branch. A loopback GitHub API checked the draft request body, head and base, and refusal when the reviewed head moved or the reply was not a draft. The permission regression rejected the previous approval code and panel approval for publication. These checks used local fixtures. The GitHub API permits branch movement between the final ref check and creation. When the returned refs differ from the review, the assistant reports the mismatch.

The release build, formatting, strict workspace Clippy, 216 workspace tests, and three opt-in Windows isolation tests passed.

### Private GitHub voice acceptance

On November 28, 2026, the RTX 5090 assistant used Qwen Fast and synthetic voice through Sonar to trust a disposable Cargo project, run its failing test, review and apply a one-line repair, pass the separately approved rerun, and create the separately approved local commit `83dbf2f`. The rerun code worked on its first attempt and reached first audio in 212.4 ms.

The real GitHub fixture was created private with only the four synthetic project files. Independent GitHub API checks confirmed that the repository had only the original `main` and zero pull requests while the push review was open. The first spoken publishing code created one `swarm/` branch at `83dbf2f`. GitHub still reported zero pull requests. Reusing the push code left the draft approval pending and the pull request count at zero. Only the new spoken code created draft pull request #1. The API confirmed its open draft state, exact title and body, reviewed head and base, and private repository. `main` remained at the seed commit. The spoken draft confirmation reached first audio in 2.85 s. The Swarm panel displayed the draft URL. The private repository and draft are retained for inspection, with local fixture trust revoked and the proof files saved under `.local/swarm-real-private-check/`.

### Project navigation, recovery, and display

The trusted-project flow now reviews literal source searches and shows matching paths and line numbers in the scrollable Permissions pane. Opening a nested file takes its own approval. Edit and repair proposals use relevant conventions from the first 4 KiB of a root `AGENTS.md` and check the captured guidance again at approval. “Undo last project edit” shows an inverse diff before restoring the latest uncommitted batch of existing files. If a file changes during review, the whole restore stops. The README lists the supported coding workflow and its local, voice-first advantages. The built-in local test runners cover Rust and Python, and swarm jobs are scoped to the active session.

The default console uses an ivory nameplate, restrained cassette-label stripes, walnut-colored rails, graphite display glass, and a segmented face. The upper-left header shows only the assistant’s name. The room label moved to Conversation. The 1280 × 800 RTX 5090 Vulkan preview presented 90 frames with zero skips, 1.064 ms p95 CPU render time, and 0.031 ms p95 GPU render time. A preview and measurements are under `.local/face-refinement/`.

Formatting, strict workspace Clippy, the release build, 221 workspace tests, three opt-in Windows isolation tests, and the native GPU glyph and phosphor regression passed.

### Voice-approved pull request readiness and merge

“Mark pull request one ready” and “Merge pull request one” start independent reviews for the numbered PR in the selected trusted GitHub checkout. The passing Cargo snapshot must match the exact PR head in Git, and its sole parent must match the reviewed base. Permissions shows the account, repository visibility, local Cargo result, GitHub checks, and the complete bounded text diff. The desktop requires a new voice code for each action. Pending or unsuccessful posted checks block merging. GitHub can also refuse the merge under its repository rules.

Before writing, the assistant revalidates the trusted checkout and the GitHub repository, pull request, refs, diff, and checks. GitHub accepts an expected head SHA for a merge. The assistant checks the base before submission and verifies the resulting merge commit’s parents and tree afterward. [GitHub merge API](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)

On November 28, 2026, the RTX 5090 assistant replayed the full voice sequence through Sonar against the previously created private PR #1. The isolated Cargo run passed for commit `83dbf2f`. Both approval previews showed the local pass, zero posted GitHub checks, and the one-line `src/lib.rs` diff from `4` to `5`. A spoken merge request while the PR was still a draft produced no approval. The fresh ready code opened it for review while GitHub still reported it unmerged. Replaying that code at the merge prompt was rejected and left the PR unmerged. The separate merge code created `db06522` on the private repository’s `main`. Independent API verification confirmed the reviewed base and feature parents in order and the exact tested tree. Local trust was revoked and the proofs are under `.local/swarm-ready-merge-check/`.

The first merge succeeded on GitHub while the assistant’s receipt check failed because the current REST API had removed the `merge_commit_sha` field. The receipt now uses GitHub’s GraphQL merge commit field and bounded read-only confirmation. This recovery sends one merge request, then checks the receipt and commit through reads. The GraphQL receipt was verified against the real merged PR. [GitHub REST API breaking changes](https://docs.github.com/en/rest/about-the-rest-api/breaking-changes#version-2026-03-10)

Formatting, strict workspace Clippy, the release build, 233 workspace tests, and three opt-in Windows isolation tests passed. Regressions cover incomplete diffs, pending and unsuccessful checks, stale checkout or PR data, and verification of a delayed merge receipt after a single write.

### Voice-approved repair from GitHub Actions logs

“Fix checks for pull request” with its number reads a failed Actions job for the exact current PR head and trusted checkout. The swarm reduces the log to bounded Rust diagnostics and proposes an edit against the matching sources. The operator separately reviews the edit, isolated Cargo run, local commit, and branch update. The last voice approval advances the same feature branch by one exact commit. GitHub then starts a fresh pull-request workflow at the repaired SHA. GitHub reruns of existing jobs use the original SHA. [GitHub rerun behavior](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs)

The feature update checks the old branch tip, the approved repair, and the failed attempt immediately before pushing. Ready and merge reviews can attest a bounded linear feature history against the exact PR base. Merge requires successful Actions runs on the current repaired head, including when check results have yet to appear. Standard GitHub repository merge rules still apply.

On November 28, 2026, the RTX 5090 assistant replayed spoken commands and approval codes through the Sonar virtual microphone against a real private PR #2. Isolated Cargo passed on `31fbb1b`, but the assistant refused to offer a merge approval because the Actions run had failed. The swarm read the failed assertion and proposed a one-line `src/lib.rs` change from `4` to `5`. The edit, isolated Cargo run, local commit, and CI update each required a fresh voice code. Replaying the edit code at the CI prompt was rejected, and an independent GitHub read confirmed the remote commit and failing run were unchanged at that point.

The separate CI approval advanced the PR to `8847720`. the Actions run and its `Cargo fixture` check both completed successfully for that exact commit. A new spoken merge request showed the passing check and final diff in a separate approval. The merge was declined and verified locally and through GitHub. The private PR remains open and the test folder's trust was revoked. The live run completed before a merge request could be checked while CI was queued. The automated gate test covers absent, queued, in-progress, failed, stale, and successful runs. Local receipts are under `.local/swarm-actions-check/`.

Formatting, strict workspace Clippy, the release build, 241 workspace tests, and three opt-in Windows isolation tests passed. The final workspace run used one test thread after a loopback HTTP fixture timed out during a parallel run.

### Slow Actions merge gate

On November 28, 2026, the RTX 5090 desktop assistant replayed spoken commands and codes through Sonar against a new private PR #1. A local Cargo pass and a spoken ready approval started the Actions run for `534cccd`. The check took 432 seconds. When the workflow and its check were in progress, a spoken merge request produced no approval. The queue cleared before a separate live merge request could be evaluated. The automated gate verifies queued and running workflows, including when the job check or PR association has yet to appear.

After the exact-head run and check succeeded, a new spoken merge request showed the passing check and the `src/lib.rs` change from `4` to `5`. Reusing the ready code was rejected. The fresh merge code produced `3fffdb3`. Independent GitHub reads verified the merge actor, the reviewed base and feature parents, and the tested tree. Local fixture trust was revoked and the checkout archived. Receipts are under `.local/swarm-slow-ci-check/`.

### Internet access and research

The desktop Internet switch defaults to Off, persists separately, and takes effect immediately. It gates public web research, authenticated GitHub requests and Git transport, and browser launches or navigation through the assistant. Switching Off cancels active research and GitHub requests. Local models and household room sessions remain available. Separate processes and Windows network access use their own controls.

On the RTX 5090, switching Off blocked spoken research and a spoken GitHub merge request in the same desktop process. Switching On restored access. A spoken request about the Galilean moons returned five Wikipedia sources and read a complete excerpt about Galileo’s discovery with its source number. The research path verifies model-selected excerpts against the retrieved text and can read a complete source sentence when the selected excerpts fail validation. General web search uses a configured Brave key. The live test used the Wikipedia fallback.

### Custom agents, project rosters, and voices

The native Agents panel saves a name, personality, local model, and optional voice WAV. Spoken commands switch the active speaker or prepare the next project roster. Custom managers and workers use their saved personality and model when they run as a group. A manager can propose an exact roster and one new profile. The application shows the plan and waits for a one-time spoken approval before writing the profile or launching workers. The active speaking agent uses its configured local PocketTTS reference when selected.

On the RTX 5090, Cedar and Maple were saved in the native panel with different WAV references. Spoken number commands selected each agent, and both completed replies in their configured voices with the correct names. A denied manager roster kept the profile store unchanged. A later approval created Seedling Guide and ran its assigned task. A separate spoken project assigned every available worker. Cedar managed, and Maple on Inkling and Seedling Guide on Qwen both returned results. The resulting profile, voice, and project receipts are under `.local/custom-agent-check/`.

The release build, formatting, strict Clippy, 267 workspace tests, and three opt-in Windows isolation tests passed. The GitHub review fixture now switches accepted Windows loopback sockets to blocking mode before reading requests.

### Swarm progress and results in each agent’s voice

Voice-started named projects speak short worker updates and results in each worker’s configured PocketTTS voice, followed by the manager’s summary in the manager’s voice. Voice loading runs in the background and is bounded per project. The desktop identifies the current swarm speaker in its activity panel. The same playback and interruption path serves foreground replies and swarm announcements. Foreground speech takes priority. When it cuts off an announcement, the project continues and later announcements remain queued. Say “Read agent Maple report” to replay a saved result in its assigned voice without rerunning the work.

On November 28, 2026, two live desktop runs used the RTX 5090, Sonar’s virtual microphone, and Arctis WASAPI playback. Cedar managed on Qwen, Maple worked on Inkling, and Willow worked on Qwen. The baseline completed seven announcements using three distinct local WAV references. The interruption test spoke “Calculate nine times eight” over Maple’s audible result. Independent WASAPI captures measured 29.3 ms from microphone onset to output silence, and the assistant’s playback trace measured 42.7 ms. Both were within the 100 ms barge-in target. The foreground assistant spoke the correct result, 72, and Cedar completed the synthesis afterward. “Read agent Maple report” replayed the same result in Maple’s voice on the same project. Receipts are under `.local/swarm-agent-voices-check/`.

The release build, formatting, strict workspace Clippy, and 270 workspace tests passed.

### Two-room swarm voice pilot

The network core loads the saved custom-agent catalog and keeps agent assignments, active projects, announcements, and report replay in each enrolled user’s session. When the user wakes in another room, the core moves that session and its in-progress playback to the destination. The core synthesizes the custom voices and each satellite renders the streamed audio. New background speech waits while the satellite verifies the active user’s next utterance. “Play agent number two report” uses the number from “List agents” when a name is hard to recognize.

The live satellite’s `--timing-report` records wake cue, first reply audio, handoff, and barge-in events using estimates from the local audio device clock. A shared recording clock is needed for the audible gap between physical rooms. [Live measurements](crates/satellite/README.md#measure-a-live-room)

The RTX 5090 replay ran two Windows satellites over loopback TLS with separate WASAPI outputs and prerecorded input for two enrolled test speakers. Maple’s custom Inkling report retained its turn and session when Alice moved to the second output. The interruption canceled that turn and the foreground calculation returned 72. The numbered command replayed the exact saved text in Maple’s voice. Bob and Alice recalled their own separate bicycle facts, with 10.5 seconds of overlapping playback across the two sessions. Cedar and Willow also spoke in their assigned voices. Cedar’s final synthesis did not complete within the replay window.

| Digital measurement | Result |
| --- | --- |
| Wake detector match to verified acceptance, 3 wakes | 86.6–228.0 ms |
| TTFA from end of speech, 7 turns | 199.4 ms p50 / 242.2 ms p95 |
| Destination wake match to resumed audio | 285.0 ms |
| Last source audio to first destination audio | 70.6 ms |
| Barge-in to silence during the transferred Maple report | 36.7 ms |

TTFA and interruption passed the 700 ms p50, 1,000 ms p95, and 100 ms interruption targets. The digital replay muted wake cues. The receipt is `.local/phase4/room-swarm-1f9438ccd598443f946da6d7abc2195a/summary.json`.

The release builds, formatting, strict workspace Clippy, and 274 workspace tests passed. The timing tests passed in both display and audio-only builds.

### Raspberry Pi and RTX 5090 acoustic pilot

On November 29, 2026, a native ARM64 Home AI satellite on a Raspberry Pi 4B connected directly over Wi-Fi to the RTX 5090 core. The Garage fixture played prerecorded commands through the Pi's analog loudspeaker into the physical HyperX SoloCast. The Study fixture used prerecorded input and a WASAPI playback loopback. Two separately enrolled test voices represented Alice and Bob. Household speaker checks remain open.

- Cedar, Maple, and Willow spoke with three distinct custom voice references. The core preserved Alice's session and Maple's original turn, verified the Study cutoff, and delivered that turn to the Pi. The Pi recorded no first resumed audio for that turn.
- The Pi logged a stop request for the transferred turn, and Alice's foreground calculation returned 72. The later replay started on the Pi in Maple's voice with the exact saved report text. An unexpected local stop cut the replay short with no fixture utterance scheduled at the time.
- Bob opened a separate Study session while Alice's session was active in Garage. Both saved facts were scoped to their own users, and Bob heard only his own fact. Alice's recall clip started just before the fixture deadline and did not finish.

| Measurement | Result |
| --- | --- |
| Garage wake detector to first cue | 14.9 ms |
| Wake detector to verified acceptance | Garage 152.9 ms. Study 96.0 and 161.4 ms |
| TTFA from estimated speech end | Garage 223.1 ms p50 / 257.3 ms p95 (2 replies). Study 114.2 ms p50 / 223.5 ms p95 (4 replies) |
| Handoff control with confirmed source cutoff | 46.9 ms |
| Garage wake detector to handoff receipt | 149.8 ms |
| Garage speech onset to local playback stop request | 62.1 ms |

The measured cue and TTFA samples met the 50 ms wake cue and 700/1,000 ms TTFA targets. The 62.1 ms stop request is a device-clock estimate. Acoustic interruption-to-silence and the audible gap between rooms remain unmeasured. This attempt left resumed sound, complete replay, and Alice's Garage recall unverified.

The first attempt exposed an unsupported ALSA buffer setting in the fixture. The retry used default playback timing. Wyoming was paused for the trials and restored afterward. The temporary Windows processes were stopped and the pilot room credentials were removed. The native satellite binary remains installed on the Pi. Receipts are under `.local/two-room-pilot/lan-5090-2eb8a8d9/hardware-fixture-retry/`, including `partial-summary.json`, `kitchen-timing.json`, `study.json`, and `turns.jsonl`.

### Garage handoff and replay retest

The satellite now holds output locally when it detects a possible interruption. The core cancels the addressed turn only after verifying the active speaker. A rejected capture releases the hold and keeps the queued audio. The core allows up to 120 ms of unacknowledged audio to cover network and callback jitter. The source still confirms its cutoff before the destination plays the remaining frames.

On November 29, 2026, the fixed native satellite in the garage used the same physical SoloCast and analog speaker over Wi-Fi to the RTX 5090. The Pi played the first resumed audio for Maple's original turn in Alice's existing session. The fixture waited for that sample before playing the interruption and heard the assistant answer 72. Alice heard only her saved bicycle fact in Garage, and Bob heard only his in Study in a distinct session. Both were enrolled prerecorded test voices.

The first replay command was misheard during a Cedar announcement. After the reports and both private recalls finished, a fresh Garage wake restored Alice's original session and the same replay command was recognized. The Pi played the exact saved report in Maple's custom voice through the final audio frame, 16.83 seconds after the first sample. Speaker verification rejected two captures during replay and the report had no stop request.

| Measurement | Result |
| --- | --- |
| Garage wake detector to first cue / verified acceptance | 17.9 / 185.1 ms |
| Study wake detector to verified acceptance | 116.8 and 195.5 ms |
| TTFA, Garage, 3 replies | 229.2 ms p50 / 254.0 ms p95 |
| TTFA, Study, 4 replies | 118.7 ms p50 / 149.9 ms p95 |
| Core handoff control with source cutoff confirmed | 62.3 ms |
| Garage handoff receipt to first resumed audio | 33.9 ms |
| Garage wake detection to first resumed audio | 216.8 ms |
| Garage speech onset to local hold for the verified interruption | 63.2 ms |

The retest passed the playback, private recall, and measured latency checks. Cue and TTFA met the 50 ms and 700/1,000 ms targets. The confirmed interruption's local hold was within 100 ms. These are device-clock estimates. The audible gap between rooms and time to acoustic silence were not measured.

The retest receipt is `.local/two-room-pilot/lan-5090-99618a2f/hardware-fixture/pi-pilot-summary.json`. The exact tested ARM64 binary was installed in the Pi's Home AI satellite directory. Wyoming was verified disabled and inactive, and the pilot room credentials were removed. The Windows release build, 277 workspace tests (11 ignored), six audio-only satellite tests, and strict Clippy for the audio-only satellite passed.

### Automatic 5090 core and Garage satellite startup

The 5090's `Home AI Network Core` task runs at Windows startup under the local account with limited privileges. The supervisor waits for the configured LAN address and authenticates room connections without preloading voice models when nobody is enrolled. With enrollment, it starts voice only when Windows has the configured model allocation budget plus a 6 GiB reserve. It releases its model processes if headroom falls below the reserve and keeps an authenticated room connection available. This deployment uses Qwen3-1.7B for both voice tiers with an 8 GiB startup budget. The deployment settings live in `.local/network-core/startup.json`, the task installer is `scripts/Register-NetworkCoreStartup.ps1`, and its receipts are under `.local/network-core/logs/`.

The native `home-ai-satellite.service` in the garage starts at boot under its unprivileged audio account. It uses the pinned core certificate and Garage room token, opens the SoloCast and analog output, and retries the core every five seconds. TCP keepalive releases idle connections if a peer disappears. [Pi service setup](crates/satellite/README.md#start-the-pi-satellite-at-boot)

On November 29, 2026, a real Pi reboot changed the kernel boot ID. Systemd started the native satellite automatically, Garage authenticated, and Wyoming stayed disabled and inactive. The prerecorded speaker woke the assistant through the physical speaker and SoloCast and heard “Nine times eight is 72.” The temporary test enrollment was removed immediately afterward.

The first full Windows reboot started the scheduled task and both originally configured models in Session 0. Garage reconnected about 64.0 seconds after Windows boot. The desktop had approximately 1 GiB of Windows allocation headroom while both models were resident. The startup was then changed to defer model loading. In a live pressure check with a temporary enrollment, the task kept Garage connected and launched zero models while available headroom stayed below the 14 GiB needed for the configured budget and reserve.

A second full Windows reboot verified the revised setup. The core started 22.4 seconds after Windows boot and the Pi independently observed Garage reconnect at 29.8 seconds. No model processes were loaded. Windows had 18.6 GiB of allocation headroom at verification and the core used 6.7 MiB of private memory. The native service remains active and Wyoming remains disabled and inactive. Voice stays closed until a household speaker enrolls. Windows recorded both planned restarts. The reported crash cause remains unconfirmed.

Receipts include `.local/network-core/windows-safe-after.json`, `.local/network-core/safe-commit-pressure-proof.json`, and `.local/two-room-pilot/pi-reboot-144ef3/windows-safe-watch.jsonl`. The startup implementation passed 277 workspace tests with 11 ignored. The memory update also passed a Windows release build, 26 focused voice tests, and isolated checks for blocked model startup.

### Household voice enrollment and Garage reboot

On November 29, 2026, the Garage Pi's SoloCast captured three enrollment sentences that the enrolled speaker confirmed reading. The 5090 created one local ERes2Net profile for the household speaker. The temporary WAV files were deleted from both machines after enrollment. The profile and test receipts remain local. Earlier takes were discarded after the speaker reported missing the prompts.

The Pi reboot changed its kernel boot ID, and the native satellite started and authenticated automatically with Wyoming disabled and inactive. When a local wake match arrived with a missing or stale voice activity onset, the satellite now retains the bounded pre-roll and sends a valid starting sample to the core for speaker verification. The native service picked up the fix on restart. The core verified the speaker at 0.543–0.582 against the existing 0.48 match threshold. It completed two live commands in the same Garage session and spoke “Thirteen times seven is ninety-one” and the local time, 10:02 p.m. MST.

Windows startup now accepts a per-model `context_per_slot` setting. The Garage deployment loaded only Qwen3-1.7B-Q8_0, with eight slots at 2,048 tokens each and a 7,424 MiB model startup budget. The 6 GiB Windows allocation reserve stayed in force. During startup and both voice commands, 246 samples showed at least 7.26 GiB of commit headroom and 14.44 GiB of available physical memory. The model's peak private memory was 4.76 GiB. The Windows boot time stayed the same and its event log recorded no memory exhaustion during the measured run.

Garage remained connected with the real profile enrolled and the model active. Wyoming stayed disabled and inactive. All seven audio-only satellite tests passed on the Pi, including the wake pre-roll regression. The private proof files are under `.local/network-core/household-enrollment-f06b88/`, including `pi-after-reboot.json`, `live-command-proof.json`, and `memory-proof.json`.

### Enrolled 5090 cold reboot

On November 29, 2026, Windows restarted with the verified household voice profile installed. The startup task launched a fresh core and one Qwen3-1.7B-Q8_0 server in Session 0. Qwen reported ready 34.2 seconds after boot using eight 2,048-token slots. The core started at 34.5 seconds.

The Garage observer recorded the native connection dropping across the Windows reboot while the Pi kept the same boot ID. Garage first connected at 43.4 seconds. The native process then exited on an output tap overflow, and systemd brought the stable connection back at 49.8 seconds. The core authenticated the room. Wyoming stayed disabled and inactive in every observer sample and at the final check.

The same Qwen process stayed healthy across 263 post-boot memory samples. Windows had at least 10.16 GiB of commit headroom and 14.49 GiB of available physical memory in that sample window. Windows recorded zero memory exhaustion events from boot through verification. This sample window started after Qwen loaded.

Garage accepted the real enrolled speaker's wake at a 0.518 match score. The user reported incomplete replies, and the journal had no completed calculation or clock turn in the new Windows session. The cold-boot follow-up commands still need a live retry.

The Windows, Pi, and memory receipts are in `.local/network-core/enrolled-cold-9a639c/`. The enrolled voice profile stayed on the 5090 with the same file contents. The core and the native Garage satellite were active at the end of the check.

### Windows launcher and native Linux package

The Windows build has a double-clickable `Home AI.exe` and a per-user Start menu entry. The launcher finds the installed assistant from its own path, uses `config/local.json` when present, and starts the existing model launcher. Tests verified a checkout path with spaces, configuration selection, error reporting, and the real Start menu shortcut. The RTX 5090 completed a three-second headless wake-listening check in 9.2 seconds total, including process and model startup and cleanup.

The native x86-64 Linux package installs a desktop entry and command-line launchers under the current user. It can share local model files and use a local Vulkan or ROCm model server configured for the Strix Halo. The Ubuntu 24.04 WSL build verified installation and reinstall, assistant and satellite probes, a synthesized 2-second Piper WAV, and streaming Qwen replies over loopback on CPU. The verified 49 MiB archive and checksum are in `.local/packages/`. The Halo’s physical audio, graphics, GPU offload, and latency still need hardware verification.

The Windows release build, formatting, strict workspace Clippy, and 275 workspace tests passed. The extracted Linux archive also produced a Piper WAV through its installed speech worker.

## Pending

- Acoustic timing and echo behavior depend on microphone placement, speaker volume, and the room. The reproducible gate measures the digital WASAPI route. Voice recognition accuracy on household speakers still needs household recordings.
- A synthetic memory trial transcribed “blue” as “BL” at the end of the utterance. Save and recall now read back the recognized fact verbatim so the error is audible. The acceptance fixture confirmed the intended fact with “blue” earlier in the sentence.
- The single-room `voice` command uses its configured user. Network mode uses enrolled voices. Conversation history lasts for the running core or voice process, and memory facts and reminders persist across restarts. Household speaker validation and shared-clock handoff timing remain to be measured.
- Native diagnostics cover local health traffic and one-shot Windows desktop controls. The released machine agent is limited to fixed read-only system inventory commands. Operator-run diagnostics and trusted-folder project automation use their own commands and approvals.
