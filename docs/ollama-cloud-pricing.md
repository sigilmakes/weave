# Ollama Cloud pricing

Weave records a cost for every assistant message. For Ollama Cloud that cost
comes from Ollama's published per-model list rates, because this account's
usage API cannot supply it. This page describes where the rates come from, how
they are cached, how the peak schedule is chosen, and what the number does and
does not mean.

## Where the rates come from

Each model page at `https://ollama.com/library/<slug>` carries a
`div.pricing-block`. Inside it, `div.pricing-rate[data-rate]` elements hold the
input, cached-input and output prices in USD per million tokens, each followed
by its label (`input`, `cached`, `output`). Sibling
`button.pricing-rate-tab[data-rate]` elements name the period of each schedule.

`crates/pa-models/src/ollama_cloud_pricing.rs` parses that block strictly. A
missing block, a renamed label, an empty or absent rate, or a partial second
schedule is an error for that model; it never reads as a zero price.

The attribute names are not stable across pages. A live page calls
`data-rate="base"` Peak and the hidden `data-rate="peak"` Off-Peak; an archived
page calls the same attributes Base and Peak. The tab label is the only
trustworthy period name, so the parser classifies each schedule from its label
and rejects a pair whose labels are unknown or ambiguous.

The catalog id is used as the library slug. A cloud-only model also publishes
under `<id>-cloud` (`gpt-oss:120b-cloud`, `gemma4:31b-cloud`), so the fetch
tries the exact id, then `<id>-cloud`, then the untagged stem and
`<stem>-cloud`. Library pages are public and are fetched without the provider
credential.

## Peak and off-peak schedules

Some models publish two schedules. The published rule is: off-peak applies
outside 12:00 and 18:00 UTC on weekdays and all day at weekends, so peak is
12:00-18:00 UTC Monday through Friday. Off-peak is therefore the default and
the normal case. Top-level rate fields always carry the off-peak rate when two
schedules exist; the peak rate lives beside them.

`Model.cost` is static on the catalog entry and cannot vary per message. The
catalog refresh therefore selects the schedule in effect at refresh time:
off-peak outside the peak window, peak inside it. A refresh runs hourly, so a
message at a window edge can be priced with the previous period for at most one
refresh interval. Historical rows should be recomputed from each message's own
UTC timestamp (the backfill path does this); live Weave uses this bounded
approximation.

## Why not the usage API

`GET https://ollama.com/api/usage` on a legacy plan returns `request_count`
only: no `usage_usd`, and no input/cached/output token buckets, in totals or
per-model groups. `GET /api/balance` reports included-quota percentages, not
per-request money. Chat responses carry token counts but no cost field.

Published list rates applied to locally counted tokens are therefore the only
truthful per-request cost source available here.

## Token semantics

Ollama's `prompt_tokens` includes cached tokens. Weave's OpenAI-compatible usage
parser subtracts `cacheRead` from `prompt_tokens` before storing usage
(`crates/pa-ai/src/providers/openai_completions/convert.rs`), so Weave's
`usage.input` already excludes cached input. The stored `Model.cost` fields are
per million tokens, and `pa-ai`'s cost calculation applies them to those
already-split buckets:

```text
usd = input/1e6 * input_rate
    + cache_read/1e6 * cached_input_rate
    + output/1e6 * output_rate
```

Ollama Cloud does not bill cache writes, so `cacheWrite` is always `0`. Pricing
adds no rounding: `$0.003` parsed from HTML and `0.003` parsed from JSON both
land on the same nearest f64, so the cost calculation produces the same bits as
the session backfill.

## Refresh, caching and TTL

Rates are fetched inside the catalog refresh path
(`ProviderCatalog::refresh` for the `Ollama` format), never during model
resolution or rendering. The refreshed payload carries a `pricing` table of
the selected schedule, which the Ollama normalizer turns into `input_price`,
`output_price` and `cache_read` on the persisted discovery metadata. The cached
and republished catalog therefore keeps the costs, so a later offline start
reports the same numbers without any rate fetch.

The full table is also cached as `ollama-cloud-pricing.v1.json` beside the
model catalog snapshots, written with the same atomic-write helper as the
catalog cache. Each model has its own `fetchedAt`, and `PRICE_TTL_MS` is 24
hours (the catalog refresh interval is one hour). Inside the TTL a cached entry
costs no HTTP; an expired entry is refetched alone, so a partial batch never
refreshes a model it did not fetch.

Each page request is bounded by `FETCH_TIMEOUT`. The whole pricing batch has a
separate 30-second budget and eight workers, so a slow link still prices most
models instead of aborting the batch. The catalog refresh succeeds either way.

## Offline and failure behavior

- A failed page request keeps that model's last-good cached rate. A failure
  with no cached rate leaves the model unpriced and is logged as a fetch
  failure with the priced/total count.
- A model whose pages publish no complete pricing block is logged separately
  as having no published price.
- A model without any cached rate keeps the last-good price from the prior
  catalog metadata.
- With neither source, cost stays zero. Zero here means "no published source",
  not "free".

## Residuals

- Rates are the current list prices, not the price at the time of an old
  request. Recomputing historical messages from current rates is an estimate.
- Under the legacy plan, historical spend was consumed included quota rather
  than billed dollars. Recomputed costs describe list value, not an invoice.
- Live Weave fixes the schedule at refresh time; the error is bounded by one
  refresh interval at a peak-window edge.
- Coverage is page-based. A model whose only published price is the
  `https://ollama.com/pricing` table, with no model-page pricing block (for
  example `nemotron-3-super` at the time of writing), stays at zero cost.
  `clef:27b` publishes input only and stays unpriced rather than inventing
  cached and output rates. `web_search` and `web_fetch` are non-token usage and
  are not priced as models.
- Retired models have no live page and are not priced from archives.
