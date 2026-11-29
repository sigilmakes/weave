//! Published-rate parsing, schedule selection, TTL caching, and the catalog
//! cost regression. Every endpoint is loopback and every cache directory is
//! temporary.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::{
    CatalogFormat, CatalogInputs, ModelCatalog, RefreshPolicy, RefreshRequest, ResolvedSource,
    SnapshotRequirement, UnknownModelPolicy,
};

const GLM_PAGE: &str = include_str!("../tests/fixtures/ollama-cloud-pricing-glm-5.3.html");
const DEEPSEEK_PAGE: &str =
    include_str!("../tests/fixtures/ollama-cloud-pricing-deepseek-v4.1-flash-1017-cloud.html");
const ARCHIVED_PAGE: &str =
    include_str!("../tests/fixtures/ollama-cloud-pricing-archived-labels.html");
const GPT_OSS_PAGE: &str =
    include_str!("../tests/fixtures/ollama-cloud-pricing-gpt-oss-120b-cloud.html");

const GLM_RATES: ModelRates = ModelRates {
    default: Rates {
        input: 1.4,
        cached_input: 0.26,
        output: 4.4,
    },
    peak: None,
};
const DEEPSEEK_OFF_PEAK: Rates = Rates {
    input: 0.15,
    cached_input: 0.003,
    output: 0.6,
};
const DEEPSEEK_PEAK: Rates = Rates {
    input: 0.3,
    cached_input: 0.006,
    output: 1.2,
};

const TUESDAY_13: u64 = 1_796_130_000_000;
const TUESDAY_03: u64 = 1_796_094_000_000;
const SUNDAY_13: u64 = 1_796_562_000_000;
const SUNDAY_03: u64 = 1_796_526_000_000;
const FRIDAY_1759: u64 = 1_796_407_140_000;
const FRIDAY_18: u64 = 1_796_407_200_000;
const MONDAY_1159: u64 = 1_796_039_940_000;
const MONDAY_12: u64 = 1_796_040_000_000;

struct Request {
    path: String,
    authorization: Option<String>,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    content_type: &'static str,
}

impl Reply {
    fn json(body: &serde_json::Value) -> Self {
        Self {
            status: 200,
            body: body.to_string().into_bytes(),
            content_type: "application/json",
        }
    }

    fn html(body: &str) -> Self {
        Self {
            status: 200,
            body: body.as_bytes().to_vec(),
            content_type: "text/html",
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            content_type: "text/plain",
        }
    }
}

struct Server {
    base: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handler = Arc::new(handler);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let records = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let handler = Arc::clone(&handler);
                let records = Arc::clone(&records);
                sockets.spawn(async move {
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        let read = socket.read(&mut chunk).await.unwrap();
                        assert!(read > 0);
                        bytes.extend_from_slice(&chunk[..read]);
                        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            break index + 4;
                        }
                        assert!(bytes.len() < 16_384);
                    };
                    let head = String::from_utf8_lossy(&bytes[..head_end]).to_lowercase();
                    let request = Request {
                        path: head
                            .lines()
                            .next()
                            .unwrap()
                            .split_whitespace()
                            .nth(1)
                            .unwrap()
                            .into(),
                        authorization: head
                            .lines()
                            .find_map(|line| line.strip_prefix("authorization: "))
                            .map(str::to_string),
                    };
                    let reply = handler(&request);
                    records.lock().unwrap().push(request);
                    let response = format!(
                        "HTTP/1.1 {} Fixture\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&reply.body).await;
                });
            }
        });
        Self {
            base,
            requests,
            task,
        }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn expire(path: &std::path::Path) {
    let mut file: RateFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for rate in file.rates.values_mut() {
        rate.fetched_at = 0;
    }
    std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
}

#[test]
fn published_page_rates_parse_from_the_pricing_block() {
    assert_eq!(parse_pricing_block(GLM_PAGE), Ok(GLM_RATES));
}

#[test]
fn label_named_tabs_classify_peak_and_off_peak_rates() {
    assert_eq!(
        parse_pricing_block(DEEPSEEK_PAGE),
        Ok(ModelRates {
            default: DEEPSEEK_OFF_PEAK,
            peak: Some(DEEPSEEK_PEAK),
        }),
        "data-rate=base carries Peak and data-rate=peak carries Off-Peak"
    );
    let published = parse_pricing_block(DEEPSEEK_PAGE).unwrap();
    let stored = serde_json::to_value(published).unwrap();
    assert_eq!(
        serde_json::from_value::<ModelRates>(stored.clone()).unwrap(),
        published,
        "both schedules survive the rate cache's flattened shape"
    );
    assert_eq!(
        RateTable::from_payload(&serde_json::json!({"pricing": {"m": stored}})).get("m"),
        Some(&published)
    );
    assert_eq!(
        parse_pricing_block(ARCHIVED_PAGE),
        Ok(ModelRates {
            default: Rates {
                input: 0.22,
                cached_input: 0.007,
                output: 0.66,
            },
            peak: Some(Rates {
                input: 0.44,
                cached_input: 0.014,
                output: 1.32,
            }),
        }),
        "the same attributes are labelled Base and Peak on an archived page"
    );
    assert_eq!(
        parse_pricing_block(GPT_OSS_PAGE),
        Ok(ModelRates {
            default: Rates {
                input: 0.15,
                cached_input: 0.014,
                output: 0.6,
            },
            peak: None,
        })
    );
}

#[test]
fn peak_window_is_noon_to_six_utc_on_weekdays_only() {
    let scheduled = ModelRates {
        default: DEEPSEEK_OFF_PEAK,
        peak: Some(DEEPSEEK_PEAK),
    };
    assert_eq!(scheduled.at(TUESDAY_13), DEEPSEEK_PEAK);
    assert_eq!(scheduled.at(MONDAY_12), DEEPSEEK_PEAK);
    assert_eq!(scheduled.at(FRIDAY_1759), DEEPSEEK_PEAK);
    assert_eq!(scheduled.at(MONDAY_1159), DEEPSEEK_OFF_PEAK);
    assert_eq!(scheduled.at(TUESDAY_03), DEEPSEEK_OFF_PEAK);
    assert_eq!(scheduled.at(FRIDAY_18), DEEPSEEK_OFF_PEAK);
    assert_eq!(scheduled.at(SUNDAY_13), DEEPSEEK_OFF_PEAK);
    assert_eq!(scheduled.at(SUNDAY_03), DEEPSEEK_OFF_PEAK);
    assert_eq!(GLM_RATES.at(TUESDAY_13), GLM_RATES.default);
    assert_eq!(GLM_RATES.at(SUNDAY_03), GLM_RATES.default);
    assert_eq!(GLM_RATES.at(FRIDAY_1759), GLM_RATES.default);
}

#[test]
fn pages_without_a_complete_pricing_block_are_rejected() {
    assert_eq!(
        parse_pricing_block("<html><div class=\"other\">$1.00</div></html>"),
        Err(PricingError::MissingBlock)
    );
    let renamed = GLM_PAGE.replace(">output<", ">prompt<");
    assert_eq!(
        parse_pricing_block(&renamed),
        Err(PricingError::MissingRate("output"))
    );
    let emptied = GLM_PAGE.replace("$0.26", "");
    assert_eq!(
        parse_pricing_block(&emptied),
        Err(PricingError::MissingRate("cached"))
    );
    let unreadable = GLM_PAGE.replace("$0.26", "$free");
    assert_eq!(
        parse_pricing_block(&unreadable),
        Err(PricingError::InvalidRate("cached"))
    );
    let partial_alternate = DEEPSEEK_PAGE.replace("$0.60", "");
    assert_eq!(
        parse_pricing_block(&partial_alternate),
        Err(PricingError::MissingRate("off-peak output")),
        "a partial peak pair is a structural change, not a mixed schedule"
    );
    let input_only = "<div class=\"pricing-block\"><div><div data-rate=\"base\" class=\"pricing-rate\">$0.24</div><div>input</div></div></div>";
    assert_eq!(
        parse_pricing_block(input_only),
        Err(PricingError::MissingRate("cached")),
        "an input-only page stays unpriced"
    );
}

#[test]
fn rate_merge_sets_costs_and_leaves_unpriced_models_at_zero() {
    let mut models = crate::ollama_cloud::pinned_models(crate::ollama_cloud::BASE_URL);
    let table = RateTable(BTreeMap::from([("glm-5.3".to_string(), GLM_RATES)]));
    assert_eq!(merge_rates(&mut models, &table), 1);
    let glm = models.iter().find(|model| model.id == "glm-5.3").unwrap();
    assert_eq!(
        (
            glm.cost.input,
            glm.cost.output,
            glm.cost.cache_read,
            glm.cost.cache_write
        ),
        (
            JsNumber::from(1.4),
            JsNumber::from(4.4),
            JsNumber::from(0.26),
            JsNumber::from(0.0)
        )
    );
    let unpriced = models.iter().find(|model| model.id == "kimi-k3").unwrap();
    assert_eq!(unpriced.cost.input, JsNumber::from(0.0));
}

#[tokio::test]
async fn rate_cache_skips_http_inside_the_ttl_and_refetches_when_expired() {
    let serving = Arc::new(AtomicBool::new(true));
    let gate = Arc::clone(&serving);
    let server = Server::start(move |request| {
        if request.path == "/library/glm-5.3" && gate.load(Ordering::SeqCst) {
            Reply::html(GLM_PAGE)
        } else {
            Reply::status(503)
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cache = RateCache::new(Some(dir.path()));
    let first = cache.refresh(&server.base, &["glm-5.3"]).await;
    assert_eq!(first.table.get("glm-5.3").copied(), Some(GLM_RATES));
    assert!(first.failed.is_empty());
    assert_eq!(server.count(), 1);
    let second = cache.refresh(&server.base, &["glm-5.3"]).await;
    assert_eq!(second.table, first.table);
    assert_eq!(server.count(), 1, "a fresh entry performs no HTTP");
    let path = dir.path().join(PRICING_CACHE_FILE);
    expire(&path);
    let third = cache.refresh(&server.base, &["glm-5.3"]).await;
    assert_eq!(third.table, first.table);
    assert_eq!(server.count(), 2, "an expired entry refetches");
    serving.store(false, Ordering::SeqCst);
    expire(&path);
    let fourth = cache.refresh(&server.base, &["glm-5.3"]).await;
    assert_eq!(
        fourth.table, first.table,
        "a failed refetch keeps the last-good rate"
    );
    assert!(
        fourth.failed.is_empty(),
        "a last-good rate is not a failure"
    );
    assert_eq!(server.count(), 3);
}

#[tokio::test]
async fn a_partial_batch_leaves_the_unfetched_models_timestamp_alone() {
    let server = Server::start(|_| Reply::html(GLM_PAGE)).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = RateCache::new(Some(dir.path()));
    let first = cache.refresh(&server.base, &["glm-5.3", "kimi-k3"]).await;
    assert_eq!(first.table.len(), 2);
    let path = dir.path().join(PRICING_CACHE_FILE);
    let glm_fetched_at = {
        let mut file: RateFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        file.rates.get_mut("kimi-k3").unwrap().fetched_at = 0;
        let glm = file.rates["glm-5.3"].fetched_at;
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        glm
    };
    let second = cache.refresh(&server.base, &["glm-5.3", "kimi-k3"]).await;
    assert_eq!(second.table.len(), 2);
    assert_eq!(server.count(), 3, "only the expired model is refetched");
    let file: RateFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        file.rates["glm-5.3"].fetched_at, glm_fetched_at,
        "a model outside the batch keeps its fetch time"
    );
    assert!(file.rates["kimi-k3"].fetched_at > 0);
}

#[tokio::test]
async fn absent_pages_leave_models_unpriced_without_caching_a_zero() {
    let server = Server::start(|_| Reply::status(404)).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = RateCache::new(Some(dir.path()));
    let refresh = cache.refresh(&server.base, &["gpt-oss:120b"]).await;
    assert!(refresh.table.is_empty());
    assert_eq!(refresh.unpublished, vec!["gpt-oss:120b"]);
    assert!(refresh.failed.is_empty());
    assert!(
        !dir.path().join(PRICING_CACHE_FILE).exists(),
        "a miss must not persist a zero rate"
    );
    let mut models = crate::ollama_cloud::pinned_models(crate::ollama_cloud::BASE_URL);
    assert_eq!(merge_rates(&mut models, &refresh.table), 0);
    assert_eq!(
        models
            .iter()
            .find(|model| model.id == "gpt-oss:120b")
            .unwrap()
            .cost
            .input,
        JsNumber::from(0.0)
    );
}

#[tokio::test]
async fn cloud_library_aliases_are_discovered() {
    let server = Server::start(|request| match request.path.as_str() {
        "/library/gpt-oss:120b" => Reply::html("<html><body>no pricing here</body></html>"),
        "/library/gpt-oss:120b-cloud" => Reply::html(GPT_OSS_PAGE),
        _ => Reply::status(404),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cache = RateCache::new(Some(dir.path()));
    let refresh = cache.refresh(&server.base, &["gpt-oss:120b"]).await;
    assert_eq!(
        refresh.table.get("gpt-oss:120b").map(|rates| rates.default),
        Some(Rates {
            input: 0.15,
            cached_input: 0.014,
            output: 0.6,
        })
    );
    assert_eq!(server.count(), 2, "the exact page is tried before -cloud");
}

#[tokio::test]
async fn refresh_time_selects_the_schedule_in_effect() {
    let server = Server::start(|request| {
        if request.path == "/library/deepseek-v4.1-flash:1017-cloud" {
            Reply::html(DEEPSEEK_PAGE)
        } else {
            Reply::status(404)
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cache = RateCache::new(Some(dir.path()));
    let mut payload = json!({"models":{"deepseek-v4.1-flash:1017":{
        "capabilities":["tools"], "model_info":{}
    }}});
    attach_rates(&mut payload, &server.base, &cache, TUESDAY_13).await;
    assert_eq!(payload["pricing"]["deepseek-v4.1-flash:1017"]["input"], 0.3);
    assert_eq!(
        payload["pricing"]["deepseek-v4.1-flash:1017"]["output"],
        1.2
    );
    attach_rates(&mut payload, &server.base, &cache, SUNDAY_03).await;
    assert_eq!(
        payload["pricing"]["deepseek-v4.1-flash:1017"]["input"],
        0.15
    );
    assert_eq!(
        payload["pricing"]["deepseek-v4.1-flash:1017"]["output"],
        0.6
    );
    assert_eq!(
        server.count(),
        2,
        "the cached schedules serve both selections"
    );
}

fn model_catalog(server: &Server, dir: &std::path::Path) -> ModelCatalog {
    ModelCatalog::with_discovery_urls(
        Some(dir.into()),
        Some(dir.join("no-bundled-assets")),
        &format!("{}/curated", server.base),
        &format!("{}/prime", server.base),
        &HashMap::new(),
        &server.base,
    )
}

fn inputs(server: &Server) -> CatalogInputs {
    CatalogInputs {
        sources: vec![ResolvedSource {
            id: "ollama-cloud".into(),
            provider: crate::ollama_cloud::PROVIDER_ID.into(),
            format: CatalogFormat::Ollama,
            url: server.base.clone(),
            headers: vec![("authorization".into(), "Bearer fixture-key".into())],
            unknown_models: UnknownModelPolicy::ProviderMetadata {
                template: crate::ollama_cloud::pinned_models(&server.base)
                    .into_iter()
                    .next()
                    .unwrap(),
            },
            is_current: None,
        }],
        seeds: Vec::new(),
    }
}

async fn refresh(catalog: &ModelCatalog, server: &Server) -> crate::RefreshPublication {
    catalog
        .refresh(
            &inputs(server),
            &RefreshRequest {
                policy: RefreshPolicy::Force,
                sources: Some(vec!["ollama-cloud".into()]),
            },
        )
        .await
}

fn cloud_model<'a>(models: &'a [crate::Model], id: &str) -> &'a crate::Model {
    models
        .iter()
        .find(|model| model.provider == crate::ollama_cloud::PROVIDER_ID && model.id == id)
        .expect("discovered Ollama Cloud model")
}

fn catalog_server(pricing: Option<&'static str>) -> impl Fn(&Request) -> Reply + Send + Sync {
    move |request| match request.path.as_str() {
        "/v1/models" => Reply::json(&json!({"data":[{"id":"glm-5.3"}]})),
        "/api/show" => Reply::json(&json!({
            "capabilities":["tools","thinking"],
            "model_info":{"fixture.context_length":1_000_000}
        })),
        "/library/glm-5.3" => pricing.map_or_else(|| Reply::status(503), Reply::html),
        _ => Reply::status(500),
    }
}

#[tokio::test]
async fn catalog_refresh_records_published_rates_and_reports_no_credentials() {
    let server = Server::start(catalog_server(Some(GLM_PAGE))).await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = model_catalog(&server, dir.path());
    let publication = refresh(&catalog, &server).await;
    assert_eq!(publication.sources[0].model_count, Some(1));
    let model = cloud_model(&publication.snapshot.models, "glm-5.3");
    assert_eq!(
        (
            model.cost.input,
            model.cost.output,
            model.cost.cache_read,
            model.cost.cache_write
        ),
        (
            JsNumber::from(1.4),
            JsNumber::from(4.4),
            JsNumber::from(0.26),
            JsNumber::from(0.0)
        )
    );
    let requests = server.requests.lock().unwrap();
    let library = requests
        .iter()
        .find(|request| request.path == "/library/glm-5.3")
        .expect("the published page was fetched");
    assert_eq!(
        library.authorization, None,
        "the public rate page must not receive credentials"
    );
    assert!(requests
        .iter()
        .filter(|request| request.path != "/library/glm-5.3")
        .all(|request| request.authorization.as_deref() == Some("bearer fixture-key")));
    drop(requests);
    let reloaded = model_catalog(&server, dir.path());
    let applied = reloaded.adopt(&inputs(&server), SnapshotRequirement::default());
    assert!(applied
        .report
        .applied
        .iter()
        .any(|source| source == "ollama-cloud"));
    assert_eq!(
        cloud_model(&applied.snapshot.models, "glm-5.3").cost,
        model.cost,
        "an offline start republishes the persisted rates"
    );
}

#[tokio::test]
async fn catalog_refresh_without_published_rates_keeps_zero_cost_and_admits_the_model() {
    let server = Server::start(catalog_server(None)).await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = model_catalog(&server, dir.path());
    let publication = refresh(&catalog, &server).await;
    let model = cloud_model(&publication.snapshot.models, "glm-5.3");
    assert_eq!(
        (
            model.cost.input,
            model.cost.output,
            model.cost.cache_read,
            model.cost.cache_write
        ),
        (
            JsNumber::from(0.0),
            JsNumber::from(0.0),
            JsNumber::from(0.0),
            JsNumber::from(0.0)
        )
    );
    assert!(!dir.path().join(PRICING_CACHE_FILE).exists());
}
