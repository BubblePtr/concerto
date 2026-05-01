# Concerto

Concerto 是 Symphony 的 Rust 版本实现：一个长期运行的本地编排服务，持续从 Linear 拉取活跃 issue，为每个 issue 准备隔离 workspace，并在本地或 SSH worker 上驱动 `codex app-server` 完成自动化开发流程。

本 README 只保留启动与操作入口。架构、协议、状态机、失败语义和设计边界已经收编到 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)；设计决策记录见 [docs/decisions/](docs/decisions/)；agent 入口规则见 [CLAUDE.md](CLAUDE.md)。

## 当前能力

- 轮询 Linear、按 active states 调度 issue，并做并发控制
- `WORKFLOW.md` 解析、Liquid prompt 渲染与热重载
- Linear 读写集成和 `linear_graphql` 动态工具注入
- 每个 issue 一个 workspace，支持生命周期 hook
- 本地执行或 SSH worker 执行，含 host-aware retry
- Codex app-server stdio 协议、turn loop、超时、stall 检测和自动审批处理
- 结构化日志和可选本地 HTTP dashboard/API

当前仍不包含 Phoenix 风格的富观测 dashboard，也不提供 repo-local skills 本身；仓库侧 Linear / PR / land 能力需要由使用方仓库或 workflow 提供。

## 运行要求

- Rust 1.89+
- 可访问的 Linear GraphQL endpoint
- 可运行的 `codex app-server`，或在 `WORKFLOW.md` 中覆盖 `codex.command`
- `LINEAR_API_KEY` 环境变量，或在 `WORKFLOW.md` 中显式配置 `tracker.api_key`
- 如需按 assignee 路由，可配置 `tracker.assignee` 或 `LINEAR_ASSIGNEE`
- 如需远端执行，目标 SSH host 需要可达、具备可写 workspace 根目录，并能运行 `codex app-server`

## 最小 WORKFLOW.md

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
  root: ~/.concerto/workspaces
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

- `codex.approval_policy` 使用 `never`
- `codex.thread_sandbox` 使用 `workspace-write`
- `codex.turn_sandbox_policy` 按 issue workspace 自动生成 `workspaceWrite`
- 配置 `worker.ssh_hosts` 后，issue 只会在这些 SSH host 上调度，不会回落本地

更完整的闭环示例见 [WORKFLOW.example.md](WORKFLOW.example.md)。

## 启动

```bash
cargo run -- run --workflow /abs/path/to/WORKFLOW.md
```

如果不传 `--workflow`，默认读取当前工作目录下的 `WORKFLOW.md`。

如需启用本地 dashboard/API：

```bash
cargo run -- run --workflow /abs/path/to/WORKFLOW.md --port 3000
```

## 验证

```bash
cargo test
cargo clippy --all-targets --all-features -- -D warnings
```

仓库自带 `pre-commit` hook，会在提交前执行同一条 clippy 命令。若本地还没有启用仓库内 hook：

```bash
git config core.hooksPath .githooks
```
