---
tracker:
  kind: linear
  project_slug: demo
  api_key: $LINEAR_API_KEY
  assignee: $LINEAR_ASSIGNEE
  active_states:
    - Todo
    - In Progress
    - Merging
    - Rework
  terminal_states:
    - Closed
    - Cancelled
    - Canceled
    - Duplicate
    - Done
polling:
  interval_ms: 30000
workspace:
  root: /tmp/concerto_workspaces
worker:
  ssh_hosts:
    - worker-01:2222
    - worker-02:2222
  max_concurrent_agents_per_host: 2
hooks:
  before_run: |
    echo "Preparing workspace in $PWD"
  after_run: |
    echo "Finished workspace run in $PWD"
agent:
  max_concurrent_agents: 4
  max_turns: 20
codex:
  command: codex app-server
  approval_policy:
    reject:
      sandbox_approval: true
      rules: true
      mcp_elicitations: true
  thread_sandbox: workspace-write
  turn_timeout_ms: 3600000
  stall_timeout_ms: 300000
---
你正在处理 Linear issue `{{ issue.identifier }}`。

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

工作约束：

- 只在当前 workspace 中工作，不要越出该目录。
- 这是无人值守的 orchestrator session，不要要求人类做即时跟进。
- 如需修改 Linear 状态、写入工作记录或查询工作流状态，请使用 `linear_graphql` 动态工具。
- 如果仓库没有等效的 `linear` / `land` skill 或 MCP 工具，请在当前仓库自行提供等价能力。

状态流要求：

- `Todo`：先推进到 `In Progress`，然后开始分析、实现和验证。
- `In Progress`：持续执行，直到实现、验证、PR/评论整理完成。
- `Human Review`：不要继续编码；等待人工 review 决策。
- `Rework`：按 review 反馈继续修正，再回到验证与 handoff。
- `Merging`：执行仓库约定的 land/merge 流程，完成后推进到 `Done`。
- `Done`：停止，不做额外修改。

说明：

- `Cancelled` 和 `Canceled` 同时出现在 terminal states 中，是为了兼容 Linear 里常见的两种拼写；如果你的团队只使用其中一种，可以删掉另一项。

完成标准：

- 先复现问题，再做最小可维护修复。
- 运行与改动范围匹配的测试或验证命令，并记录结果。
- 更新 Linear 中的工作记录或评论，让人工 review 能看到当前结论和证据。
- 当实现和验证完成后，把 issue 推进到 `Human Review`，避免继续消耗 token。
- 如果缺少必须的权限、密钥或外部工具，明确记录阻塞原因，并把 issue 推进到合适的人工接手状态。
