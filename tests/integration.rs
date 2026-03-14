mod common;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicUsize},
    time::Duration,
};

use axum::{Json, Router, extract::State, routing::post};
use common::{SequencedTracker, sample_issue};
use concerto::{
    agent::AgentRunner,
    config::{
        AgentConfig, CodexConfig, HooksConfig, PollingConfig, ServiceConfig, TrackerConfig,
        WorkspaceConfig,
    },
    tracker::{LinearTrackerClient, TrackerClient},
    workflow::{load_workflow, render_prompt},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Mutex};

#[derive(Clone)]
struct GraphqlTracker {
    response: Value,
}

#[async_trait::async_trait]
impl TrackerClient for GraphqlTracker {
    async fn fetch_candidate_issues(
        &self,
    ) -> concerto::error::AppResult<Vec<concerto::domain::Issue>> {
        Ok(Vec::new())
    }

    async fn fetch_issues_by_states(
        &self,
        _state_names: &[String],
    ) -> concerto::error::AppResult<Vec<concerto::domain::Issue>> {
        Ok(Vec::new())
    }

    async fn fetch_issue_states_by_ids(
        &self,
        _issue_ids: &[String],
    ) -> concerto::error::AppResult<Vec<concerto::domain::Issue>> {
        Ok(Vec::new())
    }

    async fn graphql(&self, _query: &str, _variables: Value) -> concerto::error::AppResult<Value> {
        Ok(self.response.clone())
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

    let mut config = service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "approval_then_complete"),
        temp.path(),
    );
    config.agent.max_turns = 3;
    let config = Arc::new(config);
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
    assert!(log.contains("\"dynamicTools\":["));
    assert!(log.contains("\"name\":\"linear_graphql\""));
    assert_eq!(log.matches("\"method\":\"turn/start\"").count(), 2);
    assert!(log.contains("\"approved\":true"));

    let session = session.lock().await.clone();
    assert_eq!(session.turn_count, 2);
    assert_eq!(session.session_id.as_deref(), Some("thread-1-turn-2"));
    assert_eq!(session.codex_total_tokens, 30);
}

#[tokio::test]
async fn agent_runner_executes_supported_dynamic_tool_calls() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let config = Arc::new(service_config(
        fake_codex_command(
            &script_path,
            &log_path,
            &pwd_path,
            "tool_call_then_complete",
        ),
        temp.path(),
    ));
    let runner = AgentRunner::new(Arc::new(GraphqlTracker {
        response: json!({"data": {"viewer": {"id": "viewer-1"}}}),
    }));

    runner
        .run_attempt(
            config,
            sample_issue("Todo"),
            None,
            &workspace,
            Arc::new(Mutex::new(concerto::domain::LiveSession::default())),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("\"success\":true"));
    assert!(log.contains("viewer-1"));
}

#[tokio::test]
async fn agent_runner_rejects_unknown_dynamic_tool_without_stalling() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let config = Arc::new(service_config(
        fake_codex_command(
            &script_path,
            &log_path,
            &pwd_path,
            "unsupported_tool_call_then_complete",
        ),
        temp.path(),
    ));
    let runner = AgentRunner::new(Arc::new(GraphqlTracker {
        response: json!({"data": {"viewer": {"id": "viewer-1"}}}),
    }));

    runner
        .run_attempt(
            config,
            sample_issue("Todo"),
            None,
            &workspace,
            Arc::new(Mutex::new(concerto::domain::LiveSession::default())),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("Unsupported dynamic tool"));
    assert!(log.contains("\"success\":false"));
}

#[tokio::test]
async fn agent_runner_auto_approves_command_and_file_change_requests() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    for mode in [
        "command_approval_then_complete",
        "file_change_approval_then_complete",
    ] {
        let log_path = temp.path().join(format!("{mode}.log"));
        let pwd_path = temp.path().join(format!("{mode}.pwd"));
        let script_path = write_fake_codex_script(temp.path()).unwrap();

        let config = Arc::new(service_config(
            fake_codex_command(&script_path, &log_path, &pwd_path, mode),
            temp.path(),
        ));
        let runner = AgentRunner::new(Arc::new(SequencedTracker {
            issue: sample_issue("Todo"),
            states: vec!["Done".to_string()],
            calls: AtomicUsize::new(0),
        }));

        runner
            .run_attempt(
                config,
                sample_issue("Todo"),
                None,
                &workspace,
                Arc::new(Mutex::new(concerto::domain::LiveSession::default())),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

        let log = std::fs::read_to_string(log_path).unwrap();
        assert!(log.contains("\"decision\":\"acceptForSession\""));
    }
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

#[tokio::test]
async fn agent_runner_enforces_total_turn_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let exit_marker = temp.path().join("codex.exit");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let issue = sample_issue("Todo");
    let tracker = Arc::new(SequencedTracker {
        issue: issue.clone(),
        states: vec!["Todo".to_string()],
        calls: AtomicUsize::new(0),
    });

    let mut config = service_config(
        fake_codex_command_with_exit_marker(
            &script_path,
            &log_path,
            &pwd_path,
            "never_complete",
            Some(&exit_marker),
        ),
        temp.path(),
    );
    config.codex.turn_timeout = Duration::from_millis(250);
    let config = Arc::new(config);
    let runner = AgentRunner::new(tracker);
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));
    let cancellation = tokio_util::sync::CancellationToken::new();

    let error = runner
        .run_attempt(config, issue, None, &workspace, session, cancellation)
        .await
        .unwrap_err();

    assert!(
        matches!(error, concerto::error::AppError::TurnTimeout),
        "unexpected error: {error:?}"
    );
    assert!(exit_marker.exists(), "timed out child was not shut down");
}

#[tokio::test]
async fn agent_runner_returns_port_exit_when_codex_exits_early() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let config = Arc::new(service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "exit_on_initialize"),
        temp.path(),
    ));
    let runner = AgentRunner::new(Arc::new(SequencedTracker {
        issue: sample_issue("Todo"),
        states: vec!["Todo".to_string()],
        calls: AtomicUsize::new(0),
    }));
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));

    let error = runner
        .run_attempt(
            config,
            sample_issue("Todo"),
            None,
            &workspace,
            session,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, concerto::error::AppError::PortExit));
}

#[tokio::test]
async fn agent_runner_returns_response_error_for_missing_fields() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let config = Arc::new(service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "missing_thread_id"),
        temp.path(),
    ));
    let runner = AgentRunner::new(Arc::new(SequencedTracker {
        issue: sample_issue("Todo"),
        states: vec!["Todo".to_string()],
        calls: AtomicUsize::new(0),
    }));
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));

    let error = runner
        .run_attempt(
            config,
            sample_issue("Todo"),
            None,
            &workspace,
            session,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, concerto::error::AppError::ResponseError(_)));
}

#[tokio::test]
async fn agent_runner_returns_turn_cancelled_when_cancellation_is_triggered() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let config = Arc::new(service_config(
        fake_codex_command_with_exit_marker(
            &script_path,
            &log_path,
            &pwd_path,
            "never_complete",
            None,
        ),
        temp.path(),
    ));
    let runner = AgentRunner::new(Arc::new(SequencedTracker {
        issue: sample_issue("Todo"),
        states: vec!["Todo".to_string()],
        calls: AtomicUsize::new(0),
    }));
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));
    let cancellation = tokio_util::sync::CancellationToken::new();
    let child_cancellation = cancellation.clone();

    let handle = tokio::spawn(async move {
        runner
            .run_attempt(
                config,
                sample_issue("Todo"),
                None,
                &workspace,
                session,
                child_cancellation,
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    cancellation.cancel();

    let error = handle.await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        concerto::error::AppError::TurnCancelled(message) if message == "cancelled_by_reconciliation"
    ));
}

#[tokio::test]
async fn agent_runner_with_max_turns_one_skips_continuation_state_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let log_path = temp.path().join("codex.log");
    let pwd_path = temp.path().join("codex.pwd");
    let script_path = write_fake_codex_script(temp.path()).unwrap();

    let tracker = Arc::new(SequencedTracker {
        issue: sample_issue("Todo"),
        states: vec!["Todo".to_string(), "Done".to_string()],
        calls: AtomicUsize::new(0),
    });
    let mut config = service_config(
        fake_codex_command(&script_path, &log_path, &pwd_path, "approval_then_complete"),
        temp.path(),
    );
    config.agent.max_turns = 1;

    let runner = AgentRunner::new(tracker.clone());
    let session = Arc::new(Mutex::new(concerto::domain::LiveSession::default()));

    runner
        .run_attempt(
            Arc::new(config),
            sample_issue("Todo"),
            None,
            &workspace,
            session,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(tracker.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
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

#[tokio::test]
async fn linear_tracker_fetch_issue_states_by_ids_batches_large_requests() {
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

    let ids = (0..251)
        .map(|index| format!("issue-{index}"))
        .collect::<Vec<_>>();
    let issues = client.fetch_issue_states_by_ids(&ids).await.unwrap();

    assert_eq!(issues.len(), 251);
    assert_eq!(issues[0].id, "issue-0");
    assert_eq!(issues[250].id, "issue-250");

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["variables"]["ids"].as_array().unwrap().len(),
        250
    );
    assert_eq!(requests[1]["variables"]["ids"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn linear_tracker_returns_graphql_errors() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_errors_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let error = client.fetch_candidate_issues().await.unwrap_err();
    assert!(matches!(
        error,
        concerto::error::AppError::LinearGraphqlErrors(message) if message.contains("boom")
    ));
    assert_eq!(requests.lock().await.len(), 1);
}

#[tokio::test]
async fn linear_tracker_graphql_preserves_top_level_errors_for_tool_calls() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_errors_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let payload = client
        .graphql("query Viewer { viewer { id } }", json!({}))
        .await
        .unwrap();
    assert_eq!(payload["errors"][0]["message"], json!("boom"));
    assert_eq!(requests.lock().await.len(), 1);
}

#[tokio::test]
async fn linear_tracker_create_comment_and_update_issue_state_succeed() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_mutation_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    client.create_comment("issue-1", "hello").await.unwrap();
    client
        .update_issue_state("issue-1", "Human Review")
        .await
        .unwrap();

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]["query"]
            .as_str()
            .unwrap()
            .contains("commentCreate")
    );
    assert_eq!(requests[0]["variables"]["body"], json!("hello"));
    assert!(
        requests[1]["query"]
            .as_str()
            .unwrap()
            .contains("ResolveStateId")
    );
    assert!(
        requests[2]["query"]
            .as_str()
            .unwrap()
            .contains("issueUpdate")
    );
    assert_eq!(
        requests[2]["variables"]["stateId"],
        json!("state-human-review")
    );
}

#[tokio::test]
async fn linear_tracker_update_issue_state_returns_state_not_found() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_missing_state_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let error = client
        .update_issue_state("issue-1", "Human Review")
        .await
        .unwrap_err();
    assert!(matches!(error, concerto::error::AppError::StateNotFound));
    assert_eq!(requests.lock().await.len(), 1);
}

#[tokio::test]
async fn linear_tracker_returns_mutation_failures() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_mutation_failure_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let comment_error = client.create_comment("issue-1", "hello").await.unwrap_err();
    assert!(matches!(
        comment_error,
        concerto::error::AppError::CommentCreateFailed
    ));

    let state_error = client
        .update_issue_state("issue-1", "Human Review")
        .await
        .unwrap_err();
    assert!(matches!(
        state_error,
        concerto::error::AppError::IssueUpdateFailed
    ));
}

#[tokio::test]
async fn linear_tracker_returns_http_status_errors() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_status_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let error = client.fetch_candidate_issues().await.unwrap_err();
    assert!(matches!(
        error,
        concerto::error::AppError::LinearApiStatus(message) if message.contains("500")
    ));
    assert_eq!(requests.lock().await.len(), 1);
}

#[tokio::test]
async fn linear_tracker_empty_issue_state_lookup_short_circuits_without_requests() {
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let issues = client.fetch_issue_states_by_ids(&[]).await.unwrap();
    assert!(issues.is_empty());
    assert!(requests.lock().await.is_empty());
}

#[tokio::test]
async fn linear_tracker_requires_end_cursor_for_pagination() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/", post(linear_missing_cursor_handler))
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
        active_states: vec!["Todo".to_string()],
        terminal_states: vec!["Done".to_string()],
    })
    .unwrap();

    let error = client.fetch_candidate_issues().await.unwrap_err();
    assert!(matches!(
        error,
        concerto::error::AppError::LinearMissingEndCursor
    ));
    assert_eq!(requests.lock().await.len(), 1);
}

#[test]
fn workflow_example_loads_and_renders() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("WORKFLOW.example.md");
    let workflow = load_workflow(&path).unwrap();
    let config = concerto::config::ServiceConfig::from_workflow(path, workflow.clone()).unwrap();
    let rendered = render_prompt(&config.prompt_template, &sample_issue("Todo"), Some(2)).unwrap();

    assert_eq!(config.tracker.kind, "linear");
    assert!(rendered.contains("ABC-1"));
    assert!(rendered.contains("第 2 次"));
}

async fn linear_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload.clone());
    if let Some(ids) = payload
        .get("variables")
        .and_then(|value| value.get("ids"))
        .and_then(Value::as_array)
    {
        let nodes = ids
            .iter()
            .filter_map(Value::as_str)
            .map(|id| linear_issue(id, id, "Todo"))
            .collect::<Vec<_>>();
        return Json(json!({
            "data": {
                "issues": {
                    "nodes": nodes,
                }
            }
        }));
    }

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

async fn linear_errors_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload);
    Json(json!({
        "errors": [{ "message": "boom" }]
    }))
}

async fn linear_missing_cursor_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload);
    Json(json!({
        "data": {
            "issues": {
                "nodes": [linear_issue("1", "ABC-1", "Todo")],
                "pageInfo": { "hasNextPage": true, "endCursor": null }
            }
        }
    }))
}

async fn linear_status_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> impl axum::response::IntoResponse {
    state.requests.lock().await.push(payload);
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "bad gateway" })),
    )
}

async fn linear_mutation_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload.clone());
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if query.contains("commentCreate") {
        return Json(json!({
            "data": { "commentCreate": { "success": true } }
        }));
    }

    if query.contains("ResolveStateId") {
        return Json(json!({
            "data": {
                "issue": {
                    "team": {
                        "states": {
                            "nodes": [{ "id": "state-human-review" }]
                        }
                    }
                }
            }
        }));
    }

    Json(json!({
        "data": { "issueUpdate": { "success": true } }
    }))
}

async fn linear_missing_state_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload);
    Json(json!({
        "data": {
            "issue": {
                "team": {
                    "states": {
                        "nodes": []
                    }
                }
            }
        }
    }))
}

async fn linear_mutation_failure_handler(
    State(state): State<LinearState>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    state.requests.lock().await.push(payload.clone());
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if query.contains("commentCreate") {
        return Json(json!({
            "data": { "commentCreate": { "success": false } }
        }));
    }

    if query.contains("ResolveStateId") {
        return Json(json!({
            "data": {
                "issue": {
                    "team": {
                        "states": {
                            "nodes": [{ "id": "state-human-review" }]
                        }
                    }
                }
            }
        }));
    }

    Json(json!({
        "data": { "issueUpdate": { "success": false } }
    }))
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

fn service_config(command: String, temp_root: &Path) -> ServiceConfig {
    ServiceConfig {
        workflow_path: PathBuf::from("WORKFLOW.md"),
        tracker: TrackerConfig {
            kind: "linear".to_string(),
            endpoint: "http://localhost".to_string(),
            api_key: Some("token".to_string()),
            project_slug: Some("demo".to_string()),
            active_states: vec![
                "Todo".to_string(),
                "In Progress".to_string(),
                "Merging".to_string(),
                "Rework".to_string(),
            ],
            terminal_states: vec!["Done".to_string()],
        },
        polling: PollingConfig {
            interval: Duration::from_secs(1),
        },
        server: concerto::config::ServerConfig {
            host: "127.0.0.1".to_string(),
            port: None,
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
            read_timeout: Duration::from_secs(5),
            stall_timeout: 1_000,
        },
        prompt_template: "Work on {{ issue.identifier }}".to_string(),
    }
}

fn fake_codex_command(script_path: &Path, log_path: &Path, pwd_path: &Path, mode: &str) -> String {
    fake_codex_command_with_exit_marker(script_path, log_path, pwd_path, mode, None)
}

fn fake_codex_command_with_exit_marker(
    script_path: &Path,
    log_path: &Path,
    pwd_path: &Path,
    mode: &str,
    exit_marker: Option<&Path>,
) -> String {
    let exit_marker = exit_marker
        .map(shell_escape_path)
        .unwrap_or_else(|| "''".to_string());
    format!(
        "FAKE_CODEX_LOG={} FAKE_CODEX_PWD={} FAKE_CODEX_MODE={} FAKE_CODEX_EXIT_MARKER={} {}",
        shell_escape_path(log_path),
        shell_escape_path(pwd_path),
        shell_escape_value(mode),
        exit_marker,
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
	if [ -n "${FAKE_CODEX_EXIT_MARKER:-}" ]; then
	  trap 'printf exited > "$FAKE_CODEX_EXIT_MARKER"' EXIT
	fi
	pwd > "$FAKE_CODEX_PWD"
	while IFS= read -r line; do
  printf '%s\n' "$line" >> "$FAKE_CODEX_LOG"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
    *'"method":"initialize"'*)
      case "$FAKE_CODEX_MODE" in
        exit_on_initialize)
          exit 0
          ;;
        malformed_initialize)
          printf 'not-json\n'
          ;;
        *)
          printf '{"id":%s,"result":{"serverInfo":{"name":"fake"}}}\n' "$id"
          ;;
      esac
      ;;
    *'"method":"thread/start"'*)
      case "$FAKE_CODEX_MODE" in
        missing_thread_id)
          printf '{"id":%s,"result":{"thread":{}}}\n' "$id"
          ;;
        *)
          printf '{"id":%s,"result":{"thread":{"id":"thread-1"}}}\n' "$id"
          ;;
      esac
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
        command_approval_then_complete)
          printf '{"method":"item/commandExecution/requestApproval","id":"approval-1","params":{"command":"git status","cwd":"/tmp"}}\n'
          IFS= read -r approval_line
          printf '%s\n' "$approval_line" >> "$FAKE_CODEX_LOG"
          printf '{"method":"turn/completed","params":{"message":"done"}}\n'
          ;;
        file_change_approval_then_complete)
          printf '{"method":"item/fileChange/requestApproval","id":"approval-2","params":{"fileChangeCount":2}}\n'
          IFS= read -r approval_line
          printf '%s\n' "$approval_line" >> "$FAKE_CODEX_LOG"
          printf '{"method":"turn/completed","params":{"message":"done"}}\n'
          ;;
        tool_call_then_complete)
          printf '{"method":"item/tool/call","id":"tool-1","params":{"name":"linear_graphql","arguments":{"query":"query Viewer { viewer { id } }","variables":{"includeTeams":false}}}}\n'
          IFS= read -r tool_line
          printf '%s\n' "$tool_line" >> "$FAKE_CODEX_LOG"
          printf '{"method":"turn/completed","params":{"message":"done"}}\n'
          ;;
        unsupported_tool_call_then_complete)
          printf '{"method":"item/tool/call","id":"tool-2","params":{"tool":"some_tool","arguments":{}}}\n'
          IFS= read -r tool_line
          printf '%s\n' "$tool_line" >> "$FAKE_CODEX_LOG"
          printf '{"method":"turn/completed","params":{"message":"done"}}\n'
          ;;
        input_required)
          printf '{"method":"item/tool/requestUserInput","params":{}}\n'
          ;;
        never_complete)
          while :; do
            printf '{"method":"notification","params":{"message":"still working"}}\n'
            sleep 1
          done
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
