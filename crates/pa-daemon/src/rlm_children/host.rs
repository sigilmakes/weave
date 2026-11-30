//! The host adapter concern: the `RlmSubagentHost` wire surface
//! (`spawn`, `create_session`, `list_subagents`, `delete_subagent`,
//! `collect`, `rename`) over the supervisor's child-sessions registry,
//! with the spawn-admission helpers only this surface uses.
use super::{
    assert_thinking_supported, bail, create_default_rlm_subagent_session_name, json, now_ms,
    resolve_child_model, rlm_child_label, rlm_depth_limit_error, spawn_name_unavailable_error, Arc,
    ChildCloseReason, ChildRecord, Context, DaemonCommand, Duration, Instant, Mutex,
    ParentIdentity, Path, PathBuf, Result, RlmChildResult, RlmCreateSessionHandle,
    RlmCreateSessionRequest, RlmDeleteSubagentResult, RlmHostFuture, RlmSpawnHandle,
    RlmSpawnRequest, RlmSubagentEntry, RlmSubagentHost, SpawnNameReservationGuard,
    SupervisorChildSessions, SupervisorChildSessionsInner, Value, KILL_TIMEOUT_MS,
    RENAME_TIMEOUT_MS,
};

async fn plan_spawn_fork(
    request: &RlmSpawnRequest,
    identity: &ParentIdentity,
) -> Result<Option<pa_types::session::ContextForkConfig>> {
    if request.context == pa_core::session_engine::rlm_host::SpawnContext::None {
        return Ok(None);
    }
    let parent_file = identity
        .session_file
        .clone()
        .context("rlm.spawn context needs the parent session file")?;
    let parent_id = identity
        .session_id
        .clone()
        .context("rlm.spawn context needs the parent session id")?;
    let load_path = PathBuf::from(&parent_file);
    let sessions_dir = load_path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let rows =
        tokio::task::spawn_blocking(move || pa_core::session::read::read_entries(&load_path))
            .await
            .context("the parent session read task join failed")?
            .context("cannot read the parent session for rlm.spawn context")?;
    let leaf = pa_core::session::fork::active_leaf(&rows);
    let source = pa_core::session::fork::FileForkSource::new(sessions_dir);
    let composed = pa_core::session::fork::compose(&rows, &source);
    let mut composed_rows: Vec<pa_types::session::FileEntry> = Vec::new();
    let mut input_rows: Vec<pa_types::session_view::InputRow> = Vec::new();
    for borrowed in &composed.prefix {
        input_rows.push(pa_types::session_view::InputRow {
            entry: borrowed.entry.clone(),
            origin: pa_types::session_view::Origin::Borrowed {
                session: borrowed.session.clone(),
                entry: borrowed.entry.id().unwrap_or_default().to_string(),
            },
        });
        composed_rows.push(borrowed.entry.clone());
    }
    for entry in &rows {
        input_rows.push(pa_types::session_view::InputRow::owned(entry.clone()));
        composed_rows.push(entry.clone());
    }
    let view = pa_core::session::view::from_log(&input_rows, leaf.as_deref(), &[]);
    let record_rows: Vec<&pa_types::session::FileEntry> = composed_rows
        .iter()
        .filter(|entry| !matches!(entry, pa_types::session::FileEntry::Header { .. }))
        .collect();
    let archive_sources: std::collections::HashSet<usize> = record_rows
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            pa_types::session::FileEntry::Compaction { payload, .. }
                if payload.context_archive.as_ref().is_some_and(|archive| {
                    !matches!(
                        archive.representation,
                        pa_types::session::ContextRepresentation::Standard { .. }
                    )
                }) && view.rows.get(index).is_some_and(|row| {
                    matches!(row.place, pa_types::session_view::Place::InView { .. })
                }) =>
            {
                Some(index)
            }
            _ => None,
        })
        .collect();
    let records = pa_core::session::view::rows_without_header(&composed_rows);
    let (requested, span_label) = match request.context {
        pa_core::session_engine::rlm_host::SpawnContext::None => unreachable!("none returned"),
        pa_core::session_engine::rlm_host::SpawnContext::Full => (usize::MAX, None),
        pa_core::session_engine::rlm_host::SpawnContext::Messages(count) => {
            (usize::try_from(count).unwrap_or(usize::MAX), Some(count))
        }
    };
    let Some(window) = pa_core::session::request_window(&records, leaf.as_deref(), requested)
    else {
        return Ok(None);
    };
    if let Some(archive_source) = archive_sources.iter().min() {
        let first_source = record_rows
            .iter()
            .position(|entry| entry.id() == Some(window.first_kept_entry_id.as_str()))
            .unwrap_or(0);
        if first_source <= *archive_source {
            anyhow::bail!(
                "rlm.spawn context: the parent's native archive cannot be borrowed; choose a window after it"
            );
        }
    }
    let actual = window.messages;
    let first = window.first_kept_entry_id;
    let last = window.last_entry_id;
    let clamp = span_label.and_then(|requested| match actual.cmp(&(requested as usize)) {
        std::cmp::Ordering::Less => Some(format!(
            "tail of {requested} messages clamped to the parent's {actual}"
        )),
        std::cmp::Ordering::Greater => {
            Some("window widened to keep the tool exchange together".to_string())
        }
        std::cmp::Ordering::Equal => None,
    });
    let span = pa_core::session::fork::ForkSpan::FromEntry(first);
    let fork = pa_core::session::fork::ContextFork {
        parent: pa_core::session::fork::SessionRef::new(
            parent_id,
            Some(PathBuf::from(&parent_file)),
        ),
        at: pa_core::session::fork::ForkPoint::Entry(last),
        span,
        retention: pa_types::session::ForkRetention::Shared,
        by: pa_types::session::ForkAuthor::Agent,
    };
    let plan = fork
        .plan(&composed_rows, leaf.as_deref())
        .map_err(|error| anyhow::anyhow!("rlm.spawn context: {error}"))?;
    Ok(Some(pa_types::session::ContextForkConfig {
        payload: plan.payload,
        reserved_ids: plan.reserved_ids,
        clamp: clamp.or(plan.clamp),
        messages: Some(actual.min(u32::MAX as usize) as u32),
    }))
}

/// Resolve the child model with the daemon `allowedModels` allowlist enforced, refusing loudly with
/// the typed error; the settings read runs on the blocking pool.
async fn resolve_child_model_allowlisted(
    this: &SupervisorChildSessionsInner,
    reference: Option<&str>,
    target: &str,
) -> Result<String> {
    let identity = this.identity.lock().expect("identity lock").clone();
    let cwd = identity.cwd.clone().unwrap_or_else(|| "/".to_string());
    let load_cwd = cwd.clone();
    let agent_dir = this.agent_dir.clone();
    let allowlist = tokio::task::spawn_blocking(move || {
        crate::model_allowlist::load(Path::new(&load_cwd), &agent_dir)
    })
    .await
    .context("the allowlist load task join failed")?;
    resolve_child_model(
        &this.agent_dir,
        reference,
        identity.model.as_deref(),
        target,
        &allowlist,
    )
}

/// The `rlm.create_session` launch env (TS `createRlmRootSession`'s
/// minimal map: `collectDaemonLaunchEnv({ PATH })` plus the provider's
/// env API-key var plus `PRIME_TEAM_ID` for prime-inference).
fn create_session_launch_env(model: &str) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    if let Ok(path) = std::env::var("PATH") {
        env.insert("PATH".to_string(), path);
    }
    let provider = model
        .split_once('/')
        .map_or(model, |(provider, _)| provider);
    if let Some(env_key) =
        pa_ai::env_api_keys::find_env_keys(provider).and_then(|keys| keys.first().cloned())
    {
        if let Ok(value) = std::env::var(&env_key) {
            env.insert(env_key, value);
        }
    }
    if provider == "prime-inference" {
        if let Ok(team) = std::env::var("PRIME_TEAM_ID") {
            env.insert("PRIME_TEAM_ID".to_string(), team);
        }
    }
    env
}

impl RlmSubagentHost for SupervisorChildSessions {
    fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let identity = this.identity.lock().expect("identity lock").clone();
            if identity.rlm_depth >= identity.rlm_max_depth {
                bail!(rlm_depth_limit_error(
                    identity.rlm_depth,
                    identity.rlm_max_depth
                ));
            }
            let child_id = format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let name = request.name.clone().unwrap_or_else(|| {
                create_default_rlm_subagent_session_name(&request.prompt, &child_id)
            });
            // A requested name is reserved before the first await and held
            // until the admission settles, so parallel same-name spawns
            // cannot both register; a default name never reserves.
            let _reservation = request
                .name
                .is_some()
                .then(|| {
                    if !this.reserve_spawn_name(&name) {
                        return Err(spawn_name_unavailable_error(&name, identity.rlm_depth + 1));
                    }
                    Ok(SpawnNameReservationGuard {
                        inner: Arc::clone(&this),
                        name: name.clone(),
                    })
                })
                .transpose()?;
            let admission = async {
                this.assert_name_available(&name, identity.rlm_depth + 1)
                    .await?;
                let model =
                    resolve_child_model_allowlisted(&this, request.model.as_deref(), "subagent")
                        .await?;
                assert_thinking_supported(&this.agent_dir, request.thinking.as_deref(), &model)?;
                let thinking = request.thinking.as_deref().or(identity.thinking.as_deref());
                let child_dir = this.child_session_dir(&child_id, &identity)?;
                let cwd = identity.cwd.clone().unwrap_or_else(|| "/".to_string());
                let runtime_metadata = json!({
                    "kind": "subagent",
                    "rlmChildId": child_id,
                    "parentActiveSessionId": this.parent_active_session_id,
                    "rlmDepth": identity.rlm_depth + 1,
                    "createdAt": now_ms(),
                });
                let fork = plan_spawn_fork(&request, &identity).await?;
                let created = this
                    .create_child(
                        &child_id,
                        Some(&name),
                        Some(&request.prompt),
                        identity.rlm_depth + 1,
                        &model,
                        thinking,
                        &cwd,
                        &child_dir,
                        request.spawned_by_request_id.as_deref(),
                        fork.as_ref(),
                        Some(runtime_metadata),
                        &identity,
                        // TS runs `rlm.spawn` children in-process
                        // inside the parent worker, so they share its
                        // env; the Rust child is a separate worker
                        // process, so the spawn forwards the parent
                        // worker's env (filtered) instead.
                        Some(pa_types::daemon::launch_env::collect_process_launch_env()),
                    )
                    .await?;
                let fork_context = fork
                    .as_ref()
                    .map(|fork| (fork.messages, fork.clamp.is_some()));
                let record = ChildRecord {
                    rlm_child_id: child_id.clone(),
                    session_name: created.session_name.clone().unwrap_or_else(|| name.clone()),
                    active_session_id: created.active_session_id.clone(),
                    session_id: created.session_id.clone(),
                    session_dir: created.session_dir.clone(),
                    model: model.clone(),
                    label: rlm_child_label(&request.prompt),
                    started_at_ms: now_ms(),
                    settled_status: None,
                    settled: false,
                    answer_preview: None,
                    answer_text: None,
                    answer_captured: false,
                    replied_since_task: false,
                    notice_delivered: false,
                    prompt_admitted: false,
                    error: None,
                    closed_by_parent: false,
                    retirement_finished: false,
                    retirement_notified: false,
                    retirement_roster_emitted: false,
                    usage_registration_forgotten: false,
                    session_file: created.session_file.clone(),
                    attributed_rows: Some(0),
                    pending_usage_report: None,
                    usage_watch_live: false,
                    usage_rearm: false,
                    emit_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                    last_emitted_status: None,
                    rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                };
                let record = Arc::new(Mutex::new(record));
                this.children.lock().await.push(Arc::clone(&record));
                this.refresh_running().await;
                this.emit_child_update(&record).await;
                anyhow::Ok((record, created, model, fork_context))
            }
            .await;
            let (record, created, model, fork_context) = admission?;
            // TS `spawnMessage`: the kickoff rides prompt admission as
            // the parent's `agent_message` row, so the child renders a
            // parent message and the model reads the
            // "[task from parent]" label.
            let prompt = request.prompt.as_str();
            let kickoff_content = format!("[task from parent]\n\n{prompt}");
            let kickoff_row_id = format!("spawn:{child_id}");
            let mut parent_endpoint = json!({
                "activeSessionId": this.parent_active_session_id,
            });
            if let Some(session_id) = &identity.session_id {
                parent_endpoint["sessionId"] = json!(session_id);
            }
            if let Some(name) = this
                .parent_session_name
                .lock()
                .expect("parent session name lock")
                .clone()
            {
                parent_endpoint["sessionName"] = json!(name);
            }
            let kickoff_row =
                pa_core::session_engine::agent_messaging::create_agent_session_message_row(
                    &pa_core::session_engine::agent_messaging::AgentSessionMessageRowPayload {
                        id: &kickoff_row_id,
                        prompt: &kickoff_content,
                        message: prompt,
                        from: &parent_endpoint,
                        from_relationship: Some(
                            pa_core::session_engine::agent_messaging::AgentFamilyRelationship::Parent,
                        ),
                        // TS `spawnMessage` carries no `target`.
                        target: None,
                        timestamp: now_ms(),
                    },
                );
            let child_active_session_id = created.active_session_id.clone();
            let child_session_file = created.session_file.clone();
            let child_log_id = child_id.clone();
            let watcher_this = Arc::clone(&this);
            let watcher_record = Arc::clone(&record);
            // The detached task survives cancellation of the parent's tool
            // call, so a spawn never leaves a tracked child without its
            // settle watcher. The handle still waits for the admission
            // receipt below: a message the parent sends right after spawn
            // must land behind the child's task prompt, and waiting for the
            // parent turn to end let that unrelated message arrive first
            // (and delayed every task by up to sixty seconds).
            let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                if watcher_record.lock().await.closed_by_parent {
                    let _ = admitted_tx.send(false);
                    return;
                }
                watcher_record.lock().await.prompt_admitted = true;
                let mut watch = true;
                if let Err(error) = watcher_this
                    .prompt_child(
                        &child_active_session_id,
                        &kickoff_content,
                        Some(&kickoff_row),
                    )
                    .await
                {
                    // The route can fail ambiguously around a worker
                    // replacement. The durable session file arbitrates: a
                    // kickoff row in the file landed (re-sending would
                    // duplicate the first turn); one retry is safe.
                    let landed = session_file_carries_spawn_kickoff(
                        child_session_file.as_deref(),
                        &kickoff_row_id,
                    );
                    let retried = match landed {
                        Ok(true) => Ok(()),
                        Err(error) => Err(error),
                        Ok(false) => {
                            watcher_this
                                .prompt_child(
                                    &child_active_session_id,
                                    &kickoff_content,
                                    Some(&kickoff_row),
                                )
                                .await
                        }
                    };
                    if let Err(retry_error) = retried {
                        eprintln!(
                            "pa-daemon: RLM child task prompt failed for {child_log_id}: {error:#}; retry failed: {retry_error:#}"
                        );
                        let _ = watcher_this
                            .kill_child(&child_active_session_id, ChildCloseReason::Killed)
                            .await;
                        watcher_this
                            .settle_failed(
                                &watcher_record,
                                format!("{retry_error:#}"),
                                super::lifecycle::FailedArm::Prompt,
                            )
                            .await;
                        watch = false;
                    }
                }
                let _ = admitted_tx.send(watch);
                if watch {
                    watcher_this.watch_child_settle(&watcher_record).await;
                }
            });
            let _ = admitted_rx.await;
            Ok(RlmSpawnHandle {
                rlm_child_id: child_id,
                name,
                session_dir: created.session_dir,
                model,
                context_messages: fork_context
                    .and_then(|(messages, _)| messages)
                    .map(|messages| messages as usize),
                context_adjusted: fork_context.is_some_and(|(_, adjusted)| adjusted),
            })
        })
    }

    fn create_session(
        &self,
        request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let identity = this.identity.lock().expect("identity lock").clone();
            if identity.rlm_depth != 0 {
                bail!("rlm.create_session is available only from a depth-0 session");
            }
            let model = resolve_child_model_allowlisted(
                &this,
                request.model.as_deref(),
                "top-level session",
            )
            .await?;
            assert_thinking_supported(&this.agent_dir, request.thinking.as_deref(), &model)?;
            // A depth-0 resident session is created exactly like a client
            // `create`: the shared sessions dir and the requested cwd.
            let cwd = match &request.cwd {
                Some(cwd) if Path::new(cwd).is_absolute() => PathBuf::from(cwd),
                Some(cwd) => Path::new(identity.cwd.as_deref().unwrap_or("/")).join(cwd),
                None => PathBuf::from(identity.cwd.clone().unwrap_or_else(|| "/".to_string())),
            };
            let sessions_dir = crate::paths::sessions_dir(&this.agent_dir)?;
            std::fs::create_dir_all(&sessions_dir)
                .with_context(|| format!("create sessions dir {}", sessions_dir.display()))?;
            let thinking = request.thinking.as_deref().or(identity.thinking.as_deref());
            let created = this
                .launch_child(
                    "root",
                    request.name.as_deref(),
                    &request.prompt,
                    0,
                    &model,
                    thinking,
                    &cwd.to_string_lossy(),
                    &sessions_dir,
                    None,
                    &identity,
                    // The TS minimal map for a depth-0 root (the
                    // env-key heuristic is stated in the PR).
                    Some(create_session_launch_env(&model)),
                )
                .await?;
            // The TS create-path summary validation: a resident depth-0
            // session must never report another depth.
            if created.summary_rlm_depth.is_some_and(|depth| depth != 0) {
                bail!("Daemon supervisor returned an invalid depth-0 session summary");
            }
            Ok(RlmCreateSessionHandle {
                active_session_id: created.active_session_id.clone(),
                session_id: created
                    .session_id
                    .clone()
                    .unwrap_or_else(|| created.active_session_id.clone()),
                name: created
                    .session_name
                    .clone()
                    .unwrap_or_else(|| created.active_session_id.clone()),
                session_file: created.session_file.unwrap_or_default(),
                model,
            })
        })
    }

    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let records = this.children.lock().await.clone();
            let mut entries = Vec::with_capacity(records.len());
            for record in &records {
                // The settle watcher owns worker refreshes. A roster read is a
                // snapshot and must not queue behind a long supervisor request.
                let record = record.lock().await;
                entries.push(SupervisorChildSessions::entry(&record));
            }
            Ok(entries)
        })
    }

    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            if !this.replay_retired_usage(Some(&target)).await {
                bail!("RLM child usage remains owed after retirement; retry deletion");
            }
            // Selector errors surface unwrapped (the TS message is the
            // product surface); only the kill below gets a delete context.
            let record = match this.resolve_record(&target, "subagent").await {
                Ok(record) => record,
                Err(miss) => {
                    // Retirement is idempotent (the M5 class): a selector
                    // whose delete receipt already returned answers from
                    // the tombstone instead of erroring, so a re-delete of
                    // a settled child (an operator retire or a cancelled
                    // run) never reports the slot as still held.
                    let matches = this
                        .deleted_children
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .values()
                        .filter(|deleted| deleted.matches(&target))
                        .cloned()
                        .collect::<Vec<_>>();
                    match matches.len() {
                        0 => return Err(miss),
                        1 => {
                            let deleted = &matches[0];
                            return Ok(RlmDeleteSubagentResult {
                                subagent: RlmSubagentEntry {
                                    rlm_child_id: deleted.rlm_child_id.clone(),
                                    active_session_id: Some(deleted.active_session_id.clone()),
                                    session_id: deleted.session_id.clone(),
                                    session_name: deleted.session_name.clone(),
                                    session_dir: deleted.session_dir.clone(),
                                    status: deleted.status,
                                    activity: None,
                                    tool_use_count: None,
                                    duration_ms: Some(
                                        now_ms().saturating_sub(deleted.started_at_ms),
                                    ),
                                    answer_preview: deleted.answer_preview.clone(),
                                    replied_since_task: None,
                                    progress_note: None,
                                    label: None,
                                    last_activity_at: Some(deleted.started_at_ms),
                                    activity_stale_ms: None,
                                },
                                outcome: Some("deleted"),
                            });
                        }
                        _ => bail!(
                            "RLM subagent selector \"{target}\" is ambiguous in the current parent session"
                        ),
                    }
                }
            };
            let rename_lock = record.lock().await.rename_lock.clone();
            let _rename_guard = rename_lock.lock().await;
            let already_terminated = this.has_retired_usage(&record);
            let no_longer_matches = {
                let record = record.lock().await;
                (record.closed_by_parent && !already_terminated) || !record.matches(&target)
            };
            if no_longer_matches {
                bail!("No direct RLM subagent matches \"{target}\" in the current parent session");
            }
            let active_session_id = record.lock().await.active_session_id.clone();
            // Kill first: a failed kill keeps the child tracked; the
            // `rlmLedgerDelete` marker tells the supervisor this kill is a
            // delete, never a plain stop.
            let record_guard = record.lock().await;
            let command = DaemonCommand::Kill {
                id: None,
                active_session_id: active_session_id.clone(),
                rest: serde_json::Map::from_iter([
                    ("rlmLedgerDelete".to_string(), json!("user")),
                    ("rlmChildId".to_string(), json!(record_guard.rlm_child_id)),
                ]),
            };
            drop(record_guard);
            let was_running = record.lock().await.settled_status.is_none();
            // Capture before the kill: a deleted running child's durable
            // rows are its last observable spend on the parent side.
            if !already_terminated {
                this.emit_child_usage(&record).await;
                this.command(&command, KILL_TIMEOUT_MS)
                    .await
                    .with_context(|| format!("kill RLM child \"{target}\""))?;
                this.retain_retired_usage(&record, super::RetirementIntent::Delete { was_running });
                // Observe any rows that landed before the acknowledged kill.
                this.emit_child_usage(&record).await;
            }
            // The final observation landed: the registration drops.
            let usage_persisted = this.forget_child_usage(&record).await;
            this.finish_retirement(&record).await;
            let entry = {
                let record = record.lock().await;
                SupervisorChildSessions::entry(&record)
            };
            if usage_persisted {
                this.remove_retired_usage(&record);
            }
            if !usage_persisted {
                bail!("RLM child usage remains owed after retirement; retry deletion");
            }
            Ok(RlmDeleteSubagentResult {
                subagent: entry,
                outcome: Some("deleted"),
            })
        })
    }

    fn collect(&self, targets: Vec<String>, timeout_ms: u64) -> RlmHostFuture<Vec<RlmChildResult>> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            // Resolve targets outside the registry lock: `resolve_record`
            // takes it too, and the tokio mutex is not re-entrant.
            let mut records: Vec<Arc<Mutex<ChildRecord>>> = if targets.is_empty() {
                this.children.lock().await.clone()
            } else {
                Vec::with_capacity(targets.len())
            };
            // A target whose delete receipt already returned resolves
            // immediately to its settled cancelled envelope; unknown
            // selectors keep erroring (a respawned freed name wins first).
            let mut deleted_results: Vec<RlmChildResult> = Vec::new();
            for target in &targets {
                let record = match this.resolve_record(target, "child").await {
                    Ok(record) => record,
                    Err(miss) => {
                        let matches = this
                            .deleted_children
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .values()
                            .filter(|deleted| deleted.matches(target))
                            .cloned()
                            .collect::<Vec<_>>();
                        match matches.len() {
                            0 => return Err(miss),
                            1 => deleted_results
                                .push(SupervisorChildSessions::deleted_collect_result(&matches[0])),
                            _ => bail!(
                                "RLM child selector \"{target}\" is ambiguous in the current parent session"
                            ),
                        }
                        continue;
                    }
                };
                records.push(record);
            }
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut results = Vec::with_capacity(records.len());
            for record in &records {
                this.refresh_record(record).await;
                // A settled child that is busy again runs a follow-up turn:
                // re-arm usage observation (the task-run watcher retired at
                // its settle).
                if record.lock().await.settled_status.is_some() {
                    let active_session_id = record.lock().await.active_session_id.clone();
                    if matches!(this.child_busy(&active_session_id).await, Ok(true)) {
                        SupervisorChildSessionsInner::arm_usage_watch(&this, record).await;
                    }
                }
                let still_running = record.lock().await.settled_status.is_none();
                if still_running {
                    // Wait inside the shared budget, then re-read the child:
                    // a timeout yields the current snapshot, never an error.
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let active_session_id = record.lock().await.active_session_id.clone();
                    this.wait_for_child(&active_session_id, remaining).await;
                    this.refresh_record(record).await;
                }
                let result = {
                    let record = record.lock().await;
                    SupervisorChildSessions::collect_result(&record)
                };
                results.push(result);
            }
            // Live entries first, the deleted generations' envelopes after.
            results.extend(deleted_results);
            Ok(results)
        })
    }

    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            // Resolve the target: the caller's own session (an absent
            // session id, its live active id, or its durable session id),
            // or one direct child by rlm child id, active id, or durable
            // session id ONLY — a child NAME never selects a rename
            // target (TS `renameAgentFamilySession`).
            let identity = this.identity.lock().expect("identity lock").clone();
            let self_target = match &session_id {
                None => true,
                Some(target) => {
                    target == &this.parent_active_session_id
                        || identity.session_id.as_deref() == Some(target.as_str())
                }
            };
            let (active_session_id, record) = if self_target {
                (this.parent_active_session_id.clone(), None)
            } else {
                let target = session_id.clone().unwrap_or_default();
                let mut by_ids = None;
                let mut by_name = false;
                {
                    let children = this.children.lock().await;
                    for candidate in children.iter() {
                        let record = candidate.lock().await;
                        if record.matches_id(&target) {
                            by_ids = Some(Arc::clone(candidate));
                            break;
                        }
                        if record.session_name == target {
                            by_name = true;
                        }
                    }
                }
                match by_ids {
                    Some(record) => {
                        let active_session_id = record.lock().await.active_session_id.clone();
                        (active_session_id, Some(record))
                    }
                    None if by_name => bail!(
                        "rlm.rename session_id \"{target}\" must be the full session id or a child handle, not a session name or id suffix"
                    ),
                    None => bail!(
                        "rlm.rename can only rename the current session or one of its direct children"
                    ),
                }
            };
            // Serialize the daemon command and parent-side record update
            // against another rename or delete of this child.
            let rename_lock = if let Some(record) = &record {
                Some(record.lock().await.rename_lock.clone())
            } else {
                None
            };
            let _rename_guard = if let Some(lock) = &rename_lock {
                Some(lock.lock().await)
            } else {
                None
            };
            if let Some(record) = &record {
                if record.lock().await.closed_by_parent {
                    bail!(
                        "rlm.rename can only rename the current session or one of its direct children"
                    );
                }
            }
            // The rename itself is daemon-owned: the supervisor's live
            // rename route reserves the name, asserts sibling uniqueness
            // across the family, and appends the child's RLM ledger
            // rename. `renamedBy: parent` marks the parent-directed
            // rename so the renamed session's transcript notice names it.
            // The child may be passivated — or a prior wake may have
            // re-keyed its roster row past the record's spawn-time id —
            // so the rename rides the same durable-selector wake retry
            // the child prompts use (the record keeps the spawn-time
            // routing id; only its durable session id still names a
            // passivated child).
            let renamed_by = record.as_ref().map(|_| {
                pa_core::session_engine::agent_messaging::AgentFamilyRelationship::Parent
                    .as_str()
                    .to_string()
            });
            let make_command = |selector: &str| DaemonCommand::Rename {
                id: None,
                active_session_id: selector.to_string(),
                name: name.clone(),
                renamed_by: renamed_by.clone(),
                rest: serde_json::Map::default(),
            };
            this.command_with_durable_wake(
                make_command,
                &active_session_id,
                RENAME_TIMEOUT_MS,
                &format!("rename session \"{active_session_id}\""),
            )
            .await?;
            // A parent-directed rename updates the parent-side record so
            // the roster row, collect/delete selectors, and the parent's
            // name-availability check all stop matching the old name.
            if let Some(record) = record {
                record.lock().await.session_name = name.clone();
            }
            Ok(name)
        })
    }
}

/// Whether the child's durable session file already carries the spawn
/// kickoff row (`agent_message` custom row with `details.id` =
/// `spawn:<child id>`). The session file is the record a worker
/// replacement replays from, so it arbitrates an ambiguous prompt-route
/// failure: a row in the file was durably processed by the dead worker (a
/// re-send would duplicate the first turn), a missing row provably never
/// landed.
fn session_file_carries_spawn_kickoff(
    session_file: Option<&str>,
    spawn_row_id: &str,
) -> Result<bool> {
    let path = session_file
        .filter(|path| !path.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot verify child kickoff without a session file"))?;
    let entries = pa_core::session::read::read_entries(std::path::Path::new(path))
        .context("cannot verify durable child kickoff")?;
    Ok(entries.into_iter().any(|entry| match entry {
        pa_types::session::FileEntry::CustomMessage { payload, .. } => {
            payload.custom_type
                == pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE
                && payload
                    .details
                    .as_ref()
                    .and_then(|details| details.get("id"))
                    .and_then(Value::as_str)
                    == Some(spawn_row_id)
        }
        _ => false,
    }))
}

#[cfg(test)]
mod kickoff_tests {
    use super::*;
    fn append_rows(path: &std::path::Path, rows: &[serde_json::Value]) {
        let mut log = pa_core::session_log::SessionLog::open(
            path.parent().unwrap(),
            path.file_stem().unwrap().to_str().unwrap(),
            std::time::Instant::now(),
        )
        .unwrap();
        for row in rows {
            assert!(matches!(
                log.append(row, std::time::Instant::now()),
                pa_core::session_log::Outcome::Committed { .. }
            ));
        }
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn kickoff_presence_requires_valid_durable_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("child.jsonl");
        assert!(session_file_carries_spawn_kickoff(None, "spawn:child").is_err());
        assert!(
            session_file_carries_spawn_kickoff(Some(file.to_str().unwrap()), "spawn:child")
                .is_err()
        );
        append_rows(
            &file,
            &[
                json!({"type":"session","version":3,"id":"child","cwd":"/w","timestamp":"2026-09-24T00:00:00Z"}),
            ],
        );
        let path = Some(file.to_str().unwrap());
        assert!(!session_file_carries_spawn_kickoff(path, "spawn:child").unwrap());
        append_rows(
            &file,
            &[
                json!({"type":"custom_message","id":"kickoff","customType":pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE,"content":"task","display":true,"details":{"id":"spawn:child"}}),
            ],
        );
        assert!(session_file_carries_spawn_kickoff(path, "spawn:child").unwrap());
        assert!(!session_file_carries_spawn_kickoff(path, "spawn:other").unwrap());
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.pop();
        std::fs::write(&file, &bytes).unwrap();
        assert!(session_file_carries_spawn_kickoff(path, "spawn:child").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }
}

#[cfg(test)]
mod fork_plan_tests {
    use super::*;
    use serde_json::json;

    fn parent_file(dir: &Path) -> PathBuf {
        let path = dir.join("p.jsonl");
        let rows = [
            json!({"type":"session","id":"p","version":4,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}),
            json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"one","timestamp":0}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[],"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
            json!({"type":"message","id":"u2","parentId":"a1","timestamp":"2026-01-01T00:00:03Z","message":{"role":"user","content":"two","timestamp":0}}),
            json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-01T00:00:04Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[],"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|row| row.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        path
    }

    fn identity(path: &Path) -> ParentIdentity {
        ParentIdentity {
            session_id: Some("p".to_string()),
            session_file: Some(path.to_string_lossy().to_string()),
            ..ParentIdentity::default()
        }
    }

    fn request(context: pa_core::session_engine::rlm_host::SpawnContext) -> RlmSpawnRequest {
        RlmSpawnRequest {
            prompt: "task".to_string(),
            name: Some("worker".to_string()),
            model: None,
            thinking: None,
            spawned_by_request_id: None,
            context,
        }
    }

    #[tokio::test]
    async fn messages_keep_the_last_n_and_full_keeps_the_view() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = parent_file(dir.path());
        let identity = identity(&path);
        let recent = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Messages(2)),
            &identity,
        )
        .await
        .unwrap()
        .expect("message fork");
        assert_eq!(recent.payload.first_kept_entry_id.as_deref(), Some("u2"));
        assert!(recent.reserved_ids.contains(&"u2".to_string()));
        assert!(!recent.reserved_ids.contains(&"u1".to_string()));
        assert_eq!(recent.messages, Some(2));
        assert!(recent.clamp.is_none());
        let clamped = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Messages(9)),
            &identity,
        )
        .await
        .unwrap()
        .expect("clamped fork");
        assert_eq!(clamped.messages, Some(4));
        assert!(clamped
            .clamp
            .as_deref()
            .is_some_and(|clamp| clamp.contains("clamped")));

        let whole = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Full),
            &identity,
        )
        .await
        .unwrap()
        .expect("whole fork");
        assert_eq!(whole.payload.first_kept_entry_id.as_deref(), Some("u1"));
        assert_eq!(whole.messages, Some(4), "full reports its count");
        assert!(whole.reserved_ids.contains(&"u1".to_string()));
    }

    #[tokio::test]
    async fn an_inserted_message_is_a_real_window_boundary() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("p.jsonl");
        let rows = [
            json!({"type":"session","id":"p","version":4,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}),
            json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"one","timestamp":0}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[],"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
            json!({"type":"message","id":"u2","parentId":"a1","timestamp":"2026-01-01T00:00:03Z","message":{"role":"user","content":"two","timestamp":0}}),
            json!({"type":"context_edit","id":"e1","parentId":"u2","timestamp":"2026-01-01T00:00:04Z","by":"agent","changes":[{"op":"insert","text":"inserted","role":"user","after":2}]}),
            json!({"type":"message","id":"a2","parentId":"e1","timestamp":"2026-01-01T00:00:05Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[],"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|row| row.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let full = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Full),
            &identity(&path),
        )
        .await
        .unwrap()
        .expect("full fork");
        assert_eq!(full.messages, Some(5), "the inserted message is sent");
        assert_eq!(full.payload.first_kept_entry_id.as_deref(), Some("u1"));
        let last_two = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Messages(2)),
            &identity(&path),
        )
        .await
        .unwrap()
        .expect("inserted boundary");
        assert_eq!(last_two.messages, Some(2));
        assert_eq!(
            last_two.payload.first_kept_entry_id.as_deref(),
            Some("e1"),
            "the boundary is the edit row that produced the inserted message"
        );
        assert_eq!(last_two.payload.parent_entry_id, "a2");
    }

    #[tokio::test]
    async fn full_ends_at_the_last_view_message_not_a_trailing_bookkeeping_row() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("p.jsonl");
        let mut rows = std::fs::read_to_string(parent_file(dir.path())).unwrap();
        rows.push_str(
            r#"{"type":"custom","id":"s1","parentId":"a2","timestamp":"2026-01-01T00:00:05Z","customType":"note","data":{}}
"#,
        );
        std::fs::write(&path, rows).unwrap();
        let full = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Full),
            &identity(&path),
        )
        .await
        .unwrap()
        .expect("full fork");
        assert_eq!(full.payload.parent_entry_id, "a2");
        assert!(!full.reserved_ids.contains(&"s1".to_string()));
    }

    #[tokio::test]
    async fn a_native_archive_refuses_full_and_allows_a_window_after_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("p.jsonl");
        let rows = [
            r#"{"type":"session","id":"p","version":4,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}"#.to_string(),
            r#"{"type":"message","id":"u0","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"covered","timestamp":0}}"#.to_string(),
            r#"{"type":"message","id":"a0","parentId":"u0","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","content":[],"api":"test","provider":"test","model":"m","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}}"#.to_string(),
            r#"{"type":"compaction","id":"c0","parentId":"a0","timestamp":"2026-01-01T00:00:03Z","summary":"the story so far","firstKeptEntryId":"u1","tokensBefore":10,"contextArchive":{"version":1,"strategy":"standard","compactor":"c","creatorGeneration":"g","preparedLeaf":"a0","coveredEntryIds":["u0"],"representation":{"kind":"responses","provider":"openai","endpoint":"responses","model":"m","archive":"body"}}}"#.to_string(),
            r#"{"type":"message","id":"u1","parentId":"c0","timestamp":"2026-01-01T00:00:04Z","message":{"role":"user","content":"after","timestamp":0}}"#.to_string(),
            r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:05Z","message":{"role":"assistant","content":[],"api":"test","provider":"test","model":"m","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}}"#.to_string(),
        ];
        std::fs::write(&path, rows.join("\n") + "\n").unwrap();
        let error = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Full),
            &identity(&path),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("native archive"));
        let after = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Messages(1)),
            &identity(&path),
        )
        .await
        .unwrap()
        .expect("message fork after the archive");
        assert_eq!(after.payload.first_kept_entry_id.as_deref(), Some("a1"));
    }

    #[tokio::test]
    async fn a_window_on_a_tool_result_takes_the_call_and_says_it_widened() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("p.jsonl");
        let rows = [
            json!({"type":"session","id":"p","version":4,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}),
            json!({"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"run it","timestamp":0}}),
            json!({"type":"message","id":"a1","parentId":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}],"stopReason":"toolUse","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
            json!({"type":"message","id":"t0","parentId":"a1","timestamp":"2026-01-01T00:00:03Z","message":{"role":"toolResult","toolCallId":"call-1","toolName":"bash","content":[{"type":"text","text":"done"}],"isError":false,"timestamp":0}}),
            json!({"type":"message","id":"u2","parentId":"t0","timestamp":"2026-01-01T00:00:04Z","message":{"role":"user","content":"next","timestamp":0}}),
            json!({"type":"message","id":"a2","parentId":"u2","timestamp":"2026-01-01T00:00:05Z","message":{"role":"assistant","api":"test","provider":"p","model":"m","content":[],"stopReason":"stop","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"timestamp":0}}),
        ];
        std::fs::write(
            &path,
            rows.iter()
                .map(|row| row.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
        let plan = plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::Messages(3)),
            &identity(&path),
        )
        .await
        .unwrap()
        .expect("tool window");
        assert_eq!(plan.messages, Some(4));
        assert_eq!(plan.payload.first_kept_entry_id.as_deref(), Some("a1"));
        assert!(plan
            .clamp
            .as_deref()
            .is_some_and(|text| text.contains("widened")));
    }

    #[tokio::test]
    async fn context_none_plans_no_fork() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = parent_file(dir.path());
        assert!(plan_spawn_fork(
            &request(pa_core::session_engine::rlm_host::SpawnContext::None),
            &identity(&path),
        )
        .await
        .unwrap()
        .is_none());
    }
}
