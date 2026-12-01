# Decisions

| Decision | Reason |
|---|---|
| Native llama.cpp `/completion` over loopback HTTP with SSE | Keeps GPU deployment in the backend crate and exposes explicit slot selection, prefix reuse, streamed text, and token timing. |
| Pin llama.cpp b12308 with CUDA 13.5 and the official Qwen3-1.7B Q8_0 GGUF for the first measurement | A repeatable Windows RTX 5090 baseline with a small, Apache-2.0 model and room for later comparison. |
| Keep the fixed prompt, chat delimiters, and stop strings in JSON config | A model change can supply its own template and disable reasoning in its own format. |
| Benchmark one slot with global prompt cache disabled | The benchmark can attribute cache hits to reuse in the selected slot. |
| Use versioned frames with JSON metadata and binary Opus payloads | The wire contract can be exercised independently while room transport is evaluated. |
| Store turn records as versioned local JSONL and use a monotonic clock for milestones | Logs are inspectable and replayable, and stage durations survive wall-clock adjustments. |
| Use CPAL WASAPI with bounded SPSC PCM rings and native endpoint rates | Callbacks can hand off frames without waiting for inference workers. Resampling can be measured separately at the speech engine boundary. |
| Run streaming English Zipformer on a CPU worker | The general model recognized the public fixtures more accurately than the 20M model and left CUDA free for the LLM. |
| Process 10 ms mono frames with AEC3, then Silero | AEC3 receives the actual render callback PCM, including silence. Silero uses the same local ONNX Runtime as the speech models. |
| Hold playback briefly on sustained near-end energy and cancel after Silero confirms speech | Cleaned PCM and the measured playback background give an early signal. The render callback can go silent before the speech decision and resume if Silero rejects the transient. |
| Use a persistent local synthesis process with framed pipes | PCM can stream independently of CUDA generation and synthesis can be cancelled without making the audio callback wait. |
| Use the Ryan low FP32 Piper-format voice through sherpa-onnx and local eSpeak | It reached first PCM faster on this CPU than the INT8 and Supertonic candidates. It runs inside the local synthesis worker. |
| Append completed, rendered speech chunks to the current session's prompt | Slot 0 can reuse the conversation prefix. Interrupted or unrendered chunks stay out of the next prompt. |
| Observe benchmark reply audio with a separate WASAPI loopback stream | Measuring the output signal includes Windows buffering beyond the Rust queue and yields a repeatable digital latency test. |
| Keep the fast and deep models in separate loopback llama.cpp processes | The 5090 can keep both resident, and the fast process can reserve distinct cache slots for the reply, tool planner, and two specialists. |
| Route common requests in Rust and speak a short acknowledgement for deep or tool turns | Routing adds no model prefill to simple turns. The speech worker can start while the planner, specialists, and memory lookup are in progress. |
| Accept only validated tools and derive timer and reminder writes from committed speech | Structured output is useful for read-only work. Durable writes require an explicit command and happen after turn commitment. |
| Store memory and reminders in local redb databases on blocking workers | Memory is bounded per scope and retrieval can overlap generation. A reminder remains queued until the target room finishes playback. |
| Run English keyword spotting and Smart Turn locally | A wake event gates recognition. A semantic prediction can commit a short pause, with a bounded silence fallback. |
| Buffer one speculative reply until the final transcript and full prompt match | The existing completion stream can feed speech on a match. A resumed or revised utterance closes the speculative request without committing speech or tool actions. |
| Run the winit event loop on the Windows main thread and voice on a dedicated Tokio runtime | Swapchain waits and screenshot readback stay off the voice runtime. State and PCM amplitude updates use atomics, and the display samples a bounded view of text and telemetry. |
| Keep the CRT stack in a shared wgpu toolkit | The clean preset draws geometry directly. The low-power preset skips temporal history, and important alerts reduce the effects in the same renderer. |
| Generate original cue buffers at the output sample rate | Wake playback can reuse PCM and the measured onset index. The selected theme and user config cap the gain, and local quiet hours suppress audio while preserving the wake indicator. |
| Stream 10 ms mono Opus packets and control messages on TLS 1.3 with a pinned core certificate and per-room keys | One ordered connection per room carries control and audio with bounded buffering and explicit room identity. The satellite applies interruption locally. |
| Verify the speaker from the onset of each captured speech segment | The core can assign a wake to an enrolled user and protect follow-up access to conversation history and private memory. An uncertain match leaves the segment unassigned. |
| Allocate four fast-model slots and one deep slot per enrolled user | Replies, planners, specialists, speculative requests, and their prefix caches stay isolated while users speak concurrently. Both share the same local memory store with explicit user scopes. |
| Resume the acknowledged playback sequence after source cutoff | The destination keeps the same session and reply turn. A missing cutoff acknowledgement cancels the moving reply. |
| Build immutable training datasets from versioned local interaction logs | Content/session grouping, deduplication, recorded exclusions, and artifact hashes make the train/eval boundary reproducible. Shared training excludes private memory sessions and retrieved private facts. |
| Run model optimization in a pinned local PyTorch CUDA worker behind Rust commands | The existing native application keeps its inference backend while the external model runtime trains and exports LoRA, draft, and bounded repair candidates. |
| Activate model artifacts through a locked, atomic registry | Promotion checks artifact and evaluation fingerprints against the current baseline. A retained prior pointer provides rollback, and startup verifies the running inference server. |
| Carry the measured prompt and speculative decoding profile into deployment | A candidate's serving configuration must match its gate. Automatic rollback compares the expected active ID before restoring the prior version. |
| Require an experimental surgery candidate to repair its bound failure as well as pass the held-out suite | A speed fluctuation or unchanged general score cannot establish that a targeted weight edit worked. |
| Limit the machine planner to exact read-only inventory commands | Operator-run machine commands use a separate entry point. The planner records system observations in the evidence journal. |
| Measure draft acceptance, output parity, speed, and VRAM across inference modes | The existing llama.cpp backend exposes the measurements needed to compare prompt lookup and trained drafts on the Windows 5090. |

## Training contract for Phase 5

- A dataset build reads versioned turn records, retains stable turn IDs for provenance, and records the train/eval split and base-model hash in its manifest. Spoken text, interruption state, tool outcomes, and corrections are separate fields so training can distinguish an audible answer from unfinished generation.
- A training run produces a candidate artifact and manifest. The promotion gate compares the candidate with the active model on the held-out latency, tool-calling, spoken style, coding, and regression cases. Promotion switches the active model reference and retains the prior reference for rollback.
- The experimental weight-patch job accepts a base-model hash, a reproducible failing case set, and behavior logs. It returns a reversible tensor diff tied to that base hash, the tensors and ranges changed, and the evidence for the proposed repair. Applying the diff produces a candidate for the same promotion gate.
