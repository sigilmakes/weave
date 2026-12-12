#!/usr/bin/env python3
"""Test battery for the bundled-catalog build assets (catalog spec §5 gates).

Offline: the fixture mode must produce assets that pass the FULL validation
gates, and the committed snapshots must copy verbatim.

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
        (>= 42 transport tuples, >= 68 services) without any network."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "assets"
            result = run_cli(BUNDLER, ["generate", "--fixture", "--out", str(out)])
            self.assertEqual(result.returncode, 0, result.stderr)
            facts = json.loads(result.stdout)
            self.assertGreaterEqual(facts["models"]["transportTuples"],
                                    bundle_catalog.MIN_MODEL_TRANSPORT_TUPLES)
            self.assertGreaterEqual(facts["mcpServices"]["services"],
                                    bundle_catalog.MIN_MCP_SERVICES)
            # The verify command (no small-fixture waiver) agrees.
            verify = run_cli(BUNDLER, ["verify", "--out", str(out)])
            self.assertEqual(verify.returncode, 0, verify.stderr)
            self.assertGreaterEqual(
                json.loads(verify.stdout)["mcpServices"]["services"],
                bundle_catalog.MIN_MCP_SERVICES)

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
        self.assertGreaterEqual(len(seen_tuples), 42)

        plugins = json.loads(bodies["mcp-services.bundled.json"])
        # Envelope: exactly version, counts, entries, in order.
        self.assertEqual(list(plugins), ["version", "counts", "entries"])
        self.assertEqual(plugins["version"], 2)
        self.assertEqual(set(plugins["counts"]), set(bundle_catalog.COUNTS_KEYS))
        transports = {"http", "http-template", "sse", "stdio"}
        auths = {"oauth", "api_key", "none", "unknown"}
        readiness = {"oauth-ready", "user-setup", "prime-restricted", "unknown"}
        setups, verifications = set(), set()
        for entry in plugins["entries"]:
            self.assertRegex(entry["server"], r"^[a-z0-9][a-z0-9-]{0,63}$")
            self.assertIn(entry["transport"]["type"], transports)
            self.assertIn(entry["auth"]["strategy"], auths)
            self.assertIn(entry["setup"]["readiness"], readiness)
            setups.add(entry["setup"]["status"])
            verifications.add(entry["verification"]["status"])
            self.assertEqual(entry["aliases"],
                             sorted(a.lower() for a in entry["aliases"]))
            self.assertNotIn(entry["server"], entry["aliases"])
            self.assertNotIn("clientId", json.dumps(entry))
            self.assertNotIn("clientSecret", json.dumps(entry))
        # Every shape branch is exercised.
        self.assertEqual(setups, {"ready", "requires-setup"})
        self.assertEqual(verifications, {"metadata-reviewed", "unverified"})
        self.assertEqual(plugins["counts"]["total"], len(plugins["entries"]))
        self.assertGreaterEqual(len(plugins["entries"]), 68)

    def test_validation_rejects_bad_envelopes_and_minimums(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            good = json.loads(bundle_catalog.fixture_catalog_bodies()
                              ["mcp-services.bundled.json"])
            (out / "models.bundled.json").write_text(
                json.dumps({"schemaVersion": 1, "models": []}))
            (out / "mcp-services.bundled.json").write_text(json.dumps(good))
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
            bad_version = dict(good, version=3)
            (out / "mcp-services.bundled.json").write_text(json.dumps(bad_version))
            with self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_mcp_catalog(
                    out / "mcp-services.bundled.json", allow_small_fixture=True)
            (out / "mcp-services.bundled.json").write_text("{not json")
            with self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_mcp_catalog(
                    out / "mcp-services.bundled.json", allow_small_fixture=True)
            # A missing asset fails the dir gate with an actionable message.
            with contextlib.redirect_stderr(io.StringIO()) as captured, \
                    self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_catalog_dir(out / "nowhere")
            self.assertIn("Missing bundled catalog asset", captured.getvalue())

    def test_fixture_covers_paste_flow_and_builtin_shapes(self):
        """The special entries the runtime MCP lane consumes: one shared
        credentialSet alias pair (pasteable), two distinct credential sets
        (never pasteable), an api-key setup field, and the legacy builtins."""
        plugins = json.loads(
            bundle_catalog.fixture_catalog_bodies()["mcp-services.bundled.json"])
        by_server = {entry["server"]: entry for entry in plugins["entries"]}
        pasteable = by_server["fixture-paste-single"]
        sets = {field["credentialSet"] for field in pasteable["setup"]["fields"]}
        self.assertEqual(len(pasteable["setup"]["fields"]), 2)
        self.assertEqual(sets, {"fixture-pat"})  # alias names, one credential
        multi = by_server["fixture-paste-multi-cred"]
        sets = {field["credentialSet"] for field in multi["setup"]["fields"]}
        self.assertEqual(len(sets), 2)  # fail-closed: NOT pasteable
        api_key = by_server["fixture-api-key"]
        self.assertEqual(api_key["setup"]["fields"][0]["kind"], "api-key")
        for builtin in ("linear", "notion"):
            self.assertTrue(by_server[builtin]["legacyBuiltin"])
        # Counts stay derived: total counts every entry including specials.
        self.assertEqual(plugins["counts"]["total"], len(plugins["entries"]))
        self.assertEqual(
            plugins["counts"]["total"],
            bundle_catalog.MIN_MCP_SERVICES + 5)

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
            small_plugins = {"version": 2, "counts": {}, "entries": []}
            (out / "models.bundled.json").write_text(json.dumps(small_models))
            (out / "mcp-services.bundled.json").write_text(json.dumps(small_plugins))
            strict = run_cli(BUNDLER, ["verify", "--out", str(out)])
            self.assertNotEqual(strict.returncode, 0)
            self.assertIn("transport tuples", strict.stderr)
            waived = run_cli(BUNDLER,
                             ["verify", "--out", str(out), "--allow-small-fixture"])
            self.assertEqual(waived.returncode, 0, waived.stderr)

    def test_fixture_http_template_entries_match_the_runtime_schema(self):
        """Regression (Cursor Bugbot): the fixture's http-template entries
        must parse under the runtime's strict catalog_schema — template
        variables are {name, description} objects and the entry url is empty
        (a fail-closed runtime parse drops the whole asset otherwise)."""
        plugins = json.loads(bundle_catalog.fixture_catalog_bodies()
                             ["mcp-services.bundled.json"])
        templates = [entry for entry in plugins["entries"]
                     if entry["transport"]["type"] == "http-template"]
        self.assertTrue(templates, "the fixture must exercise the http-template shape")
        for entry in templates:
            transport = entry["transport"]
            self.assertEqual(set(transport), {"type", "template", "variables"})
            self.assertTrue(transport["template"])
            self.assertTrue(transport["variables"])
            for variable in transport["variables"]:
                self.assertEqual(set(variable), {"name", "description"})
                self.assertTrue(variable["name"])
                self.assertTrue(variable["description"])
            self.assertEqual(entry["url"], "")

    def test_validator_rejects_runtime_invalid_plugin_shapes(self):
        """The packaging gate must reject shapes the runtime rejects (the
        pre-fix fixture bug: string template variables + non-empty url)."""
        with tempfile.TemporaryDirectory() as tmp:
            catalog = json.loads(bundle_catalog.fixture_catalog_bodies()
                                 ["mcp-services.bundled.json"])
            entry = next(item for item in catalog["entries"]
                         if item["transport"]["type"] == "http-template")
            entry["transport"]["variables"] = ["region"]
            path = Path(tmp) / "mcp-services.bundled.json"
            path.write_text(json.dumps(catalog))
            with self.assertRaises(SystemExit):
                bundle_catalog.validate_bundled_mcp_catalog(path)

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
    """The default source is the repo's committed `catalog/` snapshots."""

    def test_generate_copies_the_committed_snapshots(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "assets"
            result = run_cli(BUNDLER, ["generate", "--out", str(out)])
            self.assertEqual(result.returncode, 0, result.stderr)
            for name in bundle_catalog.BUNDLED_CATALOG_FILES:
                self.assertEqual(
                    (out / name).read_bytes(),
                    (REPO / "catalog" / name).read_bytes())

    def test_a_missing_committed_snapshot_fails_loudly(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            (root / "scripts" / "release").mkdir(parents=True)
            shutil.copyfile(BUNDLER, root / "scripts" / "release" / "bundle_catalog.py")
            (root / "catalog").mkdir()
            shutil.copyfile(REPO / "catalog" / "models.bundled.json",
                            root / "catalog" / "models.bundled.json")
            result = run_cli(root / "scripts" / "release" / "bundle_catalog.py",
                            ["generate", "--out", str(Path(tmp) / "assets")])
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("missing committed catalog asset", result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
