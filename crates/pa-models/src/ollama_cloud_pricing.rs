//! Ollama Cloud's published per-model rates, derived during catalog refresh.
//!
//! Ollama publishes input, cached-input and output prices on each
//! `https://ollama.com/library/<slug>` page. On 2026-11-29 the usage API
//! returned request counts only (no `usage_usd` and no per-model token
//! buckets), and the stored credential later returned 401, so per-request cost
//! is the published list rate applied to locally counted tokens. Rates are
//! fetched away from the paint path, cached per model for 24 hours, and merged
//! into the catalog metadata that the cache republishes.
//!
//! Some models publish a second, cheaper schedule outside their peak window.
//! The catalog's static `Model.cost` cannot vary per message, so a fetch
//! selects the schedule in effect at that moment. The supervisor refreshes the
//! catalog hourly, but a live session adopts the new cost only when a refresh
//! command schedules it; until then the pinned schedule can be stale for the
//! session's lifetime.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cache::{now_ms, write_atomic};
use crate::fetch::{CatalogFetcher, FetchError, FetchOutcome, FETCH_TIMEOUT};
use crate::Model;
use pa_types::JsNumber;

/// How long one model's published rates stay authoritative. The rate pages
/// change rarely; the catalog itself refreshes hourly.
pub(crate) const PRICE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const _: () = assert!(PRICE_TTL_MS > crate::CATALOG_REFRESH_INTERVAL_MS);
/// The provider-keyed rate cache beside the catalog snapshots.
pub(crate) const PRICING_CACHE_FILE: &str = "ollama-cloud-pricing.v1.json";

/// The whole pricing batch's budget. Runs off the paint path; each page still
/// has `FETCH_TIMEOUT` as its own limit, so a slow link prices most models
/// instead of only the fastest few.
const PRICE_FETCH_BUDGET: Duration = Duration::from_secs(30);
const PRICING_SCHEMA: u32 = 1;
const PRICE_WORKERS: usize = 8;
const MAX_PAGE_BYTES: usize = 1_048_576;
const PRICING_BLOCK_CLASS: &str = "pricing-block";
const PRICING_RATE_CLASS: &str = "pricing-rate";
const PRICING_TAB_CLASS: &str = "pricing-rate-tab";
/// Peak is 12:00-18:00 UTC on weekdays; weekends are off-peak all day.
const PEAK_HOURS_UTC: std::ops::Range<u64> = 12..18;

/// One schedule's rates in USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rates {
    pub(crate) input: f64,
    pub(crate) cached_input: f64,
    pub(crate) output: f64,
}

impl Rates {
    fn new(input: f64, cached_input: f64, output: f64) -> Option<Self> {
        [input, cached_input, output]
            .iter()
            .all(|rate| rate.is_finite() && *rate >= 0.0)
            .then_some(Self {
                input,
                cached_input,
                output,
            })
    }
}

/// A model's default schedule and, when published, its peak schedule.
/// Top-level fields are the default (off-peak when two schedules exist), so a
/// consumer that ignores periods errs low at peak rather than high off-peak.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelRates {
    #[serde(flatten)]
    pub(crate) default: Rates,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) peak: Option<Rates>,
}

impl ModelRates {
    fn at(&self, at_ms: u64) -> Rates {
        match self.peak {
            Some(peak) if in_peak_window(at_ms) => peak,
            _ => self.default,
        }
    }
}

/// Peak is 12:00-18:00 UTC Monday-Friday. The Unix epoch was a Thursday, so
/// `(days + 4) % 7` is 0 for Sunday and 1..=5 for Monday through Friday.
fn in_peak_window(at_ms: u64) -> bool {
    let seconds = at_ms / 1_000;
    let weekday = (seconds / 86_400 + 4) % 7;
    let hour = (seconds % 86_400) / 3_600;
    (1..=5).contains(&weekday) && PEAK_HOURS_UTC.contains(&hour)
}

/// The current rates keyed by catalog model id. Unknown ids have no entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RateTable(BTreeMap<String, ModelRates>);

impl RateTable {
    pub(crate) fn get(&self, id: &str) -> Option<&ModelRates> {
        self.0.get(id)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    /// The table with each model collapsed to the schedule in effect at
    /// `at_ms`. The catalog payload carries this flat form.
    fn select(&self, at_ms: u64) -> Self {
        Self(
            self.0
                .iter()
                .map(|(id, rates)| {
                    (
                        id.clone(),
                        ModelRates {
                            default: rates.at(at_ms),
                            peak: None,
                        },
                    )
                })
                .collect(),
        )
    }

    /// Read the table a catalog payload carries, ignoring entries that do not
    /// hold three finite non-negative rates.
    pub(crate) fn from_payload(payload: &Value) -> Self {
        let entries = payload
            .get("pricing")
            .and_then(Value::as_object)
            .map(|pricing| {
                pricing
                    .iter()
                    .filter_map(|(id, raw)| {
                        let default = rates_from_value(raw)?;
                        let peak = raw.get("peak").and_then(rates_from_value);
                        Some((id.clone(), ModelRates { default, peak }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self(entries)
    }

    /// Attach the table to a catalog payload for the next normalize pass.
    fn into_payload_value(self) -> Value {
        let entries: Map<String, Value> = self
            .0
            .into_iter()
            .filter_map(|(id, rates)| serde_json::to_value(rates).ok().map(|value| (id, value)))
            .collect();
        Value::Object(entries)
    }
}

fn rates_from_value(value: &Value) -> Option<Rates> {
    let input = value.get("input").and_then(Value::as_f64)?;
    let cached_input = value.get("cachedInput").and_then(Value::as_f64)?;
    let output = value.get("output").and_then(Value::as_f64)?;
    Rates::new(input, cached_input, output)
}

/// Why a model page did not yield a complete rate table.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PricingError {
    #[error("the model page has no pricing block")]
    MissingBlock,
    #[error("the pricing block has no {0} rate")]
    MissingRate(&'static str),
    #[error("the pricing block repeats the {0} rate")]
    DuplicateRate(&'static str),
    #[error("the pricing block has an invalid {0} rate")]
    InvalidRate(&'static str),
    #[error("the pricing block's rate tabs carry no known period")]
    UnknownPeriod,
    #[error("the pricing block's peak and off-peak schedules are ambiguous")]
    AmbiguousSchedules,
}

/// Read the published rates from a model page.
///
/// `div.pricing-rate[data-rate]` elements hold the rates; the sibling
/// `button.pricing-rate-tab[data-rate]` elements name their period. The
/// attribute names are not stable across pages: a live page calls
/// `data-rate="base"` Peak and the hidden `data-rate="peak"` Off-Peak, while an
/// archived page calls the same attributes Base and Peak. The tab label is the
/// only trustworthy period name, so the pair is classified from it.
///
/// A single complete triple is one schedule for all hours. A page with an
/// alternate schedule must publish a complete second triple and both tab
/// labels; a partial pair is a structural change and fails without mixing
/// schedules. Any missing or renamed rate is an error: an absent page must
/// never read as a zero price.
fn parse_pricing_block(html: &str) -> Result<ModelRates, PricingError> {
    let block = pricing_block(html).ok_or(PricingError::MissingBlock)?;
    let base = scan_schedule(block, "base")?;
    if base.elements == 0 {
        return Err(PricingError::MissingRate("input"));
    }
    let base = complete_schedule(base.rates, "input", "cached", "output")?;
    let alternate = scan_schedule(block, "peak")?;
    if alternate.elements == 0 {
        return Ok(ModelRates {
            default: base,
            peak: None,
        });
    }
    let alternate = complete_schedule(
        alternate.rates,
        "off-peak input",
        "off-peak cached",
        "off-peak output",
    )?;
    let mut default = None;
    let mut peak = None;
    for (attribute, period) in schedule_tabs(block)? {
        let rates = match attribute {
            "base" => base,
            "peak" => alternate,
            _ => return Err(PricingError::UnknownPeriod),
        };
        match period {
            Period::Default => default = Some(rates),
            Period::Peak => peak = Some(rates),
        }
    }
    match (default, peak) {
        (Some(default), Some(peak)) => Ok(ModelRates {
            default,
            peak: Some(peak),
        }),
        _ => Err(PricingError::AmbiguousSchedules),
    }
}

struct ScheduleScan {
    elements: usize,
    rates: [Option<f64>; 3],
}

fn scan_schedule(block: &str, attribute: &str) -> Result<ScheduleScan, PricingError> {
    let needle = format!("data-rate=\"{attribute}\"");
    let positions: Vec<usize> = block
        .match_indices(&needle)
        .map(|(position, _)| position)
        .collect();
    let mut scan = ScheduleScan {
        elements: 0,
        rates: [None; 3],
    };
    for (index, position) in positions.iter().enumerate() {
        let Some(tag_start) = block[..*position].rfind('<') else {
            continue;
        };
        let Some(tag_end) = block[*position..].find('>').map(|end| *position + end) else {
            continue;
        };
        if !has_class(&block[tag_start..=tag_end], PRICING_RATE_CLASS) {
            continue;
        }
        scan.elements += 1;
        let window_end = positions.get(index + 1).copied().unwrap_or(block.len());
        let window = &block[tag_end + 1..window_end];
        let Some(label) = rate_label(window) else {
            continue;
        };
        let slot = match label {
            "input" => 0,
            "cached" => 1,
            "output" => 2,
            _ => continue,
        };
        let value = window[..window.find('<').unwrap_or(window.len())].trim();
        if value.is_empty() {
            continue;
        }
        let rate = parse_rate(value).ok_or(PricingError::InvalidRate(label))?;
        if scan.rates[slot].replace(rate).is_some() {
            return Err(PricingError::DuplicateRate(label));
        }
    }
    Ok(scan)
}

fn complete_schedule(
    schedule: [Option<f64>; 3],
    input_label: &'static str,
    cached_label: &'static str,
    output_label: &'static str,
) -> Result<Rates, PricingError> {
    Ok(Rates {
        input: schedule[0].ok_or(PricingError::MissingRate(input_label))?,
        cached_input: schedule[1].ok_or(PricingError::MissingRate(cached_label))?,
        output: schedule[2].ok_or(PricingError::MissingRate(output_label))?,
    })
}

#[derive(Clone, Copy)]
enum Period {
    Default,
    Peak,
}

fn schedule_tabs(block: &str) -> Result<Vec<(&str, Period)>, PricingError> {
    let mut tabs = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = block[cursor..].find("<button") {
        let start = cursor + offset;
        let Some(end) = block[start..].find('>').map(|end| start + end) else {
            break;
        };
        cursor = end + 1;
        let tag = &block[start..=end];
        if !has_class(tag, PRICING_TAB_CLASS) {
            continue;
        }
        let Some(attribute) = attribute(tag, "data-rate") else {
            continue;
        };
        let text_end = block[cursor..]
            .find('<')
            .map_or(block.len(), |end| cursor + end);
        let period = match block[cursor..text_end].trim().to_ascii_lowercase().as_str() {
            "peak" => Period::Peak,
            "base" | "off-peak" | "off peak" => Period::Default,
            _ => return Err(PricingError::UnknownPeriod),
        };
        tabs.push((attribute, period));
    }
    Ok(tabs)
}

/// The contents of the first `div.pricing-block`, bounded by its closing tag.
fn pricing_block(html: &str) -> Option<&str> {
    let mut cursor = 0;
    while let Some(offset) = html[cursor..].find("<div") {
        let start = cursor + offset;
        let end = start + html[start..].find('>')?;
        if has_class(&html[start..=end], PRICING_BLOCK_CLASS) {
            let content_start = end + 1;
            let content_end = matching_close(html, content_start)?;
            return Some(&html[content_start..content_end]);
        }
        cursor = end + 1;
    }
    None
}

fn matching_close(html: &str, from: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = from;
    loop {
        let open = html[cursor..].find("<div").map(|offset| cursor + offset);
        let close = html[cursor..].find("</div>").map(|offset| cursor + offset);
        match (open, close) {
            (Some(open), Some(close)) if open < close => {
                depth += 1;
                cursor = open + 4;
            }
            (_, Some(close)) => {
                depth -= 1;
                if depth == 0 {
                    return Some(close);
                }
                cursor = close + 6;
            }
            (Some(open), None) => {
                depth += 1;
                cursor = open + 4;
            }
            (None, None) => return None,
        }
    }
}

fn has_class(tag: &str, class: &str) -> bool {
    attribute(tag, "class")
        .is_some_and(|value| value.split_ascii_whitespace().any(|token| token == class))
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut cursor = 0;
    while let Some(offset) = tag[cursor..].find(name) {
        let start = cursor + offset;
        let before_ok = start == 0 || tag.as_bytes()[start - 1].is_ascii_whitespace();
        cursor = start + name.len();
        if !before_ok {
            continue;
        }
        let rest = tag[cursor..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            continue;
        };
        let value = &rest[1..];
        if let Some(end) = value.find(quote) {
            return Some(&value[..end]);
        }
    }
    None
}

/// The label text node that follows a rate, before the next rate element.
fn rate_label(window: &str) -> Option<&'static str> {
    let mut cursor = 0;
    while let Some(open) = window[cursor..].find('>') {
        let text_start = cursor + open + 1;
        let close = text_start + window[text_start..].find('<')?;
        let text = window[text_start..close].trim();
        match text {
            "input" => return Some("input"),
            "cached" => return Some("cached"),
            "output" => return Some("output"),
            _ => cursor = close + 1,
        }
    }
    None
}

fn parse_rate(text: &str) -> Option<f64> {
    let number = text.strip_prefix('$')?.replace(',', "");
    let value: f64 = number.parse().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

/// A rate as stored in the provider-keyed cache file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedRate {
    #[serde(flatten)]
    rates: ModelRates,
    slug: String,
    fetched_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateFile {
    schema: u32,
    provider: String,
    rates: BTreeMap<String, CachedRate>,
}

/// The outcome of one pricing refresh batch.
struct RateRefresh {
    table: RateTable,
    /// Requested ids with no cached or fetched rate.
    unpublished: Vec<String>,
    /// Requested ids whose page request failed and that have no last-good rate.
    failed: Vec<String>,
}

/// The provider-keyed rate cache. One file holds every model's rates and the
/// time each was fetched, so a fresh entry performs no HTTP and an expired one
/// is refetched without discarding any other model's last-good rate.
#[derive(Clone, Debug, Default)]
pub(crate) struct RateCache {
    path: Option<PathBuf>,
}

impl RateCache {
    pub(crate) fn new(models_dir: Option<&Path>) -> Self {
        Self {
            path: models_dir.map(|dir| dir.join(PRICING_CACHE_FILE)),
        }
    }

    fn load(&self) -> BTreeMap<String, CachedRate> {
        let Some(path) = &self.path else {
            return BTreeMap::new();
        };
        let Ok(bytes) = std::fs::read(path) else {
            return BTreeMap::new();
        };
        let Ok(file) = serde_json::from_slice::<RateFile>(&bytes) else {
            tracing::debug!("ignoring invalid Ollama Cloud pricing cache");
            return BTreeMap::new();
        };
        if file.schema != PRICING_SCHEMA || file.provider != crate::ollama_cloud::PROVIDER_ID {
            return BTreeMap::new();
        }
        file.rates
            .into_iter()
            .filter(|(_, rate)| {
                let rates = rate.rates;
                Rates::new(
                    rates.default.input,
                    rates.default.cached_input,
                    rates.default.output,
                )
                .is_some()
                    && rates.peak.is_none_or(|peak| {
                        Rates::new(peak.input, peak.cached_input, peak.output).is_some()
                    })
            })
            .collect()
    }

    fn store(&self, rates: &BTreeMap<String, CachedRate>) {
        let Some(path) = &self.path else {
            return;
        };
        let file = RateFile {
            schema: PRICING_SCHEMA,
            provider: crate::ollama_cloud::PROVIDER_ID.to_string(),
            rates: rates.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&file) else {
            return;
        };
        if let Err(error) = write_atomic(path, &bytes) {
            tracing::debug!(%error, "Ollama Cloud pricing cache write failed");
        }
    }

    /// Rates for `ids`, fetching only entries that are absent or past the TTL.
    /// A failed page keeps the last-good cached rate; a failed page with no
    /// cache leaves that model unpriced. Only fetched entries get a new
    /// `fetchedAt`, so a partial batch never pretends to have refreshed the
    /// rest.
    async fn refresh(&self, base_url: &str, ids: &[&str]) -> RateRefresh {
        let mut cached = self.load();
        let now = now_ms();
        let stale: Vec<String> = ids
            .iter()
            .filter(|id| {
                cached
                    .get(**id)
                    .is_none_or(|rate| now.saturating_sub(rate.fetched_at) >= PRICE_TTL_MS)
            })
            .map(|id| (*id).to_string())
            .collect();
        let mut failed = Vec::new();
        if !stale.is_empty() {
            let base = base_url.trim_end_matches('/');
            let base = base.strip_suffix("/v1").unwrap_or(base);
            let fetched = fetch_rates(base, stale).await;
            failed = fetched.failed;
            if !fetched.rates.is_empty() {
                for (id, rates, slug) in fetched.rates {
                    cached.insert(
                        id,
                        CachedRate {
                            rates,
                            slug,
                            fetched_at: now,
                        },
                    );
                }
                self.store(&cached);
            }
        }
        let failed: Vec<String> = failed
            .into_iter()
            .filter(|id| !cached.contains_key(id))
            .collect();
        let unpublished = ids
            .iter()
            .filter(|id| {
                !cached.contains_key(**id) && !failed.iter().any(|failed| failed.as_str() == **id)
            })
            .map(|id| (*id).to_string())
            .collect();
        let table = RateTable(
            ids.iter()
                .filter_map(|id| cached.get(*id).map(|rate| ((*id).to_owned(), rate.rates)))
                .collect(),
        );
        RateRefresh {
            table,
            unpublished,
            failed,
        }
    }
}

struct FetchedRates {
    rates: Vec<(String, ModelRates, String)>,
    failed: Vec<String>,
}

#[derive(Clone)]
enum PageOutcome {
    Priced(ModelRates, String),
    Unpublished,
    Failed,
}

/// Fetch every id with a bounded worker pool under the batch budget. Workers
/// record one outcome per id; ids the budget cut off have no outcome and count
/// as failed.
async fn fetch_rates(base: &str, ids: Vec<String>) -> FetchedRates {
    let queue = Arc::new(Mutex::new(ids.iter().cloned().collect::<VecDeque<_>>()));
    let outcomes = Arc::new(Mutex::new(BTreeMap::new()));
    let fetcher = Arc::new(CatalogFetcher::with_limits(FETCH_TIMEOUT, MAX_PAGE_BYTES));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..PRICE_WORKERS {
        let queue = Arc::clone(&queue);
        let outcomes = Arc::clone(&outcomes);
        let fetcher = Arc::clone(&fetcher);
        let base = base.to_string();
        workers.spawn(async move {
            loop {
                let id = queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop_front();
                let Some(id) = id else {
                    break;
                };
                let outcome = fetch_model_page(&fetcher, &base, &id).await;
                outcomes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(id, outcome);
            }
        });
    }
    let deadline = tokio::time::Instant::now() + PRICE_FETCH_BUDGET;
    loop {
        let next = tokio::time::timeout_at(deadline, workers.join_next()).await;
        if !matches!(next, Ok(Some(_))) {
            workers.abort_all();
            break;
        }
    }
    let outcomes = outcomes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut rates = Vec::new();
    let mut failed = Vec::new();
    for id in ids {
        match outcomes.get(&id) {
            Some(PageOutcome::Priced(rates_found, slug)) => {
                rates.push((id, *rates_found, slug.clone()));
            }
            Some(PageOutcome::Unpublished) => {}
            Some(PageOutcome::Failed) | None => failed.push(id),
        }
    }
    FetchedRates { rates, failed }
}

/// Try the catalog id and its known library aliases. Cloud-only models publish
/// under `<slug>-cloud`, and a tagged id whose exact page is absent falls back
/// to its untagged stem.
fn slugs(id: &str) -> Vec<String> {
    let mut bases = vec![id.to_string()];
    if let Some((stem, _)) = id.rsplit_once(':').filter(|(stem, _)| !stem.is_empty()) {
        bases.push(stem.to_string());
    }
    let mut candidates = Vec::new();
    for basis in bases {
        let alias = format!("{basis}-cloud");
        candidates.push(basis);
        candidates.push(alias);
    }
    candidates.retain(|slug| !slug.is_empty());
    candidates
}

async fn fetch_model_page(fetcher: &CatalogFetcher, base: &str, id: &str) -> PageOutcome {
    for slug in slugs(id) {
        let url = format!("{base}/library/{}", encode_segment(&slug));
        match fetcher.fetch(&url, None).await {
            Ok(FetchOutcome::Fresh { body, .. }) => {
                let html = String::from_utf8_lossy(&body);
                match parse_pricing_block(&html) {
                    Ok(rates) => return PageOutcome::Priced(rates, slug),
                    Err(PricingError::MissingBlock) => {}
                    Err(error) => {
                        tracing::debug!(model = id, %error, "Ollama Cloud pricing page is unusable");
                        return PageOutcome::Unpublished;
                    }
                }
            }
            Err(FetchError::Status { status: 404 }) | Ok(FetchOutcome::NotModified) => {}
            Err(error) => {
                tracing::debug!(model = id, %error, "Ollama Cloud pricing fetch failed");
                return PageOutcome::Failed;
            }
        }
    }
    PageOutcome::Unpublished
}

fn encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Fetch the Ollama Cloud catalog and attach the rates in effect now.
///
/// # Errors
/// Returns the catalog fetch failure unchanged. A pricing failure is not one:
/// the catalog is published with last-good or zero rates.
pub(crate) async fn fetch_catalog(
    base_url: &str,
    headers: &[(String, String)],
    models_dir: Option<&Path>,
) -> Result<Value, FetchError> {
    let mut payload = crate::ollama_cloud::fetch_catalog_with_headers(base_url, headers).await?;
    attach_rates(
        &mut payload,
        base_url,
        &RateCache::new(models_dir),
        now_ms(),
    )
    .await;
    Ok(payload)
}

async fn attach_rates(payload: &mut Value, base_url: &str, cache: &RateCache, at_ms: u64) {
    let Some(models) = payload.get("models").and_then(Value::as_object) else {
        return;
    };
    let ids: Vec<&str> = models.keys().map(String::as_str).collect();
    let refresh = cache.refresh(base_url, &ids).await;
    tracing::debug!(
        provider = crate::ollama_cloud::PROVIDER_ID,
        priced = refresh.table.len(),
        total = ids.len(),
        "Ollama Cloud pricing refresh complete"
    );
    if !refresh.failed.is_empty() {
        tracing::warn!(
            provider = crate::ollama_cloud::PROVIDER_ID,
            priced = refresh.table.len(),
            total = ids.len(),
            failed = refresh.failed.len(),
            "Ollama Cloud pricing fetch failed; keeping last-good rates or zero"
        );
        tracing::debug!(
            provider = crate::ollama_cloud::PROVIDER_ID,
            models = ?refresh.failed,
            "Ollama Cloud models whose pricing fetch failed"
        );
    }
    if !refresh.unpublished.is_empty() {
        tracing::debug!(
            provider = crate::ollama_cloud::PROVIDER_ID,
            models = ?refresh.unpublished,
            "Ollama Cloud models have no published pricing"
        );
    }
    let selected = refresh.table.select(at_ms);
    if let Some(object) = payload.as_object_mut() {
        object.insert("pricing".into(), selected.into_payload_value());
    }
}

/// Set `Model.cost` from the rate table. Cache writes are never billed by
/// Ollama Cloud, so `cache_write` is always zero.
pub(crate) fn merge_rates(models: &mut [Model], rates: &RateTable) -> usize {
    let mut priced = 0;
    for model in models {
        let Some(rate) = rates.get(&model.id) else {
            continue;
        };
        model.cost.input = JsNumber::from(rate.default.input);
        model.cost.output = JsNumber::from(rate.default.output);
        model.cost.cache_read = JsNumber::from(rate.default.cached_input);
        model.cost.cache_write = JsNumber::from(0.0);
        priced += 1;
    }
    priced
}

#[cfg(test)]
#[path = "ollama_cloud_pricing_tests.rs"]
mod tests;
