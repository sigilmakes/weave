//! Catalog facade: trusted baseline, current seeds, and scoped metadata publications.
//!
//! The baseline is the shipped snapshot: the packaged `models.bundled.json`
//! beside the executable, then the compiled model definitions. There is no
//! remote aggregate to refresh, so the `curated` and `default` sources report
//! as unconfigured; provider discovery and the credentialed Prime Inference
//! snapshot keep refreshing.
use crate::bundled::{load_bundled_models, BundledAssets};
use crate::cache::{CatalogCache, RefreshOptions, PUBLIC_SCOPE};
use crate::fetch::CatalogFetcher;
use crate::pinning::{parse_provider_model_catalog, PinnedTemplates};
use crate::{transports, Model};
use std::path::PathBuf;
use std::sync::Arc;

pub const PROVIDER_CATALOG_CACHE_FILE: &str = "provider-model-catalog.v1.json";

pub struct ModelCatalog {
    provider_cache: Option<Arc<CatalogCache<Vec<Model>>>>,
    default: Option<Arc<CatalogCache<String>>>,
    bundled: BundledAssets,
    templates: PinnedTemplates,
    compiled: Arc<Vec<Model>>,
    discovery: crate::discovery::ProviderCatalog,
    discovery_urls: std::collections::HashMap<String, String>,
    pi_base_url: Arc<str>,
    ollama_base_url: String,
}

impl ModelCatalog {
    /// The production catalog: the shipped snapshot, no remote aggregates.
    #[must_use]
    pub fn new(models_dir: Option<PathBuf>) -> Self {
        Self::with_bundled_dir(models_dir, None)
    }
    #[must_use]
    pub fn with_bundled_dir(models_dir: Option<PathBuf>, bundled_dir: Option<PathBuf>) -> Self {
        Self::build(
            models_dir,
            bundled_dir,
            None,
            crate::prime_inference::PRIME_INFERENCE_BASE_URL,
            &std::collections::HashMap::new(),
            &std::env::var("OLLAMA_API_BASE")
                .unwrap_or_else(|_| crate::ollama_cloud::BASE_URL.into()),
        )
    }
    /// A catalog over explicit endpoints and no preferred default (tests).
    #[must_use]
    pub fn with_urls(
        models_dir: Option<PathBuf>,
        bundled_dir: Option<PathBuf>,
        model_catalog_url: &str,
        pi_base_url: &str,
    ) -> Self {
        let mut catalog = Self::with_discovery_urls(
            models_dir,
            bundled_dir,
            model_catalog_url,
            pi_base_url,
            &std::collections::HashMap::new(),
            crate::ollama_cloud::BASE_URL,
        );
        catalog.default = None;
        catalog
    }
    /// A catalog over explicit endpoints (hermetic tests, staged installs).
    #[must_use]
    pub fn with_discovery_urls(
        models_dir: Option<PathBuf>,
        bundled_dir: Option<PathBuf>,
        model_catalog_url: &str,
        pi_base_url: &str,
        discovery_urls: &std::collections::HashMap<String, String>,
        ollama_base_url: &str,
    ) -> Self {
        Self::build(
            models_dir,
            bundled_dir,
            Some(model_catalog_url),
            pi_base_url,
            discovery_urls,
            ollama_base_url,
        )
    }
    fn build(
        models_dir: Option<PathBuf>,
        bundled_dir: Option<PathBuf>,
        model_catalog_url: Option<&str>,
        pi_base_url: &str,
        discovery_urls: &std::collections::HashMap<String, String>,
        ollama_base_url: &str,
    ) -> Self {
        let templates = PinnedTemplates::from_compiled();
        let pin_templates = templates.clone();
        Self {
            provider_cache: model_catalog_url.map(|url| {
                Arc::new(CatalogCache::new(
                    url,
                    models_dir
                        .as_ref()
                        .map(|dir| dir.join(PROVIDER_CATALOG_CACHE_FILE)),
                    Arc::new(CatalogFetcher::new()),
                    Arc::new(move |payload, _| {
                        parse_provider_model_catalog(payload, &pin_templates)
                    }),
                ))
            }),
            default: discovery_urls.get("default").map(|url| {
                Arc::new(CatalogCache::new(
                    url,
                    models_dir
                        .as_ref()
                        .map(|dir| dir.join("default-model.v1.json")),
                    Arc::new(CatalogFetcher::new()),
                    Arc::new(|payload, _| crate::provider_catalogs::parse_default(payload)),
                ))
            }),
            bundled: bundled_dir
                .map_or_else(BundledAssets::at_package_root, BundledAssets::from_dir),
            compiled: Arc::new(transports::compiled_models().to_vec()),
            templates,
            discovery: crate::discovery::ProviderCatalog::new(models_dir),
            discovery_urls: discovery_urls.clone(),
            pi_base_url: Arc::from(pi_base_url),
            ollama_base_url: ollama_base_url.into(),
        }
    }
    #[must_use]
    pub fn discovery_url_override(&self, provider: &str) -> Option<&str> {
        self.discovery_urls.get(provider).map(String::as_str)
    }
    #[must_use]
    pub fn prime_inference_base_url(&self) -> &str {
        &self.pi_base_url
    }
    #[must_use]
    pub fn ollama_base_url(&self) -> &str {
        &self.ollama_base_url
    }
    fn baseline(&self) -> Vec<Model> {
        let cached = self
            .provider_cache
            .as_ref()
            .and_then(|cache| cache.get(PUBLIC_SCOPE));
        if let Some(remote) = cached {
            // A validated last-good snapshot of an explicit remote aggregate
            // plus the compiled offline Prime Inference entries (private/live
            // entries come from the credentialed snapshot below).
            let mut models = remote;
            for model in transports::prime_inference_offline_entries() {
                models.push(model);
            }
            return models;
        }
        // The shipped snapshot beside the executable (damaged assets are None).
        match self
            .bundled
            .read_models()
            .and_then(|asset| load_bundled_models(&asset, &self.templates))
        {
            Some(bundled) => bundled,
            // Compiled fallback.
            None => self.compiled.as_ref().clone(),
        }
    }
    fn preferred_default(&self) -> Option<String> {
        self.default
            .as_ref()
            .and_then(|cache| cache.get(PUBLIC_SCOPE))
    }
    #[must_use]
    pub fn snapshot(&self, inputs: &crate::CatalogInputs) -> crate::CatalogSnapshot {
        let mut baseline = self.baseline();
        for seed in &inputs.seeds {
            if let Some(model) = baseline
                .iter_mut()
                .find(|model| model.provider == seed.provider && model.id == seed.id)
            {
                *model = seed.clone();
            } else {
                baseline.push(seed.clone());
            }
        }
        let (models, authorized_private_prime_models) =
            self.discovery.resolve(&inputs.sources, &baseline);
        crate::CatalogSnapshot {
            models,
            preferred_default: self.preferred_default(),
            authorized_private_prime_models,
        }
    }
    /// Refresh selected sources and return the current catalog snapshot.
    /// The shipped snapshot is the source: `curated` and `default` report as
    /// unconfigured instead of fetching a remote aggregate.
    pub async fn refresh(
        &self,
        inputs: &crate::CatalogInputs,
        request: &crate::RefreshRequest,
    ) -> crate::RefreshPublication {
        let selected = request.sources.as_deref();
        let force = request.policy == crate::RefreshPolicy::Force;
        let discovery = self
            .discovery
            .refresh(&inputs.sources, request.policy, selected);
        let curated_cache = self.provider_cache.clone();
        let templates = self.templates.clone();
        let refresh_curated = crate::provider_catalogs::selected(selected, "curated");
        let curated = async move {
            if !refresh_curated {
                return None;
            }
            let Some(cache) = curated_cache else {
                return Some(crate::provider_catalogs::bundled_snapshot_result("curated"));
            };
            let report = cache
                .refresh_report(
                    PUBLIC_SCOPE,
                    RefreshOptions {
                        force,
                        merge_payload: Some(Arc::new(move |payload, _| {
                            crate::pinning::parse_trusted_provider_model_catalog(
                                payload, &templates,
                            )?;
                            Ok(payload.clone())
                        })),
                        ..Default::default()
                    },
                )
                .await;
            Some(crate::provider_catalogs::source_result(
                "curated",
                &report,
                report.models.as_ref().map(Vec::len),
            ))
        };
        let default_cache = self.default.clone();
        let refresh_default = crate::provider_catalogs::selected(selected, "default");
        let default = async move {
            if !refresh_default {
                return None;
            }
            let Some(cache) = default_cache else {
                return Some(crate::provider_catalogs::bundled_snapshot_result("default"));
            };
            let report = cache
                .refresh_report(
                    PUBLIC_SCOPE,
                    RefreshOptions {
                        force,
                        ..Default::default()
                    },
                )
                .await;
            Some(crate::provider_catalogs::source_result(
                "default",
                &report,
                report.models.as_ref().map(|_| 1),
            ))
        };
        let (mut sources, curated, default) = tokio::join!(discovery, curated, default);
        sources.extend(curated);
        sources.extend(default);
        crate::RefreshPublication {
            snapshot: self.snapshot(inputs),
            sources,
        }
    }
    pub fn adopt(
        &self,
        inputs: &crate::CatalogInputs,
        requirement: crate::SnapshotRequirement,
    ) -> crate::ApplyPublication {
        let mut report = self.discovery.adopt(&inputs.sources, requirement.since);
        let fresh = |checked: Option<u64>| {
            requirement
                .since
                .is_none_or(|since| checked.is_some_and(|at| at >= since))
        };
        if let Some(cache) = &self.provider_cache {
            if cache.reload_from_disk(PUBLIC_SCOPE).is_some()
                && fresh(cache.status(PUBLIC_SCOPE).checked_at)
            {
                report.applied.push("curated".into());
            } else {
                report.missing.push("curated".into());
            }
        }
        if let Some(cache) = &self.default {
            if cache.reload_from_disk(PUBLIC_SCOPE).is_some()
                && fresh(cache.status(PUBLIC_SCOPE).checked_at)
            {
                report.applied.push("default".into());
            } else {
                report.missing.push("default".into());
            }
        }
        crate::ApplyPublication {
            snapshot: self.snapshot(inputs),
            report,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn models_json(ids: &[&str]) -> String {
        let compiled = transports::compiled_models();
        let anthropic = compiled
            .iter()
            .find(|m| m.provider == "anthropic")
            .expect("compiled anthropic");
        let models: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "name": id,
                    "api": anthropic.api,
                    "provider": anthropic.provider,
                    "baseUrl": anthropic.base_url,
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 128_000,
                    "maxTokens": 4_096,
                })
            })
            .collect();
        serde_json::to_string(&json!({"schemaVersion": 1, "models": models})).unwrap()
    }

    #[test]
    fn only_explicit_endpoints_are_remote_sources() {
        let catalog = ModelCatalog::with_urls(
            None,
            None,
            "http://127.0.0.1:1/catalog",
            "http://127.0.0.1:1/api/v1",
        );
        assert!(
            catalog.default.is_none(),
            "no implicit provider/default endpoints"
        );
        assert!(catalog.preferred_default().is_none());
        let production = ModelCatalog::new(None);
        assert!(
            production.provider_cache.is_none() && production.default.is_none(),
            "the shipped snapshot is the source; no remote aggregate is configured"
        );
    }

    #[test]
    fn compiled_fallback_when_no_cache_and_no_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.snapshot(&crate::CatalogInputs::default()).models;
        assert_eq!(
            models.len(),
            transports::compiled_models().len(),
            "compiled fallback"
        );
    }

    const TEST_CATALOG_URL: &str = "http://127.0.0.1:1/catalog";

    fn write_cache(dir: &tempfile::TempDir, fetched_at: u64, payload: &str) {
        let snapshot = json!({
            "url": TEST_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": fetched_at,
            "payload": serde_json::from_str::<serde_json::Value>(payload).unwrap(),
        });
        std::fs::write(
            dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn bundled_asset_beats_compiled_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog = ModelCatalog::with_bundled_dir(None, Some(dir.path().into()));
        let models = catalog.snapshot(&crate::CatalogInputs::default()).models;
        assert_eq!(
            models.len(),
            111,
            "1 pinned bundled entry + 110 offline prime-inference entries"
        );
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn disk_cache_beats_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        // A validated last-good disk snapshot (the shape CatalogCache writes).
        write_cache(&dir, 1, &models_json(&["cached-a"]));
        let catalog = ModelCatalog::with_discovery_urls(
            Some(dir.path().into()),
            Some(dir.path().into()),
            TEST_CATALOG_URL,
            "http://127.0.0.1:1/api/v1",
            &std::collections::HashMap::new(),
            crate::ollama_cloud::BASE_URL,
        );
        let models = catalog.snapshot(&crate::CatalogInputs::default()).models;
        assert!(models.iter().any(|m| m.id == "cached-a"));
        assert!(!models.iter().any(|m| m.id == "bundled-a"), "cache wins");
    }

    #[test]
    fn damaged_cache_file_falls_back_to_bundled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        std::fs::write(dir.path().join(PROVIDER_CATALOG_CACHE_FILE), "{broken").unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.snapshot(&crate::CatalogInputs::default()).models;
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn mid_session_refresh_never_retargets_the_active_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog = ModelCatalog::with_discovery_urls(
            Some(dir.path().into()),
            Some(dir.path().into()),
            TEST_CATALOG_URL,
            "http://127.0.0.1:1/api/v1",
            &std::collections::HashMap::new(),
            crate::ollama_cloud::BASE_URL,
        );
        let before = catalog.snapshot(&crate::CatalogInputs::default()).models;
        let active = before
            .iter()
            .find(|m| m.id == "bundled-a")
            .expect("active model")
            .clone();
        // A newer snapshot lands on disk and is adopted mid-session.
        write_cache(&dir, 2, &models_json(&["new-model"]));
        let applied = catalog.adopt(
            &crate::CatalogInputs::default(),
            crate::SnapshotRequirement::default(),
        );
        assert!(applied.report.applied.contains(&"curated".into()));
        assert!(applied.snapshot.models.iter().any(|m| m.id == "new-model"));
        assert_eq!(
            active.id, "bundled-a",
            "the active model keeps its selector"
        );
        assert_eq!(
            active.base_url,
            transports::compiled_models()
                .iter()
                .find(|m| m.provider == "anthropic")
                .unwrap()
                .base_url
        );
    }
}
