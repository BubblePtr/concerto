---
date: 2026-05-01
status: accepted
tracks: [runtime, orchestration]
---

## 背景

Concerto 是 Symphony 的 Rust 实现，核心职责是长期运行、轮询 Linear、管理子进程和 workspace，并保持足够低的运行依赖。当前代码已经围绕 Rust 2024、Tokio、Clap、Serde 和 Tracing 展开。

## 决策

使用 Rust + Tokio 实现本地 daemon。CLI、配置解析、异步轮询、子进程、取消、HTTP dashboard 和测试都保留在一个 Rust crate 中。运行态保存在 orchestrator 内存里，重启恢复依赖 tracker 状态、workspace 和 startup cleanup。

## 放弃的方案

- 继续直接移植成 Elixir/Phoenix 服务。
- 引入持久数据库或外部队列保存 retry/session 状态。
- 把 Concerto 做成通用分布式 workflow engine。

## 后果

代码可以通过 `cargo test` 和 `cargo clippy --all-targets --all-features -- -D warnings` 做统一验证，部署依赖少。代价是进程重启后不会恢复内存 retry timer 或 live session，需要依赖 Linear 状态和 workspace 做幂等恢复。
