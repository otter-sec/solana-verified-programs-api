//! Incremental output capture with one shared stdout/stderr retention budget
//! and a wall-clock deadline for the whole process group.
use crate::errors::{ApiError, Result};
use std::{process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
};
const REAP_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct BuildOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub timed_out_after: Option<Duration>,
}

/// SIGKILLs the child's process group (`git`, the `docker` client, ...) when dropped.
/// Only signalled while the leader is unreaped, so its pid (the group id) can't be reused.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0.and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: killpg has no memory-safety preconditions.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

/// Resolves once the leader has exited, leaving it unreaped.
#[cfg(unix)]
async fn leader_exited(pid: Option<u32>) -> Result<()> {
    let Some(pid) = pid else { return Ok(()) };
    let failed = |e: String| ApiError::Build(format!("wait solana-verify: {e}"));
    tokio::task::spawn_blocking(move || {
        let id = libc::id_t::try_from(pid).map_err(std::io::Error::other)?;
        loop {
            // SAFETY: siginfo_t is plain data that waitid fills in.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let rc =
                unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
            if rc == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    })
    .await
    .map_err(|e| failed(e.to_string()))?
    .map_err(|e| failed(e.to_string()))
}

#[cfg(not(unix))]
async fn leader_exited(_pid: Option<u32>) -> Result<()> {
    Ok(())
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(super) async fn run(
    cmd: &mut Command,
    max_bytes: usize,
    deadline: Duration,
) -> Result<BuildOutput> {
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::Build(format!("spawn solana-verify: {e}")))?;
    let mut group = ProcessGroup(child.id());

    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout must be piped");
    let mut stderr = child.stderr.take().expect("stderr must be piped");
    let mut tail = TailBuf::new(max_bytes);

    let finished = tokio::time::timeout(deadline, async {
        let input = async {
            if let Some(stdin) = stdin {
                respond_to_prompt(stdin).await?;
            }
            Ok(())
        };
        tokio::try_join!(
            drain(&mut stdout, &mut stderr, &mut tail),
            input,
            leader_exited(group.0)
        )
    })
    .await;

    let timed_out_after = match finished {
        Ok(result) => result.map(|_| None)?,
        Err(_) => Some(deadline),
    };
    group.kill();
    let status = tokio::time::timeout(REAP_TIMEOUT, child.wait())
        .await
        .map_err(|_| ApiError::Build("solana-verify did not exit after SIGKILL".into()))?
        .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))?;
    group.disarm();

    let (stdout, stderr, truncated) = tail.split();
    Ok(BuildOutput {
        status,
        stdout,
        stderr,
        truncated,
        timed_out_after,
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

/// Ring buffer that keeps the last `max_bytes` of stdout/stderr.
struct TailBuf {
    bytes: Vec<u8>,
    stderr_flags: Vec<bool>,
    start: usize,
    len: usize,
    truncated: bool,
}

impl TailBuf {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: vec![0; max_bytes],
            stderr_flags: vec![false; max_bytes],
            start: 0,
            len: 0,
            truncated: false,
        }
    }

    fn push(&mut self, is_stderr: bool, chunk: &[u8]) {
        let max = self.bytes.len();
        if chunk.is_empty() {
            return;
        }
        if max == 0 {
            self.truncated = true;
            return;
        }

        let chunk = if chunk.len() > max {
            self.truncated = true;
            &chunk[chunk.len() - max..]
        } else {
            chunk
        };

        for &byte in chunk {
            if self.len == max {
                self.start = (self.start + 1) % max;
                self.len -= 1;
                self.truncated = true;
            }
            let idx = (self.start + self.len) % max;
            self.bytes[idx] = byte;
            self.stderr_flags[idx] = is_stderr;
            self.len += 1;
        }
    }

    fn split(self) -> (Vec<u8>, Vec<u8>, bool) {
        let max = self.bytes.len();
        let mut out = Vec::new();
        let mut err = Vec::new();
        for offset in 0..self.len {
            let idx = if max == 0 {
                0
            } else {
                (self.start + offset) % max
            };
            if self.stderr_flags[idx] {
                err.push(self.bytes[idx]);
            } else {
                out.push(self.bytes[idx]);
            }
        }
        (out, err, self.truncated)
    }
}

async fn drain(
    stdout: &mut (impl AsyncRead + Unpin),
    stderr: &mut (impl AsyncRead + Unpin),
    tail: &mut TailBuf,
) -> Result<()> {
    let mut stdout_done = false;
    let mut stderr_done = false;

    let mut out_chunk = [0; 8192];
    let mut err_chunk = [0; 8192];

    while !stdout_done || !stderr_done {
        let (read, chunk, is_stderr, done) = tokio::select! {
            result = stdout.read(&mut out_chunk), if !stdout_done => {
                (result, &out_chunk, false, &mut stdout_done)
            }
            result = stderr.read(&mut err_chunk), if !stderr_done => {
                (result, &err_chunk, true, &mut stderr_done)
            }
        };

        let n = read.map_err(|e| ApiError::Build(format!("read build output: {e}")))?;
        if n == 0 {
            *done = true;
            continue;
        }

        tail.push(is_stderr, &chunk[..n]);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, time::Duration};
    use tokio::io::AsyncRead;

    const TEST_DEADLINE: Duration = Duration::from_secs(60);

    async fn run_script(script: &str, limit: usize) -> BuildOutput {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, limit, TEST_DEADLINE))
            .await
            .expect("output must keep draining after the retention cap")
            .unwrap()
    }

    fn script_with_pid_file(script: &str, pid_file: &std::path::Path) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script, "output-test"])
            .arg(pid_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    async fn assert_process_exits(pid_file: &std::path::Path) {
        let pid: libc::pid_t = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..100 {
            // SAFETY: signal 0 only checks that the pid exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("process {pid} is still running");
    }

    #[tokio::test]
    async fn deadline_kills_the_process_group_and_keeps_partial_output() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = script_with_pid_file(
            "sleep 30 & echo $! > \"$1\"; printf partial; printf warn >&2; wait",
            pid_file.path(),
        );
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            run(&mut cmd, 100, Duration::from_millis(300)),
        )
        .await
        .expect("deadline must end the build")
        .unwrap();
        assert_eq!(output.timed_out_after, Some(Duration::from_millis(300)));
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"partial");
        assert_eq!(output.stderr, b"warn");
        assert_process_exits(pid_file.path()).await;
    }

    #[tokio::test]
    async fn processes_left_in_the_group_are_killed_after_a_normal_exit() {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = script_with_pid_file(
            "sleep 30 >/dev/null 2>&1 & echo $! > \"$1\"; printf done",
            pid_file.path(),
        );
        let output = run(&mut cmd, 100, TEST_DEADLINE).await.unwrap();
        assert!(output.status.success());
        assert_eq!(output.timed_out_after, None);
        assert_eq!(output.stdout, b"done");
        assert_process_exits(pid_file.path()).await;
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

    struct OneByteReader {
        data: Vec<u8>,
        pos: usize,
    }

    impl AsyncRead for OneByteReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.pos < self.data.len() && buf.remaining() > 0 {
                buf.put_slice(&self.data[self.pos..self.pos + 1]);
                self.pos += 1;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn fragmented_reads_keep_the_tail_without_per_read_buffers() {
        let mut stdout = OneByteReader {
            data: b"ABCD".to_vec(),
            pos: 0,
        };
        let mut stderr = OneByteReader {
            data: Vec::new(),
            pos: 0,
        };
        let mut tail = TailBuf::new(3);
        drain(&mut stdout, &mut stderr, &mut tail).await.unwrap();
        let (out, err, truncated) = tail.split();
        assert!(truncated);
        assert_eq!(out, b"BCD");
        assert!(err.is_empty());

        let mut stdout = OneByteReader {
            data: Vec::new(),
            pos: 0,
        };
        let mut stderr = OneByteReader {
            data: b"xyz".to_vec(),
            pos: 0,
        };
        let mut tail = TailBuf::new(2);
        drain(&mut stdout, &mut stderr, &mut tail).await.unwrap();
        let (out, err, truncated) = tail.split();
        assert!(truncated);
        assert!(out.is_empty());
        assert_eq!(err, b"yz");
    }

    #[tokio::test]
    async fn keeps_the_tail_when_output_exceeds_the_cap() {
        let output = run_script(
            "printf START; head -c 64 /dev/zero | tr '\\0' x; printf END",
            16,
        )
        .await;
        assert!(output.truncated);
        assert_eq!(output.stdout.len() + output.stderr.len(), 16);
        assert!(output.stdout.ends_with(b"END"), "{:?}", output.stdout);
        assert!(!output.stdout.starts_with(b"START"));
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
        let output =
            tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, 1024, TEST_DEADLINE))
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
}
