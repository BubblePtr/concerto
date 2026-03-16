use std::net::SocketAddr;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::{domain::RuntimeSnapshot, error::AppResult, orchestrator::Orchestrator};

#[derive(Clone)]
struct AppState {
    orchestrator: Orchestrator,
}

pub struct HttpServerHandle {
    bound_addr: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl HttpServerHandle {
    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

pub async fn start_server(
    orchestrator: Orchestrator,
    host: String,
    port: u16,
) -> AppResult<HttpServerHandle> {
    let listener = TcpListener::bind((host.as_str(), port)).await?;
    let bound_addr = listener.local_addr()?;
    let shutdown = CancellationToken::new();
    let shutdown_signal = shutdown.clone();
    let app = app(orchestrator);

    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal.cancelled_owned())
            .await
        {
            error!(error = %error, "http_server outcome=failed");
        }
    });

    info!(address = %bound_addr, "http_server outcome=started");

    Ok(HttpServerHandle {
        bound_addr,
        shutdown,
        task,
    })
}

pub fn app(orchestrator: Orchestrator) -> Router {
    let state = AppState { orchestrator };

    Router::new()
        .route(
            "/",
            get(dashboard)
                .post(root_method_not_allowed)
                .put(root_method_not_allowed)
                .patch(root_method_not_allowed)
                .delete(root_method_not_allowed),
        )
        .nest("/api/v1", api_router())
        .with_state(state)
}

fn api_router() -> Router<AppState> {
    Router::new()
        .route(
            "/state",
            get(api_state)
                .post(api_method_not_allowed)
                .put(api_method_not_allowed)
                .patch(api_method_not_allowed)
                .delete(api_method_not_allowed),
        )
        .route(
            "/refresh",
            post(api_refresh)
                .get(api_method_not_allowed)
                .put(api_method_not_allowed)
                .patch(api_method_not_allowed)
                .delete(api_method_not_allowed),
        )
        .route(
            "/{issue_identifier}",
            get(api_issue)
                .post(api_method_not_allowed)
                .put(api_method_not_allowed)
                .patch(api_method_not_allowed)
                .delete(api_method_not_allowed),
        )
        .fallback(api_not_found)
}

async fn dashboard(State(state): State<AppState>) -> Html<String> {
    let snapshot = state.orchestrator.snapshot().await;
    Html(render_dashboard(&snapshot))
}

async fn api_state(State(state): State<AppState>) -> Json<RuntimeSnapshot> {
    Json(state.orchestrator.snapshot().await)
}

async fn api_issue(
    State(state): State<AppState>,
    Path(issue_identifier): Path<String>,
) -> Response {
    match state.orchestrator.snapshot_issue(&issue_identifier).await {
        Some(snapshot) => Json(snapshot).into_response(),
        None => api_error(
            StatusCode::NOT_FOUND,
            "issue_not_found",
            format!("Unknown issue identifier: {issue_identifier}"),
        ),
    }
}

async fn api_refresh(State(state): State<AppState>) -> (StatusCode, Json<RefreshEnvelope>) {
    let result = state.orchestrator.request_refresh().await;
    (
        StatusCode::ACCEPTED,
        Json(RefreshEnvelope {
            queued: result.queued,
            coalesced: result.coalesced,
            requested_at: result.requested_at,
            operations: vec!["poll".to_string(), "reconcile".to_string()],
        }),
    )
}

async fn api_method_not_allowed() -> Response {
    api_error(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "Method not allowed".to_string(),
    )
}

async fn api_not_found() -> Response {
    api_error(StatusCode::NOT_FOUND, "not_found", "Not found".to_string())
}

async fn root_method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "Method not allowed").into_response()
}

fn api_error(status: StatusCode, code: &str, message: String) -> Response {
    (
        status,
        Json(ErrorEnvelope {
            error: ErrorBody {
                code: code.to_string(),
                message,
            },
        }),
    )
        .into_response()
}

fn render_dashboard(snapshot: &RuntimeSnapshot) -> String {
    let mut html = String::new();
    html.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    html.push_str("<meta http-equiv=\"refresh\" content=\"5\">");
    html.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    html.push_str("<title>Concerto Dashboard</title><style>");
    html.push_str(
        "body{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;background:#0f172a;color:#e2e8f0;margin:0;padding:24px;}\
         h1,h2{margin:0 0 12px;}\
         .toolbar,.stats{display:flex;gap:16px;flex-wrap:wrap;margin:16px 0;}\
         .card{background:#111827;border:1px solid #334155;border-radius:12px;padding:16px;}\
         table{width:100%;border-collapse:collapse;margin-top:12px;}\
         th,td{text-align:left;padding:10px;border-bottom:1px solid #334155;vertical-align:top;}\
         th{color:#93c5fd;font-size:12px;text-transform:uppercase;letter-spacing:.08em;}\
         code{color:#bfdbfe;}\
         button{background:#38bdf8;color:#082f49;border:0;border-radius:999px;padding:10px 14px;font:inherit;font-weight:700;cursor:pointer;}\
         .muted{color:#94a3b8;}\
         .grid{display:grid;gap:16px;}\
         @media(min-width:960px){.grid{grid-template-columns:1fr 1fr;}}",
    );
    html.push_str("</style></head><body>");
    html.push_str("<h1>Concerto Operations Dashboard</h1>");
    html.push_str(&format!(
        "<p class=\"muted\">Generated at <code>{}</code></p>",
        escape_html(&snapshot.generated_at.to_string())
    ));
    html.push_str(
        "<div class=\"toolbar\"><button type=\"button\" onclick=\"refreshNow()\">Refresh now</button></div>",
    );
    html.push_str("<div class=\"stats\">");
    html.push_str(&render_stat_card(
        "Running",
        snapshot.counts.running.to_string().as_str(),
    ));
    html.push_str(&render_stat_card(
        "Retrying",
        snapshot.counts.retrying.to_string().as_str(),
    ));
    html.push_str(&render_stat_card(
        "Total tokens",
        snapshot.codex_totals.total_tokens.to_string().as_str(),
    ));
    html.push_str(&render_stat_card(
        "Seconds running",
        &format!("{:.1}", snapshot.codex_totals.seconds_running),
    ));
    html.push_str("</div>");
    html.push_str("<div class=\"grid\">");
    html.push_str("<section class=\"card\"><h2>Running sessions</h2>");
    html.push_str("<table><thead><tr><th>Issue</th><th>State</th><th>Session</th><th>Turns</th><th>Tokens</th><th>Last event</th></tr></thead><tbody>");
    if snapshot.running.is_empty() {
        html.push_str("<tr><td colspan=\"6\" class=\"muted\">No running sessions.</td></tr>");
    } else {
        for item in &snapshot.running {
            html.push_str(&format!(
                "<tr><td><strong>{}</strong><div class=\"muted\">{}</div></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&item.issue_identifier),
                escape_html(&item.issue_id),
                escape_html(&item.state),
                escape_html(item.session_id.as_deref().unwrap_or("-")),
                item.turn_count,
                item.tokens.total_tokens,
                escape_html(item.last_message.as_deref().or(item.last_event.as_deref()).unwrap_or("-")),
            ));
        }
    }
    html.push_str("</tbody></table></section>");

    html.push_str("<section class=\"card\"><h2>Retry queue</h2>");
    html.push_str("<table><thead><tr><th>Issue</th><th>Attempt</th><th>Due at</th><th>Error</th></tr></thead><tbody>");
    if snapshot.retrying.is_empty() {
        html.push_str("<tr><td colspan=\"4\" class=\"muted\">No queued retries.</td></tr>");
    } else {
        for item in &snapshot.retrying {
            html.push_str(&format!(
                "<tr><td><strong>{}</strong><div class=\"muted\">{}</div></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&item.issue_identifier),
                escape_html(&item.issue_id),
                item.attempt,
                escape_html(&item.due_at.to_string()),
                escape_html(item.error.as_deref().unwrap_or("-")),
            ));
        }
    }
    html.push_str("</tbody></table>");
    html.push_str("<h2 style=\"margin-top:20px;\">Rate limits</h2><pre>");
    html.push_str(&escape_html(
        &snapshot
            .rate_limits
            .as_ref()
            .map_or_else(|| "null".to_string(), |value| value.to_string()),
    ));
    html.push_str("</pre></section></div>");
    html.push_str(
        "<script>async function refreshNow(){await fetch('/api/v1/refresh',{method:'POST'});window.location.reload();}</script>",
    );
    html.push_str("</body></html>");
    html
}

fn render_stat_card(label: &str, value: &str) -> String {
    format!(
        "<div class=\"card\"><div class=\"muted\">{}</div><div style=\"font-size:28px;font-weight:700;\">{}</div></div>",
        escape_html(label),
        escape_html(value)
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[derive(serde::Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(serde::Serialize)]
struct ErrorBody {
    code: String,
    message: String,
}

#[derive(serde::Serialize)]
struct RefreshEnvelope {
    queued: bool,
    coalesced: bool,
    requested_at: time::OffsetDateTime,
    operations: Vec<String>,
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use reqwest::Client;
    use serde_json::Value;

    use super::*;
    use crate::{
        config::{
            AgentConfig, CodexConfig, HooksConfig, PollingConfig, ServerConfig, ServiceConfig,
            TrackerConfig, WorkerConfig, WorkspaceConfig,
        },
        domain::{Issue, LiveSession, RecentEvent},
    };

    fn sample_issue(state: &str) -> Issue {
        Issue {
            id: "issue-1".to_string(),
            identifier: "ABC-1".to_string(),
            title: "Test issue".to_string(),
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

    fn service_config(root: PathBuf) -> ServiceConfig {
        ServiceConfig {
            workflow_path: PathBuf::from("WORKFLOW.md"),
            tracker: TrackerConfig {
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
            polling: PollingConfig {
                interval: Duration::from_secs(1),
            },
            server: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: Some(0),
            },
            workspace: WorkspaceConfig { root },
            worker: WorkerConfig::default(),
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
                command: "true".to_string(),
                approval_policy: serde_json::json!("never"),
                thread_sandbox: "danger-full-access".to_string(),
                turn_sandbox_policy: None,
                turn_timeout: Duration::from_secs(1),
                read_timeout: Duration::from_secs(1),
                stall_timeout: 1_000,
            },
            prompt_template: "Hi".to_string(),
        }
    }

    #[tokio::test]
    async fn serves_dashboard_and_api_endpoints() {
        let temp = tempfile::tempdir().unwrap();
        let orchestrator = Orchestrator::new(service_config(temp.path().join("workspaces")))
            .await
            .unwrap();
        let mut session = LiveSession {
            session_id: Some("thread-1".to_string()),
            turn_count: 4,
            last_rate_limits: Some(serde_json::json!({"remaining": 11})),
            ..LiveSession::default()
        };
        session.recent_events.push_back(RecentEvent {
            at: time::OffsetDateTime::now_utc(),
            event: "turn/completed".to_string(),
            message: Some("done".to_string()),
        });
        orchestrator
            .seed_running_for_test(
                sample_issue("In Progress"),
                Some(1),
                temp.path().join("workspaces").join("ABC-1"),
                session,
            )
            .await;
        orchestrator
            .seed_retry_for_test("issue-2", "ABC-2", 3, Duration::from_secs(5), Some("boom"))
            .await;

        let server = start_server(orchestrator.clone(), "127.0.0.1".to_string(), 0)
            .await
            .unwrap();
        let client = Client::new();
        let base = format!("http://{}", server.bound_addr());

        let dashboard = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(dashboard.status(), StatusCode::OK);
        let dashboard_body = dashboard.text().await.unwrap();
        assert!(dashboard_body.contains("Concerto Operations Dashboard"));
        assert!(dashboard_body.contains("ABC-1"));

        let state = client
            .get(format!("{base}/api/v1/state"))
            .send()
            .await
            .unwrap();
        assert_eq!(state.status(), StatusCode::OK);
        let state_json: Value = state.json().await.unwrap();
        assert_eq!(state_json["counts"]["running"], 1);
        assert_eq!(state_json["counts"]["retrying"], 1);

        let issue = client
            .get(format!("{base}/api/v1/ABC-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(issue.status(), StatusCode::OK);
        let issue_json: Value = issue.json().await.unwrap();
        assert_eq!(issue_json["status"], "running");

        let missing = client
            .get(format!("{base}/api/v1/MISSING-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let missing_json: Value = missing.json().await.unwrap();
        assert_eq!(missing_json["error"]["code"], "issue_not_found");

        let refresh_first = client
            .post(format!("{base}/api/v1/refresh"))
            .send()
            .await
            .unwrap();
        assert_eq!(refresh_first.status(), StatusCode::ACCEPTED);
        let refresh_first_json: Value = refresh_first.json().await.unwrap();
        assert_eq!(refresh_first_json["queued"], true);
        assert_eq!(refresh_first_json["coalesced"], false);

        let refresh_second = client
            .post(format!("{base}/api/v1/refresh"))
            .send()
            .await
            .unwrap();
        assert_eq!(refresh_second.status(), StatusCode::ACCEPTED);
        let refresh_second_json: Value = refresh_second.json().await.unwrap();
        assert_eq!(refresh_second_json["coalesced"], true);

        let method_not_allowed = client
            .put(format!("{base}/api/v1/state"))
            .send()
            .await
            .unwrap();
        assert_eq!(method_not_allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
        let method_not_allowed_json: Value = method_not_allowed.json().await.unwrap();
        assert_eq!(
            method_not_allowed_json["error"]["code"],
            "method_not_allowed"
        );

        let unknown = client
            .get(format!("{base}/api/v1/unknown/path"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        server.shutdown().await;
    }
}
