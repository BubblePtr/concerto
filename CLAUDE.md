# CLAUDE.md

本文件是 agent 进入 Concerto 仓库后的第一入口。先读本文件，再按需要读 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)、[docs/decisions/](docs/decisions/) 和 [SPEC.md](SPEC.md)。

## 技术栈

- Rust 2024 edition，Rust 1.89+：适合实现长期运行、低依赖、可编译验证的本地 orchestrator。
- Tokio + tokio-util：承载轮询、子进程、超时、取消和多 worker 异步执行。
- Clap：提供 `concerto run` CLI 和环境变量友好的启动入口。
- Serde / serde_yaml / serde_json：解析 `WORKFLOW.md` front matter、Codex/Linear JSON 协议和 snapshot。
- Liquid：渲染 issue-aware prompt template，保持 workflow prompt 可由仓库维护。
- Reqwest + rustls + graphql-parser：访问 Linear GraphQL，并校验 `linear_graphql` 动态工具输入。
- Notify：监听 `WORKFLOW.md` 变更并触发热重载。
- Axum：提供轻量本地 dashboard 和 JSON API，避免引入独立前端应用。
- Tracing：输出 operator 可读的结构化日志。

## 硬约束

1. 不要把 Concerto 改成业务状态机；orchestrator 只负责调度、重试和 reconciliation，Linear 评论/状态推进由 workflow prompt、agent 和工具完成。原因：闭环策略属于使用方仓库，不属于 runner 核心。
2. 不要弱化 workspace 边界检查，尤其不要允许 issue workspace 跳出 `workspace.root`。原因：当前安全基线依赖每 issue 目录和显式路径校验。
3. 不要把当前 trust model 描述或实现成强沙箱。原因：本项目只提供 workspace 级隔离和 Codex sandbox 参数，系统级隔离必须由 OS、容器、VM 或远端机器承担。
4. 不要在配置了 `worker.ssh_hosts` 时静默回落本地执行。原因：远端 worker 是明确调度边界，回落会破坏 operator 对执行位置和 workspace 路径的预期。
5. 不要让真实用户输入请求挂住无人值守 session。原因：Concerto 是 daemon，`item/tool/requestUserInput` 必须快速失败并进入 retry/人工接手路径。
6. 不要把 hook 当成不可信插件系统来重构。原因：v1 明确把 hook 视为受信 workflow 配置，直接在 workspace 中执行；安全加固应先写 ADR。
7. 不要引入持久数据库、队列系统或通用 workflow engine 来解决局部状态问题。原因：当前设计要求重启后依靠 tracker 状态、workspace 和 startup cleanup 恢复。
8. 不要引入独立 SPA/React/Vite 前端作为 dashboard 的默认演进路径。原因：当前 Web UI 是服务优先的 operator 面板，路线图倾向 `axum` + server-rendered HTML + htmx/SSE。
9. 不要绕开 `TrackerClient` 抽象直接散落 Linear API 调用。原因：Linear schema 会漂移，查询、鉴权和 payload 归一化必须集中维护。
10. 不要扩大 `linear_graphql` 为任意外部系统工具。原因：它的语义是复用当前 Linear tracker 鉴权执行单个 Linear GraphQL operation。

## 知识地图

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)：当前架构、模块分层、主流程、关键协议、失败语义和当前状态。
- [docs/decisions/](docs/decisions/)：ADR。记录以后容易重复争论或踩坑的设计选择。
- [SPEC.md](SPEC.md)：语言无关的 Symphony/Concerto 行为规格。实现细节不清时用它判断语义，但最终仍以当前代码为准。
- [WORKFLOW.example.md](WORKFLOW.example.md)：推荐 workflow 配置和 prompt 约定示例。
- [docs/ROADMAP.md](docs/ROADMAP.md)：Web UI 演进路线，主要用于判断 dashboard 相关变更是否过重。

## 勿踩

- Linear 鉴权不要加 `Bearer` 前缀。曾经会导致 live smoke test 失败；避免方式是统一走 `LinearTrackerClient::post_graphql`，它使用原始 token 写入 `Authorization` header。
- Codex `approval_policy` 不要回到旧 object-form `reject` 配置。曾经会被 app-server 拒绝；避免方式是默认使用字符串 `never`，新增策略前先用当前 app-server 验证。
- SSH worker 的 `workspace.root` 是远端路径，不是 orchestrator 本机路径。踩法是本地 canonicalize 远端路径；避免方式是远端场景保留路径字符串并通过 SSH 执行。
- `Human Review` 不是 terminal state。踩法是把实现完成等同于 `Done` 或继续 dispatch；避免方式是把它视为人工 handoff 态，从 active states 中排除。
- 正常 worker 退出后仍会安排短 continuation retry。踩法是以为一次正常退出就释放 issue；避免方式是检查 issue 是否仍 active，仍 active 才继续同一 workspace。
- `after_run` 和 `before_remove` 失败只记录警告。踩法是让清理 hook 失败阻断状态释放；避免方式是保持 hook 失败语义和测试一致。
- `Todo` issue 有未终止 blocker 时不能 dispatch。踩法是只看 state 和 assignee；避免方式是保留 blocker 与 terminal state 的交叉检查。
- `linear_graphql` 只接受一个 GraphQL operation，`variables` 必须是对象。踩法是传多 operation 文档或数组变量；避免方式是依赖 `dynamic_tool.rs` 的归一化与校验。
- README 不再承载完整技术说明。踩法是在 README 里复制架构细节导致过期；避免方式是更新 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) 或 ADR，并在 README 保持入口指针。
