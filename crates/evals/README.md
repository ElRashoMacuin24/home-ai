# Local datasets and evaluations

`home-evals dataset` takes immutable snapshots of versioned interaction logs and produces `train.jsonl`, `heldout.jsonl`, `events.jsonl`, and `manifest.json`. The manifest binds every source snapshot and output file to SHA-256 and records the exact base model. Training rows retain the original turn IDs, model-ready prompt, completion, user and assistant messages, tools, and corrections.

```powershell
./target/release/home-evals.exe dataset --base-model .local/models/Qwen3-1.7B-Q8_0.gguf `
    --output .local/phase5/my-dataset .local/turns.jsonl
./target/release/home-evals.exe verify .local/phase5/my-dataset/manifest.json
```

The default shared scope excludes memory and security task turns, their recorded sessions, and prompts containing retrieved private memory. `--user <profile>` builds an explicitly scoped private dataset. Training uses completed, error-free targets. A measured spoken response supplies the target for voice turns. Text turns use the generated response. Interrupted prefixes, unheard continuations, failed calls, and corrections remain in `events.jsonl` for review. Failed tools, corrected targets, benchmark priming, performance probes, and token-limit or context-truncated generations stay out of SFT.

Connected components combine identical normalized user queries and entire recorded sessions before splitting. Consequently repeated fixture replays and their follow-ups stay on one side. Identical prompt/target examples are deduplicated, preserving all contributing turn IDs. A tiny corpus may produce one large group, which the builder reports. A dataset requires two independent eligible groups. The output directory must be new so an earlier experiment keeps its exact inputs.

The fixed quality suite has independent tool JSON, arithmetic, spoken style, Rust expression, and regression fixtures. These are exact or structural checks and measure the stated tasks. The report contains every response and denominator so a formatting failure is inspectable. Timing uses real streamed nonempty text and the inference server's generation statistics.

```powershell
./target/release/home-evals.exe run --endpoint http://127.0.0.1:8080 `
    --model .local/models/Qwen3-1.7B-Q8_0.gguf `
    --dataset-manifest .local/phase5/my-dataset/manifest.json `
    --report .local/phase5/baseline-eval.json
./target/release/home-evals.exe run --endpoint http://127.0.0.1:8082 `
    --model .local/models/Qwen3-1.7B-Q8_0.gguf --adapter .local/phase5/lora/adapter.gguf `
    --dataset-manifest .local/phase5/my-dataset/manifest.json `
    --report .local/phase5/lora-eval.json
./target/release/home-evals.exe compare --baseline .local/phase5/baseline-eval.json `
    --candidate .local/phase5/lora-eval.json --report .local/phase5/lora-gate.json
```

The evaluator checks the server's loaded model, active adapter path and scale, deterministic sampling, and build version. Windows checks also inspect the process owning the local listener, bind its executable and argument hashes, and verify the actual draft-model argument. All endpoints must be loopback. `--compact` selects the compact training prompt, whose hash differs from the normal prompt.

A passing comparison requires matching base model, dataset, fixture and prompt hashes, engine version, token budget, repetitions and case coverage. Every quality category must retain its baseline pass count. Time to first token must stay within 300 ms p95 and within 10% of baseline, while median decode speed must retain at least 90%. At least one category must improve or time/speed must improve by 2%. Case totals and latency summaries are recomputed when checking the gate. A failed gate saves its reasons and exits unsuccessfully.

Experimental repairs also replay their independent development failures against the loaded adapter. The report binds the model, adapter, development file, and actual server. Each expected response must match in all repetitions. The training registry requires this evidence before a surgery candidate can pass.

```powershell
./target/release/home-evals.exe repair --model .local/models/Qwen3-1.7B-Q8_0.gguf `
    --adapter .local/phase5/surgery-final/adapter.gguf `
    --cases .local/phase5/surgery-final/development-failures.jsonl `
    --report .local/phase5/surgery-final-repair.json
```

The logged household corpus in Phase 5 is small and includes synthetic acceptance fixtures. Dataset size and held-out loss alone cannot establish household quality. The measured fixed suite and voice regression remain part of the promotion evidence.
