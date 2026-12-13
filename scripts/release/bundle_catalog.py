#!/usr/bin/env python3
"""Copy and validate the bundled model catalog asset for Weave releases.

The asset is the client's no-cold-start layer 2 (spec §3.2):

  models.bundled.json  the committed model catalog snapshot
                       (catalog/models.bundled.json)

The snapshot is repo data: `generate` copies it verbatim from `catalog/`
into the payload directory, and `verify` gates a directory that already
holds it. `--fixture` emits a synthetic snapshot that still passes the full
validation gates so offline builds work end to end.

Validation (the release packer runs the same function before packing):
  models  schemaVersion == 1, models is an array, and at least
          MIN_MODEL_TRANSPORT_TUPLES distinct (provider, api, baseUrl) tuples

Usage:
    python3 scripts/release/bundle_catalog.py generate \
        [--fixture] [--out DIR] [--allow-small-fixture]
    python3 scripts/release/bundle_catalog.py verify [--out DIR] [--allow-small-fixture]
"""

from __future__ import annotations

import argparse
import json
import math
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent

# The bundled asset name (spec §3.2; TS bundledCatalogFile).
BUNDLED_CATALOG_FILE = "models.bundled.json"

# Release-gate minimum (spec §3.2/§3.9): >= 42 distinct transport tuples.
MIN_MODEL_TRANSPORT_TUPLES = 42

# The committed snapshot `generate` copies and `verify` gates.
SOURCE_DIR = ROOT / "catalog"


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


# --------------------------------------------------------------------------
# Validation (imported by the release packer: assemble_artifacts.py,
# package_release.py, verify_release.py)
# --------------------------------------------------------------------------

# The runtime's strict model entry schema (CatalogModelSchema:
# deny_unknown_fields, TS strictObject): one unknown key makes the strict
# parse drop the WHOLE asset, so the packaging gate rejects it too.
_MODEL_ENTRY_KEYS = {
    "id", "name", "api", "provider", "baseUrl", "reasoning", "thinkingLevelMap",
    "input", "cost", "contextWindow", "maxTokens", "featured", "compat",
}


def _is_finite_number(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) \
        and math.isfinite(value)


def validate_bundled_model_catalog(path: Path, allow_small_fixture: bool = False) -> dict:
    """Gate the bundled model catalog: envelope, per-entry schema, and the
    transport-tuple minimum.

    The per-entry checks mirror the runtime's strict parse_model_catalog
    (schemaVersion 1, Reject): a malformed entry makes the runtime drop the
    WHOLE asset (fail-closed), so the packaging gate enforces the same shape
    here — required bounded strings, boolean reasoning, 1-3 unique model inputs,
    finite bounded costs, bounded contextWindow/maxTokens, and unique
    (provider, id) pairs. The transport-tuple minimum stays the build gate.
    """
    try:
        catalog = json.loads(Path(path).read_text())
    except (OSError, ValueError) as error:
        fail(f"Invalid bundled model catalog {path}: {error}")
    if not isinstance(catalog, dict) or catalog.get("schemaVersion") != 1 \
            or not isinstance(catalog.get("models"), list):
        fail(f"Invalid bundled model catalog: {path}")
    tuples = set()
    seen_ids = set()
    for index, model in enumerate(catalog["models"]):
        entry = f"model catalog entry [{index}]"
        if not isinstance(model, dict):
            fail(f"Invalid bundled {entry}: entries must be objects")
        unknown = set(model) - _MODEL_ENTRY_KEYS
        if unknown:
            fail(f"Invalid bundled {entry}: unknown keys {sorted(unknown)} "
                 "(the strict runtime schema rejects unknown fields)")
        for key in ("id", "name", "api", "provider"):
            if not isinstance(model.get(key), str) or not model[key]:
                fail(f"Invalid bundled {entry}: {key} must be a non-empty string")
        if len(model["id"]) > 1024 or len(model["name"]) > 1024 \
                or any(ord(ch) < 0x20 for ch in model["id"] + model["name"]):
            fail(f"Invalid bundled {entry}: id/name must be bounded control-free strings")
        if not 1 <= len(model["api"]) <= 128 or not 1 <= len(model["provider"]) <= 128:
            fail(f"Invalid bundled {entry}: api/provider must be 1-128 chars")
        base_url = model.get("baseUrl")
        if not isinstance(base_url, str) or len(base_url) > 2048:
            fail(f"Invalid bundled {entry}: baseUrl must be a string of at most 2048 chars")
        if not isinstance(model.get("reasoning"), bool):
            fail(f"Invalid bundled {entry}: reasoning must be a boolean")
        inputs = model.get("input")
        if not isinstance(inputs, list) or not 1 <= len(inputs) <= 3 \
                or not all(isinstance(item, str) and item in ("text", "image", "audio")
                           for item in inputs) \
                or len(set(inputs)) != len(inputs):
            fail(f"Invalid bundled {entry}: input must be 1-3 unique of text/image/audio")
        cost = model.get("cost")
        if not isinstance(cost, dict):
            fail(f"Invalid bundled {entry}: cost must be an object")
        for key in ("input", "output", "cacheRead", "cacheWrite"):
            value = cost.get(key)
            if not _is_finite_number(value) or not 0 <= value <= 1_000_000:
                fail(f"Invalid bundled {entry}: cost.{key} must be a number in [0, 1000000]")
        for key in ("contextWindow", "maxTokens"):
            value = model.get(key)
            if not isinstance(value, int) or isinstance(value, bool) \
                    or not 1 <= value <= 100_000_000:
                fail(f"Invalid bundled {entry}: {key} must be an integer in [1, 100000000]")
        if (model["provider"], model["id"]) in seen_ids:
            fail(f"Invalid bundled {entry}: duplicate provider/id pair "
                 f"({model['provider']}, {model['id']})")
        seen_ids.add((model["provider"], model["id"]))
        tuples.add((model["provider"], model["api"], base_url))
    if not allow_small_fixture and len(tuples) < MIN_MODEL_TRANSPORT_TUPLES:
        fail(
            f"Bundled model catalog has {len(tuples)} transport tuples; "
            f"expected at least {MIN_MODEL_TRANSPORT_TUPLES}"
        )
    return {"models": len(catalog["models"]), "transportTuples": len(tuples)}

def validate_bundled_catalog_dir(directory, allow_small_fixture: bool = False) -> dict:
    """Validate the bundled model catalog in a directory (the release packer gate)."""
    directory = Path(directory)
    path = directory / BUNDLED_CATALOG_FILE
    if not path.is_file():
        fail(f"Missing bundled catalog asset: {path}")
    return {"models": validate_bundled_model_catalog(path, allow_small_fixture)}


# --------------------------------------------------------------------------
# Fixture: a synthetic snapshot that passes the FULL gates (offline builds)
# --------------------------------------------------------------------------

# The compiled transport tuples of the shipped registry (43 distinct
# (provider, api, baseUrl) triples across 32 providers, from the compiled
# model catalog, now the hand-maintained fallback table
# crates/pa-ai/src/models_generated.rs). Fixture models use real tuples so
# they survive runtime transport pinning; nothing here can introduce a
# transport the client does not implement.
FIXTURE_TRANSPORT_TUPLES = [
    ("amazon-bedrock", "bedrock-converse-stream", "https://bedrock-runtime.ap-northeast-1.amazonaws.com"),
    ("amazon-bedrock", "bedrock-converse-stream", "https://bedrock-runtime.ap-southeast-2.amazonaws.com"),
    ("amazon-bedrock", "bedrock-converse-stream", "https://bedrock-runtime.eu-central-1.amazonaws.com"),
    ("amazon-bedrock", "bedrock-converse-stream", "https://bedrock-runtime.us-east-1.amazonaws.com"),
    ("anthropic", "anthropic-messages", "https://api.anthropic.com"),
    ("azure-openai-responses", "azure-openai-responses", ""),
    ("cerebras", "openai-completions", "https://api.cerebras.ai/v1"),
    ("cloudflare-ai-gateway", "anthropic-messages", "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/anthropic"),
    ("cloudflare-ai-gateway", "openai-responses", "https://gateway.ai.cloudflare.com/v1/{CLOUDFLARE_ACCOUNT_ID}/{CLOUDFLARE_GATEWAY_ID}/openai"),
    ("cloudflare-workers-ai", "openai-completions", "https://api.cloudflare.com/client/v4/accounts/{CLOUDFLARE_ACCOUNT_ID}/ai/v1"),
    ("deepseek", "openai-completions", "https://api.deepseek.com"),
    ("fireworks", "anthropic-messages", "https://api.fireworks.ai/inference"),
    ("github-copilot", "anthropic-messages", "https://api.individual.githubcopilot.com"),
    ("github-copilot", "openai-completions", "https://api.individual.githubcopilot.com"),
    ("github-copilot", "openai-responses", "https://api.individual.githubcopilot.com"),
    ("google", "google-generative-ai", "https://generativelanguage.googleapis.com/v1beta"),
    ("google-vertex", "google-vertex", "https://{location}-aiplatform.googleapis.com"),
    ("groq", "openai-completions", "https://api.groq.com/openai/v1"),
    ("huggingface", "openai-completions", "https://router.huggingface.co/v1"),
    ("kimi-coding", "anthropic-messages", "https://api.kimi.com/coding"),
    ("minimax", "anthropic-messages", "https://api.minimax.io/anthropic"),
    ("minimax-cn", "anthropic-messages", "https://api.minimaxi.com/anthropic"),
    ("mistral", "mistral-conversations", "https://api.mistral.ai"),
    ("moonshotai", "openai-completions", "https://api.moonshot.ai/v1"),
    ("moonshotai-cn", "openai-completions", "https://api.moonshot.cn/v1"),
    ("openai", "openai-responses", "https://api.openai.com/v1"),
    ("openai-codex", "openai-codex-responses", "https://chatgpt.com/backend-api"),
    ("opencode", "anthropic-messages", "https://opencode.ai/zen"),
    ("opencode", "google-generative-ai", "https://opencode.ai/zen/v1"),
    ("opencode", "openai-completions", "https://opencode.ai/zen/v1"),
    ("opencode", "openai-responses", "https://opencode.ai/zen/v1"),
    ("opencode-go", "anthropic-messages", "https://opencode.ai/zen/go"),
    ("opencode-go", "openai-completions", "https://opencode.ai/zen/go/v1"),
    ("opencode-go", "openai-responses", "https://opencode.ai/zen/go/v1"),
    ("openrouter", "openai-completions", "https://openrouter.ai/api/v1"),
    ("prime-inference", "openai-completions", "https://api.pinference.ai/api/v1"),
    ("vercel-ai-gateway", "anthropic-messages", "https://ai-gateway.vercel.sh"),
    ("xai", "openai-completions", "https://api.x.ai/v1"),
    ("xiaomi", "anthropic-messages", "https://api.xiaomimimo.com/anthropic"),
    ("xiaomi-token-plan-ams", "anthropic-messages", "https://token-plan-ams.xiaomimimo.com/anthropic"),
    ("xiaomi-token-plan-cn", "anthropic-messages", "https://token-plan-cn.xiaomimimo.com/anthropic"),
    ("xiaomi-token-plan-sgp", "anthropic-messages", "https://token-plan-sgp.xiaomimimo.com/anthropic"),
    ("zai", "openai-completions", "https://api.z.ai/api/coding/paas/v4")
]


def fixture_model(provider: str, api: str, base_url: str, index: int, **extra) -> dict:
    model = {
        "id": f"fixture-{provider}-{index}",
        "name": f"Fixture {provider} model {index}",
        "api": api,
        "provider": provider,
        "baseUrl": base_url,
        "reasoning": False,
        "input": ["text"],
        "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": 128000,
        "maxTokens": 4096,
    }
    model.update(extra)
    return model


def fixture_models() -> list:
    """One model per compiled transport tuple, plus optional-field exercises.

    Every entry matches the strict model schema (spec §1.1): the optional
    fields (thinkingLevelMap, featured, compat) follow the documented shapes
    so the runtime's deny_unknown_fields parse succeeds.
    """
    models = []
    for index, (provider, api, base_url) in enumerate(FIXTURE_TRANSPORT_TUPLES):
        models.append(fixture_model(provider, api, base_url, index))
    # Reasoning model with an explicit thinking level map (off explicitly
    # unsupported: hidden + clamped away; xhigh/max absent: provider default).
    models.append(fixture_model(
        "anthropic", "anthropic-messages", "https://api.anthropic.com", 100,
        id="fixture-anthropic-reasoning", name="Fixture Claude (reasoning)",
        reasoning=True, input=["text", "image"], featured=True,
        thinkingLevelMap={"off": None, "low": "low", "medium": "medium", "high": "high"},
    ))
    # openai-completions compat surface (maxTokensField + thinkingFormat).
    models.append(fixture_model(
        "deepseek", "openai-completions", "https://api.deepseek.com", 101,
        id="fixture-deepseek-compat", name="Fixture DeepSeek (compat)",
        compat={"maxTokensField": "max_tokens", "thinkingFormat": "deepseek"},
    ))
    # openai-responses compat surface (sendSessionIdHeader, long cache).
    models.append(fixture_model(
        "openai", "openai-responses", "https://api.openai.com/v1", 102,
        id="fixture-openai-responses-compat", name="Fixture OpenAI (responses compat)",
        compat={"sendSessionIdHeader": False, "supportsLongCacheRetention": True},
    ))
    return models


def fixture_catalog_bodies() -> dict:
    """The synthetic asset body (2-space JSON, trailing newline — the TS
    fixture formatting)."""
    models = {"schemaVersion": 1, "models": fixture_models()}
    return {BUNDLED_CATALOG_FILE: json.dumps(models, indent=2) + "\n"}


# --------------------------------------------------------------------------
# Sources
# --------------------------------------------------------------------------

def bundled_source(catalog_dir: Path) -> Path:
    return catalog_dir / BUNDLED_CATALOG_FILE


def bundled_target(out_dir: Path) -> Path:
    return out_dir / BUNDLED_CATALOG_FILE


def generate_bundled_catalog_assets(options) -> dict:
    out_dir = Path(options.out_dir).resolve() if options.out_dir \
        else (ROOT / "target" / "catalog-assets")
    out_dir.mkdir(parents=True, exist_ok=True)
    target = bundled_target(out_dir)
    if options.fixture:
        target.write_text(fixture_catalog_bodies()[BUNDLED_CATALOG_FILE])
    else:
        # The committed snapshot is the only source.
        source = bundled_source(SOURCE_DIR)
        if not source.is_file():
            fail(f"missing committed catalog asset {source}")
        shutil.copyfile(source, target)
    allow_small = options.allow_small_fixture or options.fixture
    result = validate_bundled_catalog_dir(out_dir, allow_small_fixture=allow_small)
    result["outDir"] = str(out_dir)
    return result


def parse_args(argv=None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("command", nargs="?", default="generate",
                        choices=("generate", "verify"),
                        help="generate (default) or verify an existing --out dir")
    parser.add_argument("--out", dest="out_dir", default=None,
                        help="asset output directory (default: target/catalog-assets)")
    parser.add_argument("--fixture", action="store_true",
                        help="emit the synthetic full-gate snapshot (offline builds)")
    parser.add_argument("--allow-small-fixture", action="store_true",
                        help="skip the minimum-count gates (smoke fixtures only)")
    return parser.parse_args(argv)


def main(argv=None) -> int:
    args = parse_args(argv)
    out_dir = args.out_dir or (ROOT / "target" / "catalog-assets")
    if args.command == "verify":
        result = validate_bundled_catalog_dir(
            out_dir, allow_small_fixture=args.allow_small_fixture)
        result["outDir"] = str(out_dir)
        print(json.dumps(result, indent=2))
        return 0
    print(json.dumps(generate_bundled_catalog_assets(args), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
