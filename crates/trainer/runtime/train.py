"""Local CUDA training worker. Rust owns datasets, evaluation gates and activation."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import subprocess
import sys
import time

# Training always loads verified files already present on this machine.
os.environ["HF_HUB_OFFLINE"] = "1"
os.environ["TRANSFORMERS_OFFLINE"] = "1"
os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"

import numpy as np
import torch
from peft import LoraConfig, get_peft_model
from safetensors.torch import save_file
from transformers import AutoModelForCausalLM, AutoTokenizer


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as source:
        for block in iter(lambda: source.read(8 * 1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def write_json(path, value):
    pending = path.with_suffix(path.suffix + ".tmp")
    pending.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    os.replace(pending, path)


def rows(path):
    with path.open(encoding="utf-8-sig") as source:
        return [json.loads(line) for line in source if line.strip()]


def compact_prompt(row):
    user = next((message["content"] for message in row.get("messages", []) if message["role"] == "user"), None)
    if user is None:
        raise ValueError("compact training requires the dataset's explicit user message")
    return (
        "<|im_start|>system\nReply briefly in natural spoken English.<|im_end|>\n"
        "<|im_start|>user\n" + user + "<|im_end|>\n"
        "<|im_start|>assistant\n<think>\n\n</think>\n\n"
    )


def encode(tokenizer, row, maximum, compact):
    prompt = compact_prompt(row) if compact else row["prompt"]
    completion = row.get("completion", row.get("response"))
    if not isinstance(completion, str) or not completion.strip():
        raise ValueError("training row has no completion")
    prompt_ids = tokenizer.encode(prompt, add_special_tokens=False)
    target_ids = tokenizer.encode(completion + "<|im_end|>", add_special_tokens=False)
    # Preserve the complete prompt when possible, and always supervise a response token.
    target_ids = target_ids[: min(len(target_ids), maximum // 2)]
    prompt_ids = prompt_ids[-(maximum - len(target_ids)) :]
    if not prompt_ids:
        raise ValueError("training row has no prompt tokens")
    return {
        "input_ids": torch.tensor([prompt_ids + target_ids], device="cuda"),
        "labels": torch.tensor([[-100] * len(prompt_ids) + target_ids], device="cuda"),
        "target_ids": target_ids,
    }


@torch.inference_mode()
def evaluate(model, examples, baseline=None):
    model.eval()
    losses = []
    predictions = []
    target_correct = 0
    target_total = 0
    agreement = 0
    for index, example in enumerate(examples):
        out = model(input_ids=example["input_ids"], labels=example["labels"], use_cache=False)
        loss = float(out.loss.detach())
        if not math.isfinite(loss):
            raise ValueError("non-finite held-out loss")
        losses.append(loss)
        labels = example["labels"][0, 1:]
        active = labels != -100
        chosen = out.logits[0, :-1].argmax(-1)[active].cpu()
        truth = labels[active].cpu()
        target_correct += int((chosen == truth).sum())
        target_total += int(truth.numel())
        predictions.append(chosen)
        if baseline is not None:
            agreement += int((chosen == baseline[index]).sum())
    result = {
        "examples": len(examples),
        "response_nll": sum(losses) / len(losses),
        "next_token_accuracy": target_correct / target_total,
        "supervised_tokens": target_total,
    }
    if baseline is not None:
        result["base_token_agreement"] = agreement / target_total
    return result, predictions


def check_dataset(directory):
    manifest_path = directory / "manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8-sig"))
    for split, filename in [("train", "train.jsonl"), ("heldout", "heldout.jsonl")]:
        expected = manifest.get(split, {}).get("sha256")
        if expected and sha256(directory / filename) != expected:
            raise ValueError(f"{split} differs from the dataset manifest")
    return manifest, sha256(manifest_path)


def source_identity(directory):
    path = directory / "download-manifest.json"
    metadata = json.loads(path.read_text(encoding="utf-8-sig"))
    for item in metadata["files"]:
        artifact = directory / item["path"]
        if not artifact.resolve().is_relative_to(directory.resolve()):
            raise ValueError("model source manifest references a file outside its directory")
        if sha256(artifact) != item["sha256"]:
            raise ValueError("model source differs from verified download manifest")
    return metadata, sha256(path)


def bounded_surgery_patch(module, original, maximum_relative_norm=0.10):
    """Return the deployed adapter delta and its exact restoration evidence."""
    def extract():
        # The canonical patch uses saved FP32 factors. GPU TF32 products are
        # useful during training but can round differently from a CPU loader.
        left = module.lora_A["default"].weight.detach().float().cpu()
        right = module.lora_B["default"].weight.detach().float().cpu()
        delta = (right @ left) * module.scaling["default"]
        outside = delta.clone()
        outside[:16, :512] = 0
        if torch.count_nonzero(outside) != 0:
            raise ValueError("surgery modified an unapproved tensor region")
        return delta[:16, :512].contiguous()

    patch = extract()
    denominator = torch.linalg.vector_norm(original.double()).clamp(min=1e-9)
    relative = float(torch.linalg.vector_norm(patch.double()) / denominator)
    if not math.isfinite(relative):
        raise ValueError("surgery produced a non-finite update")
    if relative > maximum_relative_norm:
        # Recompute from the scaled factor, so the saved patch describes the
        # actual exported LoRA product including its FP32 rounding.
        module.lora_B["default"].weight.data.mul_(maximum_relative_norm / relative * (1.0 - 1e-6))
        patch = extract()
        relative = float(torch.linalg.vector_norm(patch.double()) / denominator)
    if relative > maximum_relative_norm or torch.count_nonzero(patch) == 0:
        raise ValueError("surgery update is empty or exceeds its norm bound")
    edited = original + patch
    if torch.equal(edited, original):
        raise ValueError("surgery produced no representable change to its base slice")
    restored = edited.clone()
    restored.copy_(original)
    evidence = {
        "changed_parameters": int(torch.count_nonzero(patch)),
        "relative_delta_norm": relative,
        "maximum_relative_delta_norm": maximum_relative_norm,
        "original_slice_sha256": hashlib.sha256(original.numpy().tobytes()).hexdigest(),
        "edited_slice_sha256": hashlib.sha256(edited.numpy().tobytes()).hexdigest(),
        "restored_slice_sha256": hashlib.sha256(restored.numpy().tobytes()).hexdigest(),
        "base_restoration_exact": torch.equal(restored, original),
    }
    return patch, evidence


def bind_proposal(path, output, dataset, source_hash, config_path, failures_path, patch, original):
    raw = path.read_bytes()
    proposal = json.loads(raw)
    base_hash = dataset.get("base_model_sha256", dataset.get("base_model", {}).get("sha256"))
    expected = {
        "schema_version": 1,
        "base_model_sha256": base_hash,
        "failures_sha256": sha256(failures_path),
        "model_source_manifest_sha256": source_hash,
        "source_config_sha256": sha256(config_path),
        "slice_sha256": hashlib.sha256(original.numpy().tobytes()).hexdigest(),
    }
    for field, value in expected.items():
        if proposal.get(field) != value:
            raise ValueError(f"repair proposal {field} differs from this experiment")
    expected_patch = {**patch, "maximum_relative_delta_norm": 0.10}
    if proposal.get("patch") != expected_patch:
        raise ValueError("repair proposal exceeds the supported tensor edit bounds")
    artifacts = proposal.get("artifacts", [])
    if {item.get("path") for item in artifacts} != {"context.json", "advisory.txt"}:
        raise ValueError("repair proposal lacks its source context or raw advisory")
    destination = output / "repair-proposal"
    destination.mkdir()
    (destination / "proposal.json").write_bytes(raw)
    for artifact in artifacts:
        artifact_path = path.parent / artifact["path"]
        content = artifact_path.read_bytes()
        if hashlib.sha256(content).hexdigest() != artifact.get("sha256"):
            raise ValueError("repair proposal evidence changed")
        (destination / artifact["path"]).write_bytes(content)
    return hashlib.sha256(raw).hexdigest()


def convert(args, adapter):
    source = args.llama_source.resolve()
    environment = os.environ.copy()
    environment["PYTHONPATH"] = str(source / "gguf-py")
    if args.kind == "draft":
        merged = adapter.merge_and_unload()
        model_dir = args.output / "merged"
        merged.save_pretrained(model_dir, safe_serialization=True)
        AutoTokenizer.from_pretrained(args.model, local_files_only=True).save_pretrained(model_dir)
        command = [
            sys.executable, str(source / "convert_hf_to_gguf.py"), str(model_dir),
            "--outfile", str(args.output / "model.gguf"), "--outtype", "q8_0",
        ]
    else:
        command = [
            sys.executable, str(source / "convert_lora_to_gguf.py"),
            str(args.output / "adapter"), "--base", str(args.model),
            "--outfile", str(args.output / "adapter.gguf"), "--outtype", "f16",
        ]
    subprocess.run(command, env=environment, check=True)


def run(args):
    if not torch.cuda.is_available():
        raise RuntimeError("CUDA is required for the training worker")
    if args.output.exists() and any(args.output.iterdir()):
        raise ValueError("candidate output must be empty")
    args.output.mkdir(parents=True, exist_ok=True)
    worker_source = Path(__file__).read_bytes()
    (args.output / "training-worker.py").write_bytes(worker_source)
    source, source_hash = source_identity(args.model)
    dataset, dataset_hash = check_dataset(args.dataset)
    train_rows = rows(args.dataset / "train.jsonl")
    heldout_rows = rows(args.dataset / "heldout.jsonl")
    if args.kind == "surgery":
        if args.failures is None:
            raise ValueError("surgery requires a reproducible failure-case JSONL")
        failure_snapshot = args.output / "development-failures.jsonl"
        failure_snapshot.write_bytes(args.failures.read_bytes())
        train_rows = rows(failure_snapshot)
    if not train_rows or not heldout_rows:
        raise ValueError("training and held-out examples are both required")
    if args.proposal is not None and args.kind != "surgery":
        raise ValueError("a diagnostic proposal applies only to experimental surgery")
    if not (1 <= args.steps <= 10_000 and 32 <= args.max_length <= 2048 and 1 <= args.rank <= 64):
        raise ValueError("invalid training bounds")
    if not math.isfinite(args.learning_rate) or not (0.0 < args.learning_rate <= 0.1):
        raise ValueError("learning rate must be finite and between zero and 0.1")
    if not 1 <= args.max_eval <= 256:
        raise ValueError("held-out evaluation needs between one and 256 examples")
    random.seed(args.seed)
    np.random.seed(args.seed)
    torch.manual_seed(args.seed)
    torch.cuda.manual_seed_all(args.seed)
    torch.set_num_threads(4)
    torch.backends.cuda.matmul.allow_tf32 = True
    tokenizer = AutoTokenizer.from_pretrained(args.model, local_files_only=True)
    model = AutoModelForCausalLM.from_pretrained(
        args.model, torch_dtype=torch.bfloat16,
        attn_implementation="sdpa", local_files_only=True,
    ).to("cuda")
    model.config.use_cache = False
    data = [encode(tokenizer, row, args.max_length, args.compact) for row in train_rows]
    heldout = [encode(tokenizer, row, args.max_length, args.compact) for row in heldout_rows[: args.max_eval]]
    torch.cuda.reset_peak_memory_stats()
    before, reference = evaluate(model, heldout)
    development_before = evaluate(model, data[: args.max_eval])[0] if args.kind == "surgery" else None
    surgery = None
    proposal_hash = None
    lora_args = {
        "r": args.rank,
        "lora_alpha": args.rank * 2,
        "target_modules": ["q_proj", "v_proj"],
        "lora_dropout": 0.0,
        "bias": "none",
        "task_type": "CAUSAL_LM",
    }
    if args.kind == "surgery":
        # A sparse 16-by-512 update in the last attention query matrix is an
        # explicit experimental repair surface. The full model remains frozen.
        layer = model.config.num_hidden_layers - 1
        lora_args.update(r=16, lora_alpha=16, target_modules=["q_proj"], layers_to_transform=[layer])
        original = model.model.layers[layer].self_attn.q_proj.weight[:16, :512].detach().float().cpu().clone()
        surgery = {
            "tensor": f"model.layers.{layer}.self_attn.q_proj.weight",
            "row_start": 0, "row_end": 16,
            "column_start": 0, "column_end": 512,
            "max_changed_parameters": 8192,
        }
        if args.proposal is not None:
            proposal_hash = bind_proposal(
                args.proposal, args.output, dataset, source_hash,
                args.model / "config.json", args.output / "development-failures.jsonl",
                surgery, original,
            )
    adapter = get_peft_model(model, LoraConfig(**lora_args))
    masks = []
    if surgery:
        for name, parameter in adapter.named_parameters():
            if "lora_A" in name:
                mask = torch.zeros_like(parameter)
                mask[:, :512] = 1
            elif "lora_B" in name:
                mask = torch.zeros_like(parameter)
                mask[:16, :] = 1
            else:
                continue
            parameter.data.mul_(mask)
            parameter.register_hook(lambda gradient, mask=mask: gradient * mask)
            masks.append((parameter, mask))
    parameters = [parameter for parameter in adapter.parameters() if parameter.requires_grad]
    optimizer = torch.optim.AdamW(parameters, lr=args.learning_rate, weight_decay=0.0)
    trainable = sum(parameter.numel() for parameter in parameters)
    order = list(range(len(data)))
    random.shuffle(order)
    losses = []
    torch.cuda.synchronize()
    started = time.perf_counter()
    adapter.train()
    for step in range(args.steps):
        example = data[order[step % len(order)]]
        optimizer.zero_grad(set_to_none=True)
        result = adapter(input_ids=example["input_ids"], labels=example["labels"], use_cache=False)
        if not torch.isfinite(result.loss):
            raise ValueError("non-finite training loss")
        result.loss.backward()
        torch.nn.utils.clip_grad_norm_(parameters, 1.0)
        optimizer.step()
        for parameter, mask in masks:
            parameter.data.mul_(mask)
        loss = float(result.loss.detach())
        losses.append(loss)
        if step == 0 or (step + 1) % 10 == 0:
            print(json.dumps({"step": step + 1, "loss": loss}), flush=True)
    torch.cuda.synchronize()
    elapsed = time.perf_counter() - started
    if surgery:
        module = adapter.base_model.model.model.layers[-1].self_attn.q_proj
        patch, evidence = bounded_surgery_patch(module, original)
        save_file({"original": original, "delta": patch}, str(args.output / "surgery-patch.safetensors"))
        surgery.update(evidence)
        surgery["failures_sha256"] = sha256(args.output / "development-failures.jsonl")
    after, _ = evaluate(adapter, heldout, reference)
    development_after = evaluate(adapter, data[: args.max_eval])[0] if surgery else None
    with adapter.disable_adapter():
        reverted, predictions = evaluate(adapter, heldout, reference)
    if any(not torch.equal(left, right) for left, right in zip(reference, predictions)):
        raise ValueError("disabling the intervention failed to restore base predictions")
    adapter.save_pretrained(args.output / "adapter", safe_serialization=True)
    tokenizer.save_pretrained(args.output / "adapter")
    metrics = {
        "before": before,
        "after": after,
        "reverted": reverted,
        "loss_first": losses[0],
        "loss_last": losses[-1],
        "loss_mean": sum(losses) / len(losses),
        "training_seconds": elapsed,
        "steps_per_second": args.steps / elapsed,
        "trainable_parameters": trainable,
        "peak_cuda_allocated_bytes": torch.cuda.max_memory_allocated(),
        "peak_cuda_reserved_bytes": torch.cuda.max_memory_reserved(),
    }
    if surgery:
        metrics.update(development_before=development_before, development_after=development_after)
    write_json(args.output / "metrics.json", metrics)
    if not args.no_convert:
        convert(args, adapter)
    artifacts = []
    roles = {"adapter.gguf": "lora", "model.gguf": "draft", "surgery-patch.safetensors": "tensor_patch", "metrics.json": "metrics"}
    for path in sorted(args.output.rglob("*")):
        if path.is_file():
            artifacts.append({"path": path.relative_to(args.output).as_posix(), "sha256": sha256(path), "role": roles.get(path.name, "adapter" if path.suffix == ".safetensors" else "metadata")})
    base_hash = dataset.get("base_model_sha256", dataset.get("base_model", {}).get("sha256"))
    if not base_hash:
        raise ValueError("dataset does not identify its serving base model")
    converter = args.llama_source / ("convert_hf_to_gguf.py" if args.kind == "draft" else "convert_lora_to_gguf.py")
    manifest = {
        "schema_version": 1,
        "kind": args.kind,
        "dataset_manifest_sha256": dataset_hash,
        "base_model_sha256": base_hash,
        "model_source_sha256": source_hash,
        "model_source": source,
        "artifacts": artifacts,
        "steps": args.steps,
        "rank": 16 if surgery else args.rank,
        "seed": args.seed,
        "learning_rate": args.learning_rate,
        "max_length": args.max_length,
        "compact_prompt": args.compact,
        "runtime": {
            "python": sys.version,
            "torch": torch.__version__,
            "transformers": __import__("transformers").__version__,
            "peft": __import__("peft").__version__,
            "cuda": torch.version.cuda,
            "gpu": torch.cuda.get_device_name(),
            "compute_capability": torch.cuda.get_device_capability(),
            "worker_sha256": hashlib.sha256(worker_source).hexdigest(),
            "requirements_sha256": sha256(Path(__file__).with_name("requirements.txt")),
            "converter_sha256": sha256(converter),
        },
        "metrics": metrics,
        "surgery": surgery,
        "proposal_sha256": proposal_hash,
    }
    write_json(args.output / "training-manifest.json", manifest)
    print(json.dumps(manifest, indent=2), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--kind", choices=["lora", "draft", "surgery"], required=True)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--dataset", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--failures", type=Path)
    parser.add_argument("--proposal", type=Path)
    parser.add_argument("--llama-source", type=Path, default=Path(".local/llama-converter/llama.cpp-b12308"))
    parser.add_argument("--steps", type=int, default=40)
    parser.add_argument("--rank", type=int, default=8)
    parser.add_argument("--learning-rate", type=float, default=0.0003)
    parser.add_argument("--max-length", type=int, default=256)
    parser.add_argument("--max-eval", type=int, default=32)
    parser.add_argument("--seed", type=int, default=20261124)
    parser.add_argument("--compact", action="store_true")
    parser.add_argument("--no-convert", action="store_true")
    run(parser.parse_args())
