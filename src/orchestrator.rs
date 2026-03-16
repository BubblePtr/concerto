use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    sync::{Mutex, mpsc},
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::{
    agent::{AgentRunner, AttemptTarget},
    config::ServiceConfig,
    domain::{
        AttemptSnapshot, Issue, IssueRetrySnapshot, IssueRunningSnapshot, IssueSnapshot,
        LiveSession, RefreshRequestResult, RetryEntry, RetrySnapshot, RunningEntry,
        RunningSnapshot, RuntimeCounts, RuntimeSnapshot, RuntimeState, StopDirective, StopReason,
        TokenUsage, WorkspaceSnapshot,
    },
    error::{AppError, AppResult},
    tracker::{DynTrackerClient, build_tracker_client, map_issues_by_id, sort_issues_for_dispatch},
    workflow::{load_workflow, watch_workflow},
    workspace::{WorkspaceManager, sanitize_workspace_key},
};

enum OrchestratorEvent {
    WorkerFinished {
        issue_id: String,
        issue_identifier: String,
        result: AppResult<WorkerOutcome>,
    },
    WorkflowChanged,
    RefreshRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationDecision {
    Reserved,
    Rejected,
}

#[derive(Debug)]
pub enum WorkerOutcome {
    Completed,
    RetryableFailure(String),
    Cancelled {
        cleanup_workspace: bool,
        reason: String,
    },
}

#[derive(Clone)]
pub struct Orchestrator {
    inner: Arc<OrchestratorInner>,
}

struct OrchestratorInner {
    config: Arc<Mutex<Arc<ServiceConfig>>>,
    tracker: Arc<Mutex<DynTrackerClient>>,
    workspace_manager: Arc<Mutex<WorkspaceManager>>,
    state: Arc<Mutex<RuntimeState>>,
    events_tx: mpsc::UnboundedSender<OrchestratorEvent>,
    events_rx: Mutex<mpsc::UnboundedReceiver<OrchestratorEvent>>,
}

impl Orchestrator {
    pub async fn new(config: ServiceConfig) -> AppResult<Self> {
        config.validate_dispatch()?;
        let tracker = build_tracker_client(&config.tracker)?;
        let workspace_manager =
            WorkspaceManager::new(config.workspace.root.clone(), config.hooks.clone());
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        Ok(Self {
            inner: Arc::new(OrchestratorInner {
                config: Arc::new(Mutex::new(Arc::new(config.clone()))),
                tracker: Arc::new(Mutex::new(tracker)),
                workspace_manager: Arc::new(Mutex::new(workspace_manager)),
                state: Arc::new(Mutex::new(RuntimeState {
                    poll_interval: config.polling.interval,
                    max_concurrent_agents: config.agent.max_concurrent_agents,
                    ..RuntimeState::default()
                })),
                events_tx,
                events_rx: Mutex::new(events_rx),
            }),
        })
    }

    pub async fn run(&self) -> AppResult<()> {
        self.start_workflow_watch().await?;
        self.start_retry_loop();
        self.start_refresh_trigger();
        self.start_terminal_cleanup().await;

        self.tick().await;

        loop {
            let interval = {
                let config = self.inner.config.lock().await.clone();
                config.polling.interval
            };
            tokio::select! {
                _ = sleep(interval) => {
                    self.tick().await;
                }
                event = async {
                    let mut rx = self.inner.events_rx.lock().await;
                    rx.recv().await
                } => {
                    if let Some(event) = event {
                        self.handle_event(event).await;
                    }
                }
                signal = tokio::signal::ctrl_c() => {
                    if signal.is_ok() {
                        info!("signal=ctrl_c outcome=shutting_down");
                        break;
                    }
                }
            }
        }

        Ok(())
    }

    pub async fn config(&self) -> Arc<ServiceConfig> {
        self.inner.config.lock().await.clone()
    }

    pub async fn request_refresh(&self) -> RefreshRequestResult {
        let requested_at = time::OffsetDateTime::now_utc();
        let coalesced = {
            let mut state = self.inner.state.lock().await;
            if state.refresh_pending {
                true
            } else {
                state.refresh_pending = true;
                false
            }
        };

        if !coalesced {
            let _ = self
                .inner
                .events_tx
                .send(OrchestratorEvent::RefreshRequested);
        }

        RefreshRequestResult {
            queued: true,
            coalesced,
            requested_at,
        }
    }

    pub async fn snapshot(&self) -> RuntimeSnapshot {
        let state = self.inner.state.lock().await;
        let mut running = Vec::new();
        let now = Instant::now();
        let generated_at = time::OffsetDateTime::now_utc();
        let mut latest_rate_limits = None;

        for entry in state.running.values() {
            let session = entry.live_session.lock().await.clone();
            if session.last_rate_limits.is_some()
                && latest_rate_limits.as_ref().is_none_or(
                    |(current_at, _): &(
                        Option<time::OffsetDateTime>,
                        Option<serde_json::Value>,
                    )| { session.last_codex_timestamp > *current_at },
                )
            {
                latest_rate_limits = Some((
                    session.last_codex_timestamp,
                    session.last_rate_limits.clone(),
                ));
            }
            running.push(RunningSnapshot {
                issue_id: entry.issue.id.clone(),
                issue_identifier: entry.issue.identifier.clone(),
                state: entry.issue.state.clone(),
                worker_host: entry.worker_host.clone(),
                session_id: session.session_id,
                turn_count: session.turn_count,
                last_event: session.last_codex_event,
                last_message: session.last_codex_message,
                started_at: entry.started_at,
                last_event_at: session.last_codex_timestamp,
                tokens: crate::domain::TokenUsage {
                    input_tokens: session.codex_input_tokens,
                    output_tokens: session.codex_output_tokens,
                    total_tokens: session.codex_total_tokens,
                },
            });
        }

        let retrying = state
            .retry_attempts
            .values()
            .map(|entry| RetrySnapshot {
                issue_id: entry.issue_id.clone(),
                issue_identifier: entry.identifier.clone(),
                worker_host: entry.worker_host.clone(),
                attempt: entry.attempt,
                due_at: instant_to_datetime(entry.due_at),
                error: entry.error.clone(),
            })
            .collect::<Vec<_>>();

        let active_runtime = state
            .running
            .values()
            .map(|entry| now.duration_since(entry.started_monotonic).as_secs_f64())
            .sum::<f64>();

        RuntimeSnapshot {
            generated_at,
            counts: RuntimeCounts {
                running: running.len(),
                retrying: retrying.len(),
            },
            running,
            retrying,
            codex_totals: crate::domain::TokenUsageWithRuntime {
                input_tokens: state.codex_totals.input_tokens,
                output_tokens: state.codex_totals.output_tokens,
                total_tokens: state.codex_totals.total_tokens,
                seconds_running: state.codex_totals.seconds_running + active_runtime,
            },
            rate_limits: latest_rate_limits
                .and_then(|(_, rate_limits)| rate_limits)
                .or_else(|| state.codex_rate_limits.clone()),
        }
    }

    pub async fn snapshot_issue(&self, issue_identifier: &str) -> Option<IssueSnapshot> {
        let workspace_root = {
            let config = self.inner.config.lock().await.clone();
            config.workspace.root.clone()
        };
        let state = self.inner.state.lock().await;

        let running_entry = state
            .running
            .values()
            .find(|entry| entry.issue.identifier == issue_identifier)
            .map(|entry| {
                (
                    entry.issue.clone(),
                    entry.worker_host.clone(),
                    entry.retry_attempt,
                    entry.started_at,
                    entry.workspace_path.clone(),
                    entry.live_session.clone(),
                )
            });

        if let Some((issue, worker_host, retry_attempt, started_at, workspace_path, live_session)) =
            running_entry
        {
            let session = live_session.lock().await.clone();
            return Some(IssueSnapshot {
                issue_identifier: issue.identifier.clone(),
                issue_id: issue.id.clone(),
                status: "running".to_string(),
                worker_host: worker_host.clone(),
                workspace: WorkspaceSnapshot {
                    path: workspace_path,
                },
                attempts: AttemptSnapshot {
                    restart_count: retry_attempt.unwrap_or(0),
                    current_retry_attempt: retry_attempt,
                },
                running: Some(IssueRunningSnapshot {
                    worker_host,
                    session_id: session.session_id,
                    turn_count: session.turn_count,
                    state: issue.state,
                    started_at,
                    last_event: session.last_codex_event,
                    last_message: session.last_codex_message,
                    last_event_at: session.last_codex_timestamp,
                    tokens: TokenUsage {
                        input_tokens: session.codex_input_tokens,
                        output_tokens: session.codex_output_tokens,
                        total_tokens: session.codex_total_tokens,
                    },
                }),
                retry: None,
                recent_events: session.recent_events.into_iter().collect(),
                last_error: state.last_errors.get(&issue.id).cloned(),
            });
        }

        let retry_entry = state
            .retry_attempts
            .values()
            .find(|entry| entry.identifier == issue_identifier)
            .cloned()?;
        let workspace_path = workspace_root.join(sanitize_workspace_key(&retry_entry.identifier));

        Some(IssueSnapshot {
            issue_identifier: retry_entry.identifier.clone(),
            issue_id: retry_entry.issue_id.clone(),
            status: "retrying".to_string(),
            worker_host: retry_entry.worker_host.clone(),
            workspace: WorkspaceSnapshot {
                path: workspace_path,
            },
            attempts: AttemptSnapshot {
                restart_count: retry_entry.attempt,
                current_retry_attempt: Some(retry_entry.attempt),
            },
            running: None,
            retry: Some(IssueRetrySnapshot {
                worker_host: retry_entry.worker_host.clone(),
                attempt: retry_entry.attempt,
                due_at: instant_to_datetime(retry_entry.due_at),
                error: retry_entry.error.clone(),
            }),
            recent_events: Vec::new(),
            last_error: state.last_errors.get(&retry_entry.issue_id).cloned(),
        })
    }

    async fn handle_event(&self, event: OrchestratorEvent) {
        match event {
            OrchestratorEvent::WorkerFinished {
                issue_id,
                issue_identifier,
                result,
            } => {
                self.finish_worker(issue_id, issue_identifier, result).await;
            }
            OrchestratorEvent::WorkflowChanged => {
                if let Err(error) = self.reload_workflow().await {
                    error!(error = %error, "workflow_reload outcome=failed");
                }
            }
            OrchestratorEvent::RefreshRequested => {
                self.clear_refresh_pending().await;
                self.tick().await;
            }
        }
    }

    async fn start_workflow_watch(&self) -> AppResult<()> {
        let workflow_path = self.inner.config.lock().await.workflow_path.clone();
        let mut rx = watch_workflow(workflow_path)?;
        let tx = self.inner.events_tx.clone();
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                let _ = tx.send(OrchestratorEvent::WorkflowChanged);
            }
        });
        Ok(())
    }

    fn start_retry_loop(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(250)).await;
                let due_ids = {
                    let state = this.inner.state.lock().await;
                    let now = Instant::now();
                    state
                        .retry_attempts
                        .iter()
                        .filter_map(|(issue_id, entry)| {
                            (entry.due_at <= now).then_some(issue_id.clone())
                        })
                        .collect::<Vec<_>>()
                };

                if due_ids.is_empty() {
                    continue;
                }

                for issue_id in due_ids {
                    let retry = {
                        let mut state = this.inner.state.lock().await;
                        state.retry_attempts.remove(&issue_id)
                    };

                    if let Some(retry) = retry {
                        this.try_dispatch_retry(retry).await;
                    }
                }
            }
        });
    }

    fn start_refresh_trigger(&self) {
        let tx = self.inner.events_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(OrchestratorEvent::RefreshRequested);
        });
    }

    async fn start_terminal_cleanup(&self) {
        let (tracker, workspace, terminal_states, worker_hosts) = {
            let tracker = self.inner.tracker.lock().await.clone();
            let config = self.inner.config.lock().await.clone();
            let workspace = self.inner.workspace_manager.lock().await.clone();
            (
                tracker,
                workspace,
                config.tracker.terminal_states.clone(),
                config.worker.ssh_hosts.clone(),
            )
        };
        match tracker.fetch_issues_by_states(&terminal_states).await {
            Ok(issues) => {
                for issue in issues {
                    let cleanup_hosts = if worker_hosts.is_empty() {
                        vec![None]
                    } else {
                        worker_hosts.iter().cloned().map(Some).collect::<Vec<_>>()
                    };
                    for worker_host in cleanup_hosts {
                        if let Err(error) = workspace
                            .cleanup_terminal(&issue.identifier, worker_host.as_deref())
                            .await
                        {
                            warn!(error = %error, issue_identifier = %issue.identifier, worker_host = ?worker_host, "startup_cleanup outcome=failed");
                        }
                    }
                }
            }
            Err(error) => warn!(error = %error, "startup_cleanup outcome=skipped"),
        }
    }

    async fn reload_workflow(&self) -> AppResult<()> {
        let current = self.inner.config.lock().await.clone();
        let definition = load_workflow(&current.workflow_path)?;
        let updated = ServiceConfig::from_workflow(current.workflow_path.clone(), definition)?;
        updated.validate_dispatch()?;
        let tracker = build_tracker_client(&updated.tracker)?;
        let workspace_manager =
            WorkspaceManager::new(updated.workspace.root.clone(), updated.hooks.clone());

        *self.inner.config.lock().await = Arc::new(updated.clone());
        *self.inner.tracker.lock().await = tracker;
        *self.inner.workspace_manager.lock().await = workspace_manager;

        let mut state = self.inner.state.lock().await;
        state.poll_interval = updated.polling.interval;
        state.max_concurrent_agents = updated.agent.max_concurrent_agents;
        Ok(())
    }

    async fn clear_refresh_pending(&self) {
        let mut state = self.inner.state.lock().await;
        state.refresh_pending = false;
    }

    async fn tick(&self) {
        self.reconcile_running().await;

        let config = self.inner.config.lock().await.clone();
        if let Err(error) = config.validate_dispatch() {
            error!(error = %error, "dispatch_validation outcome=failed");
            return;
        }

        let tracker = self.inner.tracker.lock().await.clone();
        let mut issues = match tracker.fetch_candidate_issues().await {
            Ok(issues) => issues,
            Err(error) => {
                error!(error = %error, "tracker_fetch outcome=failed");
                return;
            }
        };
        sort_issues_for_dispatch(&mut issues);

        for issue in issues {
            if self.try_reserve_issue(&issue, None).await != ReservationDecision::Reserved {
                continue;
            }
            if let Err(error) = self.dispatch_issue(issue, None, None).await {
                error!(error = %error, "dispatch outcome=failed");
            }
        }
    }

    async fn try_dispatch_retry(&self, retry: RetryEntry) {
        let tracker = self.inner.tracker.lock().await.clone();
        let issues = match tracker.fetch_candidate_issues().await {
            Ok(issues) => issues,
            Err(error) => {
                error!(error = %error, "retry_fetch outcome=failed");
                self.schedule_retry(
                    retry.issue_id,
                    retry.identifier,
                    retry.worker_host,
                    retry.attempt,
                    Some(error.to_string()),
                )
                .await;
                return;
            }
        };
        let mut by_id = map_issues_by_id(issues);
        let Some(issue) = by_id.remove(&retry.issue_id) else {
            let mut state = self.inner.state.lock().await;
            state.claimed.remove(&retry.issue_id);
            return;
        };

        if self.try_reserve_issue(&issue, Some(retry.attempt)).await
            == ReservationDecision::Reserved
        {
            if let Err(error) = self
                .dispatch_issue(issue, Some(retry.attempt), retry.worker_host.clone())
                .await
            {
                error!(error = %error, "retry_dispatch outcome=failed");
            }
        } else {
            self.schedule_retry(
                retry.issue_id,
                retry.identifier,
                retry.worker_host,
                retry.attempt,
                Some("no available orchestrator slots".to_string()),
            )
            .await;
        }
    }

    async fn dispatch_issue(
        &self,
        issue: Issue,
        attempt: Option<u32>,
        preferred_worker_host: Option<String>,
    ) -> AppResult<()> {
        let config = self.inner.config.lock().await.clone();
        let workspace_manager = self.inner.workspace_manager.lock().await.clone();
        let tracker = self.inner.tracker.lock().await.clone();
        let worker_host = self
            .select_worker_host(&config, preferred_worker_host.as_deref())
            .await;
        let Some(worker_host) = worker_host else {
            self.release_claim(&issue.id).await;
            return Err(AppError::Config("no available worker capacity".to_string()));
        };
        let workspace = match workspace_manager
            .prepare(&issue, worker_host.as_deref())
            .await
        {
            Ok(workspace) => workspace,
            Err(error) => {
                self.release_claim(&issue.id).await;
                return Err(error);
            }
        };
        if let Err(error) = workspace_manager
            .before_run(&workspace, worker_host.as_deref())
            .await
        {
            self.release_claim(&issue.id).await;
            return Err(error);
        }
        let runner = AgentRunner::new(tracker);
        let live_session = Arc::new(Mutex::new(LiveSession::default()));
        let cancellation = CancellationToken::new();
        let stop_directive = Arc::new(Mutex::new(None));
        let tx = self.inner.events_tx.clone();
        let issue_id = issue.id.clone();
        let issue_identifier = issue.identifier.clone();
        let workspace_path = workspace.path.clone();
        let workspace_path_for_worker = workspace_path.clone();
        let worker_host_for_worker = worker_host.clone();
        let issue_for_worker = issue.clone();
        let workspace_manager_for_worker = workspace_manager.clone();
        let live_session_for_worker = live_session.clone();
        let cancellation_for_worker = cancellation.clone();
        let stop_directive_for_worker = stop_directive.clone();

        let worker_handle = tokio::spawn(async move {
            let result = runner
                .run_attempt(
                    config.clone(),
                    issue_for_worker.clone(),
                    attempt,
                    AttemptTarget {
                        workspace_path: &workspace_path_for_worker,
                        worker_host: worker_host_for_worker.as_deref(),
                        live_session: live_session_for_worker.clone(),
                        cancellation: cancellation_for_worker.clone(),
                    },
                )
                .await;

            workspace_manager_for_worker
                .after_run(&workspace, worker_host_for_worker.as_deref())
                .await;

            let outcome = match result {
                Ok(()) => Ok(WorkerOutcome::Completed),
                Err(AppError::TurnCancelled(message)) if cancellation_for_worker.is_cancelled() => {
                    let directive =
                        stop_directive_for_worker
                            .lock()
                            .await
                            .clone()
                            .unwrap_or(StopDirective {
                                cleanup_workspace: false,
                                reason: StopReason::Inactive,
                            });
                    Ok(WorkerOutcome::Cancelled {
                        cleanup_workspace: directive.cleanup_workspace,
                        reason: format!("{:?}:{message}", directive.reason),
                    })
                }
                Err(error) => Ok(WorkerOutcome::RetryableFailure(error.to_string())),
            };

            let _ = tx.send(OrchestratorEvent::WorkerFinished {
                issue_id,
                issue_identifier,
                result: outcome,
            });
        });

        let mut state = self.inner.state.lock().await;
        state.retry_attempts.remove(&issue.id);
        state.running.insert(
            issue.id.clone(),
            RunningEntry {
                issue,
                worker_host,
                retry_attempt: attempt,
                started_at: time::OffsetDateTime::now_utc(),
                started_monotonic: Instant::now(),
                workspace_path,
                live_session,
                cancellation,
                stop_directive,
                worker_handle,
            },
        );
        Ok(())
    }

    async fn finish_worker(
        &self,
        issue_id: String,
        issue_identifier: String,
        result: AppResult<WorkerOutcome>,
    ) {
        let (entry, outcome) = {
            let mut state = self.inner.state.lock().await;
            let entry = state.running.remove(&issue_id);
            (entry, result)
        };

        let Some(entry) = entry else {
            return;
        };
        let worker_host = entry.worker_host.clone();

        let live_session = entry.live_session.lock().await.clone();
        let runtime = entry.started_monotonic.elapsed().as_secs_f64();

        {
            let mut state = self.inner.state.lock().await;
            state.codex_totals.input_tokens += live_session.codex_input_tokens;
            state.codex_totals.output_tokens += live_session.codex_output_tokens;
            state.codex_totals.total_tokens += live_session.codex_total_tokens;
            state.codex_totals.seconds_running += runtime;
            if live_session.last_rate_limits.is_some() {
                state.codex_rate_limits = live_session.last_rate_limits.clone();
            }
            state.completed.insert(issue_id.clone());
        }

        match outcome {
            Ok(WorkerOutcome::Completed) => {
                info!(issue_id = %issue_id, issue_identifier = %issue_identifier, "worker outcome=completed");
                self.schedule_retry(issue_id, issue_identifier, worker_host, 1, None)
                    .await;
            }
            Ok(WorkerOutcome::RetryableFailure(error)) => {
                warn!(issue_id = %issue_id, issue_identifier = %issue_identifier, error = %error, "worker outcome=retrying");
                let next_attempt = entry.retry_attempt.unwrap_or(0) + 1;
                self.schedule_retry(
                    issue_id,
                    issue_identifier,
                    worker_host,
                    next_attempt,
                    Some(error),
                )
                .await;
            }
            Ok(WorkerOutcome::Cancelled {
                cleanup_workspace,
                reason,
            }) => {
                info!(issue_id = %issue_id, issue_identifier = %issue_identifier, reason = %reason, "worker outcome=cancelled");
                if cleanup_workspace {
                    let workspace = self.inner.workspace_manager.lock().await.clone();
                    if let Err(error) = workspace
                        .cleanup_terminal(&issue_identifier, worker_host.as_deref())
                        .await
                    {
                        warn!(error = %error, issue_identifier = %issue_identifier, "workspace_cleanup outcome=failed");
                    }
                }
                let mut state = self.inner.state.lock().await;
                state.claimed.remove(&issue_id);
            }
            Err(error) => {
                warn!(issue_id = %issue_id, issue_identifier = %issue_identifier, error = %error, "worker outcome=retrying");
                let next_attempt = entry.retry_attempt.unwrap_or(0) + 1;
                self.schedule_retry(
                    issue_id,
                    issue_identifier,
                    worker_host,
                    next_attempt,
                    Some(error.to_string()),
                )
                .await;
            }
        }
    }

    async fn reconcile_running(&self) {
        self.reconcile_stalled().await;

        let running_ids = {
            let state = self.inner.state.lock().await;
            state.running.keys().cloned().collect::<Vec<_>>()
        };
        if running_ids.is_empty() {
            return;
        }

        let tracker = self.inner.tracker.lock().await.clone();
        let refreshed = match tracker.fetch_issue_states_by_ids(&running_ids).await {
            Ok(issues) => issues,
            Err(error) => {
                warn!(error = %error, "reconcile_refresh outcome=failed");
                return;
            }
        };
        let by_id = map_issues_by_id(refreshed);
        let config = self.inner.config.lock().await.clone();
        let active = config.active_states_normalized();
        let terminal = config.terminal_states_normalized();

        for issue_id in running_ids {
            let Some(issue) = by_id.get(&issue_id).cloned() else {
                let issue = {
                    let state = self.inner.state.lock().await;
                    state
                        .running
                        .get(&issue_id)
                        .map(|entry| entry.issue.clone())
                };
                if let Some(issue) = issue {
                    self.stop_issue(&issue_id, issue, false, StopReason::Inactive)
                        .await;
                }
                continue;
            };
            let state_name = issue.normalized_state();
            if terminal.contains(&state_name) {
                self.stop_issue(&issue_id, issue, true, StopReason::Terminal)
                    .await;
            } else if active.contains(&state_name) {
                if issue.assigned_to_worker {
                    if let Some(entry) = self.inner.state.lock().await.running.get_mut(&issue_id) {
                        entry.issue = issue;
                    }
                } else {
                    self.stop_issue(&issue_id, issue, true, StopReason::Inactive)
                        .await;
                }
            } else {
                self.stop_issue(&issue_id, issue, false, StopReason::Inactive)
                    .await;
            }
        }
    }

    async fn reconcile_stalled(&self) {
        let config = self.inner.config.lock().await.clone();
        if config.codex.stall_timeout <= 0 {
            return;
        }

        let running_ids = {
            let state = self.inner.state.lock().await;
            state.running.keys().cloned().collect::<Vec<_>>()
        };

        for issue_id in running_ids {
            let entry = {
                let state = self.inner.state.lock().await;
                state.running.get(&issue_id).map(|entry| {
                    (
                        entry.issue.clone(),
                        entry.started_monotonic,
                        entry.live_session.clone(),
                    )
                })
            };
            let Some((issue, started_monotonic, live_session)) = entry else {
                continue;
            };
            let session = live_session.lock().await.clone();
            let elapsed = if let Some(last_timestamp) = session.last_codex_timestamp {
                (time::OffsetDateTime::now_utc() - last_timestamp)
                    .whole_milliseconds()
                    .max(0) as u64
            } else {
                started_monotonic.elapsed().as_millis() as u64
            };
            if elapsed > config.codex.stall_timeout as u64 {
                self.stop_issue(&issue_id, issue, false, StopReason::Stalled)
                    .await;
            }
        }
    }

    async fn stop_issue(
        &self,
        issue_id: &str,
        updated_issue: Issue,
        cleanup_workspace: bool,
        reason: StopReason,
    ) {
        let running = {
            let mut state = self.inner.state.lock().await;
            state.running.get_mut(issue_id).map(|entry| {
                entry.issue = updated_issue;
                (
                    entry.cancellation.clone(),
                    entry.stop_directive.clone(),
                    entry.issue.identifier.clone(),
                )
            })
        };

        if let Some((cancellation, stop_directive, issue_identifier)) = running {
            *stop_directive.lock().await = Some(StopDirective {
                cleanup_workspace,
                reason,
            });
            cancellation.cancel();
            info!(issue_id = %issue_id, issue_identifier = %issue_identifier, "worker outcome=stopping");
        }
    }

    async fn try_reserve_issue(&self, issue: &Issue, attempt: Option<u32>) -> ReservationDecision {
        let config = self.inner.config.lock().await.clone();
        let active = config.active_states_normalized();
        let terminal = config.terminal_states_normalized();
        let normalized_state = issue.normalized_state();

        if terminal.contains(&normalized_state) || !active.contains(&normalized_state) {
            return ReservationDecision::Rejected;
        }

        if !issue.assigned_to_worker {
            return ReservationDecision::Rejected;
        }

        if normalized_state == "todo"
            && issue.blocked_by.iter().any(|blocker| {
                blocker
                    .state
                    .as_deref()
                    .map(|state| !terminal.contains(&state.to_ascii_lowercase()))
                    .unwrap_or(false)
            })
        {
            return ReservationDecision::Rejected;
        }

        let mut state = self.inner.state.lock().await;
        if state.running.contains_key(&issue.id) {
            return ReservationDecision::Rejected;
        }

        if attempt.is_none() && state.claimed.contains(&issue.id) {
            return ReservationDecision::Rejected;
        }

        if state.running.len() >= config.agent.max_concurrent_agents {
            return ReservationDecision::Rejected;
        }

        let per_state_limit = config
            .agent
            .max_concurrent_agents_by_state
            .get(&normalized_state)
            .copied()
            .unwrap_or(config.agent.max_concurrent_agents);

        let state_running = state
            .running
            .values()
            .filter(|entry| entry.issue.normalized_state() == normalized_state)
            .count();
        if state_running >= per_state_limit {
            return ReservationDecision::Rejected;
        }

        if self
            .select_worker_host_locked(&config, &state, None)
            .is_none()
        {
            return ReservationDecision::Rejected;
        }

        state.claimed.insert(issue.id.clone());
        ReservationDecision::Reserved
    }

    async fn release_claim(&self, issue_id: &str) {
        let mut state = self.inner.state.lock().await;
        state.claimed.remove(issue_id);
    }

    async fn schedule_retry(
        &self,
        issue_id: String,
        identifier: String,
        worker_host: Option<String>,
        attempt: u32,
        error: Option<String>,
    ) {
        let delay = if error.is_none() {
            Duration::from_millis(1000)
        } else {
            let config = self.inner.config.lock().await.clone();
            let backoff = 10_000u64.saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)));
            Duration::from_millis(backoff.min(config.agent.max_retry_backoff.as_millis() as u64))
        };

        let mut state = self.inner.state.lock().await;
        state.claimed.insert(issue_id.clone());
        if let Some(error_message) = error.as_ref() {
            state
                .last_errors
                .insert(issue_id.clone(), error_message.clone());
        } else {
            state.last_errors.remove(&issue_id);
        }
        state.retry_attempts.insert(
            issue_id.clone(),
            RetryEntry {
                issue_id,
                identifier,
                worker_host,
                attempt,
                due_at: Instant::now() + delay,
                error,
            },
        );
    }

    async fn select_worker_host(
        &self,
        config: &ServiceConfig,
        preferred_worker_host: Option<&str>,
    ) -> Option<Option<String>> {
        let state = self.inner.state.lock().await;
        self.select_worker_host_locked(config, &state, preferred_worker_host)
    }

    fn select_worker_host_locked(
        &self,
        config: &ServiceConfig,
        state: &RuntimeState,
        preferred_worker_host: Option<&str>,
    ) -> Option<Option<String>> {
        if config.worker.ssh_hosts.is_empty() {
            return Some(None);
        }

        let available_hosts = config
            .worker
            .ssh_hosts
            .iter()
            .filter(|host| self.worker_host_slots_available(config, state, host))
            .cloned()
            .collect::<Vec<_>>();
        if available_hosts.is_empty() {
            return None;
        }

        if let Some(preferred_worker_host) = preferred_worker_host
            && available_hosts
                .iter()
                .any(|host| host == preferred_worker_host)
        {
            return Some(Some(preferred_worker_host.to_string()));
        }

        available_hosts
            .into_iter()
            .min_by_key(|host| self.running_worker_host_count(state, host))
            .map(Some)
    }

    fn running_worker_host_count(&self, state: &RuntimeState, worker_host: &str) -> usize {
        state
            .running
            .values()
            .filter(|entry| entry.worker_host.as_deref() == Some(worker_host))
            .count()
    }

    fn worker_host_slots_available(
        &self,
        config: &ServiceConfig,
        state: &RuntimeState,
        worker_host: &str,
    ) -> bool {
        match config.worker.max_concurrent_agents_per_host {
            Some(limit) => self.running_worker_host_count(state, worker_host) < limit,
            None => true,
        }
    }
}

#[cfg(test)]
impl Orchestrator {
    pub(crate) async fn seed_running_for_test(
        &self,
        issue: Issue,
        retry_attempt: Option<u32>,
        workspace_path: std::path::PathBuf,
        session: LiveSession,
    ) {
        let issue_id = issue.id.clone();
        let entry = RunningEntry {
            issue,
            worker_host: None,
            retry_attempt,
            started_at: time::OffsetDateTime::now_utc(),
            started_monotonic: Instant::now(),
            workspace_path,
            live_session: Arc::new(Mutex::new(session)),
            cancellation: CancellationToken::new(),
            stop_directive: Arc::new(Mutex::new(None)),
            worker_handle: tokio::spawn(async {}),
        };

        let mut state = self.inner.state.lock().await;
        state.claimed.insert(issue_id.clone());
        state.running.insert(issue_id, entry);
    }

    pub(crate) async fn seed_retry_for_test(
        &self,
        issue_id: &str,
        issue_identifier: &str,
        attempt: u32,
        due_in: Duration,
        error: Option<&str>,
    ) {
        let mut state = self.inner.state.lock().await;
        state.claimed.insert(issue_id.to_string());
        if let Some(message) = error {
            state
                .last_errors
                .insert(issue_id.to_string(), message.to_string());
        }
        state.retry_attempts.insert(
            issue_id.to_string(),
            RetryEntry {
                issue_id: issue_id.to_string(),
                identifier: issue_identifier.to_string(),
                worker_host: None,
                attempt,
                due_at: Instant::now() + due_in,
                error: error.map(str::to_string),
            },
        );
    }
}

fn instant_to_datetime(instant: Instant) -> time::OffsetDateTime {
    let now_instant = Instant::now();
    let now = time::OffsetDateTime::now_utc();
    if instant >= now_instant {
        now + time::Duration::milliseconds(instant.duration_since(now_instant).as_millis() as i64)
    } else {
        now - time::Duration::milliseconds(now_instant.duration_since(instant).as_millis() as i64)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fs,
        path::PathBuf,
        sync::Arc,
    };

    use async_trait::async_trait;

    use super::*;
    use crate::domain::RecentEvent;
    use crate::tracker::TrackerClient;

    struct MissingIssueTracker;

    struct StateTracker {
        issue: Issue,
    }

    struct ErrorTracker;

    #[async_trait]
    impl TrackerClient for MissingIssueTracker {
        async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl TrackerClient for StateTracker {
        async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
            Ok(vec![self.issue.clone()])
        }

        async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
            Ok(vec![self.issue.clone()])
        }
    }

    #[async_trait]
    impl TrackerClient for ErrorTracker {
        async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
            Ok(Vec::new())
        }

        async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
            Err(AppError::Config("tracker refresh failed".to_string()))
        }
    }

    fn test_config() -> ServiceConfig {
        ServiceConfig {
            workflow_path: PathBuf::from("WORKFLOW.md"),
            tracker: crate::config::TrackerConfig {
                kind: "linear".to_string(),
                endpoint: "http://localhost".to_string(),
                api_key: Some("token".to_string()),
                project_slug: Some("demo".to_string()),
                assignee: None,
                active_states: vec![
                    "Todo".to_string(),
                    "In Progress".to_string(),
                    "Merging".to_string(),
                    "Rework".to_string(),
                ],
                terminal_states: vec!["Done".to_string()],
            },
            polling: crate::config::PollingConfig {
                interval: Duration::from_secs(1),
            },
            server: crate::config::ServerConfig {
                host: "127.0.0.1".to_string(),
                port: None,
            },
            workspace: crate::config::WorkspaceConfig {
                root: tempfile::tempdir().unwrap().keep(),
            },
            worker: crate::config::WorkerConfig::default(),
            hooks: crate::config::HooksConfig {
                after_create: None,
                before_run: None,
                after_run: None,
                before_remove: None,
                timeout: Duration::from_secs(1),
            },
            agent: crate::config::AgentConfig {
                max_concurrent_agents: 1,
                max_retry_backoff: Duration::from_secs(30),
                max_turns: 1,
                max_concurrent_agents_by_state: HashMap::new().into_iter().collect(),
            },
            codex: crate::config::CodexConfig {
                command: "true".to_string(),
                approval_policy: serde_json::json!("never"),
                thread_sandbox: "danger-full-access".to_string(),
                turn_sandbox_policy: None,
                turn_timeout: Duration::from_secs(1),
                read_timeout: Duration::from_secs(1),
                stall_timeout: 1000,
            },
            prompt_template: "Hi".to_string(),
        }
    }

    fn sample_issue() -> Issue {
        sample_issue_with_state("Todo")
    }

    fn sample_issue_with_state(state: &str) -> Issue {
        Issue {
            id: "issue-1".to_string(),
            identifier: "ABC-1".to_string(),
            title: "Test".to_string(),
            description: None,
            priority: Some(1),
            state: state.to_string(),
            assignee_id: None,
            assigned_to_worker: true,
            branch_name: None,
            url: None,
            labels: Vec::new(),
            blocked_by: Vec::new(),
            created_at: None,
            updated_at: None,
        }
    }

    fn running_entry(issue: Issue, retry_attempt: Option<u32>) -> RunningEntry {
        RunningEntry {
            issue,
            worker_host: None,
            retry_attempt,
            started_at: time::OffsetDateTime::now_utc(),
            started_monotonic: Instant::now() - Duration::from_secs(1),
            workspace_path: PathBuf::from("/tmp/ABC-1"),
            live_session: Arc::new(tokio::sync::Mutex::new(LiveSession::default())),
            cancellation: CancellationToken::new(),
            stop_directive: Arc::new(tokio::sync::Mutex::new(None)),
            worker_handle: tokio::spawn(async {}),
        }
    }

    #[tokio::test]
    async fn continuation_retry_uses_short_delay() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        orchestrator
            .schedule_retry("1".to_string(), "ABC-1".to_string(), None, 1, None)
            .await;
        let state = orchestrator.inner.state.lock().await;
        let retry = state.retry_attempts.get("1").unwrap();
        assert!(retry.due_at <= Instant::now() + Duration::from_secs(2));
    }

    #[tokio::test]
    async fn snapshot_reports_counts_due_at_and_rate_limits() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let session = LiveSession {
            last_codex_timestamp: Some(time::OffsetDateTime::now_utc()),
            last_rate_limits: Some(serde_json::json!({"remaining": 9})),
            codex_total_tokens: 42,
            ..LiveSession::default()
        };
        orchestrator
            .seed_running_for_test(
                sample_issue(),
                Some(2),
                PathBuf::from("/tmp/ABC-1"),
                session,
            )
            .await;
        orchestrator
            .seed_retry_for_test("issue-2", "ABC-2", 3, Duration::from_secs(30), Some("boom"))
            .await;

        let snapshot = orchestrator.snapshot().await;
        assert_eq!(snapshot.counts.running, 1);
        assert_eq!(snapshot.counts.retrying, 1);
        assert_eq!(snapshot.running[0].tokens.total_tokens, 42);
        assert_eq!(
            snapshot.rate_limits,
            Some(serde_json::json!({"remaining": 9}))
        );
        assert!(snapshot.retrying[0].due_at > snapshot.generated_at);
    }

    #[tokio::test]
    async fn snapshot_issue_returns_running_and_retry_views() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let mut session = LiveSession {
            session_id: Some("thread-1".to_string()),
            turn_count: 7,
            ..LiveSession::default()
        };
        session.recent_events.push_back(RecentEvent {
            at: time::OffsetDateTime::now_utc(),
            event: "turn/completed".to_string(),
            message: Some("done".to_string()),
        });
        orchestrator
            .seed_running_for_test(
                sample_issue(),
                Some(1),
                PathBuf::from("/tmp/ABC-1"),
                session,
            )
            .await;
        orchestrator
            .seed_retry_for_test("issue-2", "ABC-2", 3, Duration::from_secs(10), Some("boom"))
            .await;

        let running = orchestrator.snapshot_issue("ABC-1").await.unwrap();
        assert_eq!(running.status, "running");
        assert_eq!(running.attempts.restart_count, 1);
        assert_eq!(running.workspace.path, PathBuf::from("/tmp/ABC-1"));
        assert_eq!(running.running.unwrap().turn_count, 7);
        assert_eq!(running.recent_events.len(), 1);

        let retry = orchestrator.snapshot_issue("ABC-2").await.unwrap();
        assert_eq!(retry.status, "retrying");
        assert_eq!(retry.attempts.current_retry_attempt, Some(3));
        assert_eq!(retry.last_error.as_deref(), Some("boom"));
        assert!(retry.retry.unwrap().error.as_deref() == Some("boom"));

        assert!(orchestrator.snapshot_issue("missing").await.is_none());
    }

    #[tokio::test]
    async fn request_refresh_coalesces_pending_requests() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();

        let first = orchestrator.request_refresh().await;
        let second = orchestrator.request_refresh().await;

        assert!(first.queued);
        assert!(!first.coalesced);
        assert!(second.coalesced);
        assert!(orchestrator.inner.state.lock().await.refresh_pending);
    }

    #[tokio::test]
    async fn reload_workflow_updates_server_config_without_rebinding() {
        unsafe {
            std::env::set_var("LINEAR_API_KEY", "token");
        }
        let temp = tempfile::tempdir().unwrap();
        let workflow_path = temp.path().join("WORKFLOW.md");
        fs::write(
            &workflow_path,
            "---\ntracker:\n  kind: linear\n  project_slug: demo\nserver:\n  host: 127.0.0.1\n  port: 4000\n---\nHello\n",
        )
        .unwrap();
        let definition = load_workflow(&workflow_path).unwrap();
        let config = ServiceConfig::from_workflow(workflow_path.clone(), definition).unwrap();
        let orchestrator = Orchestrator::new(config).await.unwrap();

        fs::write(
            &workflow_path,
            "---\ntracker:\n  kind: linear\n  project_slug: demo\nserver:\n  host: 0.0.0.0\n  port: 4100\n---\nHello\n",
        )
        .unwrap();

        orchestrator.reload_workflow().await.unwrap();

        let config = orchestrator.config().await;
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, Some(4100));
    }

    #[tokio::test]
    async fn failed_retry_backoff_grows_and_is_capped() {
        let mut config = test_config();
        config.agent.max_retry_backoff = Duration::from_secs(15);
        let orchestrator = Orchestrator::new(config).await.unwrap();

        orchestrator
            .schedule_retry(
                "issue-1".to_string(),
                "ABC-1".to_string(),
                None,
                1,
                Some("boom".to_string()),
            )
            .await;
        let due_first = {
            let state = orchestrator.inner.state.lock().await;
            state.retry_attempts.get("issue-1").unwrap().due_at
        };

        orchestrator
            .schedule_retry(
                "issue-2".to_string(),
                "ABC-2".to_string(),
                None,
                2,
                Some("boom".to_string()),
            )
            .await;
        let due_second = {
            let state = orchestrator.inner.state.lock().await;
            state.retry_attempts.get("issue-2").unwrap().due_at
        };

        orchestrator
            .schedule_retry(
                "issue-3".to_string(),
                "ABC-3".to_string(),
                None,
                3,
                Some("boom".to_string()),
            )
            .await;
        let now = Instant::now();
        let state = orchestrator.inner.state.lock().await;
        let retry_third = state.retry_attempts.get("issue-3").unwrap();

        assert!(state.claimed.contains("issue-3"));
        assert_eq!(retry_third.attempt, 3);
        assert_eq!(retry_third.error.as_deref(), Some("boom"));
        assert!(due_second > due_first);
        assert!(retry_third.due_at.saturating_duration_since(now) <= Duration::from_secs(16));
        assert!(retry_third.due_at.saturating_duration_since(now) >= Duration::from_secs(14));
    }

    #[tokio::test]
    async fn reservation_rolls_back_when_prepare_fails() {
        let mut config = test_config();
        config.workspace.root = PathBuf::from("/dev/null/concerto-invalid");
        let orchestrator = Orchestrator::new(config).await.unwrap();
        let issue = sample_issue();

        assert_eq!(
            orchestrator.try_reserve_issue(&issue, None).await,
            ReservationDecision::Reserved
        );
        assert!(
            orchestrator
                .dispatch_issue(issue.clone(), None, None)
                .await
                .is_err()
        );

        {
            let state = orchestrator.inner.state.lock().await;
            assert!(!state.claimed.contains(&issue.id));
        }

        assert_eq!(
            orchestrator.try_reserve_issue(&issue, None).await,
            ReservationDecision::Reserved
        );
    }

    #[tokio::test]
    async fn try_reserve_rejects_non_active_and_terminal_states() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();

        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Blocked"), None)
                .await,
            ReservationDecision::Rejected
        );
        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Human Review"), None)
                .await,
            ReservationDecision::Rejected
        );
        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Done"), None)
                .await,
            ReservationDecision::Rejected
        );
    }

    #[tokio::test]
    async fn try_reserve_accepts_merging_and_rework_states() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();

        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Merging"), None)
                .await,
            ReservationDecision::Reserved
        );
        orchestrator.release_claim("issue-1").await;
        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Rework"), None)
                .await,
            ReservationDecision::Reserved
        );
    }

    #[tokio::test]
    async fn try_reserve_rejects_todo_issue_with_non_terminal_blocker() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let mut issue = sample_issue();
        issue.blocked_by.push(crate::domain::BlockerRef {
            id: Some("blocker-1".to_string()),
            identifier: Some("ABC-9".to_string()),
            state: Some("In Progress".to_string()),
        });

        assert_eq!(
            orchestrator.try_reserve_issue(&issue, None).await,
            ReservationDecision::Rejected
        );
    }

    #[tokio::test]
    async fn try_reserve_rejects_running_and_claimed_issue_but_allows_retry_attempt() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state
                .running
                .insert(issue.id.clone(), running_entry(issue.clone(), None));
        }

        assert_eq!(
            orchestrator.try_reserve_issue(&issue, None).await,
            ReservationDecision::Rejected
        );

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.running.remove(&issue.id);
        }

        assert_eq!(
            orchestrator.try_reserve_issue(&issue, None).await,
            ReservationDecision::Rejected
        );
        assert_eq!(
            orchestrator.try_reserve_issue(&issue, Some(2)).await,
            ReservationDecision::Reserved
        );
    }

    #[tokio::test]
    async fn try_reserve_honors_global_limit() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let todo_issue = sample_issue_with_state("Todo");
        let in_progress_issue = Issue {
            id: "issue-3".to_string(),
            identifier: "ABC-3".to_string(),
            state: "In Progress".to_string(),
            ..sample_issue()
        };

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.running.insert(
                todo_issue.id.clone(),
                running_entry(todo_issue.clone(), None),
            );
        }

        assert_eq!(
            orchestrator
                .try_reserve_issue(&in_progress_issue, None)
                .await,
            ReservationDecision::Rejected
        );
    }

    #[tokio::test]
    async fn try_reserve_honors_per_state_limits_without_blocking_other_states() {
        let mut config = test_config();
        config.agent.max_concurrent_agents = 2;
        config.agent.max_concurrent_agents_by_state =
            BTreeMap::from([(String::from("todo"), 1usize)]);
        let orchestrator = Orchestrator::new(config).await.unwrap();
        let todo_issue = sample_issue_with_state("Todo");
        let other_todo = Issue {
            id: "issue-2".to_string(),
            identifier: "ABC-2".to_string(),
            state: "Todo".to_string(),
            ..sample_issue()
        };
        let in_progress_issue = Issue {
            id: "issue-3".to_string(),
            identifier: "ABC-3".to_string(),
            state: "In Progress".to_string(),
            ..sample_issue()
        };

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.running.insert(
                todo_issue.id.clone(),
                running_entry(todo_issue.clone(), None),
            );
        }

        assert_eq!(
            orchestrator.try_reserve_issue(&other_todo, None).await,
            ReservationDecision::Rejected
        );
        assert_eq!(
            orchestrator
                .try_reserve_issue(&in_progress_issue, None)
                .await,
            ReservationDecision::Reserved
        );
    }

    #[tokio::test]
    async fn select_worker_host_prefers_least_loaded_and_retry_affinity() {
        let mut config = test_config();
        config.worker.ssh_hosts = vec!["worker-1".to_string(), "worker-2".to_string()];
        config.worker.max_concurrent_agents_per_host = Some(2);
        let orchestrator = Orchestrator::new(config.clone()).await.unwrap();

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.running.insert(
                "issue-a".to_string(),
                RunningEntry {
                    issue: sample_issue(),
                    worker_host: Some("worker-1".to_string()),
                    retry_attempt: None,
                    started_at: time::OffsetDateTime::now_utc(),
                    started_monotonic: Instant::now(),
                    workspace_path: PathBuf::from("/tmp/ABC-1"),
                    live_session: Arc::new(tokio::sync::Mutex::new(LiveSession::default())),
                    cancellation: CancellationToken::new(),
                    stop_directive: Arc::new(tokio::sync::Mutex::new(None)),
                    worker_handle: tokio::spawn(async {}),
                },
            );
        }

        let state = orchestrator.inner.state.lock().await;
        assert_eq!(
            orchestrator.select_worker_host_locked(&config, &state, None),
            Some(Some("worker-2".to_string()))
        );
        assert_eq!(
            orchestrator.select_worker_host_locked(&config, &state, Some("worker-1")),
            Some(Some("worker-1".to_string()))
        );
    }

    #[tokio::test]
    async fn try_reserve_rejects_when_all_worker_hosts_are_full() {
        let mut config = test_config();
        config.worker.ssh_hosts = vec!["worker-1".to_string()];
        config.worker.max_concurrent_agents_per_host = Some(1);
        let orchestrator = Orchestrator::new(config).await.unwrap();

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.running.insert(
                "issue-a".to_string(),
                RunningEntry {
                    issue: sample_issue(),
                    worker_host: Some("worker-1".to_string()),
                    retry_attempt: None,
                    started_at: time::OffsetDateTime::now_utc(),
                    started_monotonic: Instant::now(),
                    workspace_path: PathBuf::from("/tmp/ABC-1"),
                    live_session: Arc::new(tokio::sync::Mutex::new(LiveSession::default())),
                    cancellation: CancellationToken::new(),
                    stop_directive: Arc::new(tokio::sync::Mutex::new(None)),
                    worker_handle: tokio::spawn(async {}),
                },
            );
        }

        assert_eq!(
            orchestrator
                .try_reserve_issue(&sample_issue_with_state("Todo"), None)
                .await,
            ReservationDecision::Rejected
        );
    }

    #[tokio::test]
    async fn finish_worker_completed_schedules_continuation_retry_and_tracks_usage() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        let entry = running_entry(issue.clone(), None);
        {
            let mut session = entry.live_session.lock().await;
            session.codex_input_tokens = 12;
            session.codex_output_tokens = 8;
            session.codex_total_tokens = 20;
        }

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(issue.id.clone(), entry);
        }

        orchestrator
            .finish_worker(
                issue.id.clone(),
                issue.identifier.clone(),
                Ok(WorkerOutcome::Completed),
            )
            .await;

        let state = orchestrator.inner.state.lock().await;
        let retry = state.retry_attempts.get(&issue.id).unwrap();
        assert!(state.claimed.contains(&issue.id));
        assert_eq!(retry.attempt, 1);
        assert!(retry.error.is_none());
        assert_eq!(state.codex_totals.input_tokens, 12);
        assert_eq!(state.codex_totals.output_tokens, 8);
        assert_eq!(state.codex_totals.total_tokens, 20);
        assert!(state.codex_totals.seconds_running > 0.0);
    }

    #[tokio::test]
    async fn finish_worker_retryable_failure_increments_attempt() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state
                .running
                .insert(issue.id.clone(), running_entry(issue.clone(), Some(2)));
        }

        orchestrator
            .finish_worker(
                issue.id.clone(),
                issue.identifier.clone(),
                Ok(WorkerOutcome::RetryableFailure("boom".to_string())),
            )
            .await;

        let state = orchestrator.inner.state.lock().await;
        let retry = state.retry_attempts.get(&issue.id).unwrap();
        assert!(state.claimed.contains(&issue.id));
        assert_eq!(retry.attempt, 3);
        assert_eq!(retry.error.as_deref(), Some("boom"));
    }

    #[tokio::test]
    async fn retry_dispatch_releases_claim_when_issue_is_no_longer_active() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        *orchestrator.inner.tracker.lock().await = Arc::new(MissingIssueTracker);

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert("issue-1".to_string());
        }

        orchestrator
            .try_dispatch_retry(RetryEntry {
                issue_id: "issue-1".to_string(),
                identifier: "ABC-1".to_string(),
                worker_host: None,
                attempt: 1,
                due_at: Instant::now(),
                error: None,
            })
            .await;

        let state = orchestrator.inner.state.lock().await;
        assert!(!state.claimed.contains("issue-1"));
        assert!(!state.retry_attempts.contains_key("issue-1"));
        assert!(!state.running.contains_key("issue-1"));
    }

    #[tokio::test]
    async fn finish_worker_cancelled_cleanup_true_removes_workspace_and_releases_claim() {
        let mut config = test_config();
        let temp = tempfile::tempdir().unwrap();
        config.workspace.root = temp.path().join("workspaces");
        let orchestrator = Orchestrator::new(config).await.unwrap();
        let issue = sample_issue_with_state("Done");
        let workspace_path = temp.path().join("workspaces").join("ABC-1");
        std::fs::create_dir_all(&workspace_path).unwrap();

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state
                .running
                .insert(issue.id.clone(), running_entry(issue.clone(), None));
        }

        orchestrator
            .finish_worker(
                issue.id.clone(),
                issue.identifier.clone(),
                Ok(WorkerOutcome::Cancelled {
                    cleanup_workspace: true,
                    reason: "Terminal:cancelled_by_reconciliation".to_string(),
                }),
            )
            .await;

        let state = orchestrator.inner.state.lock().await;
        assert!(!state.claimed.contains(&issue.id));
        assert!(!state.running.contains_key(&issue.id));
        assert!(!workspace_path.exists());
    }

    #[tokio::test]
    async fn reconcile_missing_issue_releases_claim() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        *orchestrator.inner.tracker.lock().await = Arc::new(MissingIssueTracker);

        let issue = sample_issue();
        let cancellation = CancellationToken::new();
        let child_cancellation = cancellation.clone();
        let worker_handle = tokio::spawn(async move {
            child_cancellation.cancelled().await;
        });

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(
                issue.id.clone(),
                RunningEntry {
                    issue: issue.clone(),
                    worker_host: None,
                    retry_attempt: None,
                    started_at: time::OffsetDateTime::now_utc(),
                    started_monotonic: Instant::now(),
                    workspace_path: PathBuf::from("/tmp/ABC-1"),
                    live_session: Arc::new(tokio::sync::Mutex::new(LiveSession::default())),
                    cancellation: cancellation.clone(),
                    stop_directive: Arc::new(tokio::sync::Mutex::new(None)),
                    worker_handle,
                },
            );
        }

        orchestrator.reconcile_running().await;
        assert!(cancellation.is_cancelled());

        orchestrator
            .finish_worker(
                issue.id.clone(),
                issue.identifier.clone(),
                Ok(WorkerOutcome::Cancelled {
                    cleanup_workspace: false,
                    reason: "Inactive:cancelled_by_reconciliation".to_string(),
                }),
            )
            .await;

        let state = orchestrator.inner.state.lock().await;
        assert!(!state.claimed.contains(&issue.id));
        assert!(!state.running.contains_key(&issue.id));
    }

    #[tokio::test]
    async fn reconcile_terminal_issue_cancels_with_cleanup() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        let entry = running_entry(issue.clone(), None);
        let cancellation = entry.cancellation.clone();
        let stop_directive = entry.stop_directive.clone();
        *orchestrator.inner.tracker.lock().await = Arc::new(StateTracker {
            issue: sample_issue_with_state("Done"),
        });

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(issue.id.clone(), entry);
        }

        orchestrator.reconcile_running().await;

        let directive = stop_directive.lock().await.clone().unwrap();
        assert!(cancellation.is_cancelled());
        assert!(directive.cleanup_workspace);
        assert!(matches!(directive.reason, StopReason::Terminal));
    }

    #[tokio::test]
    async fn reconcile_inactive_issue_cancels_without_cleanup() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        let entry = running_entry(issue.clone(), None);
        let cancellation = entry.cancellation.clone();
        let stop_directive = entry.stop_directive.clone();
        *orchestrator.inner.tracker.lock().await = Arc::new(StateTracker {
            issue: sample_issue_with_state("Blocked"),
        });

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(issue.id.clone(), entry);
        }

        orchestrator.reconcile_running().await;

        let directive = stop_directive.lock().await.clone().unwrap();
        assert!(cancellation.is_cancelled());
        assert!(!directive.cleanup_workspace);
        assert!(matches!(directive.reason, StopReason::Inactive));
    }

    #[tokio::test]
    async fn reconcile_reassigned_issue_cancels_with_cleanup() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        let entry = running_entry(issue.clone(), None);
        let cancellation = entry.cancellation.clone();
        let stop_directive = entry.stop_directive.clone();
        let mut reassigned = sample_issue_with_state("In Progress");
        reassigned.assigned_to_worker = false;
        *orchestrator.inner.tracker.lock().await = Arc::new(StateTracker { issue: reassigned });

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(issue.id.clone(), entry);
        }

        orchestrator.reconcile_running().await;

        let directive = stop_directive.lock().await.clone().unwrap();
        assert!(cancellation.is_cancelled());
        assert!(directive.cleanup_workspace);
        assert!(matches!(directive.reason, StopReason::Inactive));
    }

    #[tokio::test]
    async fn reconcile_refresh_failure_keeps_running_worker_alive() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        let entry = running_entry(issue.clone(), None);
        let cancellation = entry.cancellation.clone();
        let stop_directive = entry.stop_directive.clone();
        *orchestrator.inner.tracker.lock().await = Arc::new(ErrorTracker);

        {
            let mut state = orchestrator.inner.state.lock().await;
            state.claimed.insert(issue.id.clone());
            state.running.insert(issue.id.clone(), entry);
        }

        orchestrator.reconcile_running().await;

        assert!(!cancellation.is_cancelled());
        assert!(stop_directive.lock().await.is_none());
        let state = orchestrator.inner.state.lock().await;
        assert!(state.running.contains_key(&issue.id));
    }

    #[tokio::test]
    async fn reconcile_active_issue_updates_running_state() {
        let orchestrator = Orchestrator::new(test_config()).await.unwrap();
        let issue = sample_issue();
        *orchestrator.inner.tracker.lock().await = Arc::new(StateTracker {
            issue: sample_issue_with_state("In Progress"),
        });

        {
            let mut state = orchestrator.inner.state.lock().await;
            state
                .running
                .insert(issue.id.clone(), running_entry(issue.clone(), None));
        }

        orchestrator.reconcile_running().await;

        let state = orchestrator.inner.state.lock().await;
        assert_eq!(
            state.running.get(&issue.id).unwrap().issue.state,
            "In Progress"
        );
    }
}
