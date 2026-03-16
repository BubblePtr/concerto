use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockerRef {
    pub id: Option<String>,
    pub identifier: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub priority: Option<i64>,
    pub state: String,
    pub assignee_id: Option<String>,
    pub assigned_to_worker: bool,
    pub branch_name: Option<String>,
    pub url: Option<String>,
    pub labels: Vec<String>,
    pub blocked_by: Vec<BlockerRef>,
    pub created_at: Option<OffsetDateTime>,
    pub updated_at: Option<OffsetDateTime>,
}

impl Issue {
    pub fn normalized_state(&self) -> String {
        self.state.to_ascii_lowercase()
    }
}

#[derive(Debug, Clone)]
pub struct WorkflowDefinition {
    pub raw_config: serde_yaml::Mapping,
    pub prompt_template: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: PathBuf,
    pub workspace_key: String,
    pub created_now: bool,
}

#[derive(Debug, Clone)]
pub struct RunAttempt {
    pub issue_id: String,
    pub issue_identifier: String,
    pub attempt: Option<u32>,
    pub workspace_path: PathBuf,
    pub started_at: OffsetDateTime,
    pub status: AttemptStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptStatus {
    PreparingWorkspace,
    BuildingPrompt,
    LaunchingAgentProcess,
    InitializingSession,
    StreamingTurn,
    Finishing,
    Succeeded,
    Failed,
    TimedOut,
    Stalled,
    CanceledByReconciliation,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LiveSession {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub codex_app_server_pid: Option<u32>,
    pub last_codex_event: Option<String>,
    pub last_codex_timestamp: Option<OffsetDateTime>,
    pub last_codex_message: Option<String>,
    pub recent_events: VecDeque<RecentEvent>,
    pub last_rate_limits: Option<Value>,
    pub codex_input_tokens: u64,
    pub codex_output_tokens: u64,
    pub codex_total_tokens: u64,
    pub last_reported_input_tokens: u64,
    pub last_reported_output_tokens: u64,
    pub last_reported_total_tokens: u64,
    pub turn_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecentEvent {
    pub at: OffsetDateTime,
    pub event: String,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RetryEntry {
    pub issue_id: String,
    pub identifier: String,
    pub worker_host: Option<String>,
    pub attempt: u32,
    pub due_at: Instant,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeSnapshot {
    pub generated_at: OffsetDateTime,
    pub counts: RuntimeCounts,
    pub running: Vec<RunningSnapshot>,
    pub retrying: Vec<RetrySnapshot>,
    pub codex_totals: TokenUsageWithRuntime,
    pub rate_limits: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RuntimeCounts {
    pub running: usize,
    pub retrying: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunningSnapshot {
    pub issue_id: String,
    pub issue_identifier: String,
    pub state: String,
    pub worker_host: Option<String>,
    pub session_id: Option<String>,
    pub turn_count: u32,
    pub last_event: Option<String>,
    pub last_message: Option<String>,
    pub started_at: OffsetDateTime,
    pub last_event_at: Option<OffsetDateTime>,
    pub tokens: TokenUsage,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetrySnapshot {
    pub issue_id: String,
    pub issue_identifier: String,
    pub worker_host: Option<String>,
    pub attempt: u32,
    pub due_at: OffsetDateTime,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct TokenUsageWithRuntime {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub seconds_running: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IssueSnapshot {
    pub issue_identifier: String,
    pub issue_id: String,
    pub status: String,
    pub worker_host: Option<String>,
    pub workspace: WorkspaceSnapshot,
    pub attempts: AttemptSnapshot,
    pub running: Option<IssueRunningSnapshot>,
    pub retry: Option<IssueRetrySnapshot>,
    pub recent_events: Vec<RecentEvent>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceSnapshot {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptSnapshot {
    pub restart_count: u32,
    pub current_retry_attempt: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IssueRunningSnapshot {
    pub worker_host: Option<String>,
    pub session_id: Option<String>,
    pub turn_count: u32,
    pub state: String,
    pub started_at: OffsetDateTime,
    pub last_event: Option<String>,
    pub last_message: Option<String>,
    pub last_event_at: Option<OffsetDateTime>,
    pub tokens: TokenUsage,
}

#[derive(Debug, Clone, Serialize)]
pub struct IssueRetrySnapshot {
    pub worker_host: Option<String>,
    pub attempt: u32,
    pub due_at: OffsetDateTime,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefreshRequestResult {
    pub queued: bool,
    pub coalesced: bool,
    pub requested_at: OffsetDateTime,
}

#[derive(Debug)]
pub struct RunningEntry {
    pub issue: Issue,
    pub worker_host: Option<String>,
    pub retry_attempt: Option<u32>,
    pub started_at: OffsetDateTime,
    pub started_monotonic: Instant,
    pub workspace_path: PathBuf,
    pub live_session: Arc<Mutex<LiveSession>>,
    pub cancellation: CancellationToken,
    pub stop_directive: Arc<Mutex<Option<StopDirective>>>,
    pub worker_handle: JoinHandle<()>,
}

#[derive(Debug, Clone)]
pub struct StopDirective {
    pub cleanup_workspace: bool,
    pub reason: StopReason,
}

#[derive(Debug, Clone)]
pub enum StopReason {
    Terminal,
    Inactive,
    Stalled,
}

#[derive(Debug, Default)]
pub struct RuntimeState {
    pub poll_interval: Duration,
    pub max_concurrent_agents: usize,
    pub running: HashMap<String, RunningEntry>,
    pub claimed: BTreeSet<String>,
    pub retry_attempts: HashMap<String, RetryEntry>,
    pub completed: BTreeSet<String>,
    pub codex_totals: TokenUsageWithRuntime,
    pub codex_rate_limits: Option<Value>,
    pub last_errors: BTreeMap<String, String>,
    pub refresh_pending: bool,
}
