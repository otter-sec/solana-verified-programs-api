//! Incremental output capture with one shared stdout/stderr retention budget
//! and a wall-clock limit that kills the whole process group.
use crate::errors::{ApiError, Result};
use std::{process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, Command},
};

pub(super) struct BuildOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    /// The process ran past the time limit and was killed; output is partial.
    pub timed_out: bool,
}

/// Bytes retained so far. Lives outside the drain future so a timeout keeps
/// what was captured before the process was killed.
#[derive(Default)]
struct Capture {
    out: Vec<u8>,
    err: Vec<u8>,
    truncated: bool,
}

/// Owns the build's process group: the child is the group leader, so the
/// group id equals its pid.
///
/// The group id is tracked here rather than read from `Child::id()`, which
/// turns `None` as soon as the leader is reaped even while descendants are
/// still running. To keep the id from being reused, the leader is not reaped
/// until the group has been killed: on Unix [`Self::leader_exited`] waits with
/// `WNOWAIT`, so an exited leader stays a zombie and its pid, which is also
/// the group id, can't be given to another process. Only [`Self::reap`]
/// collects the leader, and it clears the group id first.
struct ProcessGroup {
    child: Child,
    pgid: Option<u32>,
}

impl ProcessGroup {
    fn spawn(cmd: &mut Command) -> Result<Self> {
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| ApiError::Build(format!("spawn solana-verify: {e}")))?;
        let pgid = child.id();
        Ok(Self { child, pgid })
    }

    /// SIGKILLs every process still in the group. Safe while the leader is
    /// unreaped, alive or a zombie; a no-op once [`Self::reap`] has run.
    fn kill(&mut self) {
        let Some(pgid) = self.pgid else { return };
        #[cfg(unix)]
        if let Ok(pgid) = libc::pid_t::try_from(pgid) {
            // SAFETY: plain syscall; an empty group only yields ESRCH.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = pgid;
        let _ = self.child.start_kill();
    }

    /// Resolves once the leader has exited, without reaping it on Unix.
    async fn leader_exited(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            let pid = self.pgid.expect("leader not reaped yet");
            tokio::task::spawn_blocking(move || wait_without_reaping(pid))
                .await
                .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))?
                .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))
        }
        #[cfg(not(unix))]
        {
            self.child
                .wait()
                .await
                .map(drop)
                .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))
        }
    }

    /// Collects the leader's exit status. Kill the group first: after this
    /// the group id may be reused, so it is forgotten.
    async fn reap(&mut self) -> Result<ExitStatus> {
        let status = self
            .child
            .wait()
            .await
            .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))?;
        self.pgid = None;
        Ok(status)
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Runs before `child` is dropped (and handed to tokio's orphan
        // reaper), so the group id is still pinned by the unreaped leader.
        self.kill();
    }
}

/// Blocks until `pid` has exited, leaving it a zombie (`WNOWAIT`).
#[cfg(unix)]
fn wait_without_reaping(pid: u32) -> std::io::Result<()> {
    let id = libc::id_t::try_from(pid)
        .map_err(|_| std::io::Error::other(format!("pid {pid} out of range")))?;
    loop {
        // SAFETY: `siginfo_t` is plain old data; waitid fills it in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) async fn run(
    cmd: &mut Command,
    max_bytes: usize,
    time_limit: Duration,
) -> Result<BuildOutput> {
    let mut group = ProcessGroup::spawn(cmd)?;

    let stdin = group.child.stdin.take();
    let mut stdout = group.child.stdout.take().expect("stdout must be piped");
    let mut stderr = group.child.stderr.take().expect("stderr must be piped");
    let mut capture = Capture::default();

    let finished = {
        let input = async {
            if let Some(stdin) = stdin {
                respond_to_prompt(stdin).await?;
            }
            Ok(())
        };
        // When the leader exits, kill whatever it left in its group: those
        // processes could otherwise hold the pipes open (stalling the drain
        // until the time limit) or keep running after the build is over.
        let leader = async {
            group.leader_exited().await?;
            group.kill();
            Ok(())
        };
        let work = async {
            tokio::try_join!(
                drain(&mut stdout, &mut stderr, max_bytes, &mut capture),
                input,
                leader
            )
        };
        tokio::time::timeout(time_limit, work).await
    };

    let timed_out = match finished {
        Ok(result) => {
            result?;
            false
        }
        Err(_) => true,
    };
    group.kill();
    let status = group.reap().await?;

    Ok(BuildOutput {
        status,
        stdout: capture.out,
        stderr: capture.err,
        truncated: capture.truncated,
        timed_out,
    })
}

async fn respond_to_prompt(mut stdin: impl AsyncWrite + Unpin) -> Result<()> {
    if let Err(e) = stdin.write_all(b"n\n").await {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(ApiError::Build(format!(
                "write to solana-verify stdin: {e}"
            )));
        }
    }
    Ok(())
}

async fn drain(
    stdout: &mut (impl AsyncRead + Unpin),
    stderr: &mut (impl AsyncRead + Unpin),
    max_bytes: usize,
    capture: &mut Capture,
) -> Result<()> {
    let mut stdout_done = false;
    let mut stderr_done = false;

    let mut out_chunk = [0; 8192];
    let mut err_chunk = [0; 8192];

    while !stdout_done || !stderr_done {
        let remaining = max_bytes - capture.out.len() - capture.err.len();
        let (read, chunk, dest, done) = tokio::select! {
            result = stdout.read(&mut out_chunk), if !stdout_done => {
                (result, &out_chunk, &mut capture.out, &mut stdout_done)
            }
            result = stderr.read(&mut err_chunk), if !stderr_done => {
                (result, &err_chunk, &mut capture.err, &mut stderr_done)
            }
        };

        let n = read.map_err(|e| ApiError::Build(format!("read build output: {e}")))?;
        if n == 0 {
            *done = true;
            continue;
        }

        dest.extend_from_slice(&chunk[..n.min(remaining)]);
        capture.truncated |= n > remaining;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, time::Duration};

    const TEST_LIMIT: Duration = Duration::from_secs(60);

    async fn run_script(script: &str, limit: usize) -> BuildOutput {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, limit, TEST_LIMIT))
            .await
            .expect("output must keep draining after the retention cap")
            .unwrap()
    }

    #[tokio::test]
    async fn captures_both_streams_and_nonzero_exit_status() {
        let output = run_script("printf hello; printf warning >&2; exit 3", 100).await;
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"warning");
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn retention_budget_is_shared_and_exact_limit_is_not_truncated() {
        for (script, limit, truncated) in [
            ("printf abc; printf def >&2", 6, false),
            ("printf abc; printf def >&2", 5, true),
            ("printf abcdef", 5, true),
            ("printf abcdef >&2", 5, true),
            ("exit 0", 0, false),
            ("printf x", 0, true),
        ] {
            let output = run_script(script, limit).await;
            assert!(output.status.success(), "{script}");
            assert_eq!(output.stdout.len() + output.stderr.len(), limit);
            assert_eq!(output.truncated, truncated, "{script}");
        }
    }

    #[tokio::test]
    async fn drains_megabytes_on_both_pipes_and_allows_child_to_finish() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "head -c 2097152 /dev/zero & out=$!; head -c 2097152 /dev/zero >&2 & err=$!; wait \"$out\" || exit 21; wait \"$err\" || exit 22; printf finished > \"$1\"; exit 7",
            "output-test",
        ])
        .arg(marker.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, 1024, TEST_LIMIT))
            .await
            .expect("discarded output must still be drained")
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout.len() + output.stderr.len(), 1024);
        assert!(output.truncated);
        assert_eq!(std::fs::read_to_string(marker.path()).unwrap(), "finished");
    }

    #[tokio::test]
    async fn one_closed_pipe_does_not_drop_the_other_stream() {
        for script in [
            "printf first; exec 1>&-; printf last >&2; exit 3",
            "printf last >&2; exec 2>&-; printf first; exit 3",
        ] {
            let output = run_script(script, 100).await;
            assert_eq!(output.status.code(), Some(3));
            assert_eq!(output.stdout, b"first");
            assert_eq!(output.stderr, b"last");
            assert!(!output.truncated);
        }
    }

    #[tokio::test]
    async fn child_receives_prompt_response_followed_by_eof() {
        let output = run_script(
            "read answer; [ \"$answer\" = n ] || exit 3; if read more; then exit 4; fi; printf confirmed",
            100,
        )
        .await;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"confirmed");
    }

    #[tokio::test]
    async fn broken_pipe_is_ignored_but_other_input_errors_propagate() {
        let (writer, reader) = tokio::io::duplex(16);
        drop(reader);
        respond_to_prompt(writer).await.unwrap();

        let mut storage = [0u8; 0];
        let error = respond_to_prompt(std::io::Cursor::new(storage.as_mut_slice()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("write to solana-verify stdin"));

        let output = run_script("exec 0<&-; printf result; exit 3", 100).await;
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"result");
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Polls until the grandchild whose pid the script wrote is gone.
    async fn assert_grandchild_killed(pid_file: &std::path::Path) {
        let pid = std::fs::read_to_string(pid_file).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty(), "script must record the grandchild pid");
        for _ in 0..100 {
            if !alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("grandchild {pid} outlived the killed build");
    }

    fn hanging_build(pid_file: &std::path::Path) -> Command {
        // The backgrounded `sleep` inherits stdout/stderr, so without a
        // group kill the pipes would stay open after `sh` dies.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf started; printf warn >&2; sleep 60 & echo $! > \"$1\"; wait",
            "timeout-test",
        ])
        .arg(pid_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        cmd
    }

    #[tokio::test]
    async fn time_limit_kills_process_group_and_keeps_partial_output() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = hanging_build(pid_file.path());
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            run(&mut cmd, 1024, Duration::from_millis(300)),
        )
        .await
        .expect("time limit must end a build that never exits")
        .unwrap();
        assert!(output.timed_out);
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"started");
        assert_eq!(output.stderr, b"warn");
        assert!(!output.truncated);
        assert_grandchild_killed(pid_file.path()).await;
    }

    #[tokio::test]
    async fn dropping_the_run_future_kills_the_process_group() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = hanging_build(pid_file.path());
        let abandoned = tokio::time::timeout(
            Duration::from_millis(300),
            run(&mut cmd, 1024, Duration::from_secs(60)),
        )
        .await;
        assert!(abandoned.is_err(), "build must still be running");
        assert_grandchild_killed(pid_file.path()).await;
    }

    #[tokio::test]
    async fn finishing_within_the_limit_is_not_timed_out() {
        let output = run_script("printf done", 100).await;
        assert!(!output.timed_out);
        assert!(output.status.success());
    }

    #[tokio::test]
    async fn leader_exit_kills_leftover_descendants_without_waiting_for_the_limit() {
        // First script: the leftover keeps the pipes open, which used to stall
        // the drain until the time limit. Second: it detaches from the pipes
        // and would otherwise keep running after the build finished.
        for script in [
            "printf done; sleep 60 & echo $! > \"$1\"; exit 0",
            "printf done; sleep 60 >/dev/null 2>&1 & echo $! > \"$1\"; exit 0",
        ] {
            let pid_file = tempfile::NamedTempFile::new().unwrap();
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script, "leader-exit-test"])
                .arg(pid_file.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let output = tokio::time::timeout(
                Duration::from_secs(5),
                run(&mut cmd, 1024, Duration::from_secs(60)),
            )
            .await
            .expect("leftover descendants must not stall the build")
            .unwrap();
            assert!(!output.timed_out, "{script}");
            assert!(output.status.success(), "{script}");
            assert_eq!(output.stdout, b"done", "{script}");
            assert_grandchild_killed(pid_file.path()).await;
        }
    }

    #[tokio::test]
    async fn dropping_the_group_after_leader_exit_kills_descendants() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "sleep 60 >/dev/null 2>&1 & echo $! > \"$1\"; exit 0",
            "cancel-test",
        ])
        .arg(pid_file.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let mut group = ProcessGroup::spawn(&mut cmd).unwrap();
        tokio::time::timeout(Duration::from_secs(5), group.leader_exited())
            .await
            .expect("leader exits on its own")
            .unwrap();
        // The leader is gone but not reaped: the group id is still tracked.
        assert!(group.pgid.is_some());
        drop(group);
        assert_grandchild_killed(pid_file.path()).await;
    }

    #[tokio::test]
    async fn reaped_group_forgets_its_id() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 4"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut group = ProcessGroup::spawn(&mut cmd).unwrap();
        group.leader_exited().await.unwrap();
        group.kill();
        assert_eq!(group.reap().await.unwrap().code(), Some(4));
        assert!(group.pgid.is_none(), "a reaped id may be reused");
    }
}
