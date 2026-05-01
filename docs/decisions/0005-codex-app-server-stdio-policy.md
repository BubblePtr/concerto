---
date: 2026-05-01
status: accepted
tracks: [agent, codex]
---

## 背景

Concerto 通过本地或远端子进程驱动 `codex app-server`。daemon 环境不能等待交互式审批或用户输入，否则 issue 会无限挂起。

## 决策

通过 stdio 启动并管理 `codex app-server`：先 `initialize`，再 `thread/start`，随后按 turn loop 发送 `turn/start`。默认 `approval_policy` 为字符串 `never`，`thread_sandbox` 为 `workspace-write`，turn sandbox 默认按 workspace 生成 object-form `workspaceWrite`。命令和文件修改审批请求自动批准 for session；真实用户输入请求快速失败。

## 放弃的方案

- 使用旧 object-form `approval_policy.reject` 默认配置。
- 让 app-server 用户输入请求挂起等待 operator。
- 每个 continuation 都重发完整原始 prompt。
- 把动态工具失败升级为整个 turn 的强制失败。

## 后果

无人值守流程可持续运行，失败会进入 retry 或人工接手路径。代价是 workflow 和 trust model 必须清楚说明自动审批的安全含义，且 Codex 协议变更需要用集成测试锁住。
