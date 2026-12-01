# Local training and deployment

The Rust registry verifies dataset, model, candidate, and evaluation hashes. The local PyTorch CUDA worker performs LoRA optimization and exports the adapter through the pinned llama.cpp converter. Draft training fine-tunes the same-tokenizer Qwen3-0.6B on the completed responses and exports a merged Q8 GGUF. All model execution and training data stay on this PC.

## Prepare the runtime

Run from the repository root in PowerShell. Setup downloads the pinned public Python environment, CUDA PyTorch runtime, Qwen checkpoints, and conversion tools into `.local`.

```powershell
./scripts/Setup-Training.ps1
cargo build --locked --release --workspace
```

## Build an immutable dataset

```powershell
./target/release/home-ai.exe evals dataset `
    --base-model .local/models/Qwen3-1.7B-Q8_0.gguf `
    --output .local/training/dataset-001 .local/turns.jsonl
```

The manifest records the input hashes, stable turn IDs, base model, deterministic split, and exclusions. Duplicate content and entire sessions stay on the same side of the split. Interrupted speech, errors, tool outcomes, and corrections stay in `events.jsonl`. Shared training excludes private memory sessions and retrieved private facts. `--user` builds a private scoped corpus. Shared deployment rejects private scoped corpora.

The local log currently contains repeated latency probes. The builder excludes truncated and performance-only generations. For a reproducible infrastructure trial with additional completed examples, run `scripts/New-TrainingFixtures.ps1`. Those turns are explicitly synthetic local-model outputs and have their own provenance file.

## Train and evaluate

Keep enough GPU memory free for the training model. The existing Qwen3 fast server can remain idle. Stop the large deep model during training if needed.

```powershell
./scripts/Improve-Local.ps1 -Kind lora -Dataset .local/training/dataset-001
./scripts/Improve-Local.ps1 -Kind draft -Dataset .local/training/dataset-001
```

Each run evaluates the active baseline, trains a fresh candidate, loads its exported artifact, evaluates the same cases, and records a hash-bound gate receipt. A passing candidate is promoted unless `-KeepCandidate` is selected. Failed candidates retain their reports. The active pointer updates atomically under a process lock. Promotion rechecks the artifacts and baseline identity so concurrent runs cannot silently overwrite each other.

The quality suite checks tool JSON, arithmetic, spoken style, Rust expressions, and regressions. It requires every category to retain its baseline score, p95 first-token latency within 300 ms and 10% of the baseline, and median decode throughput within 10%. A candidate must show a measured quality or speed improvement. The server's loaded model, adapter, and draft are verified against the actual local process and runtime properties.

For individual stages, use the native app commands.

```powershell
./target/release/home-ai.exe training train --kind lora `
    --dataset .local/training/dataset-001 --output .local/training/candidate-001 --steps 40
./target/release/home-ai.exe training status --registry .local/training/registry.json
./target/release/home-ai.exe training rollback --registry .local/training/registry.json
```

Start the active deployment with the registry.

```powershell
./crates/llm/scripts/Start-Cuda.ps1 -Slots 8 -RegistryPath .local/training/registry.json
```

Set `llm.deployment_registry` in the voice configuration to the same registry path. At startup the application verifies that the selected artifacts match the running server and labels its interactions with the selected candidate. Restart the inference server and voice process after promotion or rollback. New sessions then use that deployment.

The registry launcher uses the measured prompt and draft profile. If a registered candidate fails validation or its server stops unexpectedly, it can restore the verified previous deployment once. The rollback checks the expected active candidate under the same lock so it cannot undo a newer concurrent promotion. Use `-NoAutoRollback` for a diagnostic launch that should stop at the failure.

## Experimental bounded weight surgery

A surgery run takes a development failure JSONL containing the exact model-ready `prompt`, expected `completion`, and observed error. It binds the case hash and base hash to a small low-rank edit of a specified tensor slice. The current experiment permits at most 8,192 entries in the last attention query projection and caps the relative Frobenius norm at 0.10. Its backup and delta are stored in safetensors, with the original and restored tensor hashes recorded.

```powershell
./scripts/Propose-Repair.ps1 -Failures .local/development-failures.jsonl `
    -Output .local/repair-proposal
./scripts/Improve-Local.ps1 -Kind surgery -Dataset .local/training/dataset-001 `
    -Failures .local/development-failures.jsonl -Proposal .local/repair-proposal/proposal.json
```

The proposal step uses the local deep model to inspect the actual development error, source configuration, and weight-slice statistics. It preserves its raw advice and binds the proposal to the measured base and failure cases. Optimization and the acceptance gate retain separate records.

Surgery must pass the general suite and reproduce every bound development repair before promotion. The measured arithmetic patch left its target error unchanged and was rejected. CPU backup restoration and adapter-disable reversion are tested. FP32 patch factors and the F16 inference adapter have separate precision boundaries.

## Speculative decoding measurements

```powershell
./scripts/Measure-Speculation.ps1 -TrainedDraftPath .local/phase5/draft-final/model.gguf
```

The sweep compares target-only generation, prompt lookup, and trained and untrained drafts at widths 2, 4, and 8. Reports include draft acceptance, exact greedy output parity, first-token latency, throughput, and board memory.
