"""CPU checks for source integrity and the experimental tensor edit boundary."""

import json
from pathlib import Path
import tempfile
import unittest
import sys

sys.dont_write_bytecode = True

import torch

from train import bind_proposal, bounded_surgery_patch, check_dataset, sha256, source_identity


class SparseAdapter(torch.nn.Module):
    def __init__(self, empty=False, outside=False):
        super().__init__()
        self.lora_A = torch.nn.ModuleDict({"default": torch.nn.Linear(1024, 16, bias=False)})
        self.lora_B = torch.nn.ModuleDict({"default": torch.nn.Linear(16, 32, bias=False)})
        self.scaling = {"default": 1.0}
        with torch.no_grad():
            self.lora_A["default"].weight.fill_(0)
            self.lora_A["default"].weight[:, :512] = 0 if empty else 2
            self.lora_B["default"].weight.fill_(0)
            self.lora_B["default"].weight[:16, :] = 3
            if outside:
                self.lora_B["default"].weight[-1, :] = 3

    def get_delta_weight(self, name):
        return self.lora_B[name].weight @ self.lora_A[name].weight


class RuntimeTests(unittest.TestCase):
    def test_model_source_and_dataset_mutations_are_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            weights = directory / "model.safetensors"
            weights.write_bytes(b"verified-source")
            (directory / "download-manifest.json").write_text(json.dumps({
                "repository": "local-fixture", "revision": "fixed",
                "files": [{"path": weights.name, "sha256": sha256(weights)}],
            }))
            source_identity(directory)
            weights.write_bytes(b"changed-source")
            with self.assertRaisesRegex(ValueError, "differs"):
                source_identity(directory)
            for filename in ["train.jsonl", "heldout.jsonl"]:
                (directory / filename).write_text("{}\n")
            (directory / "manifest.json").write_text(json.dumps({
                "train": {"sha256": sha256(directory / "train.jsonl")},
                "heldout": {"sha256": sha256(directory / "heldout.jsonl")},
            }))
            check_dataset(directory)
            (directory / "heldout.jsonl").write_text('{"changed":true}\n')
            with self.assertRaisesRegex(ValueError, "differs"):
                check_dataset(directory)

    def test_sparse_edit_is_bounded_deployed_and_exactly_reversible(self):
        module = SparseAdapter()
        original = torch.ones(16, 512)
        patch, evidence = bounded_surgery_patch(module, original)
        self.assertEqual(evidence["changed_parameters"], 8192)
        self.assertLessEqual(evidence["relative_delta_norm"], 0.10)
        self.assertTrue(torch.equal(patch, module.get_delta_weight("default")[:16, :512].detach()))
        self.assertFalse(torch.equal(original + patch, original))
        self.assertTrue(evidence["base_restoration_exact"])
        self.assertEqual(evidence["original_slice_sha256"], evidence["restored_slice_sha256"])
        self.assertNotEqual(evidence["edited_slice_sha256"], evidence["original_slice_sha256"])

    def test_empty_and_out_of_bounds_edits_are_rejected(self):
        original = torch.ones(16, 512)
        with self.assertRaisesRegex(ValueError, "empty"):
            bounded_surgery_patch(SparseAdapter(empty=True), original)
        with self.assertRaisesRegex(ValueError, "unapproved"):
            bounded_surgery_patch(SparseAdapter(outside=True), original)

    def test_proposal_binds_inputs_and_preserves_a_no_patch_advisory(self):
        import hashlib

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            config = directory / "config.json"
            failures = directory / "failures.jsonl"
            config.write_text("{}")
            failures.write_text('{"id":"development"}\n')
            original = torch.ones(16, 512)
            patch = {
                "tensor": "model.layers.27.self_attn.q_proj.weight",
                "row_start": 0, "row_end": 16,
                "column_start": 0, "column_end": 512,
                "max_changed_parameters": 8192,
            }
            (directory / "context.json").write_text("{}")
            (directory / "advisory.txt").write_text("Collect more evidence before editing.")
            proposal = {
                "schema_version": 1,
                "base_model_sha256": "b" * 64,
                "failures_sha256": sha256(failures),
                "model_source_manifest_sha256": "s" * 64,
                "source_config_sha256": sha256(config),
                "slice_sha256": hashlib.sha256(original.numpy().tobytes()).hexdigest(),
                "patch": {**patch, "maximum_relative_delta_norm": 0.10},
                "recommendation": "no_patch",
                "artifacts": [
                    {"path": name, "sha256": sha256(directory / name)}
                    for name in ["context.json", "advisory.txt"]
                ],
            }
            source = directory / "proposal.json"
            source.write_text(json.dumps(proposal))
            output = directory / "candidate"
            output.mkdir()
            bound = bind_proposal(source, output, {"base_model_sha256": "b" * 64}, "s" * 64, config, failures, patch, original)
            self.assertEqual(bound, sha256(source))
            copied = json.loads((output / "repair-proposal" / "proposal.json").read_text())
            self.assertEqual(copied["recommendation"], "no_patch")
            proposal["patch"]["row_end"] = 32
            source.write_text(json.dumps(proposal))
            with self.assertRaisesRegex(ValueError, "edit bounds"):
                bind_proposal(source, output, {"base_model_sha256": "b" * 64}, "s" * 64, config, failures, patch, original)


if __name__ == "__main__":
    torch.set_num_threads(2)
    unittest.main()
