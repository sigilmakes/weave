//! One registry update flow for picker readiness, explicit refresh and local adoption.

use pa_models::cache::CatalogRefreshOutcome;
use pa_models::{RefreshPolicy, RefreshRequest, SnapshotRequirement};
use pa_types::model_refresh::{
    ModelRefreshApplyReport, ModelRefreshReason, ModelRefreshReport, ModelRefreshSourceResult,
    ModelRefreshStatus,
};

use super::catalog_sources::{is_builtin_provider, plugin_catalog_request, plugin_catalog_scope};
use super::{now_millis, ModelRegistry};
use crate::models::private_auth::is_offline_mode_enabled;

impl ModelRegistry {
    pub(super) async fn update_catalog(
        &mut self,
        policy: RefreshPolicy,
        sources: Option<&[String]>,
    ) -> ModelRefreshReport {
        let started_at = now_millis();
        self.auth.reload();
        let offline = is_offline_mode_enabled();
        if !offline {
            self.refresh_plugin_catalogs(policy, sources).await;
        }
        let (custom, inputs) = self.prepare_catalog(offline);
        let mut publication = self
            .catalog
            .refresh(
                &inputs,
                &RefreshRequest {
                    policy,
                    sources: sources.map(<[String]>::to_vec),
                },
            )
            .await;
        for source in &self.unresolved_catalog_sources {
            if sources.is_none_or(|selected| selected.contains(source)) {
                publication.sources.push(ModelRefreshSourceResult {
                    source: source.clone(),
                    status: ModelRefreshStatus::Skipped,
                    reason: Some(ModelRefreshReason::Unconfigured),
                    model_count: None,
                });
            }
        }
        // A file/auth change can supersede a publication. Rebuild local configuration
        // too, rather than serving old explicit definitions with a new account.
        if inputs
            .sources
            .iter()
            .any(|source| source.is_current.as_ref().is_some_and(|current| !current()))
        {
            self.auth.reload();
            self.load_models();
        } else {
            self.accept_catalog_snapshot(custom, publication.snapshot);
        }
        ModelRefreshReport {
            started_at,
            finished_at: now_millis(),
            sources: publication.sources,
            workers: None,
        }
    }

    /// Refresh every selected plugin provider catalog before the registry reads
    /// the caches again. A failed request keeps the last good catalog and only
    /// logs; it never fails the refresh or the session.
    async fn refresh_plugin_catalogs(&mut self, policy: RefreshPolicy, sources: Option<&[String]>) {
        for fact in &self.provider_facts {
            // A fact that collides with a builtin never materializes; the merge
            // reports the collision and the builtin keeps its own discovery.
            if fact.catalog.is_none()
                || is_builtin_provider(&fact.name)
                || !sources.is_none_or(|selected| selected.iter().any(|id| id == &fact.name))
            {
                continue;
            }
            let request = match plugin_catalog_request(fact) {
                Ok(request) => Some(request),
                Err(error) => {
                    tracing::warn!(
                        provider = %fact.name,
                        plugin = %fact.plugin,
                        %error,
                        "Plugin provider catalog refresh is not configured"
                    );
                    None
                }
            };
            let Some(request) = request else {
                continue;
            };
            let scope = plugin_catalog_scope(fact);
            let Some(report) = self
                .plugin_catalog
                .refresh(fact, policy, &request, &scope)
                .await
            else {
                continue;
            };
            if let CatalogRefreshOutcome::Error { error } = report.outcome {
                tracing::warn!(
                    provider = %fact.name,
                    plugin = %fact.plugin,
                    %error,
                    "Plugin provider catalog refresh failed; keeping the last good catalog"
                );
            }
        }
    }

    pub async fn wait_for_catalog_publication(&mut self) {
        self.update_catalog(RefreshPolicy::IfStale, None).await;
    }

    pub async fn refresh_catalogs(&mut self) -> ModelRefreshReport {
        self.update_catalog(RefreshPolicy::Force, None).await
    }

    pub async fn refresh_catalog_sources(
        &mut self,
        sources: Option<&[String]>,
    ) -> ModelRefreshReport {
        self.update_catalog(RefreshPolicy::Force, sources).await
    }

    /// Only local snapshots: no command keys, OAuth renewal or HTTP requests.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn apply_catalog_refresh(&mut self, since: Option<u64>) -> ModelRefreshApplyReport {
        self.auth.reload();
        let (custom, inputs) = self.prepare_catalog(true);
        let mut publication = self.catalog.adopt(&inputs, SnapshotRequirement { since });
        for source in &self.unresolved_catalog_sources {
            let provider = if source.starts_with("prime-inference-") {
                "prime-inference"
            } else {
                source
            };
            if self.get_provider_auth_status(provider).configured {
                publication.report.missing.push(source.clone());
            } else {
                publication.report.skipped.push(source.clone());
            }
        }
        self.accept_catalog_snapshot(custom, publication.snapshot);
        publication.report
    }

    pub fn preferred_default_model_id(&self) -> Option<String> {
        self.preferred_default.clone()
    }
}

#[cfg(test)]
#[path = "catalog_refresh_tests.rs"]
mod tests;
