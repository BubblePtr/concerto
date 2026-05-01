pub mod agent;
pub mod config;
pub mod domain;
pub mod dynamic_tool;
pub mod error;
pub mod logging;
pub mod orchestrator;
pub mod ssh;
pub mod tracker;
pub mod web;
pub mod workflow;
pub mod workspace;

#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
