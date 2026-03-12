use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{Json, Router, extract::State, routing::post};
use concerto::{
    agent::AgentRunner,
    config::{
        AgentConfig, CodexConfig, HooksConfig, PollingConfig, ServiceConfig, TrackerConfig,
        WorkspaceConfig,
    },
    domain::Issue,
    error::AppResult,
    tracker::{LinearTrackerClient, TrackerClient},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Mutex};

struct SequencedTracker {
    issue: Issue,
    states: Vec<String>,
    calls: AtomicUsize,
}

#[async_trait]
impl TrackerClient for SequencedTracker {
    async fn fetch_candidate_issues(&self) -> AppResult<Vec<Issue>> {
        Ok(vec![self.issue.clone()])
    }

    async fn fetch_issues_by_states(&self, _state_names: &[String]) -> AppResult<Vec<Issue>> {
        Ok(vec![self.issue.clone()])
    }

    async fn fetch_issue_states_by_ids(&self, _issue_ids: &[String]) -> AppResult<Vec<Issue>> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let state = self.states.get(index).cloned().unwrap_or_else(|| {
            self.states
                .last()
                .cloned()
                .unwrap_or_else(|| "Done".to_string())
        });
        let mut issue = self.issue.clone();
        issue.state = state;
        Ok(vec![issue])
    }
}

#[tokio::test]
async fn agent_runner_handles_approval_and_continuation() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let issue = sample_issue("Todo");
    let tracker = Arc::new(SequencedTracker {
        issue: issue.clone(),
        states: vec!["Todo".to_string(), "Done".to_string()],
        calls: AtomicUsize::new(0),
    });

    let config = Arc::new(service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "approval_then_complete"),
        temp.path(),
    ));
    let runner = AgentRunner::new(tracker);
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));
    let cancellation = tokio_util::sync::CancellationToken::new();

    runner
        .run_attempt(
            config,
            issue,
            None,
            &workspace,
            session.clone(),
            cancellation,
        )
        .await
        .unwrap();

    let log = std::fs::read_to_string(log_path).unwrap();
    let pwd = std::fs::read_to_string(pwd_path).unwrap();
    assert_eq!(
        Path::new(pwd.trim()).canonicalize().unwrap(),
        workspace.canonicalize().unwrap()
    );
    assert!(log.contains("\"method\":\"initialize\""));
    assert!(log.contains("\"method\":\"thread/start\""));
    assert_eq!(log.matches("\"method\":\"turn/start\"").count(), 2);
    assert!(log.contains("\"approved\":true"));

    let session = session.lock().await.clone();
    assert_eq!(session.turn_count, 2);
    assert_eq!(session.session_id.as_deref(), Some("thread-1-turn-2"));
    assert_eq!(session.codex_total_tokens, 30);
}

#[tokio::test]
async fn agent_runner_fails_fast_on_user_input_request() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let issue = sample_issue("Todo");
    let tracker = Arc::new(SequencedTracker {
        issue: issue.clone(),
        states: vec!["Todo".to_string()],
        calls: AtomicUsize::new(0),
    });

    let config = Arc::new(service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "input_required"),
        temp.path(),
    ));
    let runner = AgentRunner::new(tracker);
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));
    let cancellation = tokio_util::sync::CancellationToken::new();

    let error = runner
        .run_attempt(config, issue, None, &workspace, session, cancellation)
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        concerto::error::AppError::TurnInputRequired
    ));
}

#[derive(Clone)]
struct LinearState {
    requests: Arc<Mutex<Vec<Value>>>,
}

#[tokio::test]
async fn linear_tracker_fetch_candidate_issues_paginates() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_handler))
        .with_state(LinearState {
            requests: requests.clone(),
        });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = LinearTrackerClient::new(TrackerConfig {
        kind: "linear".to_string(),
        endpoint: format!("http://{addr}/"),
        api_key: Some("token".to_string()),
        project_slug: Some("demo".to_string()),
        active_states: vec!["Todo".to_string(), "In Progress".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let issues = client.fetch_candidate_issues().await.unwrap();
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].identifier, "ABC-1");
    assert_eq!(issues[1].identifier, "ABC-2");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["variables"]["after"], Value::Null);
    assert_eq!(requests[1]["variables"]["after"], json!("cursor-1"));
}

async fn linear_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload.clone());
    let after = payload
        .get("variables")
        .and_then(|value| value.get("after"))
        .cloned()
        .unwrap_or(Value::Null);

    let body = if after.is_null() {
        json!({
            "data": {
                "issues": {
                    "nodes": [linear_issue("1", "ABC-1", "Todo")],
                    "pageInfo": { "hasNextPage": true, "endCursor": "cursor-1" }
                }
            }
        })
    } else {
        json!({
            "data": {
                "issues": {
                    "nodes": [linear_issue("2", "ABC-2", "In Progress")],
                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                }
            }
        })
    };

    Json(body)
}

fn linear_issue(id: &str, identifier: &str, state: &str) -> Value {
    json!({
        "id": id,
        "identifier": identifier,
        "title": format!("Issue {identifier}"),
        "description": "body",
        "priority": 1,
        "url": "https://linear.app/demo",
        "branchName": null,
        "createdAt": "2026-03-10T00:00:00Z",
        "updatedAt": "2026-03-10T00:00:00Z",
        "state": { "name": state },
        "labels": { "nodes": [] },
        "inverseRelations": { "nodes": [] }
    })
}

fn sample_issue(state: &str) -> Issue {
    Issue {
        id: "issue-1".to_string(),
        identifier: "ABC-1".to_string(),
        title: "Test issue".to_string(),
        description: Some("body".to_string()),
        priority: Some(1),
        state: state.to_string(),
        branch_name: None,
        url: None,
        labels: Vec::new(),
        blocked_by: Vec::new(),
        created_at: None,
        updated_at: None,
    }
}

fn service_config(command: String, temp_root: &Path) -> ServiceConfig {
    ServiceConfig {
        workflow_path: PathBuf::from("WORKFLOW.md"),
        tracker: TrackerConfig {
            kind: "linear".to_string(),
            endpoint: "http://localhost".to_string(),
            api_key: Some("token".to_string()),
            project_slug: Some("demo".to_string()),
            active_states: vec!["Todo".to_string(), "In Progress".to_string()],
            terminal_states: vec!["Done".to_string()],
        },
        polling: PollingConfig {
            interval: Duration::from_secs(1),
        },
        workspace: WorkspaceConfig {
            root: temp_root.join("workspaces"),
        },
        hooks: HooksConfig {
            after_create: None,
            before_run: None,
            after_run: None,
            before_remove: None,
            timeout: Duration::from_secs(1),
        },
        agent: AgentConfig {
            max_concurrent_agents: 1,
            max_retry_backoff: Duration::from_secs(30),
            max_turns: 2,
            max_concurrent_agents_by_state: Default::default(),
        },
        codex: CodexConfig {
            command,
            approval_policy: Some("never".to_string()),
            thread_sandbox: Some("danger-full-access".to_string()),
            turn_sandbox_policy: Some("danger-full-access".to_string()),
            turn_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_secs(2),
            stall_timeout: 1_000,
        },
        prompt_template: "Work on {{ issue.identifier }}".to_string(),
    }
}

fn fake_codex_command(script_path: &Path, log_path: &Path, pwd_path: &Path, mode: &str) -> String {
    format!(
        "FAKE_CODEX_LOG={} FAKE_CODEX_PWD={} FAKE_CODEX_MODE={} {}",
        shell_escape_path(log_path),
        shell_escape_path(pwd_path),
        shell_escape_value(mode),
        shell_escape_path(script_path),
    )
}

fn shell_escape_path(path: &Path) -> String {
    shell_escape_value(&path.display().to_string())
}

fn shell_escape_value(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn write_fake_codex_script(dir: &Path) -> std::io::Result<PathBuf> {
    let script_path = dir.join("fake_codex.sh");
    let script = r#"#!/bin/sh
set -eu
turn_count=0
: "${FAKE_CODEX_LOG:?}"
: "${FAKE_CODEX_PWD:?}"
: "${FAKE_CODEX_MODE:?}"
pwd > "$FAKE_CODEX_PWD"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$FAKE_CODEX_LOG"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"serverInfo":{"name":"fake"}}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"thread-1"}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      turn_count=$((turn_count + 1))
      printf '{"id":%s,"result":{"turn":{"id":"turn-%s"}}}\n' "$id" "$turn_count"
      case "$FAKE_CODEX_MODE" in
        approval_then_complete)
          printf '{"method":"item/tool/requestApproval","id":"approval-1","params":{"id":"approval-1"}}\n'
          IFS= read -r approval_line
          printf '%s\n' "$approval_line" >> "$FAKE_CODEX_LOG"
          input_tokens=$((turn_count * 10))
          output_tokens=$((turn_count * 5))
          total_tokens=$((input_tokens + output_tokens))
          printf '{"method":"thread/tokenUsage/updated","params":{"usage":{"input_tokens":%s,"output_tokens":%s,"total_tokens":%s}}}\n' "$input_tokens" "$output_tokens" "$total_tokens"
          printf '{"method":"turn/completed","params":{"message":"done"}}\n'
          ;;
        input_required)
          printf '{"method":"item/tool/requestUserInput","params":{}}\n'
          ;;
      esac
      ;;
  esac
done
"#;
    std::fs::write(&script_path, script)?;
    let mut perms = std::fs::metadata(&script_path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms)?;
    }
    Ok(script_path)
}
