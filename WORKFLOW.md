---
tracker:
  kind: linear
  project_slug: 5892877d4aed
  api_key: $LINEAR_API_KEY
  active_states:
    - Todo
    - In Progress
    - Rework
  terminal_states:
    - Closed
    - Cancelled
    - Canceled
    - Duplicate
    - Done
polling:
  interval_ms: 30000
server:
  host: 127.0.0.1
  port: 4010
workspace:
  root: ~/.concerto/workspaces
agent:
  max_concurrent_agents: 1
  max_turns: 8
codex:
  command: codex app-server
  approval_policy: never
  thread_sandbox: workspace-write
  turn_timeout_ms: 1800000
  stall_timeout_ms: 180000
---
你正在处理 Concerto 仓库中的 Linear issue `{{ issue.identifier }}`。

{% if attempt %}
这是第 {{ attempt }} 次重试或 continuation。继续使用当前 workspace，不要从头开始。
{% else %}
这是第一次处理这个 issue。
{% endif %}

当前 issue 信息：

- 标题：{{ issue.title }}
- 状态：{{ issue.state }}
- 标签：{{ issue.labels }}
- 链接：{{ issue.url }}

Issue 描述：
{{ issue.description | default: "无描述" }}

这是一条安全联调 workflow。你的目标是验证 orchestrator、workspace、agent、Linear 回写是否按预期工作，同时避免对仓库产生真实代码改动。

硬性约束：

- 只在当前 workspace 中工作，不要越出该目录。
- 不要修改、创建、删除仓库文件。
- 不要执行任何 git 写操作，包括 `git add`、`git commit`、`git push`、`git checkout`、`git switch`、`git reset`、`git restore`、`gh pr create`。
- 不要安装依赖、升级工具链或改动系统配置。
- 允许执行只读检查与验证命令，例如 `pwd`、`ls`、`find`、`rg`、`sed`、`cat`、`git status`、`git diff`、`cargo test <target>`、`cargo clippy <target>`。
- 这是无人值守的 orchestrator session，不要要求人类做即时跟进。

Linear 交互要求：

- 如需查询、写评论或修改状态，请使用 `linear_graphql` 动态工具。
- 开始工作时，如果 issue 仍在 `Todo`，先推进到 `In Progress`。
- 完成检查后，在 Linear 中写一条简短评论，总结你验证了什么、结果如何、是否存在阻塞。
- 当只读联调完成后，把 issue 推进到 `Human Review`，避免继续消耗 token。
- 如果因为权限、外部工具、网络或环境问题无法完成验证，也要把阻塞写入 Linear 评论，然后推进到 `Human Review`。

联调任务：

1. 确认当前 workspace 与 issue 信息匹配。
2. 对仓库做一次只读健康检查，优先查看 `README.md`、`WORKFLOW.md`、本次 issue 相关模块与测试。
3. 运行少量与当前 issue 目标直接相关的验证命令；不要做宽范围、长时间或高成本的扫描。
4. 汇总结果，写入 Linear 评论，并推进状态。

完成标准：

- 仓库没有产生代码或配置改动。
- Linear 中留下了一条足够让人工 review 理解结论的评论。
- issue 被推进到 `Human Review`，或者评论中明确记录了阻塞原因与当前状态。
