# Local training worker

The Rust application owns dataset provenance, evaluation receipts, active model selection, and rollback. This directory contains the PyTorch model runtime used for supervised LoRA, draft adaptation, and the experimental sparse repair.

Run `scripts/Setup-Training.ps1` from the repository root with `uv` installed. It creates a workspace Python 3.12.14 environment, installs the CUDA 12.8 PyTorch wheel and pinned libraries, verifies the llama.cpp b12308 converter archive, and downloads two public models at fixed Hugging Face revisions. Model files retain SHA-256 manifests.

```powershell
./scripts/Train-Candidate.ps1 -Kind lora -Dataset .local/phase5/dataset-final -Output .local/phase5/lora-new -Steps 40
./scripts/Train-Candidate.ps1 -Kind draft -Dataset .local/phase5/dataset-final -Output .local/phase5/draft-new -Steps 40
```

The worker checks the dataset and base files against their manifests, supervises only response tokens, and records held-out response loss and next-token accuracy before and after training. It also checks that disabling the adapter reproduces the base model's held-out token predictions. Artifacts remain local and include hashes of the model source, dataset, runtime, converter, and all candidate outputs.

LoRA and surgery export `adapter.gguf` for the existing llama.cpp server. Draft training adapts Qwen3-0.6B to the logged target completions, merges its adapter, and exports `model.gguf` for llama.cpp speculative decoding. Compare that candidate with the untrained draft and the target alone before activation.

`-Compact` uses the shorter system text `Reply briefly in natural spoken English.` and retains the Qwen non-thinking assistant suffix. An evaluation of prompt compression must use that exact template for the trained candidate and include the base model under both templates.

For surgery, pass `-Kind surgery -Failures <failure-cases.jsonl>`. Each case needs the same `prompt` and `completion` fields as a training row. The worker fits a rank-16 update confined to the first 16 rows and 512 columns of the final attention query matrix. It allows at most 8,192 changed base entries and a 0.10 relative Frobenius norm within that region. The artifact includes the original slice and delta, exact restoration hashes, and the failure-set hash. The model registry applies the same quality and latency gates to this candidate.

The local deep model can diagnose a development failure before the experiment. Start the configured deep server, then record a proposal using the actual source configuration and selected tensor statistics.

```powershell
./scripts/Propose-Repair.ps1 -Failures .local/phase5/surgery-development.jsonl -Output .local/phase5/repair-proposal-new
./scripts/Train-Candidate.ps1 -Kind surgery -Dataset .local/phase5/dataset-final `
    -Output .local/phase5/surgery-new -Failures .local/phase5/surgery-development.jsonl `
    -Proposal .local/phase5/repair-proposal-new/proposal.json -Steps 40
```

The proposal preserves the raw advisory, including a refusal or a recommendation to collect more evidence. Its recommendation is advisory. The runtime verifies the target model, cases, source model, configuration, slice fingerprint, and edit bounds, then copies the proposal evidence into the candidate and records its hash. The independent development retest must show the error repaired before surgery can pass promotion.

`metrics.json` reports teacher-forced response loss and token accuracy on the held-out dataset. These measurements describe the recorded corpus. The independent application evaluation and voice latency gates determine whether a candidate can be promoted.

The measured final dataset has 39 training rows and four held-out rows. It includes explicitly labeled calibration turns and excludes performance probes, token-limit stops, and truncated answers. The initial `dataset`, `lora`, and `draft` directories retain diagnostic runs made before those filters were corrected. Use a fresh dataset build for subsequent training.

Run the CPU source-integrity and sparse-patch checks with the configured model runtime.

```powershell
./.local/training-venv/Scripts/python.exe crates/trainer/runtime/test_runtime.py
./.local/training-venv/Scripts/python.exe crates/trainer/runtime/verify_candidate.py .local/phase5/surgery-final
```

The verifier loads every output against its manifest hash and checks the sparse patch against the saved adapter factors. The GGUF converter stores those factors in F16. The report includes the resulting numeric difference from the FP32 factors. Restoring the saved original slice is exact, and the independent quality gate tests the actual GGUF candidate through the CUDA server.
