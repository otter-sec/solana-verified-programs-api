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
}
