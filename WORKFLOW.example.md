---
tracker:
  kind: linear
  project_slug: demo
  api_key: $LINEAR_API_KEY
polling:
  interval_ms: 30000
workspace:
  root: /tmp/concerto_workspaces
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
  approval_policy: never
  thread_sandbox: danger-full-access
  turn_sandbox_policy: danger-full-access
  turn_timeout_ms: 3600000
  stall_timeout_ms: 300000
---
你正在处理 Linear issue {{ issue.identifier }}: {{ issue.title }}

Issue 描述：
{{ issue.description | default: "无描述" }}

{% if attempt %}
这是第 {{ attempt }} 次重试或 continuation。
{% else %}
这是第一次处理这个 issue。
{% endif %}

要求：
- 只在当前 workspace 中工作，不要越出该目录。
- 先理解问题，再实现最小可维护修复。
- 运行相关测试或验证命令，并确保结果可信。
- 如果失败，明确写出失败原因、阻塞点和下一步建议。
