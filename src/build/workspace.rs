//! Per-build working directories and the build containers that mount them.
use crate::errors::{ApiError, Result};
use serde::Deserialize;
use std::{
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};
use tokio::{fs, process::Command};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Must be visible to the Docker daemon at the same path, it bind-mounts the clone from here.
pub const WORK_ROOT: &str = "/tmp/solana-verify/jobs";
const DOCKER_TIMEOUT: Duration = Duration::from_secs(60);
const DOCKER: &[&str] = &["docker"];

/// `solana-verify --current-dir` clones into this directory. Dropping it
/// without [`Workspace::remove`] (e.g. on cancellation) cleans up in the background.
pub(super) struct Workspace {
    dir: Option<PathBuf>,
    docker: &'static [&'static str],
}

impl Workspace {
    pub(super) async fn create(root: &Path, build_id: Uuid) -> Result<Self> {
        Self::create_with(root, build_id, DOCKER).await
    }

    async fn create_with(
        root: &Path,
        build_id: Uuid,
        docker: &'static [&'static str],
    ) -> Result<Self> {
        let failed = |e| ApiError::Build(format!("create build workspace: {e}"));
        fs::create_dir_all(root).await.map_err(failed)?;
        // solana-verify mounts the resolved working directory
        let dir = fs::canonicalize(root)
            .await
            .map_err(failed)?
            .join(build_id.to_string());
        fs::create_dir(&dir).await.map_err(failed)?;
        Ok(Self {
            dir: Some(dir),
            docker,
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.as_deref().expect("workspace not removed yet")
    }

    pub(super) async fn remove(mut self) {
        if let Some(dir) = self.dir.take() {
            remove_build(&dir, self.docker).await;
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let docker = self.docker;
                runtime.spawn(async move { remove_build(&dir, docker).await });
            }
        }
    }
}

async fn remove_build(dir: &Path, docker: &[&str]) {
    remove_containers(docker, |source| source.starts_with(dir)).await;
    remove_dir(dir).await;
}

/// Removes build directories under `root` last modified more than `max_age`
/// ago, and containers mounting a directory that is expired or already gone.
pub async fn collect_garbage(root: &Path, max_age: Duration) {
    collect_garbage_with(root, max_age, DOCKER).await
}

async fn collect_garbage_with(root: &Path, max_age: Duration, docker: &[&str]) {
    let root = match fs::canonicalize(root).await {
        Ok(root) => root,
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) => {
            error!("resolve build workspace root: {e}");
            return;
        }
    };
    let now = SystemTime::now();
    remove_containers(docker, |source| {
        build_dir_of(&root, source).is_some_and(|dir| is_expired(&dir, now, max_age))
    })
    .await;

    let mut entries = match fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) => {
            error!("read build workspaces: {e}");
            return;
        }
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(e) => {
                error!("read build workspace entry, retrying next cleanup: {e}");
                break;
            }
        };
        let dir = entry.path();
        if is_expired(&dir, now, max_age) {
            info!(dir = %dir.display(), "removing expired build workspace");
            remove_dir(&dir).await;
        }
    }
}

fn build_dir_of(root: &Path, source: &Path) -> Option<PathBuf> {
    match source.strip_prefix(root).ok()?.components().next()? {
        Component::Normal(name) => Some(root.join(name)),
        _ => None,
    }
}

fn is_expired(dir: &Path, now: SystemTime, max_age: Duration) -> bool {
    match std::fs::symlink_metadata(dir).and_then(|m| m.modified()) {
        Ok(modified) => now.duration_since(modified).unwrap_or_default() >= max_age,
        Err(e) => e.kind() == ErrorKind::NotFound,
    }
}

async fn remove_dir(dir: &Path) {
    match fs::remove_dir_all(dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => error!(dir = %dir.display(), "remove build workspace: {e}"),
    }
}

#[derive(Deserialize)]
struct Container {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Mounts", default)]
    mounts: Vec<Mount>,
}

#[derive(Deserialize)]
struct Mount {
    #[serde(rename = "Source", default)]
    source: PathBuf,
}

async fn remove_containers(program: &[&str], owned: impl Fn(&Path) -> bool) {
    let containers = match list_containers(program).await {
        Ok(containers) => containers,
        Err(e) => {
            warn!("list build containers: {e}");
            return;
        }
    };
    let ids: Vec<String> = containers
        .into_iter()
        .filter(|c| c.mounts.iter().any(|m| owned(&m.source)))
        .map(|c| c.id)
        .collect();
    if ids.is_empty() {
        return;
    }
    let mut args = vec!["rm", "-f"];
    args.extend(ids.iter().map(String::as_str));
    match docker(program, &args).await {
        Ok(output) if output.status.success() => {
            info!(count = ids.len(), "removed build containers")
        }
        Ok(output) => error!(
            "remove build containers: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(e) => error!("remove build containers: {e}"),
    }
}

async fn list_containers(program: &[&str]) -> std::io::Result<Vec<Container>> {
    let output = docker(program, &["ps", "-aq", "--no-trunc"]).await?;
    if !output.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let ids = String::from_utf8_lossy(&output.stdout);
    let mut args = vec!["inspect"];
    args.extend(ids.split_whitespace());
    if args.len() == 1 {
        return Ok(Vec::new());
    }
    // A container removed after `ps` fails `inspect`, which still prints the rest.
    let output = docker(program, &args).await?;
    parse_containers(&output.stdout)
}

fn parse_containers(json: &[u8]) -> std::io::Result<Vec<Container>> {
    if json.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    serde_json::from_slice(json).map_err(std::io::Error::other)
}

async fn docker(program: &[&str], args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new(program[0]);
    cmd.args(&program[1..])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    tokio::time::timeout(DOCKER_TIMEOUT, cmd.output())
        .await
        .map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "docker command timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_mounts_map_to_their_build_directory() {
        let root = Path::new("/tmp/solana-verify/jobs");
        assert_eq!(
            build_dir_of(root, Path::new("/tmp/solana-verify/jobs/abc/.uuid/repo")),
            Some(root.join("abc"))
        );
        assert_eq!(build_dir_of(root, root), None);
        assert_eq!(
            build_dir_of(root, Path::new("/tmp/solana-verify/other")),
            None
        );
        assert_eq!(build_dir_of(root, Path::new("/var/lib/docker")), None);
    }

    #[test]
    fn parses_docker_inspect_output() {
        let containers = parse_containers(
            br#"[{"Id":"a","Mounts":[{"Source":"/tmp/solana-verify/jobs/x/.u/repo"}]},{"Id":"b"}]"#,
        )
        .unwrap();
        assert_eq!(containers.len(), 2);
        assert_eq!(
            containers[0].mounts[0].source,
            Path::new("/tmp/solana-verify/jobs/x/.u/repo")
        );
        assert!(containers[1].mounts.is_empty());
        assert!(parse_containers(b"\n").unwrap().is_empty());
    }

    #[test]
    fn missing_directories_are_expired_and_fresh_ones_are_not() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        assert!(is_expired(&root.path().join("gone"), now, Duration::ZERO));
        assert!(!is_expired(root.path(), now, Duration::from_secs(60)));
        assert!(is_expired(
            root.path(),
            now + Duration::from_secs(120),
            Duration::from_secs(60)
        ));
    }

    /// `docker` stand-in run through `sh`: `inspect` prints `containers`
    /// (`(id, mount source)` pairs) and `rm` appends its arguments to the returned log.
    fn docker_stub(dir: &Path, containers: &[(&str, &Path)]) -> (&'static [&'static str], PathBuf) {
        let json: Vec<_> = containers
            .iter()
            .map(|(id, source)| serde_json::json!({ "Id": id, "Mounts": [{ "Source": source }] }))
            .collect();
        let inspect = dir.join("inspect.json");
        let log = dir.join("rm.log");
        let script = dir.join("docker.sh");
        std::fs::write(&inspect, serde_json::to_vec(&json).unwrap()).unwrap();
        std::fs::write(
            &script,
            format!(
                "case \"$1\" in\n  ps) echo ids ;;\n  inspect) cat '{}' ;;\n  rm) shift; echo \"$@\" >> '{}' ;;\nesac\n",
                inspect.display(),
                log.display()
            ),
        )
        .unwrap();
        let script: &'static str = Box::leak(script.display().to_string().into_boxed_str());
        (Box::leak(vec!["/bin/sh", script].into_boxed_slice()), log)
    }

    fn removed(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    #[tokio::test]
    async fn workspace_removal_removes_its_containers_then_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let stub = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let dir = root.path().canonicalize().unwrap().join(id.to_string());
        let (docker, log) = docker_stub(
            stub.path(),
            &[
                ("mine", &dir.join(".clone/repo")),
                ("other", Path::new("/var/other")),
            ],
        );

        let workspace = Workspace::create_with(root.path(), id, docker)
            .await
            .unwrap();
        std::fs::create_dir_all(dir.join(".clone/repo")).unwrap();
        workspace.remove().await;
        assert!(!dir.exists());
        assert_eq!(removed(&log), "-f mine\n");
    }

    #[tokio::test]
    async fn dropped_workspace_is_removed_in_the_background() {
        let root = tempfile::tempdir().unwrap();
        let stub = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let dir = root.path().canonicalize().unwrap().join(id.to_string());
        let (docker, log) = docker_stub(stub.path(), &[("mine", &dir.join(".clone"))]);

        drop(
            Workspace::create_with(root.path(), id, docker)
                .await
                .unwrap(),
        );
        for _ in 0..250 {
            if !dir.exists() {
                assert_eq!(removed(&log), "-f mine\n");
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("dropped workspace was not removed");
    }

    #[tokio::test]
    async fn garbage_collection_removes_only_expired_workspaces_and_their_containers() {
        let root = tempfile::tempdir().unwrap();
        let stub = tempfile::tempdir().unwrap();
        let jobs = root.path().canonicalize().unwrap();
        let (fresh, old, gone) = (jobs.join("fresh"), jobs.join("old"), jobs.join("gone"));
        std::fs::create_dir(&fresh).unwrap();
        std::fs::create_dir(&old).unwrap();
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        let (docker, log) = docker_stub(
            stub.path(),
            &[
                ("old", &old.join("x")),
                ("fresh", &fresh.join("x")),
                ("gone", &gone.join("x")),
                ("unrelated", Path::new("/var/lib/other")),
            ],
        );

        collect_garbage_with(root.path(), Duration::from_secs(3600), docker).await;
        assert_eq!(removed(&log), "-f old gone\n");
        assert!(fresh.exists());
        assert!(!old.exists());

        collect_garbage_with(&root.path().join("missing"), Duration::ZERO, docker).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_matches_containers_through_a_symlinked_root() {
        let base = tempfile::tempdir().unwrap();
        let stub = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let (real, link) = (base_path.join("real"), base_path.join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let id = Uuid::new_v4();
        let mount = real.join(id.to_string()).join(".clone");
        let (docker, log) = docker_stub(stub.path(), &[("mine", &mount)]);

        let workspace = Workspace::create_with(&link, id, docker).await.unwrap();
        assert_eq!(workspace.path(), real.join(id.to_string()));
        workspace.remove().await;
        assert_eq!(removed(&log), "-f mine\n");

        collect_garbage_with(&link, Duration::from_secs(3600), docker).await;
        assert_eq!(removed(&log), "-f mine\n-f mine\n");
    }
}
