use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::{process::Command, time::timeout};
use tracing::{info, warn};

use crate::{
    config::HooksConfig,
    domain::{Issue, Workspace},
    error::{AppError, AppResult},
    ssh,
};

#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
    hooks: HooksConfig,
}

impl WorkspaceManager {
    pub fn new(root: PathBuf, hooks: HooksConfig) -> Self {
        Self { root, hooks }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn workspace_path_for_issue(&self, issue_identifier: &str) -> PathBuf {
        self.root.join(sanitize_workspace_key(issue_identifier))
    }

    pub async fn prepare(&self, issue: &Issue, worker_host: Option<&str>) -> AppResult<Workspace> {
        match worker_host {
            Some(worker_host) => self.prepare_remote(issue, worker_host).await,
            None => self.prepare_local(issue).await,
        }
    }

    pub async fn before_run(
        &self,
        workspace: &Workspace,
        worker_host: Option<&str>,
    ) -> AppResult<()> {
        self.run_hook(
            "before_run",
            self.hooks.before_run.as_deref(),
            &workspace.path,
            worker_host,
        )
        .await
    }

    pub async fn after_run(&self, workspace: &Workspace, worker_host: Option<&str>) {
        if let Err(error) = self
            .run_hook(
                "after_run",
                self.hooks.after_run.as_deref(),
                &workspace.path,
                worker_host,
            )
            .await
        {
            warn!(error = %error, path = %workspace.path.display(), worker_host, "hook=after_run outcome=failed");
        }
    }

    pub async fn cleanup_terminal(
        &self,
        issue_identifier: &str,
        worker_host: Option<&str>,
    ) -> AppResult<()> {
        match worker_host {
            Some(worker_host) => self.cleanup_remote(issue_identifier, worker_host).await,
            None => self.cleanup_local(issue_identifier).await,
        }
    }

    async fn prepare_local(&self, issue: &Issue) -> AppResult<Workspace> {
        fs::create_dir_all(&self.root)?;
        let workspace_key = sanitize_workspace_key(&issue.identifier);
        let path = self.root.join(&workspace_key);
        ensure_path_within_root(&self.root, &path)?;

        let created_now = if path.exists() {
            false
        } else {
            fs::create_dir_all(&path)?;
            true
        };

        let workspace = Workspace {
            path,
            workspace_key,
            created_now,
        };

        if workspace.created_now {
            self.run_hook(
                "after_create",
                self.hooks.after_create.as_deref(),
                &workspace.path,
                None,
            )
            .await?;
        }

        Ok(workspace)
    }

    async fn prepare_remote(&self, issue: &Issue, worker_host: &str) -> AppResult<Workspace> {
        let workspace_key = sanitize_workspace_key(&issue.identifier);
        let path = self.root.join(&workspace_key);
        let remote_path = remote_path_string(&path)?;
        let (output, status) = ssh::run(
            worker_host,
            &format!("test -d {}", shell_escape(&remote_path)),
            None,
        )
        .await?;
        let created_now = if status == 0 {
            false
        } else {
            let (mkdir_output, mkdir_status) = ssh::run(
                worker_host,
                &format!("mkdir -p {}", shell_escape(&remote_path)),
                None,
            )
            .await?;
            if mkdir_status != 0 {
                return Err(AppError::Workspace(format!(
                    "remote workspace create failed on {worker_host}: {mkdir_output}"
                )));
            }
            if !output.is_empty() {
                info!(worker_host, output = %output.trim(), "workspace outcome=creating_remote");
            }
            true
        };

        let workspace = Workspace {
            path,
            workspace_key,
            created_now,
        };

        if workspace.created_now {
            self.run_hook(
                "after_create",
                self.hooks.after_create.as_deref(),
                &workspace.path,
                Some(worker_host),
            )
            .await?;
        }

        Ok(workspace)
    }

    async fn cleanup_local(&self, issue_identifier: &str) -> AppResult<()> {
        let path = self.workspace_path_for_issue(issue_identifier);
        if !path.exists() {
            return Ok(());
        }

        ensure_path_within_root(&self.root, &path)?;
        if let Err(error) = self
            .run_hook(
                "before_remove",
                self.hooks.before_remove.as_deref(),
                &path,
                None,
            )
            .await
        {
            warn!(error = %error, path = %path.display(), "hook=before_remove outcome=failed");
        }
        fs::remove_dir_all(path)?;
        Ok(())
    }

    async fn cleanup_remote(&self, issue_identifier: &str, worker_host: &str) -> AppResult<()> {
        let path = self.workspace_path_for_issue(issue_identifier);
        let remote_path = remote_path_string(&path)?;
        let (output, status) = ssh::run(
            worker_host,
            &format!("test -d {}", shell_escape(&remote_path)),
            None,
        )
        .await?;
        match status {
            0 => {}
            1 => return Ok(()),
            _ => {
                return Err(AppError::Workspace(format!(
                    "remote workspace probe failed on {worker_host}: {output}"
                )));
            }
        }

        if let Err(error) = self
            .run_hook(
                "before_remove",
                self.hooks.before_remove.as_deref(),
                &path,
                Some(worker_host),
            )
            .await
        {
            warn!(error = %error, path = %path.display(), worker_host, "hook=before_remove outcome=failed");
        }

        let (output, remove_status) = ssh::run(
            worker_host,
            &format!("rm -rf {}", shell_escape(&remote_path)),
            None,
        )
        .await?;
        if remove_status != 0 {
            return Err(AppError::Workspace(format!(
                "remote workspace cleanup failed on {worker_host}: {output}"
            )));
        }

        Ok(())
    }

    async fn run_hook(
        &self,
        name: &str,
        script: Option<&str>,
        cwd: &Path,
        worker_host: Option<&str>,
    ) -> AppResult<()> {
        let Some(script) = script else {
            return Ok(());
        };
        if script.trim().is_empty() {
            return Ok(());
        }

        info!(hook = name, cwd = %cwd.display(), worker_host, "hook=start");
        match worker_host {
            Some(worker_host) => self.run_remote_hook(name, script, cwd, worker_host).await,
            None => self.run_local_hook(name, script, cwd).await,
        }
    }

    async fn run_local_hook(&self, name: &str, script: &str, cwd: &Path) -> AppResult<()> {
        let mut child = Command::new("bash");
        child
            .arg("-lc")
            .arg(script)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = child.spawn()?;
        let output = timeout(self.hooks.timeout, child.wait_with_output())
            .await
            .map_err(|_| AppError::HookTimeout(name.to_string()))??;

        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(AppError::HookFailed(format!("{name}: {stderr}")))
    }

    async fn run_remote_hook(
        &self,
        name: &str,
        script: &str,
        cwd: &Path,
        worker_host: &str,
    ) -> AppResult<()> {
        let cwd = remote_path_string(cwd)?;
        let output = timeout(
            self.hooks.timeout,
            ssh::run(worker_host, script, Some(&cwd)),
        )
        .await
        .map_err(|_| AppError::HookTimeout(name.to_string()))??;

        if output.1 == 0 {
            return Ok(());
        }

        Err(AppError::HookFailed(format!("{name}: {}", output.0.trim())))
    }
}

pub fn sanitize_workspace_key(identifier: &str) -> String {
    identifier
        .chars()
        .map(|ch| match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' => ch,
            _ => '_',
        })
        .collect()
}

pub fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn ensure_path_within_root(root: &Path, path: &Path) -> AppResult<()> {
    let root_abs = absolutize(root)?;
    let path_abs = absolutize(path)?;
    if path_abs.starts_with(&root_abs) {
        return Ok(());
    }
    Err(AppError::Workspace(format!(
        "workspace path escapes root: {}",
        path.display()
    )))
}

fn remote_path_string(path: &Path) -> AppResult<String> {
    let value = path.to_string_lossy().to_string();
    if value.trim().is_empty() || value.contains(['\n', '\r', '\0']) {
        return Err(AppError::Workspace(format!(
            "invalid remote workspace path: {value:?}"
        )));
    }
    Ok(value)
}

fn absolutize(path: &Path) -> AppResult<PathBuf> {
    if path.exists() {
        return Ok(path.canonicalize()?);
    }

    let mut current = path;
    let mut suffix = Vec::new();
    while !current.exists() {
        let Some(name) = current.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        current = current
            .parent()
            .ok_or_else(|| AppError::Workspace(format!("invalid path: {}", path.display())))?;
    }

    let mut base = if current.exists() {
        current.canonicalize()?
    } else {
        std::env::current_dir()?
    };
    for segment in suffix.iter().rev() {
        base.push(segment);
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{Mutex, OnceLock},
        time::Duration,
    };

    use super::*;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn sanitizes_workspace_key() {
        assert_eq!(sanitize_workspace_key("ABC-123/hello"), "ABC-123_hello");
    }

    #[test]
    fn rejects_path_escape() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let path = temp.path().join("outside");
        let err = ensure_path_within_root(&root, &path).unwrap_err();
        assert!(matches!(err, AppError::Workspace(_)));
    }

    #[test]
    fn escapes_shell_single_quotes() {
        assert_eq!(shell_escape("printf 'ok'"), "'printf '\"'\"'ok'\"'\"''");
    }

    fn sample_issue() -> Issue {
        Issue {
            id: "issue-1".to_string(),
            identifier: "ABC-1".to_string(),
            title: "Test".to_string(),
            description: None,
            priority: Some(1),
            state: "Todo".to_string(),
            assignee_id: None,
            assigned_to_worker: true,
            branch_name: None,
            url: None,
            labels: Vec::new(),
            blocked_by: Vec::new(),
            created_at: None,
            updated_at: None,
        }
    }

    #[tokio::test]
    async fn before_run_ignores_missing_and_blank_scripts() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace {
            path: temp.path().join("workspace"),
            workspace_key: "ABC-1".to_string(),
            created_now: false,
        };
        fs::create_dir_all(&workspace.path).unwrap();

        let manager_none = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: None,
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );
        manager_none.before_run(&workspace, None).await.unwrap();

        let manager_blank = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: Some("   ".to_string()),
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );
        manager_blank.before_run(&workspace, None).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_marks_first_create_and_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let manager = WorkspaceManager::new(
            temp.path().join("root"),
            HooksConfig {
                after_create: None,
                before_run: None,
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );

        let first = manager.prepare(&sample_issue(), None).await.unwrap();
        assert!(first.created_now);

        let second = manager.prepare(&sample_issue(), None).await.unwrap();
        assert!(!second.created_now);
    }

    #[tokio::test]
    async fn hook_timeout_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace {
            path: temp.path().join("workspace"),
            workspace_key: "ABC-1".to_string(),
            created_now: false,
        };
        fs::create_dir_all(&workspace.path).unwrap();
        let manager = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: Some("sleep 1".to_string()),
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(50),
            },
        );

        let err = manager.before_run(&workspace, None).await.unwrap_err();
        assert!(matches!(err, AppError::HookTimeout(name) if name == "before_run"));
    }

    #[tokio::test]
    async fn hook_failure_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace {
            path: temp.path().join("workspace"),
            workspace_key: "ABC-1".to_string(),
            created_now: false,
        };
        fs::create_dir_all(&workspace.path).unwrap();
        let manager = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: Some("echo fail >&2; exit 7".to_string()),
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );

        let err = manager.before_run(&workspace, None).await.unwrap_err();
        assert!(matches!(err, AppError::HookFailed(message) if message.contains("before_run")));
    }

    #[tokio::test]
    async fn after_run_failure_is_swallowed() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace {
            path: temp.path().join("workspace"),
            workspace_key: "ABC-1".to_string(),
            created_now: false,
        };
        fs::create_dir_all(&workspace.path).unwrap();
        let manager = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: None,
                after_run: Some("echo fail >&2; exit 9".to_string()),
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );

        manager.after_run(&workspace, None).await;
    }

    #[tokio::test]
    async fn cleanup_terminal_missing_directory_is_noop() {
        let temp = tempfile::tempdir().unwrap();
        let manager = WorkspaceManager::new(
            temp.path().to_path_buf(),
            HooksConfig {
                after_create: None,
                before_run: None,
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );

        manager.cleanup_terminal("ABC-1", None).await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn cleanup_remote_reports_probe_failures() {
        let _guard = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let fake_ssh = temp.path().join("ssh");
        let previous_path = env::var("PATH").ok();

        fs::write(
            &fake_ssh,
            "#!/bin/sh\nprintf 'probe failed\\n' >&2\nexit 255\n",
        )
        .unwrap();
        fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

        unsafe {
            env::set_var(
                "PATH",
                format!(
                    "{}:{}",
                    temp.path().display(),
                    previous_path.clone().unwrap_or_default()
                ),
            );
        }

        let manager = WorkspaceManager::new(
            PathBuf::from("/remote/root"),
            HooksConfig {
                after_create: None,
                before_run: None,
                after_run: None,
                before_remove: None,
                timeout: Duration::from_millis(100),
            },
        );

        let error = manager
            .cleanup_terminal("ABC-1", Some("worker-01:2200"))
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::Workspace(message) if message.contains("probe failed")));

        match previous_path {
            Some(path) => unsafe { env::set_var("PATH", path) },
            None => unsafe { env::remove_var("PATH") },
        }
    }
}
