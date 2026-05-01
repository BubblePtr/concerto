---
date: 2026-05-01
status: accepted
tracks: [tracker, dynamic-tool]
---

## 背景

Concerto 当前只实现 Linear tracker。agent 需要在无人值守流程中写评论、查 workflow state、推进 issue，但 orchestrator 不应硬编码业务状态推进。

## 决策

保留 `TrackerClient` 抽象，当前实现为 Linear。Linear token 直接写入 `Authorization` header，不加 `Bearer` 前缀；project 过滤使用 `slugId`。向 Codex app-server 广告一个 `linear_graphql` 动态工具，复用当前 Linear endpoint 和 auth，允许 agent 执行单个 GraphQL operation。

## 放弃的方案

- 在 orchestrator 中直接实现固定的状态推进流程。
- 在代码各处散落 Linear API 请求。
- 暴露任意外部系统工具或允许一次 `linear_graphql` 执行多个 operation。
- 给 Linear token 自动添加 `Bearer` 前缀。

## 后果

状态推进逻辑保持在 workflow/agent 层，tracker 查询和鉴权集中维护。代价是 workflow 必须明确告诉 agent 如何使用 `linear_graphql`，而且 raw GraphQL 工具需要保持输入校验和审查约束。
