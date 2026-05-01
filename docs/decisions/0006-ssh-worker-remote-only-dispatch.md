---
date: 2026-05-01
status: accepted
tracks: [worker, ssh, workspace]
---

## 背景

Concerto 支持在多个 SSH worker 上运行 agent。远端执行时，workspace root、Codex 可执行文件、认证和文件系统都属于远端环境；如果远端不可用时静默回落本地，会破坏 operator 对执行位置的判断。

## 决策

当 `worker.ssh_hosts` 非空时，所有 issue 都只在这些 host 上调度，不回落本地。`workspace.root` 解释为远端路径。retry 优先复用上一次 host；如果该 host 不可用，再选择有容量的 host。

## 放弃的方案

- SSH host 全满或失败时自动本地运行。
- 把远端 workspace path 当成本地 path canonicalize。
- 不记录或不暴露 worker host。

## 后果

执行位置明确，workspace 语义稳定，operator 可以按 host 排查问题。代价是 SSH 配置错误会阻止 dispatch，需要通过日志、snapshot 和 workflow 说明暴露出来。
