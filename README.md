# Concerto

Concerto 是 Symphony 的 Rust 版本实现。它是一个长期运行的本地服务，负责从 Linear 拉取活跃 issue，为每个 issue 准备隔离 workspace，并在该 workspace 内驱动 Codex app-server 完成自动化开发流程。

## 当前范围

- 核心调度能力：轮询、并发控制、重试与 continuation retry
- `WORKFLOW.md` 解析与动态重载
- Linear 只读集成
- workspace 生命周期与 hook 执行
- Codex app-server stdio 协议集成
- 结构化日志

当前不包含：

- HTTP dashboard / JSON API
- SSH worker 分发
- `linear_graphql` 动态工具

## Trust Model

Concerto v1 默认面向高信任环境：

- Codex 审批请求自动批准
- 用户输入请求立即失败，避免会话无限挂起
- hook 脚本被视为受信配置，直接在 workspace 中执行
- 安全基线依赖 workspace 根目录约束、每个 issue 的隔离目录和显式路径校验

这不是沙箱产品。若要运行在更严格环境，应在进程外增加 OS / 容器 / 网络层隔离。

## 运行要求

- Rust 1.89+
- 可访问的 Linear GraphQL endpoint
- 可运行的 `codex app-server`，或在 `WORKFLOW.md` 里覆盖 `codex.command`
- `LINEAR_API_KEY` 环境变量，或在 `WORKFLOW.md` 中显式配置 `tracker.api_key`

## 最小 `WORKFLOW.md`

```md
---
tracker:
  kind: linear
  project_slug: demo
polling:
  interval_ms: 30000
workspace:
  root: /tmp/concerto_workspaces
agent:
  max_concurrent_agents: 4
  max_turns: 20
codex:
  command: codex app-server
  approval_policy: never
  thread_sandbox: danger-full-access
  turn_sandbox_policy: danger-full-access
---
你正在处理 Linear issue {{ issue.identifier }}: {{ issue.title }}
请在当前 workspace 内完成实现、测试和必要验证。
```

## 启动

```bash
cargo run -- run --workflow /abs/path/to/WORKFLOW.md
```

如果不传 `--workflow`，默认读取当前工作目录下的 `WORKFLOW.md`。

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
- 服务运行期间如果 `WORKFLOW.md` 变更，会尝试热重载；无效配置不会使服务崩溃，而是保留最后一份有效配置
- worker 正常退出后会在约 1 秒后再次检查 issue 是否仍 active；若仍 active，会重新调度
- 失败会按指数退避重试，直到 issue 脱离 active 状态
- issue 进入 terminal state 后，对应 workspace 会在 reconciliation 或下次启动清理

## 失败语义

- `WORKFLOW.md` 读取或 YAML 解析失败：阻止新 dispatch
- tracker 拉取失败：当前 tick 跳过 dispatch，等待下次轮询
- hook 的 `after_create` / `before_run` 失败：当前 attempt 失败并重试
- Codex 请求用户输入：当前 attempt 立即失败
- agent turn 失败、超时、进程退出、stalled：当前 attempt 失败并重试
