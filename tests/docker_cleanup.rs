//! Deterministic Docker protocol fixtures: creation, removal and daemon outages.
use std::{os::unix::fs::PermissionsExt, process::Stdio, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::{process::Command, sync::Semaphore};
use verified_programs_api::build::docker::BuildContainers;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        // Ensure Cargo builds the companion executable for these tests.
        assert!(std::path::Path::new(env!("CARGO_BIN_EXE_build-docker")).is_file());
        let dir = tempfile::tempdir().unwrap();
        let docker = dir.path().join("docker");
        std::fs::write(
            &docker,
            r#"#!/bin/sh
base=$(dirname "$0")
case "$1" in
image)
  [ ! -f "$base/require-pull" ] || exit 1
  ;;
pull)
  echo "$$" > "$base/pull-pid"
  touch "$base/pulling"
  while [ -f "$base/hang-pull" ]; do sleep 0.01; done
  ;;
create)
  printf '%s\n' "$@" > "$base/create-args"
  touch "$base/creating"
  while [ -f "$base/delay" ]; do sleep 0.01; done
  echo abcdef > "$base/live"
  echo abcdef
  ;;
start)
  if [ -f "$base/hang-start" ]; then
    while [ -f "$base/live" ]; do sleep 0.01; done
  else
    echo abcdef
  fi
  ;;
ps)
  [ ! -f "$base/offline" ] || exit 1
  if [ -f "$base/live" ]; then cat "$base/live"; fi
  ;;
rm)
  [ ! -f "$base/offline" ] || exit 1
  rm -f "$base/live"
  ;;
*) exit 2 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.0.path().join(name), "").unwrap();
    }
    fn exists(&self, name: &str) -> bool {
        self.0.path().join(name).exists()
    }

    fn cli(&self, script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        let mut paths = vec![self.0.path().to_path_buf()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        cmd.args(["-c", script])
            .env("PATH", std::env::join_paths(paths).unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cleanup must finish");
}

#[tokio::test]
async fn repeated_failed_builds_remove_containers_and_reuse_the_slot() {
    let f = Fixture::new();
    let slots = Arc::new(Semaphore::new(1));
    for _ in 0..3 {
        let mut cmd = f.cli("docker run --rm -dit image bash; exit 1");
        let mut guard =
            BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
                .await
                .unwrap();
        assert_eq!(cmd.status().await.unwrap().code(), Some(1));
        assert!(f.exists("live"));
        guard.finish().await.unwrap();
        assert_eq!(
            slots.available_permits(),
            0,
            "log-buffer owner still holds the slot"
        );
        drop(guard);
        assert!(!f.exists("live"));
        assert_eq!(slots.available_permits(), 1);
        let args = std::fs::read_to_string(f.0.path().join("create-args")).unwrap();
        assert!(args.contains("io.osec.sol-verify.build="));
        assert!(args.contains("--pull=never"));
        assert!(args.contains("\n-it\n"));
        assert!(!args.contains("\n-dit\n"));
    }
}

#[tokio::test]
async fn cancellation_during_create_waits_for_gate_and_rejects_late_creation() {
    let f = Fixture::new();
    f.flag("delay");
    let slots = Arc::new(Semaphore::new(1));
    let mut cmd = f.cli("docker run --rm -dit image bash; exit 1");
    let guard = BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
        .await
        .unwrap();
    let mut late = f.cli("docker run --rm -dit image bash; exit 1");
    for (key, value) in cmd.as_std().get_envs() {
        if let Some(value) = value {
            late.env(key, value);
        }
    }
    let mut child = cmd.spawn().unwrap();
    until(|| f.exists("creating")).await;
    child.kill().await.unwrap();
    drop(guard);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        slots.available_permits(),
        0,
        "in-flight creation must retain capacity"
    );
    std::fs::remove_file(f.0.path().join("delay")).unwrap();
    until(|| slots.available_permits() == 1).await;
    assert!(!f.exists("live"));
    assert!(!late.status().await.unwrap().success());
    assert!(
        !f.exists("live"),
        "late creation must not bypass the closed gate"
    );
}

#[tokio::test]
async fn hung_foreground_container_can_be_removed() {
    let f = Fixture::new();
    f.flag("hang-start");
    let slots = Arc::new(Semaphore::new(1));
    let mut cmd = f.cli("docker run --rm image pwd; exit 1");
    let mut guard =
        BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
            .await
            .unwrap();
    let mut child = cmd.spawn().unwrap();
    until(|| f.exists("live")).await;
    child.kill().await.unwrap();
    guard.finish().await.unwrap();
    drop(guard);
    assert!(!f.exists("live"));
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn daemon_outage_retains_slot_then_recovers_automatically() {
    let f = Fixture::new();
    let slots = Arc::new(Semaphore::new(1));
    let mut cmd = f.cli("docker run --rm -dit image bash; exit 1");
    let guard = BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
        .await
        .unwrap();
    cmd.status().await.unwrap();
    f.flag("offline");
    drop(guard);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(slots.available_permits(), 0);
    assert!(f.exists("live"));
    std::fs::remove_file(f.0.path().join("offline")).unwrap();
    until(|| slots.available_permits() == 1).await;
    assert!(!f.exists("live"));
}

#[tokio::test]
async fn real_docker_preserves_probe_output_and_removes_detached_containers() {
    let slots = Arc::new(Semaphore::new(1));
    // Same image used by the repository's PostgreSQL test harness.
    for (script, probe) in [
        (
            "docker run --rm postgres:11-alpine printf probe; exit 1",
            true,
        ),
        (
            "docker run --rm -dit postgres:11-alpine sh -c 'sleep 60'; exit 1",
            false,
        ),
    ] {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut guard =
            BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
                .await
                .unwrap();
        let label = cmd
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == "SOL_VERIFY_DOCKER_LABEL")
            .unwrap()
            .1
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let output = cmd.output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        if probe {
            assert_eq!(
                output.stdout,
                b"probe",
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        } else {
            assert!(
                !output.stdout.is_empty(),
                "detached start must return container ID"
            );
        }
        guard.finish().await.unwrap();
        drop(guard);
        let output = Command::new("docker")
            .args(["ps", "-aq", "--filter", &format!("label={label}")])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(slots.available_permits(), 1);
    }
}

#[tokio::test]
async fn base_image_cannot_override_ownership_label() {
    let f = Fixture::new();
    let slots = Arc::new(Semaphore::new(1));
    let mut cmd = f.cli("docker run --rm --label=io.osec.sol-verify.build=other image");
    let mut guard =
        BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
            .await
            .unwrap();
    assert!(!cmd.status().await.unwrap().success());
    assert!(!f.exists("creating"));
    guard.finish().await.unwrap();
    drop(guard);
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn hung_registry_pull_does_not_block_cleanup_or_late_create() {
    for delete_gate in [false, true] {
        let f = Fixture::new();
        f.flag("require-pull");
        f.flag("hang-pull");
        let slots = Arc::new(Semaphore::new(1));
        let mut cmd = f.cli("docker run --rm -dit image bash; exit 1");
        let mut guard =
            BuildContainers::prepare(&mut cmd, slots.clone().acquire_owned().await.unwrap())
                .await
                .unwrap();
        let mut child = cmd.spawn().unwrap();
        until(|| f.exists("pulling")).await;
        if delete_gate {
            let gate = cmd
                .as_std()
                .get_envs()
                .find(|(key, _)| *key == "SOL_VERIFY_DOCKER_GATE")
                .unwrap()
                .1
                .unwrap();
            std::fs::remove_file(gate).unwrap();
        }
        child.kill().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), guard.finish())
            .await
            .expect("a registry pull must not own the creation gate")
            .unwrap();
        drop(guard);
        until(|| slots.available_permits() == 1).await;
        let pid = std::fs::read_to_string(f.0.path().join("pull-pid")).unwrap();
        until(|| {
            !std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        })
        .await;
        std::fs::remove_file(f.0.path().join("hang-pull")).unwrap();
        assert!(
            !f.exists("creating"),
            "cancelled pulls must never issue a late create"
        );
        assert!(!f.exists("live"));
    }
}
