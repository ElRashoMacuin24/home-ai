"""Verify an exported candidate and its optional sparse repair without CUDA."""

import argparse
import hashlib
import json
from pathlib import Path


def sha256(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def verify(directory):
    directory = directory.resolve()
    manifest = json.loads((directory / "training-manifest.json").read_text(encoding="utf-8-sig"))
    if manifest.get("schema_version") != 1 or manifest.get("kind") not in {"lora", "draft", "surgery"}:
        raise ValueError("unsupported training manifest")
    primary_role = "draft" if manifest["kind"] == "draft" else "lora"
    if not any(artifact.get("role") == primary_role for artifact in manifest["artifacts"]):
        raise ValueError("training run has no exported serving artifact")
    for artifact in manifest["artifacts"]:
        path = (directory / artifact["path"]).resolve()
        if not path.is_relative_to(directory) or sha256(path) != artifact["sha256"]:
            raise ValueError(f"candidate artifact changed or escaped its directory: {artifact['path']}")
    result = {"kind": manifest["kind"], "verified_artifacts": len(manifest["artifacts"])}
    if manifest["kind"] == "surgery":
        import torch
        from safetensors.torch import load_file

        torch.set_num_threads(2)
        tensors = load_file(directory / "surgery-patch.safetensors")
        original, patch = tensors["original"], tensors["delta"]
        weights = load_file(directory / "adapter" / "adapter_model.safetensors")
        left = [tensor for name, tensor in weights.items() if ".lora_A." in name]
        right = [tensor for name, tensor in weights.items() if ".lora_B." in name]
        if len(left) != 1 or len(right) != 1:
            raise ValueError("sparse surgery must target exactly one projection")
        config = json.loads((directory / "adapter" / "adapter_config.json").read_text())
        reconstructed = right[0].float() @ left[0].float() * (config["lora_alpha"] / config["r"])
        outside = reconstructed.clone()
        outside[:16, :512] = 0
        if torch.count_nonzero(outside) != 0 or patch.shape != (16, 512):
            raise ValueError("surgery escaped its approved tensor region")
        fp32_difference = float((patch - reconstructed[:16, :512]).abs().max())
        # Older experimental runs formed the backup using GPU TF32. Report
        # that small numeric difference explicitly, while rejecting a distinct edit.
        if not torch.allclose(patch, reconstructed[:16, :512], atol=1e-5, rtol=1e-4):
            raise ValueError("saved sparse patch differs from its adapter factors")
        if torch.count_nonzero(patch) == 0 or torch.equal(original + patch, original):
            raise ValueError("surgery candidate is an empty edit")
        relative = float(torch.linalg.vector_norm(patch.double()) / torch.linalg.vector_norm(original.double()))
        evidence = manifest["surgery"]
        if relative > evidence["maximum_relative_delta_norm"] + 1e-7:
            raise ValueError("surgery exceeds its recorded norm bound")
        edited = original + patch
        restored = edited.clone()
        restored.copy_(original)
        for label, tensor in [("original", original), ("edited", edited), ("restored", restored)]:
            digest = hashlib.sha256(tensor.numpy().tobytes()).hexdigest()
            if digest != evidence[f"{label}_slice_sha256"]:
                raise ValueError(f"{label} slice differs from its recorded restoration evidence")
        from gguf import GGUFReader

        reader = GGUFReader(directory / "adapter.gguf")
        gguf_left = [tensor for tensor in reader.tensors if tensor.name.endswith(".lora_a")]
        gguf_right = [tensor for tensor in reader.tensors if tensor.name.endswith(".lora_b")]
        if len(gguf_left) != 1 or len(gguf_right) != 1:
            raise ValueError("exported surgery must target exactly one projection")
        left_f16 = torch.tensor(gguf_left[0].data, dtype=torch.float32)
        right_f16 = torch.tensor(gguf_right[0].data, dtype=torch.float32)
        gguf_delta = (right_f16 @ left_f16) * (float(reader.fields["adapter.lora.alpha"].contents()) / config["r"])
        gguf_outside = gguf_delta.clone()
        gguf_outside[:16, :512] = 0
        if torch.count_nonzero(gguf_outside) != 0:
            raise ValueError("exported F16 surgery escaped its approved region")
        result.update(
            changed_entries=int(torch.count_nonzero(patch)),
            relative_delta_norm=relative,
            fp32_factor_max_difference=fp32_difference,
            f16_export_max_difference=float((gguf_delta[:16, :512] - reconstructed[:16, :512]).abs().max()),
            restoration_exact=torch.equal(restored, original),
        )
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    print(json.dumps(verify(parser.parse_args().directory), indent=2))
