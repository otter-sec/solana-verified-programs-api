//! Bounded subprocess output collection. No reader tasks outlive the build.

use crate::errors::{ApiError, Result};
use std::{process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, Command},
};

const TERM_GRACE: Duration = Duration::from_secs(15);
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct BuildOutput {
    pub status: Result<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(super) async fn run(
    cmd: &mut Command,
    max_bytes: usize,
    timeout: Duration,
) -> Result<BuildOutput> {
    let mut child = cmd
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| ApiError::Build(format!("spawn solana-verify: {e}")))?;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout must be piped");
    let mut stderr = child.stderr.take().expect("stderr must be piped");
    let mut out = Vec::new();
    let mut err = Vec::new();

    let collect = async {
        let input = async {
            if let Some(stdin) = stdin.take() {
                respond_to_prompt(stdin).await?;
            }
            Ok(())
        };
        let wait = async {
            child
                .wait()
                .await
                .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))
        };
        let (_, (), status) = tokio::try_join!(
            drain(&mut stdout, &mut stderr, &mut out, &mut err, max_bytes,),
            input,
            wait,
        )?;
        Ok(status)
    };
    let mut status = match tokio::time::timeout(timeout, collect).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::Build(format!(
            "build timed out after {} seconds",
            timeout.as_secs()
        ))),
    };

    if let Err(original_error) = &status {
        // Keep draining without retaining bytes during graceful shutdown, so
        // cleanup messages cannot block the CLI on a full pipe.
        let stop = stop_child(&mut child);
        tokio::pin!(stop);
        let discard = async {
            let mut out_sink = tokio::io::sink();
            let mut err_sink = tokio::io::sink();
            let _ = tokio::join!(
                tokio::io::copy(&mut stdout, &mut out_sink),
                tokio::io::copy(&mut stderr, &mut err_sink),
            );
        };
        let cleanup = tokio::select! {
            result = &mut stop => result,
            _ = discard => stop.await,
        };
        if let Err(error) = cleanup {
            tracing::error!("stop solana-verify: {error}");
            status = Err(ApiError::Build(format!(
                "{original_error}; cleanup failed: {error}"
            )));
        }
    }
    Ok(BuildOutput {
        status,
        stdout: out,
        stderr: err,
    })
}

async fn respond_to_prompt(mut stdin: impl AsyncWrite + Unpin) -> Result<()> {
    if let Err(error) = stdin.write_all(b"n\n").await {
        // A child may close stdin or exit without asking the prompt. Continue
        // draining its output and waiting for its actual exit status.
        if error.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(ApiError::Build(format!(
                "write to solana-verify stdin: {error}"
            )));
        }
    }
    Ok(()) // Drop stdin to deliver EOF after the response.
}

async fn drain(
    stdout: &mut (impl AsyncRead + Unpin),
    stderr: &mut (impl AsyncRead + Unpin),
    out: &mut Vec<u8>,
    err: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<()> {
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut out_chunk = [0; 8192];
    let mut err_chunk = [0; 8192];
    while !stdout_done || !stderr_done {
        let remaining = max_bytes - out.len() - err.len();
        let (read, chunk, dest, done) = tokio::select! {
            result = stdout.read(&mut out_chunk), if !stdout_done => {
                (result, &out_chunk, &mut *out, &mut stdout_done)
            }
            result = stderr.read(&mut err_chunk), if !stderr_done => {
                (result, &err_chunk, &mut *err, &mut stderr_done)
            }
        };
        let n = read.map_err(|e| ApiError::Build(format!("read build output: {e}")))?;
        if n == 0 {
            *done = true;
            continue;
        }
        // Both streams share one budget. Check before extending either buffer.
        dest.extend_from_slice(&chunk[..n.min(remaining)]);
        if n > remaining {
            return Err(ApiError::Build(format!(
                "build output exceeded {max_bytes} byte limit"
            )));
        }
    }
    Ok(())
}

async fn stop_child(child: &mut Child) -> Result<()> {
    if let Ok(Some(_)) = child.try_wait() {
        return Ok(());
    }
    if let Some(pid) = child.id() {
        // solana-verify handles SIGTERM at cleanup checkpoints. This is best
        // effort: it cannot guarantee Docker cleanup while the CLI is blocked.
        let mut signal = Command::new("kill");
        signal.args(["-TERM", &pid.to_string()]).kill_on_drop(true);
        let graceful = async {
            let _ = signal.status().await;
            child.wait().await
        };
        if matches!(tokio::time::timeout(TERM_GRACE, graceful).await, Ok(Ok(_))) {
            return Ok(());
        }
    }
    child
        .start_kill()
        .map_err(|e| ApiError::Build(format!("kill solana-verify: {e}")))?;
    wait_for_reap(child, KILL_REAP_TIMEOUT).await
}

async fn wait_for_reap(child: &mut Child, timeout: Duration) -> Result<()> {
    tokio::time::timeout(timeout, child.wait())
        .await
        .map_err(|_| ApiError::Build("timed out reaping solana-verify after SIGKILL".into()))?
        .map(|_| ())
        .map_err(|e| ApiError::Build(format!("reap solana-verify: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn command(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    async fn run_script(script: &str, limit: usize, timeout: Duration) -> BuildOutput {
        tokio::time::timeout(
            Duration::from_secs(20),
            run(&mut command(script), limit, timeout),
        )
        .await
        .expect("collector must finish")
        .expect("spawn child")
    }

    #[tokio::test]
    async fn captures_both_streams_and_exit_status() {
        let output = run_script(
            "printf hello; printf warning >&2; exit 3",
            100,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(output.status.unwrap().code(), Some(3));
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"warning");
    }

    #[tokio::test]
    async fn accepts_exact_combined_limit_and_empty_output() {
        for (script, limit) in [("printf abc; printf def >&2", 6), ("exit 0", 0)] {
            let output = run_script(script, limit, Duration::from_secs(2)).await;
            assert!(output.status.unwrap().success());
            assert_eq!(output.stdout.len() + output.stderr.len(), limit);
        }
    }

    #[tokio::test]
    async fn enforces_shared_budget_before_appending() {
        for script in [
            "printf abc; printf defg >&2",
            "printf abcdefg",
            "printf abcdefg >&2",
        ] {
            let output = run_script(script, 6, Duration::from_secs(2)).await;
            assert!(output.status.unwrap_err().to_string().contains("exceeded"));
            assert_eq!(output.stdout.len() + output.stderr.len(), 6);
        }
    }

    #[tokio::test]
    async fn drains_after_one_pipe_closes() {
        let output = run_script(
            "printf ok; exec 1>&-; printf bye >&2; exit 1",
            100,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(output.status.unwrap().code(), Some(1));
        assert_eq!(output.stdout, b"ok");
        assert_eq!(output.stderr, b"bye");
    }

    #[tokio::test]
    async fn responds_to_prompt_and_closes_stdin() {
        let output = run_script(
            "read answer; printf '%s' \"$answer\"; if read again; then exit 1; fi",
            100,
            Duration::from_secs(2),
        )
        .await;
        assert!(output.status.unwrap().success());
        assert_eq!(output.stdout, b"n");
    }

    #[tokio::test]
    async fn prompt_response_accepts_broken_pipe() {
        let (stdin, reader) = tokio::io::duplex(16);
        drop(reader);
        respond_to_prompt(stdin).await.unwrap();
    }

    #[tokio::test]
    async fn prompt_response_propagates_other_write_errors() {
        use std::{
            io,
            pin::Pin,
            task::{Context, Poll},
        };
        struct FailingWriter;
        impl AsyncWrite for FailingWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Err(io::ErrorKind::PermissionDenied.into()))
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let error = respond_to_prompt(FailingWriter).await.unwrap_err();
        assert!(error.to_string().contains("write to solana-verify stdin"));
    }

    #[tokio::test]
    async fn closed_stdin_preserves_output_and_exit_status() {
        for code in [0, 3] {
            let output = run_script(
                &format!("exec 0<&-; printf result; printf diagnostic >&2; exit {code}"),
                100,
                Duration::from_secs(2),
            )
            .await;
            assert_eq!(output.status.unwrap().code(), Some(code));
            assert_eq!(output.stdout, b"result");
            assert_eq!(output.stderr, b"diagnostic");
        }
    }

    async fn assert_stopped(script: &str, limit: usize, timeout: Duration, message: &str) {
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = format!("printf '%s' \"$$\" > \"$1\"; {script}");
        let mut cmd = command(&script);
        cmd.arg("test-build").arg(pid_file.path());
        let output = tokio::time::timeout(Duration::from_secs(20), run(&mut cmd, limit, timeout))
            .await
            .expect("collector must finish")
            .unwrap();
        assert!(output.status.unwrap_err().to_string().contains(message));
        assert!(output.stdout.len() + output.stderr.len() <= limit);
        let pid = std::fs::read_to_string(pid_file.path()).unwrap();
        assert!(!pid.is_empty());
        let alive = Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(!alive.success(), "child {pid} must be killed and reaped");
    }

    #[tokio::test]
    async fn kills_and_reaps_noisy_children_on_either_stream() {
        for script in [
            "while :; do printf xxxxxxxxx; done",
            "while :; do printf xxxxxxxxx >&2; done",
            "while :; do printf xxxxxxxxx; printf yyyyyyyyy >&2; done",
        ] {
            assert_stopped(script, 1024, Duration::from_secs(2), "exceeded").await;
        }
    }

    #[tokio::test]
    async fn times_out_silent_child_even_after_both_pipes_close() {
        assert_stopped(
            "exec 1>&- 2>&-; while :; do :; done",
            1024,
            Duration::from_millis(100),
            "timed out",
        )
        .await;
    }

    #[tokio::test]
    async fn timeout_preserves_partial_output() {
        let output = run_script(
            "printf partial; printf diagnostic >&2; while :; do :; done",
            1024,
            Duration::from_millis(100),
        )
        .await;
        assert!(output.status.unwrap_err().to_string().contains("timed out"));
        assert_eq!(output.stdout, b"partial");
        assert_eq!(output.stderr, b"diagnostic");
    }

    #[tokio::test]
    async fn deadline_covers_pipes_held_open_after_child_exit() {
        let output = run_script("sleep 0.3 & exit 0", 1024, Duration::from_millis(100)).await;
        assert!(output.status.unwrap_err().to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn escalates_when_sigterm_is_ignored() {
        assert_stopped(
            "trap '' TERM; while :; do printf xxxxxxxxx; done",
            1024,
            Duration::from_secs(2),
            "exceeded",
        )
        .await;
    }

    #[tokio::test]
    async fn reap_wait_returns_error_when_child_does_not_exit() {
        // Leave the child alive to exercise a stalled reap deterministically,
        // without requiring an uninterruptible kernel process in the test.
        let mut child = command("exec sleep 60").kill_on_drop(true).spawn().unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_reap(&mut child, Duration::from_millis(20)),
        )
        .await
        .expect("reap deadline must bound the wait");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("timed out reaping"));

        child.start_kill().unwrap();
        wait_for_reap(&mut child, Duration::from_secs(2))
            .await
            .unwrap();
    }
}
