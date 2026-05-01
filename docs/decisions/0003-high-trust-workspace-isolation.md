---
date: 2026-05-01
status: accepted
tracks: [workspace, security]
---

## 背景

Concerto v1 面向受信环境。当前实现依赖每 issue 一个 workspace、严格路径校验、Codex sandbox 参数和 operator 配置，而不是完整 OS 级沙箱。

## 决策

保留高信任模型：agent 只在 per-issue workspace cwd 中运行，workspace path 必须位于 `workspace.root` 下，issue identifier 先 sanitize 后作为目录名。hook 视为受信 `WORKFLOW.md` 配置，在 workspace 内直接执行。需要更强隔离时，由进程外 OS、容器、VM、网络或远端 worker 提供。

## 放弃的方案

- 在 Concerto 内实现完整沙箱产品。
- 把 hook 改成不可信插件系统。
- 默认允许任意 workspace path 或跨 root 写入。

## 后果

实现简单、可调试，符合本地 orchestrator 目标。代价是不能向用户承诺系统级隔离；macOS GUI、Keychain、Simulator、网络和全机资源仍可能互相影响。
