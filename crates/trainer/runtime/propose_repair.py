"""Ask the local deep model to diagnose one bounded repair experiment."""

import argparse
import hashlib
import ipaddress
import json
from pathlib import Path
import urllib.parse
import urllib.request

import torch
from safetensors import safe_open


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def write_new(path, content):
    with path.open("x", encoding="utf-8", newline="\n") as target:
        target.write(content)


def local_json(endpoint, route, payload=None):
    url = urllib.parse.urlsplit(endpoint)
    host = url.hostname
    if (
        url.scheme != "http"
        or not host
        or not (host == "localhost" or ipaddress.ip_address(host).is_loopback)
        or url.username
        or url.password
        or url.query
        or url.fragment
        or url.path not in ("", "/")
    ):
        raise ValueError("repair diagnosis requires a loopback HTTP model endpoint")
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(
        endpoint.rstrip("/") + route,
        data=data,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        content = response.read(512 * 1024 + 1)
    if len(content) > 512 * 1024:
        raise ValueError("local model response exceeded the diagnosis limit")
    return json.loads(content)


def find_model_path(value):
    if isinstance(value, dict):
        for key in ("model_path", "model"):
            if isinstance(value.get(key), str):
                return value[key]
        for child in value.values():
            if isinstance(child, dict):
                found = find_model_path(child)
                if found:
                    return found
    return None


def context(args):
    config = json.loads(args.config.read_text(encoding="utf-8-sig"))
    source_config = json.loads((args.model / "config.json").read_text(encoding="utf-8-sig"))
    sources = json.loads((args.model / "download-manifest.json").read_text(encoding="utf-8-sig"))
    layer = source_config["num_hidden_layers"] - 1
    tensor = f"model.layers.{layer}.self_attn.q_proj.weight"
    index = json.loads((args.model / "model.safetensors.index.json").read_text(encoding="utf-8-sig"))
    weight_path = (args.model / index["weight_map"][tensor]).resolve()
    if not weight_path.is_relative_to(args.model.resolve()):
        raise ValueError("source tensor path escaped the model directory")
    identity = next((item for item in sources["files"] if item["path"] == weight_path.name), None)
    if identity is None or sha256(weight_path) != identity["sha256"]:
        raise ValueError("source weight file differs from its verified download")
    config_identity = next((item for item in sources["files"] if item["path"] == "config.json"), None)
    if config_identity is None or sha256(args.model / "config.json") != config_identity["sha256"]:
        raise ValueError("source model config differs from its verified download")
    torch.set_num_threads(2)
    with safe_open(weight_path, framework="pt", device="cpu") as source:
        view = source.get_slice(tensor)
        shape = view.get_shape()
        selected = view[:16, :512].float().contiguous()
    if selected.shape != (16, 512) or not torch.isfinite(selected).all():
        raise ValueError("invalid proposed weight slice")
    if args.failures.stat().st_size > 256 * 1024:
        raise ValueError("development cases exceeded the diagnosis input limit")
    failures = [json.loads(line) for line in args.failures.read_text(encoding="utf-8-sig").splitlines() if line.strip()]
    if not 1 <= len(failures) <= 20:
        raise ValueError("diagnosis needs between one and twenty development cases")
    for failure in failures:
        if (
            not isinstance(failure.get("prompt"), str)
            or not 1 <= len(failure["prompt"]) <= 8192
            or not isinstance(failure.get("completion"), str)
            or not 1 <= len(failure["completion"]) <= 1024
        ):
            raise ValueError("invalid repair development case")
    patch = {
        "tensor": tensor,
        "row_start": 0, "row_end": 16,
        "column_start": 0, "column_end": 512,
        "max_changed_parameters": 8192,
        "maximum_relative_delta_norm": 0.10,
    }
    evidence = {
        "base_model_sha256": sha256(args.base_model),
        "failures_sha256": sha256(args.failures),
        "model_source_manifest_sha256": sha256(args.model / "download-manifest.json"),
        "model_source_repository": sources["repository"],
        "model_source_revision": sources["revision"],
        "source_config": source_config,
        "source_config_sha256": sha256(args.model / "config.json"),
        "development_cases": failures,
        "patch": patch,
        "slice_statistics": {
            "full_tensor_shape": shape,
            "entries": selected.numel(),
            "mean": float(selected.mean()),
            "standard_deviation": float(selected.std()),
            "minimum": float(selected.min()),
            "maximum": float(selected.max()),
            "frobenius_norm": float(torch.linalg.vector_norm(selected.double())),
            "zero_entries": int(torch.count_nonzero(selected == 0)),
            "float32_sha256": hashlib.sha256(selected.numpy().tobytes()).hexdigest(),
        },
    }
    return config, evidence


def run(args):
    if args.output.exists():
        raise ValueError("proposal destination already exists; choose a new immutable directory")
    config, evidence = context(args)
    endpoint = args.endpoint or config["phase2"]["deep_endpoint"]
    props = local_json(endpoint, "/props")
    model_path = find_model_path(props)
    if not model_path or not Path(model_path).is_file():
        raise ValueError("the local deep model did not expose its loaded model path")
    if Path(model_path).resolve() == args.base_model.resolve():
        raise ValueError("diagnosis needs the configured stronger model")
    adviser = {
        "endpoint": endpoint,
        "model_path": model_path,
        "model_sha256": sha256(Path(model_path)),
        "props_sha256": hashlib.sha256(json.dumps(props, sort_keys=True).encode()).hexdigest(),
    }
    system = (
        "You diagnose an existing local voice model before an experimental tensor repair. "
        "Use the measured failures and actual tensor statistics supplied as data. "
        "Recommend whether this narrow experiment is justified. Preserve uncertainty. "
        "The operator fixes the allowed tensor, slice, norm and evaluation cases. "
        "Give a short JSON object with diagnosis, recommendation, objective and validation. "
        "Recommendation must be try_bounded_patch, collect_more_evidence or no_patch. "
        "A repair can only address an existing capability."
    )
    prompt = (
        "<|im_start|>system\n" + system + "<|im_end|>\n<|im_start|>user\n"
        + json.dumps(evidence, separators=(",", ":"))
        + "<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n"
    )
    response = local_json(endpoint, "/completion", {
        "prompt": prompt, "n_predict": 512, "temperature": 0,
        "cache_prompt": True, "id_slot": 0, "stream": False, "stop": ["<|im_end|>"],
    })
    advisory = response.get("content")
    if not isinstance(advisory, str) or not advisory.strip():
        raise ValueError("deep model returned no diagnostic advisory")
    parsed = None
    candidate = advisory.strip()
    if candidate.startswith("```json") and candidate.endswith("```"):
        candidate = candidate[7:-3].strip()
    try:
        parsed = json.loads(candidate)
    except json.JSONDecodeError:
        pass
    recommendation = parsed.get("recommendation") if isinstance(parsed, dict) else None
    if recommendation not in {"try_bounded_patch", "collect_more_evidence", "no_patch"}:
        recommendation = "unstructured_advisory"
    args.output.mkdir(parents=True)
    write_new(args.output / "context.json", json.dumps(evidence, indent=2) + "\n")
    write_new(args.output / "advisory.txt", advisory + "\n")
    proposal = {
        "schema_version": 1,
        "base_model_sha256": evidence["base_model_sha256"],
        "failures_sha256": evidence["failures_sha256"],
        "model_source_manifest_sha256": evidence["model_source_manifest_sha256"],
        "source_config_sha256": evidence["source_config_sha256"],
        "slice_sha256": evidence["slice_statistics"]["float32_sha256"],
        "patch": evidence["patch"],
        "adviser": adviser,
        "recommendation": recommendation,
        "parsed_advisory": parsed,
        "bounds_enforced_by_runtime": True,
        "artifacts": [
            {"path": name, "sha256": sha256(args.output / name)}
            for name in ["context.json", "advisory.txt"]
        ],
    }
    write_new(args.output / "proposal.json", json.dumps(proposal, indent=2) + "\n")
    print(json.dumps(proposal, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--failures", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--base-model", type=Path, default=Path(".local/models/Qwen3-1.7B-Q8_0.gguf"))
    parser.add_argument("--model", type=Path, default=Path(".local/models/training/Qwen3-1.7B"))
    parser.add_argument("--config", type=Path, default=Path("config/default.json"))
    parser.add_argument("--endpoint")
    run(parser.parse_args())
