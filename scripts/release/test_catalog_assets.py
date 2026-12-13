#!/usr/bin/env python3
"""Test battery for the bundled model catalog build asset (catalog spec §5 gates).

Offline: the fixture mode must produce an asset that passes the FULL
validation gates, and the committed snapshot must copy verbatim.

Run: python3 scripts/release/test_catalog_assets.py  (or: make catalog-assets-gates)
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO = SCRIPTS_DIR.parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import bundle_catalog  # noqa: E402  (same release-scripts directory)

BUNDLER = SCRIPTS_DIR / "bundle_catalog.py"


def run_cli(script, args, env_extra=None, cwd=None):
    env = dict(os.environ)
    env.pop("GITHUB_TOKEN", None)
    env.pop("PRIME_CATALOG_REPO_TOKEN", None)
    if env_extra:
        env.update(env_extra)
    return subprocess.run(
        [sys.executable, str(script), *args],
        capture_output=True, text=True, env=env, cwd=cwd or REPO, check=False,
    )


class ValidationGates(unittest.TestCase):

    def test_fixture_passes_the_full_gates(self):
        """Offline build verifier: --fixture produces a VALIDATED snapshot
        (>= 42 transport tuples) without any network."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "assets"
            result = run_cli(BUNDLER, ["generate", "--fixture", "--out", str(out)])
            self.assertEqual(result.returncode, 0, result.stderr)
            facts = json.loads(result.stdout)
            self.assertGreaterEqual(facts["models"]["transportTuples"],
                                    bundle_catalog.MIN_MODEL_TRANSPORT_TUPLES)
            # The verify command (no small-fixture waiver) agrees.
            verify = run_cli(BUNDLER, ["verify", "--out", str(out)])
            self.assertEqual(verify.returncode, 0, verify.stderr)
            self.assertGreaterEqual(
                json.loads(verify.stdout)["models"]["transportTuples"],
                bundle_catalog.MIN_MODEL_TRANSPORT_TUPLES)

    def test_fixture_shapes_match_the_catalog_contract(self):
        bodies = bundle_catalog.fixture_catalog_bodies()
        models = json.loads(bodies["models.bundled.json"])
        self.assertEqual(set(models), {"schemaVersion", "models"})
        self.assertEqual(models["schemaVersion"], 1)
        seen_tuples = set()
        for model in models["models"]:
            # Strict model schema (spec §1.1): no headers, bounded fields.
            self.assertNotIn("headers", model)
            for field in ("id", "name"):
                self.assertTrue(1 <= len(model[field]) <= 1024)
                self.assertFalse(any(ord(ch) < 0x20 for ch in model[field]))
            self.assertLessEqual(len(model["provider"]), 128)
            self.assertLessEqual(len(model["baseUrl"]), 2048)
            self.assertLessEqual(len(model["input"]), 3)
            self.assertTrue(set(model["input"]) <= {"text", "image", "audio"})
            self.assertIn(model["api"], ("anthropic-messages", "openai-completions",
                                        "openai-responses", "bedrock-converse-stream",
                                        "google-generative-ai", "google-vertex",
                                        "mistral-conversations", "openai-codex-responses",
                                        "azure-openai-responses"))
            for cost in model["cost"].values():
                self.assertTrue(0 <= cost <= 1_000_000)
            self.assertLessEqual(model["contextWindow"], 100_000_000)
            self.assertLessEqual(model["maxTokens"], 100_000_000)
            seen_tuples.add((model["provider"], model["api"], model["baseUrl"]))
        self.assertGreaterEqual(
            len(seen_tuples), bundle_catalog.MIN_MODEL_TRANSPORT_TUPLES)

    def test_validation_rejects_bad_envelopes_and_minimums(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "models.bundled.json").write_text(
                json.dumps({"schemaVersion": 1, "models": []}))
            with self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_model_catalog(
                    out / "models.bundled.json")  # 0 tuples < 42
            small = {"schemaVersion": 1, "models": [json.loads(
                bundle_catalog.fixture_catalog_bodies()["models.bundled.json"]
            )["models"][0]]}
            (out / "models.bundled.json").write_text(json.dumps(small))
            # The small-fixture waiver skips the minimum-count gate only.
            bundle_catalog.validate_bundled_model_catalog(
                out / "models.bundled.json", allow_small_fixture=True)
            # A missing asset fails the dir gate with an actionable message.
            with contextlib.redirect_stderr(io.StringIO()) as captured, \
                    self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_catalog_dir(out / "nowhere")
            self.assertIn("Missing bundled catalog asset", captured.getvalue())

    def test_small_fixture_verify_waiver(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "assets"
            out.mkdir()
            small_models = {"schemaVersion": 1, "models": [
                {"id": "x", "name": "X", "api": "openai-responses",
                 "provider": "openai", "baseUrl": "https://api.openai.com/v1",
                 "reasoning": False, "input": ["text"],
                 "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                 "contextWindow": 128000, "maxTokens": 4096}]}
            (out / "models.bundled.json").write_text(json.dumps(small_models))
            strict = run_cli(BUNDLER, ["verify", "--out", str(out)])
            self.assertNotEqual(strict.returncode, 0)
            self.assertIn("transport tuples", strict.stderr)
            waived = run_cli(BUNDLER,
                             ["verify", "--out", str(out), "--allow-small-fixture"])
            self.assertEqual(waived.returncode, 0, waived.stderr)

    def test_validator_rejects_models_missing_required_fields(self):
        """The packaging gate must reject model entries the runtime's strict
        parse would drop (missing cost/contextWindow pass the tuple count but
        fail the runtime schema)."""
        with tempfile.TemporaryDirectory() as tmp:
            models = {"schemaVersion": 1, "models": [json.loads(
                bundle_catalog.fixture_catalog_bodies()["models.bundled.json"]
            )["models"][0]]}
            del models["models"][0]["cost"]
            del models["models"][0]["contextWindow"]
            path = Path(tmp) / "models.bundled.json"
            path.write_text(json.dumps(models))
            with self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_model_catalog(
                    path, allow_small_fixture=True)


class CommittedSnapshots(unittest.TestCase):
    """The default source is the repo's committed `catalog/` snapshot."""

    def test_generate_copies_the_committed_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "assets"
            result = run_cli(BUNDLER, ["generate", "--out", str(out)])
            self.assertEqual(result.returncode, 0, result.stderr)
            name = bundle_catalog.BUNDLED_CATALOG_FILE
            self.assertEqual(
                (out / name).read_bytes(),
                (REPO / "catalog" / name).read_bytes())

    def test_a_missing_committed_snapshot_fails_loudly(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            (root / "scripts" / "release").mkdir(parents=True)
            shutil.copyfile(BUNDLER, root / "scripts" / "release" / "bundle_catalog.py")
            (root / "catalog").mkdir()
            result = run_cli(root / "scripts" / "release" / "bundle_catalog.py",
                            ["generate", "--out", str(Path(tmp) / "assets")])
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("missing committed catalog asset", result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
