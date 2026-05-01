---
date: 2026-05-01
status: accepted
tracks: [workflow, config]
---

## 背景

Concerto 的行为需要由使用方仓库控制：Linear 状态流、agent prompt、workspace hook、Codex 参数和验证/交接约定都可能因仓库不同而变化。把这些策略写死在 orchestrator 会让 Concerto 变成业务状态机。

## 决策

`WORKFLOW.md` 是 repo-owned contract。YAML front matter 定义运行配置，Markdown body 是 Liquid prompt template。Concerto 启动时加载它，运行中监听变更并热重载；热重载失败时记录错误并保留最后一份有效配置。

## 放弃的方案

- 只通过 CLI flags 或环境变量配置所有行为。
- 把状态推进、评论、PR/land 流程硬编码进 orchestrator。
- 要求修改 workflow 后重启服务。

## 后果

仓库可以版本化自己的 agent 策略，Concerto 核心保持通用。代价是 `WORKFLOW.md` 必须写得自包含；无效配置会阻止新 dispatch 或热重载，但不会替 agent 弥补缺失的仓库侧工具链。
