//! Incremental output capture with one shared stdout/stderr retention budget.
use crate::errors::{ApiError, Result};
use std::process::ExitStatus;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
};
pub(super) struct BuildOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

pub(super) async fn run(cmd: &mut Command, max_bytes: usize) -> Result<BuildOutput> {
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::Build(format!("spawn solana-verify: {e}")))?;

    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout must be piped");
    let mut stderr = child.stderr.take().expect("stderr must be piped");

    let input = async {
        if let Some(stdin) = stdin {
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

    let ((stdout, stderr, truncated), (), status) =
        tokio::try_join!(drain(&mut stdout, &mut stderr, max_bytes), input, wait)?;

    Ok(BuildOutput {
        status,
        stdout,
        stderr,
        truncated,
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
) -> Result<(Vec<u8>, Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut err = Vec::new();

    let mut truncated = false;
    let mut stdout_done = false;
    let mut stderr_done = false;

    let mut out_chunk = [0; 8192];
    let mut err_chunk = [0; 8192];

    while !stdout_done || !stderr_done {
        let remaining = max_bytes - out.len() - err.len();
        let (read, chunk, dest, done) = tokio::select! {
            result = stdout.read(&mut out_chunk), if !stdout_done => {
                (result, &out_chunk, &mut out, &mut stdout_done)
            }
            result = stderr.read(&mut err_chunk), if !stderr_done => {
                (result, &err_chunk, &mut err, &mut stderr_done)
            }
        };

        let n = read.map_err(|e| ApiError::Build(format!("read build output: {e}")))?;
        if n == 0 {
            *done = true;
            continue;
        }

        dest.extend_from_slice(&chunk[..n.min(remaining)]);
        truncated |= n > remaining;
    }

    Ok((out, err, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, time::Duration};

    async fn run_script(script: &str, limit: usize) -> BuildOutput {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, limit))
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
        let output = tokio::time::timeout(Duration::from_secs(5), run(&mut cmd, 1024))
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
