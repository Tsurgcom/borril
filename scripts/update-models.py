#!/usr/bin/env python3
"""Update the built-in model catalog, and its table in the docs, from models.dev.

Listed models get the prices and limits models.dev gives. A model is added when it is newer
than every listed model of its family. Review the diff against the providers' own price pages
before you commit it: models.dev can be early or wrong.
"""

import argparse
import datetime
import json
import pathlib
import re
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
CATALOG = ROOT / "crates/borril-providers/data/models.default.json"
DOCS = ROOT / "website/content/docs/reference/(configuration)/model-catalog.mdx"
URL = "https://models.dev/api.json"
SOURCE_IDS = {"gemini": "google"}
PRICES = ("input", "output", "cache_read", "cache_write")
ONE_HOUR_WRITES = {"anthropic": 2}
LIMITS = {
    "context_window": "context",
    "max_input_tokens": "input",
    "max_output_tokens": "output",
}
DATES = {"knowledge_cutoff": "knowledge", "release_date": "release_date"}
CURATED = (
    "adaptive_thinking",
    "thinking_always_on",
    "strict_tools",
    "web_search",
    "prompt_cache",
    "mid_convo_system",
)


def download() -> dict:
    request = urllib.request.Request(
        URL, headers={"User-Agent": "model-catalog-update"}
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def usable(model_id: str, model: dict) -> bool:
    cost = model.get("cost") or {}
    return (
        not model_id.startswith("~")
        and model.get("status") != "deprecated"
        and model.get("tool_call") is True
        and "text" in model.get("modalities", {}).get("output", [])
        and cost.get("input", -1) >= 0
        and cost.get("output", -1) >= 0
        and model.get("limit", {}).get("context", 0) > 0
        and model.get("limit", {}).get("output", 0) > 0
    )


def tier_prices(cost: dict) -> dict | None:
    """Returns where the first long-prompt tier starts, with the prices of the last.

    A model with more than one is then counted too high between them, never too low.
    """
    tiers = [
        tier
        for tier in cost.get("tiers") or []
        if tier.get("tier", {}).get("type") == "context"
    ]
    if not tiers:
        return None
    tiers.sort(key=lambda tier: tier["tier"]["size"])
    prices = {key: tiers[-1][key] for key in PRICES if tiers[-1].get(key) is not None}
    return {"above_input_tokens": tiers[0]["tier"]["size"], **prices}


def state_one_hour_writes(provider_id: str, pricing: dict) -> None:
    """Adds the price of a one-hour cache write, which models.dev leaves out."""
    if factor := ONE_HOUR_WRITES.get(provider_id):
        for prices in (pricing, pricing.get("long_prompt")):
            if prices:
                prices["cache_write_1h"] = round(prices["input"] * factor, 6)


def new_model(model: dict, sibling: dict) -> dict:
    capabilities = {
        "reasoning": model.get("reasoning", False),
        "tool_call": True,
        "structured_output": model.get("structured_output"),
        "input_modalities": model.get("modalities", {}).get("input"),
        "temperature": model.get("temperature"),
    }
    for option in model.get("reasoning_options") or []:
        if option.get("type") == "effort":
            capabilities["reasoning_efforts"] = option.get("values")
    field = model.get("interleaved")
    if isinstance(field, dict):
        capabilities["interleaved_reasoning_field"] = field.get("field")
    for key in CURATED:
        capabilities[key] = sibling.get("capabilities", {}).get(key)
    limit, cost = model["limit"], model["cost"]
    entry = {"name": model["name"], "family": model["family"]}
    entry |= {key: limit.get(source) for key, source in LIMITS.items()}
    entry["pricing"] = {key: cost[key] for key in PRICES if cost.get(key) is not None}
    if long := tier_prices(cost):
        entry["pricing"]["long_prompt"] = long
    entry["capabilities"] = {k: v for k, v in capabilities.items() if v is not None}
    entry["knowledge_cutoff"] = model.get("knowledge")
    entry["release_date"] = model.get("release_date")
    return {key: value for key, value in entry.items() if value is not None}


def update(catalog: dict, source: dict, keep: set[str]) -> list[str]:
    report = []
    for provider_id, provider in catalog["providers"].items():
        models = provider.get("models")
        listed = source.get(SOURCE_IDS.get(provider_id, provider_id), {}).get("models")
        if not models or not listed:
            continue
        newest: dict[str, dict] = {}
        for model in models.values():
            family = model.get("family", "")
            if model.get("release_date", "") >= newest.get(family, {}).get(
                "release_date", ""
            ):
                newest[family] = model
        aliases = {
            alias for model in models.values() for alias in model.get("aliases", [])
        }
        for model_id, model in models.items():
            name = f"{provider_id}/{model_id}"
            if model_id not in listed:
                if not model.get("deprecated"):
                    report.append(f"? {name}: models.dev no longer lists it")
                continue
            if name in keep:
                continue
            found = listed[model_id]
            pricing, cost = model.get("pricing", {}), found.get("cost") or {}
            fields = [(pricing, key, cost.get(key)) for key in PRICES]
            fields += [
                (model, key, found.get("limit", {}).get(name_there))
                for key, name_there in LIMITS.items()
            ]
            for target, key, value in fields:
                old = target.get(key)
                if value is None or value == old or (not value and old):
                    continue
                target[key] = value
                report.append(f"~ {name}: {key} {old} -> {value}")
            old, long = pricing.get("long_prompt") or {}, tier_prices(cost)
            if long and long != {k: old[k] for k in old if k != "cache_write_1h"}:
                pricing["long_prompt"] = long
                report.append(f"~ {name}: long_prompt {old} -> {long}")
            for key, name_there in DATES.items():
                if key not in model and found.get(name_there):
                    model[key] = found[name_there]
            if found.get("status") == "deprecated" and not model.get("deprecated"):
                model["deprecated"] = True
                report.append(f"~ {name}: deprecated")
        for model_id, model in listed.items():
            sibling = newest.get(model.get("family", ""))
            if (
                sibling is None
                or model_id in models
                or model_id in aliases
                or f"{provider_id}/{model_id}" in keep
                or not usable(model_id, model)
                or model.get("release_date", "") <= sibling.get("release_date", "")
            ):
                continue
            models[model_id] = new_model(model, sibling)
            report.append(f"+ {provider_id}/{model_id}: {models[model_id]['pricing']}")
        for model in models.values():
            if "pricing" in model:
                state_one_hour_writes(provider_id, model["pricing"])
        provider["models"] = dict(sorted(models.items()))
    return report


def tokens(count: int) -> str:
    if count >= 1_000_000:
        return f"{count / 1_000_000:.6g}M"
    return f"{count // 1000}K"


def row(name: str, model: dict, defaults: dict) -> str:
    pricing = model.get("pricing", {})
    notes = ["deprecated"] if model.get("deprecated") else []
    if limit := model.get("max_input_tokens"):
        notes.append(f"max input {tokens(limit)}")
    if long := pricing.get("long_prompt"):
        size = tokens(long["above_input_tokens"])
        notes.append(
            f"above {size}: {long['input']:.10g} in, {long['output']:.10g} out"
        )
    if aliases := model.get("aliases"):
        notes.append("aliases: " + ", ".join(f"`{alias}`" for alias in aliases))
    cells = [f"`{name}`"]
    cells += [
        tokens(model.get(key, defaults[key]))
        for key in ("context_window", "max_output_tokens")
    ]
    cells += [f"{pricing.get(key, pricing.get('input', 0)):.10g}" for key in PRICES]
    return "| " + " | ".join([*cells, "; ".join(notes)]) + " |"


def document(catalog: dict, page: str) -> str:
    for provider_id, provider in catalog["providers"].items():
        if not provider.get("models"):
            continue
        defaults = catalog["model_defaults"] | provider.get("model_defaults", {})
        rows = "".join(
            row(f"{provider_id}/{model_id}", model, defaults) + "\n"
            for model_id, model in sorted(provider["models"].items())
        )
        table = re.compile(
            rf"(\(`{provider_id}`\)\n\n\| Model .*\n\| --- .*\n)(?:\| .*\n)*"
        )
        page, found = table.subn(lambda match, rows=rows: match[1] + rows, page)
        if found != 1:
            raise SystemExit(f"{DOCS}: no table for {provider_id}")
    return page


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--from", dest="file", help="read a saved copy of " + URL)
    parser.add_argument(
        "--keep",
        action="append",
        default=[],
        metavar="PROVIDER/MODEL",
        help="leave this model as it is, or leave it out when it is not listed yet",
    )
    parser.add_argument(
        "--docs-only", action="store_true", help="only rewrite the docs table"
    )
    parser.add_argument(
        "--check", action="store_true", help="fail when the docs table is stale"
    )
    args = parser.parse_args()
    catalog = json.loads(CATALOG.read_text())
    if args.check:
        if document(catalog, DOCS.read_text()) != DOCS.read_text():
            raise SystemExit(
                f"{DOCS} is stale: run scripts/update-models.py --docs-only"
            )
        return
    if not args.docs_only:
        source = (
            json.loads(pathlib.Path(args.file).read_text()) if args.file else download()
        )
        report = update(catalog, source, set(args.keep))
        catalog["updated"] = (
            datetime.datetime.now(datetime.timezone.utc).date().isoformat()
        )
        CATALOG.write_text(json.dumps(catalog, indent=1, ensure_ascii=False) + "\n")
        print("\n".join(report) or "Nothing changed.")
    DOCS.write_text(document(catalog, DOCS.read_text()))


if __name__ == "__main__":
    main()
