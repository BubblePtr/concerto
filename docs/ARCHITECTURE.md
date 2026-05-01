# Concerto 架构

本文是 Concerto 的技术上下文主入口。README 只保留启动和操作指针；架构、状态机、协议和失败语义以本文为准。关键设计决策见 [decisions/](decisions/)，agent 入口规则见 [../CLAUDE.md](../CLAUDE.md)，语言无关规格见 [../SPEC.md](../SPEC.md)。

## 当前状态

Concerto 当前处于 finishing/hardening 阶段，不是绿地项目。核心闭环已经具备：Linear 轮询、active state 调度、每 issue workspace、Codex app-server turn loop、continuation retry、指数退避、workflow 热重载、SSH worker、`linear_graphql` 动态工具、结构化日志和可选 HTTP dashboard/API。

仍未内置的部分：

- Phoenix 风格富 dashboard。
- 仓库侧 `linear`、`land`、PR 发布等 skills。
- 强沙箱、多租户控制面或持久化任务数据库。

## 模块分层图

```text
CLI / host process
  src/main.rs
    - 解析 `concerto run`
    - 加载 WORKFLOW.md
    - 启动 Orchestrator 和可选 HTTP server

Policy layer
  WORKFLOW.md / WORKFLOW.example.md
    - YAML front matter 定义运行配置
    - Markdown body 是 Liquid prompt template

Configuration and workflow layer
  src/workflow.rs
    - 解析 front matter 和 prompt body
    - 监听 WORKFLOW.md 变更
    - 渲染 issue-aware prompt
  src/config.rs
    - 将 raw workflow config 转成 typed ServiceConfig
    - 应用默认值、环境变量、路径展开和 dispatch validation

Coordination layer
  src/orchestrator.rs
  src/domain.rs
    - 维护唯一权威 RuntimeState
    - 负责 tick、dispatch、reservation、retry、reconciliation、snapshot

Execution layer
  src/workspace.rs
  src/agent.rs
  src/ssh.rs
    - 创建/复用/清理 workspace
    - 执行 hook
    - 本地或 SSH 启动 codex app-server
    - 管理 app-server stdio 协议、turn loop、取消和超时

Integration layer
  src/tracker.rs
  src/dynamic_tool.rs
    - Linear GraphQL 查询和 payload 归一化
    - tracker 抽象和 raw `linear_graphql` 动态工具

Observability layer
  src/logging.rs
  src/web.rs
    - tracing 日志
    - HTML dashboard
    - `/api/v1/state`、`/api/v1/refresh`、`/api/v1/{issue_identifier}`
```

## 核心主流程

### 启动链路

```text
main()
  -> load_workflow(path)
  -> ServiceConfig::from_workflow(path, definition)
  -> Orchestrator::new(config)
       -> config.validate_dispatch()
       -> build_tracker_client(config.tracker)
       -> WorkspaceManager::new(config.workspace.root, config.hooks)
  -> optional start_server(orchestrator, host, port)
  -> orchestrator.run()
```

启动后 `run()` 会：

1. 监听 `WORKFLOW.md`。
2. 启动 retry loop 和 refresh trigger。
3. 执行 startup terminal workspace cleanup。
4. 立即跑一次 tick，然后按 `polling.interval_ms` 循环。

### Poll / dispatch 链路

```text
tick()
  -> reconcile_running()
       -> reconcile_stalled()
       -> tracker.fetch_issue_states_by_ids(running_ids)
       -> terminal state: cancel worker and cleanup workspace
       -> non-active state: cancel worker without cleanup
       -> active but unassigned: cancel worker and cleanup workspace
  -> config.validate_dispatch()
  -> tracker.fetch_candidate_issues()
  -> sort_issues_for_dispatch(priority, created_at, identifier)
  -> try_reserve_issue(issue)
  -> dispatch_issue(issue)
       -> select_worker_host()
       -> workspace.prepare(issue, worker_host)
       -> workspace.before_run()
       -> spawn AgentRunner::run_attempt()
       -> insert RunningEntry into RuntimeState
```

`try_reserve_issue()` 只接受满足这些条件的 issue：

- state 在 `active_states` 中，且不在 `terminal_states` 中。
- 如果配置了 assignee 过滤，issue 必须分配给匹配 worker。
- `Todo` issue 不能被未终止 blocker 阻塞。
- 全局并发、按 state 并发和 SSH host 并发都有空位。
- issue 没有 running，也没有被 claimed 的普通 dispatch。

### Worker / Codex 链路

```text
AgentRunner::run_attempt(config, issue, attempt, target)
  -> 确认 workspace_path 是绝对路径
  -> render_prompt(config.prompt_template, issue, attempt)
  -> config.codex_runtime_settings(workspace_path, worker_host)
  -> spawn_codex()
       -> local: bash -lc <codex.command> with current_dir(workspace)
       -> SSH: ssh host "bash -lc 'cd <workspace> && exec <codex.command>'"
  -> initialize
  -> thread/start with approvalPolicy, sandbox, cwd, dynamicTools
  -> turn/start with prompt, cwd, sandboxPolicy
  -> stream_turn()
       -> turn/completed: finish current turn
       -> turn/failed: fail attempt
       -> turn/cancelled: fail attempt
       -> item/tool/requestUserInput: fail fast
       -> item/tool/call: execute supported dynamic tool
       -> approval request variants: auto-approve for session
  -> after each completed turn:
       -> stop if max_turns reached
       -> fetch current issue state
       -> continue only if active, non-terminal, and assigned_to_worker
```

正常 worker 退出后，orchestrator 仍会安排约 1 秒后的 continuation retry；下一次 retry 会重新读取 tracker，只有 issue 仍 active 时才继续。

## 关键抽象和协议

### `WORKFLOW.md`

`WORKFLOW.md` 是 repo-owned contract，不是临时提示词。它包含可选 YAML front matter 和 Markdown prompt body：

- Front matter 进入 `ServiceConfig`。
- Prompt body 使用 Liquid 渲染，当前可访问 `issue` 和可选 `attempt`。
- 文件变更会触发热重载；无效配置不会使服务崩溃，而是记录错误并保留上一份有效配置。

默认配置要点：

- `tracker.kind = linear`
- `tracker.endpoint = https://api.linear.app/graphql`
- `tracker.active_states = ["Todo", "In Progress", "Merging", "Rework"]`
- `tracker.terminal_states = ["Closed", "Cancelled", "Canceled", "Duplicate", "Done"]`
- `polling.interval_ms = 30000`
- `workspace.root = ~/.concerto/workspaces`
- `agent.max_concurrent_agents = 10`
- `agent.max_turns = 20`
- `codex.command = "codex app-server"`
- `codex.approval_policy = "never"`
- `codex.thread_sandbox = "workspace-write"`
- `codex.turn_sandbox_policy` 默认按 workspace 生成 object-form `workspaceWrite`

### Tracker 与 Linear

`TrackerClient` 是 orchestrator 唯一依赖的 tracker 抽象：

- `fetch_candidate_issues()`
- `fetch_issues_by_states()`
- `fetch_issue_states_by_ids()`
- `create_comment()`
- `update_issue_state()`
- `graphql()`

当前实现只有 Linear。Linear 语义：

- `tracker.project_slug` 映射 Linear project `slugId`。
- token 写入原始 `Authorization` header，不加 `Bearer`。
- candidate fetch 按 active states 查询并分页。
- assignee 可配置为具体 ID/email-like 字符串或 `me`。
- label 归一化为小写。
- blockers 来自 `inverseRelations` 中 `type == "blocks"` 的 relation。

### `linear_graphql` 动态工具

`linear_graphql` 是 Codex app-server 会话中广告的唯一动态工具。它复用当前 tracker 的 Linear endpoint 和 auth，允许 agent 执行一个 raw GraphQL query 或 mutation。

输入语义：

- 可以传 GraphQL 字符串 shorthand。
- 也可以传 `{ "query": "...", "variables": { ... } }`。
- `query` 必须非空。
- `variables` 必须是对象。
- 每次调用必须只有一个 GraphQL operation。

工具调用失败不会直接终止 turn；结果会以 tool response 返回给 agent，由 agent 自行处理。

### Workspace

每个 issue 的 workspace path 是：

```text
<workspace.root>/<sanitized_issue_identifier>
```

`sanitize_workspace_key()` 只保留 `[A-Za-z0-9._-]`，其他字符替换为 `_`。本地 workspace 会校验目标路径仍在 root 内。成功 run 不会自动删除 workspace；terminal issue 的 workspace 会在 startup cleanup 或 active reconciliation 时清理。

Hook 语义：

- `after_create`：仅新建 workspace 时运行；失败会中止 workspace 创建。
- `before_run`：每次 attempt 前运行；失败会中止当前 attempt。
- `after_run`：每次 attempt 后运行；失败只记录 warning。
- `before_remove`：删除 workspace 前运行；失败只记录 warning。

### SSH worker

配置 `worker.ssh_hosts` 后，调度只在这些远端 host 上进行，不回落本地。此时：

- `workspace.root` 解释为远端路径。
- workspace 创建、hook、cleanup 和 `codex app-server` 都经 SSH 执行。
- retry 会优先复用上一次 host；不可用时才在可用 host 中按当前运行数选择。
- `worker.max_concurrent_agents_per_host` 是每 host 上限。

### Codex app-server

Concerto 通过 stdio 与 `codex app-server` 通讯：

- `initialize`
- `initialized`
- `thread/start`
- 多次 `turn/start`
- streaming async messages

协议处理边界：

- `item/tool/requestUserInput` 立即返回 `TurnInputRequired`，避免 daemon 卡死。
- command/file-change approval 变体自动批准 for session。
- turn timeout、read timeout、process exit、stalled 都会映射为 attempt failure，并交给 orchestrator retry。
- 子进程在 Unix 下使用独立 process group，shutdown 时优先 SIGTERM，超时后 SIGKILL；reconciliation cancellation 直接杀掉。

### Runtime state 和 snapshot

`RuntimeState` 是 orchestrator 内存中的唯一权威运行态，包括：

- `running`
- `claimed`
- `retry_attempts`
- `completed`
- `last_errors`
- `codex_totals`
- 最新 rate limits
- refresh pending flag

HTTP API 暴露的是 snapshot，不是第二套状态机：

- `GET /api/v1/state`
- `POST /api/v1/refresh`
- `GET /api/v1/{issue_identifier}`

## 闭环状态约定

推荐 Linear 状态流：

```text
Todo -> In Progress -> Human Review -> Merging -> Done
                         ^              |
                         |              v
                       Rework <---------
```

默认 active states：

- `Todo`
- `In Progress`
- `Merging`
- `Rework`

默认 terminal states：

- `Done`
- `Closed`
- `Cancelled`
- `Canceled`
- `Duplicate`

`Human Review` 是人工 handoff 态，不是 terminal，也不在默认 active states 中。agent 完成实现与验证后应把 issue 推到 `Human Review`，人工批准后再推到 `Merging`，由 agent 执行 land 流程后推到 `Done`。

## 失败语义

- `WORKFLOW.md` 缺失、读取失败或 YAML 解析失败：阻止新 dispatch。
- workflow 热重载失败：记录错误并保留上一份有效配置。
- tracker 拉取失败：当前 tick 跳过 dispatch，等待下次轮询。
- `after_create` / `before_run` 失败：当前 attempt 失败并进入 retry。
- `after_run` / `before_remove` 失败：记录 warning，不阻断主流程。
- Codex 请求真实用户输入：当前 attempt 失败。
- turn failed、turn cancelled、timeout、process exit、stalled：当前 attempt 失败并 retry。
- dynamic tool 调用失败：turn 继续，agent 收到失败结果。
- terminal state reconciliation：取消 worker 并清理 workspace。
- non-active non-terminal reconciliation：取消 worker，不清理 workspace。

## 知识地图入口

- [../CLAUDE.md](../CLAUDE.md)：agent 入口、硬约束和已知陷阱。
- [decisions/0001-rust-tokio-local-orchestrator.md](decisions/0001-rust-tokio-local-orchestrator.md)：Rust/Tokio 本地 daemon 选型。
- [decisions/0002-workflow-md-repo-contract.md](decisions/0002-workflow-md-repo-contract.md)：`WORKFLOW.md` 作为 repo contract。
- [decisions/0003-high-trust-workspace-isolation.md](decisions/0003-high-trust-workspace-isolation.md)：workspace 隔离和 trust model。
- [decisions/0004-linear-tracker-and-graphql-tool.md](decisions/0004-linear-tracker-and-graphql-tool.md)：Linear tracker 与 `linear_graphql`。
- [decisions/0005-codex-app-server-stdio-policy.md](decisions/0005-codex-app-server-stdio-policy.md)：Codex app-server 协议和无人值守策略。
- [decisions/0006-ssh-worker-remote-only-dispatch.md](decisions/0006-ssh-worker-remote-only-dispatch.md)：SSH worker 不本地回落。
- [../WORKFLOW.example.md](../WORKFLOW.example.md)：完整 workflow 示例。
- [ROADMAP.md](ROADMAP.md)：Web UI 演进路线。
