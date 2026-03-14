use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::{
    domain::WorkflowDefinition,
    error::{AppError, AppResult},
};

const DEFAULT_LINEAR_ENDPOINT: &str = "https://api.linear.app/graphql";
const DEFAULT_POLL_INTERVAL_MS: u64 = 30_000;
const DEFAULT_HOOK_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MAX_CONCURRENT_AGENTS: usize = 10;
const DEFAULT_MAX_RETRY_BACKOFF_MS: u64 = 300_000;
const DEFAULT_MAX_TURNS: u32 = 20;
const DEFAULT_TURN_TIMEOUT_MS: u64 = 3_600_000;
const DEFAULT_READ_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_STALL_TIMEOUT_MS: i64 = 300_000;

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub workflow_path: PathBuf,
    pub tracker: TrackerConfig,
    pub polling: PollingConfig,
    pub server: ServerConfig,
    pub workspace: WorkspaceConfig,
    pub hooks: HooksConfig,
    pub agent: AgentConfig,
    pub codex: CodexConfig,
    pub prompt_template: String,
}

impl ServiceConfig {
    pub fn from_workflow(workflow_path: PathBuf, workflow: WorkflowDefinition) -> AppResult<Self> {
        let raw: RawWorkflowConfig =
            serde_yaml::from_value(serde_yaml::Value::Mapping(workflow.raw_config.clone()))?;

        let tracker = TrackerConfig {
            kind: raw
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.kind.clone())
                .unwrap_or_default(),
            endpoint: raw
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.endpoint.clone())
                .unwrap_or_else(|| DEFAULT_LINEAR_ENDPOINT.to_string()),
            api_key: resolve_secret(
                raw.tracker
                    .as_ref()
                    .and_then(|tracker| tracker.api_key.clone()),
                Some("LINEAR_API_KEY"),
            ),
            project_slug: raw
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.project_slug.clone()),
            active_states: raw
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.active_states.clone())
                .unwrap_or_else(|| {
                    vec![
                        "Todo".to_string(),
                        "In Progress".to_string(),
                        "Merging".to_string(),
                        "Rework".to_string(),
                    ]
                }),
            terminal_states: raw
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.terminal_states.clone())
                .unwrap_or_else(|| {
                    vec![
                        "Closed".to_string(),
                        "Cancelled".to_string(),
                        "Canceled".to_string(),
                        "Duplicate".to_string(),
                        "Done".to_string(),
                    ]
                }),
        };

        let polling = PollingConfig {
            interval: Duration::from_millis(parse_u64(
                raw.polling.and_then(|polling| polling.interval_ms),
                DEFAULT_POLL_INTERVAL_MS,
            )),
        };

        let server = ServerConfig {
            host: raw
                .server
                .as_ref()
                .and_then(|server| server.host.clone())
                .filter(|host| !host.trim().is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_string()),
            port: raw.server.and_then(|server| server.port),
        };

        let workspace_root = raw
            .workspace
            .and_then(|workspace| workspace.root)
            .map(resolve_path_like)
            .transpose()?
            .unwrap_or_else(default_workspace_root);

        let hooks = HooksConfig {
            after_create: raw
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.after_create.clone()),
            before_run: raw
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.before_run.clone()),
            after_run: raw.hooks.as_ref().and_then(|hooks| hooks.after_run.clone()),
            before_remove: raw
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.before_remove.clone()),
            timeout: Duration::from_millis(validate_positive_u64(
                raw.hooks.and_then(|hooks| hooks.timeout_ms),
                DEFAULT_HOOK_TIMEOUT_MS,
            )),
        };

        let raw_agent = raw.agent.as_ref();
        let agent = AgentConfig {
            max_concurrent_agents: parse_u64(
                raw_agent.and_then(|agent| agent.max_concurrent_agents.clone()),
                DEFAULT_MAX_CONCURRENT_AGENTS as u64,
            ) as usize,
            max_retry_backoff: Duration::from_millis(parse_u64(
                raw_agent.and_then(|agent| agent.max_retry_backoff_ms.clone()),
                DEFAULT_MAX_RETRY_BACKOFF_MS,
            )),
            max_turns: parse_u32(
                raw_agent.and_then(|agent| agent.max_turns),
                DEFAULT_MAX_TURNS,
            ),
            max_concurrent_agents_by_state: raw_agent
                .and_then(|agent| agent.max_concurrent_agents_by_state.clone())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(state, value)| {
                    let parsed = parse_u64(Some(value), 0);
                    (parsed > 0).then_some((state.to_ascii_lowercase(), parsed as usize))
                })
                .collect(),
        };

        let codex = CodexConfig {
            command: raw
                .codex
                .as_ref()
                .and_then(|codex| codex.command.clone())
                .unwrap_or_else(|| "codex app-server".to_string()),
            approval_policy: raw
                .codex
                .as_ref()
                .and_then(|codex| codex.approval_policy.clone()),
            thread_sandbox: raw
                .codex
                .as_ref()
                .and_then(|codex| codex.thread_sandbox.clone()),
            turn_sandbox_policy: raw
                .codex
                .as_ref()
                .and_then(|codex| codex.turn_sandbox_policy.clone()),
            turn_timeout: Duration::from_millis(parse_u64(
                raw.codex
                    .as_ref()
                    .and_then(|codex| codex.turn_timeout_ms.map(NumericValue::Int)),
                DEFAULT_TURN_TIMEOUT_MS,
            )),
            read_timeout: Duration::from_millis(parse_u64(
                raw.codex
                    .as_ref()
                    .and_then(|codex| codex.read_timeout_ms.map(NumericValue::Int)),
                DEFAULT_READ_TIMEOUT_MS,
            )),
            stall_timeout: parse_i64(
                raw.codex.and_then(|codex| codex.stall_timeout_ms),
                DEFAULT_STALL_TIMEOUT_MS,
            ),
        };

        Ok(Self {
            workflow_path,
            tracker,
            polling,
            server,
            workspace: WorkspaceConfig {
                root: workspace_root,
            },
            hooks,
            agent,
            codex,
            prompt_template: workflow.prompt_template,
        })
    }

    pub fn validate_dispatch(&self) -> AppResult<()> {
        if self.tracker.kind.trim().is_empty() {
            return Err(AppError::UnsupportedTrackerKind(String::new()));
        }

        if self.tracker.kind != "linear" {
            return Err(AppError::UnsupportedTrackerKind(self.tracker.kind.clone()));
        }

        if self
            .tracker
            .api_key
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(AppError::MissingTrackerApiKey);
        }

        if self
            .tracker
            .project_slug
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(AppError::MissingTrackerProjectSlug);
        }

        if self.codex.command.trim().is_empty() {
            return Err(AppError::Config(
                "codex.command must be non-empty".to_string(),
            ));
        }

        Ok(())
    }

    pub fn active_states_normalized(&self) -> BTreeSet<String> {
        self.tracker
            .active_states
            .iter()
            .map(|state| state.to_ascii_lowercase())
            .collect()
    }

    pub fn terminal_states_normalized(&self) -> BTreeSet<String> {
        self.tracker
            .terminal_states
            .iter()
            .map(|state| state.to_ascii_lowercase())
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct TrackerConfig {
    pub kind: String,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub project_slug: Option<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PollingConfig {
    pub interval: Duration,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct HooksConfig {
    pub after_create: Option<String>,
    pub before_run: Option<String>,
    pub after_run: Option<String>,
    pub before_remove: Option<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_concurrent_agents: usize,
    pub max_retry_backoff: Duration,
    pub max_turns: u32,
    pub max_concurrent_agents_by_state: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub command: String,
    pub approval_policy: Option<String>,
    pub thread_sandbox: Option<String>,
    pub turn_sandbox_policy: Option<String>,
    pub turn_timeout: Duration,
    pub read_timeout: Duration,
    pub stall_timeout: i64,
}

#[derive(Debug, Deserialize)]
struct RawWorkflowConfig {
    #[serde(default)]
    tracker: Option<RawTrackerConfig>,
    #[serde(default)]
    polling: Option<RawPollingConfig>,
    #[serde(default)]
    server: Option<RawServerConfig>,
    #[serde(default)]
    workspace: Option<RawWorkspaceConfig>,
    #[serde(default)]
    hooks: Option<RawHooksConfig>,
    #[serde(default)]
    agent: Option<RawAgentConfig>,
    #[serde(default)]
    codex: Option<RawCodexConfig>,
}

#[derive(Debug, Deserialize)]
struct RawTrackerConfig {
    kind: Option<String>,
    endpoint: Option<String>,
    api_key: Option<String>,
    project_slug: Option<String>,
    active_states: Option<Vec<String>>,
    terminal_states: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct RawPollingConfig {
    interval_ms: Option<NumericValue>,
}

#[derive(Debug, Deserialize)]
struct RawServerConfig {
    host: Option<String>,
    port: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct RawWorkspaceConfig {
    root: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawHooksConfig {
    after_create: Option<String>,
    before_run: Option<String>,
    after_run: Option<String>,
    before_remove: Option<String>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawAgentConfig {
    max_concurrent_agents: Option<NumericValue>,
    max_retry_backoff_ms: Option<NumericValue>,
    max_turns: Option<u32>,
    #[serde(default)]
    max_concurrent_agents_by_state: Option<BTreeMap<String, NumericValue>>,
}

#[derive(Debug, Deserialize)]
struct RawCodexConfig {
    command: Option<String>,
    approval_policy: Option<String>,
    thread_sandbox: Option<String>,
    turn_sandbox_policy: Option<String>,
    turn_timeout_ms: Option<u64>,
    read_timeout_ms: Option<u64>,
    stall_timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum NumericValue {
    Int(u64),
    String(String),
}

fn parse_u64(value: Option<NumericValue>, default: u64) -> u64 {
    match value {
        Some(NumericValue::Int(value)) => value,
        Some(NumericValue::String(value)) => value.parse::<u64>().unwrap_or(default),
        None => default,
    }
}

fn parse_u32(value: Option<u32>, default: u32) -> u32 {
    value.unwrap_or(default)
}

fn parse_i64(value: Option<i64>, default: i64) -> i64 {
    value.unwrap_or(default)
}

fn validate_positive_u64(value: Option<u64>, default: u64) -> u64 {
    match value {
        Some(value) if value > 0 => value,
        _ => default,
    }
}

fn resolve_secret(value: Option<String>, canonical_env: Option<&str>) -> Option<String> {
    match value {
        Some(value) if value.starts_with('$') => env::var(value.trim_start_matches('$')).ok(),
        Some(value) if !value.trim().is_empty() => Some(value),
        _ => canonical_env.and_then(|name| env::var(name).ok()),
    }
    .filter(|value| !value.trim().is_empty())
}

fn resolve_path_like(value: String) -> AppResult<PathBuf> {
    let expanded_env = if value.starts_with('$') {
        env::var(value.trim_start_matches('$'))
            .map_err(|_| AppError::Config(format!("environment variable not found: {value}")))?
    } else {
        value
    };

    if let Some(home_relative) = expanded_env.strip_prefix("~/") {
        let home = env::var("HOME")
            .map_err(|_| AppError::Config("HOME is required for ~ expansion".to_string()))?;
        return Ok(Path::new(&home).join(home_relative));
    }

    Ok(PathBuf::from(expanded_env))
}

fn default_workspace_root() -> PathBuf {
    env::temp_dir().join("concerto_workspaces")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow_with_yaml(yaml: &str) -> WorkflowDefinition {
        WorkflowDefinition {
            raw_config: serde_yaml::from_str(yaml).unwrap(),
            prompt_template: "Hello {{ issue.identifier }}".to_string(),
        }
    }

    #[test]
    fn applies_defaults() {
        let config =
            ServiceConfig::from_workflow(PathBuf::from("WORKFLOW.md"), workflow_with_yaml("{}"))
                .unwrap();

        assert_eq!(config.polling.interval, Duration::from_millis(30_000));
        assert_eq!(config.agent.max_turns, 20);
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, None);
        assert_eq!(
            config.workspace.root,
            env::temp_dir().join("concerto_workspaces")
        );
    }

    #[test]
    fn parses_server_config() {
        let config = ServiceConfig::from_workflow(
            PathBuf::from("WORKFLOW.md"),
            workflow_with_yaml("server:\n  host: 0.0.0.0\n  port: 4000\n"),
        )
        .unwrap();

        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, Some(4000));
    }

    #[test]
    fn resolves_env_secret() {
        unsafe {
            env::set_var("LINEAR_API_KEY", "token-123");
        }
        let config = ServiceConfig::from_workflow(
            PathBuf::from("WORKFLOW.md"),
            workflow_with_yaml("tracker:\n  kind: linear\n  project_slug: demo\n"),
        )
        .unwrap();

        assert_eq!(config.tracker.api_key.as_deref(), Some("token-123"));
    }

    #[test]
    fn rejects_missing_project_slug() {
        unsafe {
            env::set_var("LINEAR_API_KEY", "token-123");
        }
        let config = ServiceConfig::from_workflow(
            PathBuf::from("WORKFLOW.md"),
            workflow_with_yaml("tracker:\n  kind: linear\n"),
        )
        .unwrap();

        assert!(matches!(
            config.validate_dispatch(),
            Err(AppError::MissingTrackerProjectSlug)
        ));
    }
}
