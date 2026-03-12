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

    pub async fn prepare(&self, issue: &Issue) -> AppResult<Workspace> {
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
            )
            .await?;
        }

        Ok(workspace)
    }

    pub async fn before_run(&self, workspace: &Workspace) -> AppResult<()> {
        self.run_hook(
            "before_run",
            self.hooks.before_run.as_deref(),
            &workspace.path,
        )
        .await
    }

    pub async fn after_run(&self, workspace: &Workspace) {
        if let Err(error) = self
            .run_hook(
                "after_run",
                self.hooks.after_run.as_deref(),
                &workspace.path,
            )
            .await
        {
            warn!(error = %error, path = %workspace.path.display(), "hook=after_run outcome=failed");
        }
    }

    pub async fn cleanup_terminal(&self, issue_identifier: &str) -> AppResult<()> {
        let workspace_key = sanitize_workspace_key(issue_identifier);
        let path = self.root.join(workspace_key);
        if !path.exists() {
            return Ok(());
        }

        ensure_path_within_root(&self.root, &path)?;
        if let Err(error) = self
            .run_hook("before_remove", self.hooks.before_remove.as_deref(), &path)
            .await
        {
            warn!(error = %error, path = %path.display(), "hook=before_remove outcome=failed");
        }
        fs::remove_dir_all(path)?;
        Ok(())
    }

    async fn run_hook(&self, name: &str, script: Option<&str>, cwd: &Path) -> AppResult<()> {
        let Some(script) = script else {
            return Ok(());
        };
        if script.trim().is_empty() {
            return Ok(());
        }

        info!(hook = name, cwd = %cwd.display(), "hook=start");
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
    use super::*;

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
}
