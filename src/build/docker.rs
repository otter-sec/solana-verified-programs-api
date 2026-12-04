//! Per-build Docker ownership. Creation is gated against cleanup across processes.

use crate::errors::{ApiError, Result};
use std::{
    fs::{File, OpenOptions, TryLockError},
    os::unix::fs::{FileExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{process::Command, sync::OwnedSemaphorePermit};
use uuid::Uuid;

const REAL: &str = "SOL_VERIFY_DOCKER_REAL";
const GATE: &str = "SOL_VERIFY_DOCKER_GATE";
const LABEL: &str = "SOL_VERIFY_DOCKER_LABEL";
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
static SHIM: Mutex<Option<TempDir>> = Mutex::new(None);

#[doc(hidden)]
pub struct BuildContainers {
    job: Option<Job>,
    permit: Arc<OwnedSemaphorePermit>,
}

struct Job {
    dir: TempDir,
    docker: PathBuf,
    gate: Arc<File>,
    label: String,
}

fn shim_directory(helper: &Path, path: &std::ffi::OsStr) -> std::io::Result<PathBuf> {
    let mut shim = SHIM
        .lock()
        .map_err(|_| std::io::Error::other("Docker shim lock poisoned"))?;
    let valid = shim.as_ref().is_some_and(|dir| {
        std::fs::read_link(dir.path().join("docker")).is_ok_and(|target| target == helper)
    });
    if !valid {
        let dir = tempfile::Builder::new()
            .prefix("sol-verify-docker-shim-")
            .tempdir()?;
        std::os::unix::fs::symlink(helper, dir.path().join("docker"))?;
        // Snapshot the executable search path with Docker replaced. There is
        // deliberately no fallback PATH: deleting this directory must cause
        // command lookup to fail, never launch an unlabelled real Docker.
        for source in std::env::split_paths(path) {
            let Ok(entries) = std::fs::read_dir(&source) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let destination = dir.path().join(&name);
                if name == "docker" || destination.symlink_metadata().is_ok() {
                    continue;
                }
                let Ok(metadata) = std::fs::metadata(entry.path()) else {
                    continue;
                };
                if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
                    std::os::unix::fs::symlink(std::path::absolute(entry.path())?, destination)?;
                }
            }
        }
        *shim = Some(dir);
    }
    // Keep the shim for the API's lifetime. Late CLI commands must fail on a
    // missing/closed gate, never fall through PATH to the real Docker binary.
    Ok(shim.as_ref().unwrap().path().to_path_buf())
}

impl BuildContainers {
    pub async fn prepare(cmd: &mut Command, permit: OwnedSemaphorePermit) -> Result<Self> {
        let path = cmd
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .and_then(|(_, value)| value.map(|value| value.to_owned()))
            .unwrap_or_else(|| std::env::var_os("PATH").unwrap_or_default());
        let (job, shim) = tokio::task::spawn_blocking(move || {
            let docker = std::env::split_paths(&path)
                .map(|dir| dir.join("docker"))
                .find(|path| path.is_file())
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "docker not found")
                })?;
            let mut helper_dir = std::env::current_exe()?.parent().unwrap().to_path_buf();
            if helper_dir.ends_with("deps") {
                helper_dir.pop();
            }
            let helper = helper_dir.join("build-docker");
            if !helper.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "build-docker helper not installed beside API",
                ));
            }
            let dir = tempfile::Builder::new()
                .prefix("sol-verify-docker-")
                .tempdir()?;
            let gate = Arc::new(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(dir.path().join("gate"))?,
            );
            let shim = shim_directory(&helper, &path)?;
            Ok::<_, std::io::Error>((
                Job {
                    dir,
                    docker: std::fs::canonicalize(docker)?,
                    gate,
                    label: format!("io.osec.sol-verify.build={}", Uuid::new_v4()),
                },
                shim,
            ))
        })
        .await
        .map_err(|e| ApiError::Build(format!("prepare Docker helper: {e}")))??;
        cmd.env("PATH", shim)
            .env(REAL, &job.docker)
            .env(GATE, job.dir.path().join("gate"))
            .env(LABEL, &job.label);
        Ok(Self {
            job: Some(job),
            permit: Arc::new(permit),
        })
    }

    /// Retry cleanup in an owned task. A dead Docker daemon must retain capacity,
    /// but must not keep the build row/logging lifecycle pending forever.
    pub async fn finish(&mut self) -> Result<()> {
        let task = self.start_cleanup();
        tokio::time::timeout(CLEANUP_TIMEOUT, task)
            .await
            .map_err(|_| {
                ApiError::Build(
                    "Docker cleanup pending; build slot retained until cleanup succeeds".into(),
                )
            })?
            .map_err(|e| ApiError::Build(format!("Docker cleanup task: {e}")))
    }

    pub(super) fn abort_before_spawn(&mut self) {
        // No CLI means no Docker requests could have been issued for this job.
        if let Some(job) = self.job.take() {
            tokio::task::spawn_blocking(move || drop(job));
        }
    }

    fn start_cleanup(&mut self) -> tokio::task::JoinHandle<()> {
        let job = self.job.take().expect("cleanup starts once");
        // Both cleanup and the log-buffer owner retain capacity. Neither can
        // release a slot while the other still owns containers or captured logs.
        let permit = self.permit.clone();
        tokio::spawn(async move {
            let mut retry_delay = Duration::from_secs(1);
            loop {
                match job.cleanup().await {
                    Ok(true) => break,
                    Ok(false) => {} // A create request still owns the gate.
                    Err(e) => tracing::warn!(label = %job.label, "Docker cleanup will retry: {e}"),
                }
                tokio::time::sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
            }
            tokio::task::spawn_blocking(move || drop(job));
            drop(permit);
        })
    }
}

impl Drop for BuildContainers {
    fn drop(&mut self) {
        if self.job.is_some() {
            // Cancellation also closes creation and removes containers. Dropping
            // the JoinHandle detaches cleanup; it does not cancel it.
            self.start_cleanup();
        }
    }
}

impl Job {
    async fn cleanup(&self) -> Result<bool> {
        // Keep the inode open: temp-directory GC must not prevent sealing a
        // gate already opened by a helper, even after its path disappears.
        let gate = self.gate.clone();
        let sealed = tokio::task::spawn_blocking(move || match gate.try_lock() {
            Ok(()) => {
                let written = gate.write_all_at(b"x", 0);
                let unlocked = gate.unlock();
                written?;
                unlocked?;
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        })
        .await
        .map_err(|e| ApiError::Build(format!("seal Docker creation gate: {e}")))??;
        if !sealed {
            return Ok(false);
        }
        let ids = self.list().await?;
        if !ids.is_empty() {
            let mut args = vec!["rm", "--force"];
            args.extend(ids.split_whitespace());
            // --rm containers may disappear concurrently. Verify absence even
            // if rm reports one of those IDs already missing.
            let _ = self.command(&args).await?;
        }
        Ok(self.list().await?.is_empty())
    }

    async fn list(&self) -> Result<String> {
        let output = self
            .command(&[
                "ps",
                "--all",
                "--quiet",
                "--filter",
                &format!("label={}", self.label),
            ])
            .await?;
        if !output.status?.success() {
            return Err(ApiError::Build("cannot list build containers".into()));
        }
        let ids = String::from_utf8(output.stdout)?;
        if !ids
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c.is_ascii_whitespace())
        {
            return Err(ApiError::Build("invalid Docker container IDs".into()));
        }
        Ok(ids)
    }

    async fn command(&self, args: &[&str]) -> Result<super::output::BuildOutput> {
        super::output::run(
            Command::new(&self.docker)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
            64 * 1024,
            Duration::from_secs(5),
        )
        .await
    }
}

/// Entry point for the companion executable, placed on the CLI's PATH as docker.
#[doc(hidden)]
pub fn proxy_main() -> std::io::Result<i32> {
    let real =
        std::env::var_os(REAL).ok_or_else(|| std::io::Error::other("missing real Docker path"))?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|arg| arg != "run") {
        return Ok(std::process::Command::new(real)
            .args(args)
            .status()?
            .code()
            .unwrap_or(125));
    }
    let gate_path =
        std::env::var_os(GATE).ok_or_else(|| std::io::Error::other("missing creation gate"))?;
    let gate = OpenOptions::new().read(true).write(true).open(gate_path)?;
    if creation_closed(&gate)? {
        return Err(std::io::Error::other("build container creation is closed"));
    }
    let label =
        std::env::var_os(LABEL).ok_or_else(|| std::io::Error::other("missing build label"))?;
    // Split the pinned CLI's run forms into create + start. Only the create
    // request holds the shared lock: a hung foreground probe must be removable.
    let mut create = std::process::Command::new(&real);
    create.args(["create", "--pull=never"]);
    let mut detached = false;
    let mut remaining = args.iter().skip(1).peekable();
    while let Some(arg) = remaining.peek() {
        match arg.to_str() {
            Some("--rm") => {
                create.arg(remaining.next().unwrap());
            }
            Some("-dit") => {
                remaining.next();
                detached = true;
                create.arg("-it");
            }
            Some("-v" | "--memory" | "--cpus") => {
                create.arg(remaining.next().unwrap());
                create.arg(
                    remaining
                        .next()
                        .ok_or_else(|| std::io::Error::other("missing Docker option value"))?,
                );
            }
            _ => break,
        }
    }
    // Only the pinned CLI's flags are supported. In particular, a repository's
    // base-image value must never override the ownership label or add run flags.
    if remaining
        .peek()
        .is_none_or(|image| image.to_string_lossy().starts_with('-'))
    {
        return Err(std::io::Error::other("unsupported Docker run arguments"));
    }
    let image = (*remaining.peek().unwrap()).clone();
    let inspected = before_creation(
        std::process::Command::new(&real)
            .args(["image", "inspect", "--"])
            .arg(&image)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        &gate,
    )?;
    if !inspected.success() {
        let pulled = before_creation(
            std::process::Command::new(&real)
                .arg("pull")
                .arg("--")
                .arg(&image)
                .stdout(Stdio::from(std::io::stderr()))
                .stderr(Stdio::inherit()),
            &gate,
        )?;
        if !pulled.success() {
            return Ok(pulled.code().unwrap_or(125));
        }
    }
    // Registry/network waits above hold no creation lock. Cleanup may close the
    // gate while they run; recheck under the lock before issuing any create.
    gate.lock_shared()?;
    if creation_closed(&gate)? {
        return Err(std::io::Error::other("build container creation is closed"));
    }
    create.arg("--label").arg(label).arg("--").args(remaining);
    let output = create
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Ok(output.status.code().unwrap_or(125));
    }
    let id = String::from_utf8(output.stdout).map_err(std::io::Error::other)?;
    let id = id.trim();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(std::io::Error::other("invalid Docker create response"));
    }
    drop(gate); // Cleanup can now seal creation and remove this container.
    let mut start = std::process::Command::new(real);
    start.arg("start");
    if !detached {
        start.arg("--attach");
    }
    Ok(start.arg(id).status()?.code().unwrap_or(125))
}

fn creation_closed(gate: &File) -> std::io::Result<bool> {
    let mut byte = [0];
    Ok(gate.read_at(&mut byte, 0)? != 0)
}

fn before_creation(
    cmd: &mut std::process::Command,
    gate: &File,
) -> std::io::Result<std::process::ExitStatus> {
    if creation_closed(gate)? {
        return Err(std::io::Error::other("build container creation is closed"));
    }
    let mut child = cmd.stdin(Stdio::null()).spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if creation_closed(gate).unwrap_or(true) {
            let _ = child.kill();
            // No create was issued. Bound reaping without ever entering the
            // creation gate, even if a Docker client is uninterruptible.
            for _ in 0..50 {
                if child.try_wait()?.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            return Err(std::io::Error::other("build container creation is closed"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_shim_fails_closed_and_is_rebuilt() {
        let tools = tempfile::tempdir().unwrap();
        let helper = std::env::current_exe().unwrap();
        std::os::unix::fs::symlink(&helper, tools.path().join("docker")).unwrap();
        std::os::unix::fs::symlink(&helper, tools.path().join("git")).unwrap();
        let shim = shim_directory(&helper, tools.path().as_os_str()).unwrap();
        assert!(
            shim.join("git").is_file(),
            "symlinked tools must remain available"
        );
        std::fs::remove_dir_all(&shim).unwrap();
        let error = std::process::Command::new("docker")
            .env("PATH", &shim)
            .status()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        let rebuilt = shim_directory(&helper, tools.path().as_os_str()).unwrap();
        assert_ne!(shim, rebuilt);
        assert_eq!(std::fs::read_link(rebuilt.join("docker")).unwrap(), helper);
    }
}
