# Concerto

Concerto 是 Symphony 的 Rust 版本实现。它是一个长期运行的本地编排服务，负责从 Linear 拉取活跃
issue，为每个 issue 准备隔离 workspace，并在本地或 SSH worker 上驱动 Codex app-server 完成自动化开发流程。

当前实现已经补齐 Symphony 参考闭环里的关键底座能力：

- Core orchestration：轮询、并发控制、continuation retry、指数退避重试
- `WORKFLOW.md` 解析与热重载
- Linear 读写集成
- assignee 路由
- `linear_graphql` 动态工具注入
- workspace 生命周期与 hook 执行（含 SSH worker）
- SSH worker 分发与 host-aware retry
- Codex app-server stdio 协议集成
- 结构化日志

当前仍不包含：

- Phoenix 风格的富观测 dashboard
- repo-local skills 本身（例如 `linear` / `land`），这些需要由使用方仓库自行提供

## 闭环模型

Concerto 本身仍然是 scheduler/runner，不在 orchestrator 里硬编码业务状态推进。真实闭环通过：

- workflow prompt
- Codex app-server session
- `linear_graphql` 动态工具
- Linear 工作流状态

默认推荐的 Linear 状态流与 Symphony Elixir 一致：

- `Todo`
- `In Progress`
- `Human Review`
- `Merging`
- `Rework`
- `Done`

其中：

- `Todo` / `In Progress` / `Merging` / `Rework` 属于 active states
- `Human Review` 是人工 handoff 态，不会继续 dispatch
- `Done` / `Closed` / `Cancelled` / `Canceled` / `Duplicate` 属于 terminal states
  这里同时保留 `Cancelled` 和 `Canceled`，是为了兼容 Linear 工作流里常见的英式/美式两种拼写。

这意味着：

- agent 完成实现与验证后，应把 issue 推到 `Human Review`
- 人工批准后，把 issue 推到 `Merging`
- agent 在 `Merging` 中执行 land 流程，完成后推到 `Done`

如果你的仓库没有等效的 Linear/PR/tooling skills，仍然可以使用 Concerto，但需要自己在 workflow 中补齐这条闭环。

## Trust Model

Concerto v1 仍然面向受信环境，但默认值已收敛到更保守的 safer defaults：

- `approval_policy` 默认拒绝 sandbox/rules/mcp elicitations 审批
- `thread_sandbox` 默认 `workspace-write`
- `turn_sandbox_policy` 默认按 issue workspace 动态生成 `workspaceWrite`
- 真正的用户输入请求立即失败，避免会话无限挂起
- hook 脚本被视为受信配置，直接在 workspace 中执行
- 安全基线依赖 workspace 根目录约束、每个 issue 的隔离目录和显式路径校验
- 若配置了 `worker.ssh_hosts`，`workspace.root` 将解释为远端路径，且不会回落到本地执行

这不是沙箱产品。若要运行在更严格环境，应在进程外增加 OS / 容器 / 网络层隔离。

## 运行要求

- Rust 1.89+
- 可访问的 Linear GraphQL endpoint
- 可运行的 `codex app-server`，或在 `WORKFLOW.md` 中覆盖 `codex.command`
- `LINEAR_API_KEY` 环境变量，或在 `WORKFLOW.md` 中显式配置 `tracker.api_key`
- 如需按 assignee 路由，可配置 `tracker.assignee` 或 `LINEAR_ASSIGNEE`
- 如需远端执行，目标 SSH host 需要可达、具备可写 workspace 根目录，以及可运行 `codex app-server`
- 仓库侧若要完整闭环，需提供等效的 Linear / PR / land 工具链或 skills

## 最小 `WORKFLOW.md`

```md
---
tracker:
  kind: linear
  project_slug: demo
  assignee: $LINEAR_ASSIGNEE
  active_states:
    - Todo
    - In Progress
    - Merging
    - Rework
polling:
  interval_ms: 30000
workspace:
  root: /tmp/concerto_workspaces
agent:
  max_concurrent_agents: 4
  max_turns: 20
codex:
  command: codex app-server
---
你正在处理 Linear issue {{ issue.identifier }}: {{ issue.title }}
完成实现与验证后，请通过 `linear_graphql` 将 issue 推进到下一个正确状态。
```

默认情况下：

- `codex.approval_policy` 会使用 safer reject policy
- `codex.thread_sandbox` 会使用 `workspace-write`
- `codex.turn_sandbox_policy` 会按 workspace 自动生成
- 当配置 `worker.ssh_hosts` 时，issue 只会在这些 SSH host 上调度，不会回落本地

更完整的闭环示例见 [`WORKFLOW.example.md`](/Users/void/code/opensource/concerto/WORKFLOW.example.md)。

## 启动

```bash
cargo run -- run --workflow /abs/path/to/WORKFLOW.md
```

如果不传 `--workflow`，默认读取当前工作目录下的 `WORKFLOW.md`。

## 与 Symphony Elixir 的对齐程度

本仓库当前已对齐：

- `linear_graphql` 动态工具广告与执行
- Linear 写回能力
- `tracker.assignee` / `LINEAR_ASSIGNEE` 路由
- `Human Review / Merging / Rework` 状态闭环
- SSH worker 与 host-aware retry
- active / terminal 状态驱动的调度与回收

本仓库当前未对齐：

- Phoenix dashboard
- 仓库侧 skills、PR 媒体上传、land skill 实现本身

## Git Hook

仓库自带 `pre-commit` hook，会在提交前执行：

```bash
cargo clippy --all-targets --all-features -- -D warnings
```

只要 `clippy` 不通过，commit 就会被拦截。若本地还没有启用仓库内 hook，可执行：

```bash
git config core.hooksPath .githooks
```

## 行为说明

- 启动时会先校验配置；失败则直接退出
- `WORKFLOW.md` 变更会触发热重载；无效配置不会使服务崩溃，而是保留最后一份有效配置
- worker 正常退出后会在约 1 秒后再次检查 issue 是否仍 active；若仍 active，会重新调度
- 失败会按指数退避重试，直到 issue 脱离 active 状态
- 若配置了 `worker.ssh_hosts`，调度会按 host 容量选择目标 host，并优先复用上一次 retry 的 host
- issue 进入 terminal state 后，对应 workspace 会在 reconciliation 或下次启动时清理
- 如果 workflow/skills 正确把 issue 推到 `Human Review`，Concerto 会自然停止继续为该 issue 消耗 token

## 失败语义

- `WORKFLOW.md` 读取或 YAML 解析失败：阻止新 dispatch
- tracker 拉取失败：当前 tick 跳过 dispatch，等待下次轮询
- hook 的 `after_create` / `before_run` 失败：当前 attempt 失败并重试
- Codex 请求真正的用户输入：当前 attempt 立即失败
- agent turn 失败、超时、进程退出、stalled：当前 attempt 失败并重试
- 动态工具调用失败：turn 继续，agent 可自行处理失败结果
