//! Hook trigger state on RLM heartbeat rows: listing, durable fire
//! bookkeeping, and the context re-arm flag.

use super::{iso_from_millis, AgentCronJobStore};
use crate::cron::{AgentCronJob, JobStatus};

impl AgentCronJobStore {
    /// Active trigger hooks for a session, in creation order.
    #[must_use]
    pub fn list_hook_triggers(&self, active_session_id: &str) -> Vec<AgentCronJob> {
        let mut jobs: Vec<AgentCronJob> = self
            .read_jobs()
            .into_iter()
            .filter(|job| {
                job.active_session_id == active_session_id
                    && job.source.as_deref() == Some("rlm_heartbeat")
                    && job.trigger.is_some()
                    && job.status == JobStatus::Active
            })
            .collect();
        jobs.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        jobs
    }

    /// Record one delivered trigger durably before the caller wakes the
    /// session: `lastRunAt`, `runCount`, and (for a context crossing) the
    /// disarmed flag.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn record_trigger_fired(
        &self,
        job_id: &str,
        now: u64,
        armed: Option<bool>,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        self.mutate_states(|state| {
            for job in &mut state.jobs {
                if job.id != job_id || job.trigger.is_none() || job.status != JobStatus::Active {
                    continue;
                }
                job.last_run_at = Some(now_iso.clone());
                job.run_count = job.run_count.saturating_add(1);
                job.updated_at.clone_from(&now_iso);
                if let Some(armed) = armed {
                    job.trigger_armed = armed;
                }
                updated = Some(job.clone());
            }
            Vec::new()
        })?;
        Ok(updated)
    }

    /// Persist a context trigger's armed state without recording a fire.
    ///
    /// # Errors
    ///
    /// Returns an error when the state lock or write fails.
    pub fn set_trigger_armed(
        &self,
        job_id: &str,
        armed: bool,
        now: u64,
    ) -> anyhow::Result<Option<AgentCronJob>> {
        let now_iso = iso_from_millis(now);
        let mut updated = None;
        self.mutate_states(|state| {
            for job in &mut state.jobs {
                if job.id != job_id || job.trigger.is_none() {
                    continue;
                }
                job.trigger_armed = armed;
                job.updated_at.clone_from(&now_iso);
                updated = Some(job.clone());
            }
            Vec::new()
        })?;
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cron::store::CreateAgentCronJobInput;
    use crate::cron::trigger::HookTrigger;

    fn temp_store() -> (tempfile::TempDir, AgentCronJobStore) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = AgentCronJobStore::new(dir.path().join("jobs.json"));
        (dir, store)
    }

    fn trigger_input(trigger: &str) -> CreateAgentCronJobInput {
        CreateAgentCronJobInput {
            active_session_id: "live-1".to_string(),
            session_id: "session-1".to_string(),
            session_file: "/w/session.jsonl".to_string(),
            cwd: "/w".to_string(),
            prompt: "trim the context".to_string(),
            schedule_text: String::new(),
            trigger: Some(trigger.to_string()),
            now: Some(1_700_000_000_000),
            ..Default::default()
        }
    }

    #[test]
    fn a_trigger_hook_has_no_clock_target_and_records_fires() {
        let (_dir, store) = temp_store();
        let job = store
            .create_rlm_heartbeat(&trigger_input("context:75"))
            .unwrap();
        assert_eq!(job.trigger.as_deref(), Some("context:75"));
        assert_eq!(
            HookTrigger::parse(job.trigger.as_deref().unwrap())
                .unwrap()
                .canonical(),
            "context:75"
        );
        assert!(job.trigger_armed);
        assert_eq!(job.next_run_at, None);
        assert_eq!(job.schedule.kind, crate::cron::ScheduleKind::Once);

        let listed = store.list_hook_triggers("live-1");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, job.id);

        let fired = store
            .record_trigger_fired(&job.id, 1_700_000_060_000, Some(false))
            .unwrap()
            .expect("the trigger row");
        assert_eq!(fired.run_count, 1);
        assert!(!fired.trigger_armed);
        assert_eq!(
            fired.last_run_at.as_deref(),
            Some(iso_from_millis(1_700_000_060_000).as_str())
        );

        let rearmed = store
            .set_trigger_armed(&job.id, true, 1_700_000_120_000)
            .unwrap()
            .expect("the trigger row");
        assert!(rearmed.trigger_armed);
        assert_eq!(rearmed.run_count, 1);
    }

    #[test]
    fn a_paused_trigger_is_not_listed_as_active() {
        let (_dir, store) = temp_store();
        let job = store
            .create_rlm_heartbeat(&trigger_input("idle:5m"))
            .unwrap();
        store
            .update_rlm_heartbeat(
                "live-1",
                &job.id,
                &crate::cron::store::RlmHeartbeatUpdate {
                    status: Some(crate::cron::store::RlmHeartbeatStatusUpdate::Pause),
                    now: Some(1_700_000_001_000),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.list_hook_triggers("live-1").is_empty());
        // Resume keeps the trigger and re-arms it without a clock target.
        let resumed = store
            .update_rlm_heartbeat(
                "live-1",
                &job.id,
                &crate::cron::store::RlmHeartbeatUpdate {
                    status: Some(crate::cron::store::RlmHeartbeatStatusUpdate::Resume),
                    now: Some(1_700_000_002_000),
                    ..Default::default()
                },
            )
            .unwrap()
            .expect("the resumed row");
        assert_eq!(resumed.status, JobStatus::Active);
        assert_eq!(resumed.next_run_at, None);
        assert!(resumed.trigger_armed);
    }
}
