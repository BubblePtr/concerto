use tokio::process::{Child, Command};

use crate::{
    error::{AppError, AppResult},
    workspace::shell_escape,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct SshTarget {
    destination: String,
    port: Option<String>,
}

pub async fn run(host: &str, command: &str, cwd: Option<&str>) -> AppResult<(String, i32)> {
    let executable = ssh_executable()?;
    let mut process = Command::new(executable);
    process.args(ssh_args(host, command, cwd));
    let output = process.output().await.map_err(map_spawn_error)?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((combined, output.status.code().unwrap_or_default()))
}

pub fn start_port(host: &str, command: &str, cwd: Option<&str>) -> AppResult<Child> {
    let executable = ssh_executable()?;
    let mut process = Command::new(executable);
    process
        .args(ssh_args(host, command, cwd))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    process.process_group(0);

    process.spawn().map_err(map_spawn_error)
}

pub fn remote_shell_command(command: &str, cwd: Option<&str>) -> String {
    let command = match cwd {
        Some(cwd) if !cwd.trim().is_empty() => {
            format!("cd {} && {}", shell_escape(cwd), command)
        }
        _ => command.to_string(),
    };
    format!("bash -lc {}", shell_escape(&command))
}

fn ssh_executable() -> AppResult<String> {
    Ok("ssh".to_string())
}

fn ssh_args(host: &str, command: &str, cwd: Option<&str>) -> Vec<String> {
    let target = parse_target(host);
    let mut args = Vec::new();
    if let Ok(config_path) = std::env::var("CONCERTO_SSH_CONFIG")
        && !config_path.trim().is_empty()
    {
        args.push("-F".to_string());
        args.push(config_path);
    }
    args.push("-T".to_string());
    if let Some(port) = target.port {
        args.push("-p".to_string());
        args.push(port);
    }
    args.push(target.destination);
    args.push(remote_shell_command(command, cwd));
    args
}

fn parse_target(target: &str) -> SshTarget {
    let trimmed = target.trim();
    if let Some((destination, port)) = trimmed.rsplit_once(':')
        && !destination.is_empty()
        && port.chars().all(|ch| ch.is_ascii_digit())
        && (!destination.contains(':') || bracketed_host(destination))
    {
        return SshTarget {
            destination: destination.to_string(),
            port: Some(port.to_string()),
        };
    }

    SshTarget {
        destination: trimmed.to_string(),
        port: None,
    }
}

fn bracketed_host(destination: &str) -> bool {
    destination.contains('[') && destination.contains(']')
}

fn map_spawn_error(error: std::io::Error) -> AppError {
    if error.kind() == std::io::ErrorKind::NotFound {
        AppError::SshNotFound
    } else {
        AppError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        sync::{Mutex, OnceLock},
    };

    use super::*;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parses_host_port_targets() {
        let target = parse_target("worker-01:2200");
        assert_eq!(target.destination, "worker-01");
        assert_eq!(target.port.as_deref(), Some("2200"));
    }

    #[test]
    fn keeps_user_prefix_when_parsing_targets() {
        let target = parse_target("root@127.0.0.1:2200");
        assert_eq!(target.destination, "root@127.0.0.1");
        assert_eq!(target.port.as_deref(), Some("2200"));
    }

    #[test]
    fn keeps_unbracketed_ipv6_targets_intact() {
        let target = parse_target("::1:2200");
        assert_eq!(target.destination, "::1:2200");
        assert_eq!(target.port, None);
    }

    #[test]
    fn keeps_bracketed_ipv6_host_and_port() {
        let target = parse_target("root@[::1]:2200");
        assert_eq!(target.destination, "root@[::1]");
        assert_eq!(target.port.as_deref(), Some("2200"));
    }

    #[test]
    fn escapes_embedded_single_quotes() {
        assert_eq!(
            remote_shell_command("printf 'hello'", None),
            "bash -lc 'printf '\"'\"'hello'\"'\"''"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn run_returns_error_when_ssh_is_missing() {
        let _guard = env_lock();
        let previous_path = env::var("PATH").ok();
        unsafe {
            env::set_var("PATH", "/definitely/missing");
        }

        let error = run("localhost", "printf ok", None).await.unwrap_err();
        assert!(matches!(error, AppError::SshNotFound));

        match previous_path {
            Some(path) => unsafe { env::set_var("PATH", path) },
            None => unsafe { env::remove_var("PATH") },
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn start_port_uses_host_port_and_remote_shell() {
        let _guard = env_lock();
        let temp = tempfile::tempdir().unwrap();
        let trace_file = temp.path().join("ssh.trace");
        let fake_ssh = temp.path().join("ssh");
        let previous_path = env::var("PATH").ok();
        let previous_config = env::var("CONCERTO_SSH_CONFIG").ok();

        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\nprintf 'ARGV:%s\\n' \"$*\" >> {}\nprintf 'ready\\n'\n",
                trace_file.display()
            ),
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
            env::set_var("CONCERTO_SSH_CONFIG", "/tmp/concerto-test-ssh-config");
        }

        let mut child = start_port("worker-01:2200", "printf ok", Some("/remote/work")).unwrap();
        let _ = child.wait().await;

        let trace = fs::read_to_string(trace_file).unwrap();
        assert!(trace.contains("-F /tmp/concerto-test-ssh-config"));
        assert!(trace.contains("-T -p 2200 worker-01 bash -lc"));
        assert!(trace.contains("/remote/work"));
        assert!(trace.contains("printf ok"));

        match previous_path {
            Some(path) => unsafe { env::set_var("PATH", path) },
            None => unsafe { env::remove_var("PATH") },
        }
        match previous_config {
            Some(path) => unsafe { env::set_var("CONCERTO_SSH_CONFIG", path) },
            None => unsafe { env::remove_var("CONCERTO_SSH_CONFIG") },
        }
    }
}
