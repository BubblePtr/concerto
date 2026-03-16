use std::{
    path::Path,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    config::ServiceConfig,
    domain::{Issue, LiveSession, RecentEvent},
    dynamic_tool::{DynamicToolExecutor, supports_tool},
    error::{AppError, AppResult},
    ssh,
    tracker::DynTrackerClient,
    workflow::render_prompt,
};

const RECENT_EVENT_CAPACITY: usize = 50;

#[derive(Clone)]
pub struct AgentRunner {
    tracker: DynTrackerClient,
}

pub struct AttemptTarget<'a> {
    pub workspace_path: &'a Path,
    pub worker_host: Option<&'a str>,
    pub live_session: Arc<Mutex<LiveSession>>,
    pub cancellation: CancellationToken,
}

impl AgentRunner {
    pub fn new(tracker: DynTrackerClient) -> Self {
        Self { tracker }
    }

    pub async fn run_attempt(
        &self,
        config: Arc<ServiceConfig>,
        issue: Issue,
        attempt: Option<u32>,
        target: AttemptTarget<'_>,
    ) -> AppResult<()> {
        let AttemptTarget {
            workspace_path,
            worker_host,
            live_session,
            cancellation,
        } = target;
        if !workspace_path.is_absolute() {
            return Err(AppError::InvalidWorkspaceCwd);
        }

        let initial_prompt = if config.prompt_template.trim().is_empty() {
            "You are working on an issue from Linear.".to_string()
        } else {
            render_prompt(&config.prompt_template, &issue, attempt)?
        };
        let dynamic_tool_executor = DynamicToolExecutor::new(self.tracker.clone());
        let session_policies = config.codex_runtime_settings(workspace_path, worker_host)?;

        let mut child = spawn_codex(&config, workspace_path, worker_host)?;
        {
            let mut session = live_session.lock().await;
            session.codex_app_server_pid = child.id();
        }
        let stdout = child.stdout.take().ok_or(AppError::PortExit)?;
        let stderr = child.stderr.take().ok_or(AppError::PortExit)?;
        tokio::spawn(log_stderr(stderr));
        let mut reader = BufReader::new(stdout).lines();
        let stdin = child.stdin.take().ok_or(AppError::PortExit)?;
        let mut writer = stdin;
        let attempt_result = async {
            send_json_line(
                &mut writer,
                &json!({
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "capabilities": { "experimentalApi": true },
                        "clientInfo": { "name": "concerto", "version": env!("CARGO_PKG_VERSION") },
                    }
                }),
            )
            .await?;
            wait_for_response(
                &mut reader,
                &mut child,
                &config,
                live_session.clone(),
                &cancellation,
                1,
            )
            .await?;

            send_json_line(
                &mut writer,
                &json!({ "method": "initialized", "params": {} }),
            )
            .await?;

            send_json_line(
                &mut writer,
                &json!({
                    "id": 2,
                    "method": "thread/start",
                    "params": {
                        "approvalPolicy": session_policies.approval_policy,
                        "sandbox": session_policies.thread_sandbox,
                        "cwd": workspace_path,
                        "dynamicTools": DynamicToolExecutor::tool_specs(),
                    }
                }),
            )
            .await?;
            let thread_response = wait_for_response(
                &mut reader,
                &mut child,
                &config,
                live_session.clone(),
                &cancellation,
                2,
            )
            .await?;
            let thread_id = thread_response
                .get("result")
                .and_then(|value| value.get("thread"))
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ResponseError(thread_response.to_string()))?
                .to_string();

            {
                let mut session = live_session.lock().await;
                session.thread_id = Some(thread_id.clone());
            }

            let active_states = config.active_states_normalized();
            let terminal_states = config.terminal_states_normalized();
            let continuation_prompt =
                "Continue working in the existing thread. Do not repeat the original task prompt.";

            let mut turn_index = 0u32;
            let mut next_input = initial_prompt;

            loop {
                turn_index += 1;
                send_json_line(
                    &mut writer,
                    &json!({
                        "id": 1000 + turn_index,
                        "method": "turn/start",
                        "params": {
                            "threadId": thread_id,
                            "input": [{ "type": "text", "text": next_input }],
                            "cwd": workspace_path,
                            "title": format!("{}: {}", issue.identifier, issue.title),
                            "approvalPolicy": session_policies.approval_policy,
                            "sandboxPolicy": session_policies.turn_sandbox_policy,
                        }
                    }),
                )
                .await?;

                let start_response = wait_for_response(
                    &mut reader,
                    &mut child,
                    &config,
                    live_session.clone(),
                    &cancellation,
                    1000 + turn_index,
                )
                .await?;

                let turn_id = start_response
                    .get("result")
                    .and_then(|value| value.get("turn"))
                    .and_then(|value| value.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::ResponseError(start_response.to_string()))?
                    .to_string();

                {
                    let mut session = live_session.lock().await;
                    session.turn_id = Some(turn_id.clone());
                    session.session_id = Some(format!("{thread_id}-{turn_id}"));
                    session.turn_count = turn_index;
                }
                let turn_deadline = Instant::now() + config.codex.turn_timeout;

                let turn_finished = stream_turn(
                    &mut reader,
                    &mut writer,
                    &mut child,
                    turn_deadline,
                    live_session.clone(),
                    &cancellation,
                    dynamic_tool_executor.clone(),
                )
                .await?;
                if !turn_finished {
                    return Err(AppError::PortExit);
                }

                if turn_index >= config.agent.max_turns {
                    break;
                }

                let refreshed = self
                    .tracker
                    .fetch_issue_states_by_ids(std::slice::from_ref(&issue.id))
                    .await?;
                let Some(current) = refreshed.into_iter().next() else {
                    break;
                };
                let state = current.normalized_state();
                if terminal_states.contains(&state)
                    || !active_states.contains(&state)
                    || !current.assigned_to_worker
                {
                    break;
                }

                next_input = continuation_prompt.to_string();
            }

            Ok(())
        }
        .await;

        shutdown_child(&mut child, &cancellation).await?;
        attempt_result
    }
}

fn spawn_codex(
    config: &ServiceConfig,
    workspace_path: &Path,
    worker_host: Option<&str>,
) -> AppResult<Child> {
    match worker_host {
        Some(worker_host) => ssh::start_port(
            worker_host,
            &format!("exec {}", config.codex.command),
            Some(&workspace_path.to_string_lossy()),
        ),
        None => {
            let mut command = Command::new("bash");
            command
                .arg("-lc")
                .arg(&config.codex.command)
                .current_dir(workspace_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            command.process_group(0);

            command.spawn().map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    AppError::CodexNotFound
                } else {
                    AppError::Io(error)
                }
            })
        }
    }
}

async fn log_stderr(stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        debug!(stderr = %line, "codex_stderr");
    }
}

async fn send_json_line<W>(writer: &mut W, payload: &Value) -> AppResult<()>
where
    W: AsyncWriteExt + Unpin,
{
    let line = serde_json::to_vec(payload)?;
    writer.write_all(&line).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn wait_for_response(
    reader: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    child: &mut Child,
    config: &ServiceConfig,
    live_session: Arc<Mutex<LiveSession>>,
    cancellation: &CancellationToken,
    request_id: u32,
) -> AppResult<Value> {
    loop {
        let next_line = timeout(
            config.codex.read_timeout,
            next_protocol_line(reader, child, cancellation),
        )
        .await
        .map_err(|_| AppError::ResponseTimeout)??;

        let payload: Value = serde_json::from_str(&next_line)
            .map_err(|error| AppError::ResponseError(error.to_string()))?;
        process_async_message(&payload, live_session.clone()).await?;

        if payload.get("id").and_then(Value::as_u64) == Some(request_id as u64) {
            if payload.get("error").is_some() {
                return Err(AppError::ResponseError(payload.to_string()));
            }
            return Ok(payload);
        }
    }
}

async fn stream_turn<W>(
    reader: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    writer: &mut W,
    child: &mut Child,
    turn_deadline: Instant,
    live_session: Arc<Mutex<LiveSession>>,
    cancellation: &CancellationToken,
    dynamic_tool_executor: DynamicToolExecutor,
) -> AppResult<bool>
where
    W: AsyncWriteExt + Unpin,
{
    loop {
        let remaining = turn_deadline
            .checked_duration_since(Instant::now())
            .unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            return Err(AppError::TurnTimeout);
        }
        let next_line = timeout(remaining, next_protocol_line(reader, child, cancellation))
            .await
            .map_err(|_| AppError::TurnTimeout)??;
        let payload: Value = serde_json::from_str(&next_line)
            .map_err(|error| AppError::ResponseError(error.to_string()))?;
        process_async_message(&payload, live_session.clone()).await?;

        if let Some(method) = payload.get("method").and_then(Value::as_str) {
            match method {
                "turn/completed" => return Ok(true),
                "turn/failed" => {
                    return Err(AppError::TurnFailed(
                        payload
                            .get("params")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "turn failed".to_string()),
                    ));
                }
                "turn/cancelled" => {
                    return Err(AppError::TurnCancelled(
                        payload
                            .get("params")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "turn cancelled".to_string()),
                    ));
                }
                "item/tool/requestUserInput" => return Err(AppError::TurnInputRequired),
                "item/tool/call" => {
                    handle_dynamic_tool_call(
                        writer,
                        &payload,
                        &dynamic_tool_executor,
                        live_session.clone(),
                    )
                    .await?;
                }
                "item/tool/requestApproval"
                | "item/commandExecution/requestApproval"
                | "item/fileChange/requestApproval"
                | "execCommandApproval"
                | "applyPatchApproval" => {
                    auto_approve(writer, &payload).await?;
                }
                _ => {}
            }
        }
    }
}

async fn process_async_message(
    payload: &Value,
    live_session: Arc<Mutex<LiveSession>>,
) -> AppResult<()> {
    let mut session = live_session.lock().await;
    if let Some(method) = payload.get("method").and_then(Value::as_str) {
        let now = OffsetDateTime::now_utc();
        session.last_codex_event = Some(method.to_string());
        session.last_codex_timestamp = Some(now);
        session.last_codex_message = payload
            .get("params")
            .and_then(|params| params.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string);

        if let Some(rate_limits) = payload
            .get("params")
            .and_then(|params| params.get("rateLimits"))
            .cloned()
        {
            session.last_rate_limits = Some(rate_limits.clone());
            session.last_codex_message = Some(rate_limits.to_string());
        }
        let recent_message = session.last_codex_message.clone();

        push_recent_event(
            &mut session,
            RecentEvent {
                at: now,
                event: method.to_string(),
                message: recent_message,
            },
        );

        if let Some(usage) = extract_absolute_usage(payload) {
            let delta_input = usage
                .input_tokens
                .saturating_sub(session.last_reported_input_tokens);
            let delta_output = usage
                .output_tokens
                .saturating_sub(session.last_reported_output_tokens);
            let delta_total = usage
                .total_tokens
                .saturating_sub(session.last_reported_total_tokens);
            session.codex_input_tokens += delta_input;
            session.codex_output_tokens += delta_output;
            session.codex_total_tokens += delta_total;
            session.last_reported_input_tokens = usage.input_tokens;
            session.last_reported_output_tokens = usage.output_tokens;
            session.last_reported_total_tokens = usage.total_tokens;
        }
    }
    Ok(())
}

async fn auto_approve<W>(writer: &mut W, payload: &Value) -> AppResult<()>
where
    W: AsyncWriteExt + Unpin,
{
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let approval_id = payload
        .get("id")
        .cloned()
        .or_else(|| {
            payload
                .get("params")
                .and_then(|params| params.get("id"))
                .cloned()
        })
        .unwrap_or(Value::Null);
    let response = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "id": approval_id, "result": { "decision": "acceptForSession" } })
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({ "id": approval_id, "result": { "decision": "approved_for_session" } })
        }
        _ => json!({ "id": approval_id, "result": { "approved": true } }),
    };
    send_json_line(writer, &response).await
}

async fn handle_dynamic_tool_call<W>(
    writer: &mut W,
    payload: &Value,
    dynamic_tool_executor: &DynamicToolExecutor,
    live_session: Arc<Mutex<LiveSession>>,
) -> AppResult<()>
where
    W: AsyncWriteExt + Unpin,
{
    let tool_id = payload.get("id").cloned().unwrap_or(Value::Null);
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    let tool_name = tool_call_name(&params);
    let result = dynamic_tool_executor
        .execute(tool_name.as_deref(), tool_call_arguments(&params))
        .await;

    send_json_line(
        writer,
        &json!({
            "id": tool_id,
            "result": result
        }),
    )
    .await?;

    let event = match tool_name.as_deref() {
        None => "dynamic_tool/unsupported",
        Some(name) if !supports_tool(name) => "dynamic_tool/unsupported",
        Some(_) if result.get("success").and_then(Value::as_bool) == Some(true) => {
            "dynamic_tool/completed"
        }
        Some(_) => "dynamic_tool/failed",
    };
    let message = tool_name.unwrap_or_else(|| "unknown".to_string());
    record_local_event(live_session, event, Some(message)).await;
    Ok(())
}

fn tool_call_name(params: &Value) -> Option<String> {
    params
        .get("tool")
        .or_else(|| params.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn tool_call_arguments(params: &Value) -> Value {
    params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

async fn record_local_event(
    live_session: Arc<Mutex<LiveSession>>,
    event: &str,
    message: Option<String>,
) {
    let mut session = live_session.lock().await;
    let now = OffsetDateTime::now_utc();
    session.last_codex_event = Some(event.to_string());
    session.last_codex_timestamp = Some(now);
    session.last_codex_message = message.clone();
    push_recent_event(
        &mut session,
        RecentEvent {
            at: now,
            event: event.to_string(),
            message,
        },
    );
}

fn push_recent_event(session: &mut LiveSession, event: RecentEvent) {
    if session.recent_events.len() >= RECENT_EVENT_CAPACITY {
        session.recent_events.pop_front();
    }
    session.recent_events.push_back(event);
}

async fn next_protocol_line(
    reader: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    child: &mut Child,
    cancellation: &CancellationToken,
) -> AppResult<String> {
    tokio::select! {
        _ = cancellation.cancelled() => {
            shutdown_child(child, cancellation).await?;
            Err(AppError::TurnCancelled("cancelled_by_reconciliation".to_string()))
        }
        line = reader.next_line() => {
            match line? {
                Some(line) => Ok(line),
                None => {
                    let _status = child.wait().await?;
                    Err(AppError::PortExit)
                }
            }
        }
    }
}

async fn shutdown_child(child: &mut Child, cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        terminate_child(child, libc::SIGKILL).await?;
        return Ok(());
    }
    if child.try_wait()?.is_some() {
        return Ok(());
    }

    terminate_child(child, libc::SIGTERM).await?;
    if timeout(Duration::from_millis(250), child.wait())
        .await
        .is_err()
    {
        terminate_child(child, libc::SIGKILL).await?;
        let _ = child.wait().await;
    }

    Ok(())
}

#[cfg(unix)]
async fn terminate_child(child: &mut Child, signal: libc::c_int) -> AppResult<()> {
    if let Some(pid) = child.id() {
        // Put the shell into its own process group so shutdown can reach the spawned app-server too.
        let _ = unsafe { libc::kill(-(pid as i32), signal) };
    } else {
        let _ = child.kill().await;
    }
    Ok(())
}

#[cfg(not(unix))]
async fn terminate_child(child: &mut Child, _signal: i32) -> AppResult<()> {
    let _ = child.kill().await;
    Ok(())
}

pub fn extract_absolute_usage(payload: &Value) -> Option<crate::domain::TokenUsage> {
    let candidates = [
        payload
            .get("params")
            .and_then(|params| params.get("total_token_usage")),
        payload
            .get("params")
            .and_then(|params| params.get("usage"))
            .filter(|_| {
                payload.get("method").and_then(Value::as_str) == Some("thread/tokenUsage/updated")
            }),
    ];

    if let Some(candidate) = candidates.into_iter().flatten().next() {
        let input = candidate
            .get("input_tokens")
            .or_else(|| candidate.get("inputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = candidate
            .get("output_tokens")
            .or_else(|| candidate.get("outputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = candidate
            .get("total_tokens")
            .or_else(|| candidate.get("totalTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(input + output);
        return Some(crate::domain::TokenUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::json;

    use super::*;

    #[test]
    fn extracts_absolute_usage_without_double_counting_inputs() {
        let usage = extract_absolute_usage(&json!({
            "method": "thread/tokenUsage/updated",
            "params": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 4,
                    "total_tokens": 14
                }
            }
        }))
        .unwrap();
        assert_eq!(usage.total_tokens, 14);
    }

    #[tokio::test]
    async fn local_events_keep_recent_ring_buffer() {
        let session = Arc::new(Mutex::new(LiveSession {
            recent_events: VecDeque::new(),
            ..LiveSession::default()
        }));

        for index in 0..55 {
            record_local_event(session.clone(), &format!("event-{index}"), None).await;
        }

        let snapshot = session.lock().await.clone();
        assert_eq!(snapshot.recent_events.len(), 50);
        assert_eq!(
            snapshot
                .recent_events
                .front()
                .map(|event| event.event.as_str()),
            Some("event-5")
        );
        assert_eq!(
            snapshot
                .recent_events
                .back()
                .map(|event| event.event.as_str()),
            Some("event-54")
        );
    }

    #[tokio::test]
    async fn async_messages_record_recent_events_and_rate_limits() {
        let session = Arc::new(Mutex::new(LiveSession::default()));
        process_async_message(
            &json!({
                "method": "thread/tokenUsage/updated",
                "params": {
                    "message": "Working",
                    "rateLimits": {"remaining": 12},
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5,
                        "total_tokens": 15
                    }
                }
            }),
            session.clone(),
        )
        .await
        .unwrap();

        let snapshot = session.lock().await.clone();
        assert_eq!(
            snapshot
                .recent_events
                .back()
                .map(|event| event.event.as_str()),
            Some("thread/tokenUsage/updated")
        );
        assert_eq!(snapshot.codex_total_tokens, 15);
        assert_eq!(snapshot.last_rate_limits, Some(json!({"remaining": 12})));
    }
}
