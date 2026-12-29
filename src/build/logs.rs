use crate::errors::{ApiError, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tracing::{error, info};
use uuid::Uuid;

/// The directory where logs are stored
const LOGS_DIR: &str = "/logs";

/// Solana mainnet RPC URL for replacing sensitive environment values
const SOLANA_MAINNET_RPC: &str = "https://api.mainnet-beta.solana.com";

/// Rejects file names that aren't UUIDs. Defence-in-depth against any
/// caller (or DB row) trying to escape `/logs` via path components.
fn validate_file_name(file_name: &str) -> Result<()> {
    Uuid::parse_str(file_name)
        .map(|_| ())
        .map_err(|_| ApiError::BadRequest(format!("Invalid log file name: {file_name}")))
}

/// Writes build logs to separate files for stdout and stderr
///
/// # Arguments
/// * `std_err` - Standard error output from build process
/// * `std_out` - Standard output from build process
/// * `file_name` - Base name for log files
///
/// # Returns
/// * `Result<()>` - Success or error status
///
/// Creates two files:
/// - `{file_name}_err.log` for stderr
/// - `{file_name}_out.log` for stdout
///
/// Note: Replaces any `rpc_url` occurrences with the Solana mainnet RPC URL.
pub async fn write_logs(
    std_err: &str,
    std_out: &str,
    file_name: &str,
    rpc_url: &str,
    truncated: bool,
) -> Result<()> {
    write_logs_in_dir(
        std_err,
        std_out,
        file_name,
        rpc_url,
        truncated,
        Path::new(LOGS_DIR),
    )
    .await
}

async fn write_logs_in_dir(
    std_err: &str,
    std_out: &str,
    file_name: &str,
    rpc_url: &str,
    truncated: bool,
    logs_dir: &Path,
) -> Result<()> {
    validate_file_name(file_name)?;

    if !fs::try_exists(logs_dir).await? {
        error!("Logs directory does not exist: {}", logs_dir.display());
        return Err(
            std::io::Error::new(std::io::ErrorKind::NotFound, "Logs directory not found").into(),
        );
    }

    let sanitized_stderr = sanitize_log_content(std_err, rpc_url, truncated);
    let sanitized_stdout = sanitize_log_content(std_out, rpc_url, truncated);

    // Write stderr log
    let err_path = get_log_path(file_name, "err", logs_dir);
    write_log_file(&err_path, &sanitized_stderr)
        .await
        .map_err(|e| {
            error!("Failed to write stderr log: {}", e);
            e
        })?;

    // Write stdout log
    let out_path = get_log_path(file_name, "out", logs_dir);
    write_log_file(&out_path, &sanitized_stdout)
        .await
        .map_err(|e| {
            error!("Failed to write stdout log: {}", e);
            e
        })?;

    info!("Successfully wrote logs for {}", file_name);
    Ok(())
}

/// Reads build logs from files and returns them as JSON
///
/// # Arguments
/// * `file_name` - Base name of log files to read
///
/// # Returns
/// * `Value` - JSON object containing logs or error message
pub async fn read_logs(file_name: &str) -> Value {
    if let Err(e) = validate_file_name(file_name) {
        error!("Refusing to read logs with bad file name: {}", e);
        return json!({ "error": "We could not find the logs for this program" });
    }
    let err_path = get_log_path(file_name, "err", Path::new(LOGS_DIR));
    let out_path = get_log_path(file_name, "out", Path::new(LOGS_DIR));

    // Read log contents
    let std_err = fs::read_to_string(&err_path).await.unwrap_or_else(|e| {
        error!("Failed to read stderr log: {}", e);
        String::new()
    });

    let std_out = fs::read_to_string(&out_path).await.unwrap_or_else(|e| {
        error!("Failed to read stdout log: {}", e);
        String::new()
    });

    // Return error if both logs are empty
    if std_err.is_empty() && std_out.is_empty() {
        error!("No logs found for {}", file_name);
        return json!({
            "error": "We could not find the logs for this program"
        });
    }

    json!({
        "std_err": std_err,
        "std_out": std_out,
    })
}

/// Replaces any occurrence of the (potentially secret) `rpc_url` with the
/// Solana mainnet endpoint so build logs don't leak API keys.
pub(super) fn sanitize_log_content(content: &str, rpc_url: &str, truncated: bool) -> String {
    if rpc_url.is_empty() {
        return content.to_owned();
    }

    let mut redacted = content.replace(rpc_url, SOLANA_MAINNET_RPC);
    if truncated {
        // Truncation drops the head, so a partial URL can sit at the start.
        let trimmed = content.trim_start_matches(char::REPLACEMENT_CHARACTER);
        let mut strip = 0usize;
        if !trimmed.starts_with(rpc_url) {
            for i in trimmed
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(trimmed.len()))
            {
                if i == 0 || i >= rpc_url.len() {
                    continue;
                }
                if rpc_url.ends_with(&trimmed[..i]) {
                    strip = i;
                }
            }
        }
        redacted = trimmed[strip..].replace(rpc_url, SOLANA_MAINNET_RPC);
    }
    redacted
}

/// Constructs the full path for a log file
fn get_log_path(file_name: &str, log_type: &str, logs_dir: &Path) -> PathBuf {
    logs_dir.join(format!("{file_name}_{log_type}.log"))
}

/// Writes content to a log file
async fn write_log_file(path: &Path, content: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .await?;

    file.write_all(content.as_bytes()).await?;
    file.flush().await?;
    Ok(())
}

/// Deletes build log files last modified more than `max_age` ago.
pub async fn remove_expired_logs(max_age: std::time::Duration) {
    remove_expired_logs_in_dir(Path::new(LOGS_DIR), max_age, std::time::SystemTime::now()).await
}

async fn remove_expired_logs_in_dir(
    logs_dir: &Path,
    max_age: std::time::Duration,
    now: std::time::SystemTime,
) {
    let mut entries = match fs::read_dir(logs_dir).await {
        Ok(entries) => entries,
        Err(e) => {
            error!("read logs directory: {e}");
            return;
        }
    };
    let mut removed = 0usize;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let is_build_log = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                name.strip_suffix("_err.log")
                    .or_else(|| name.strip_suffix("_out.log"))
            })
            .is_some_and(|id| validate_file_name(id).is_ok());
        let expired = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|modified| now.duration_since(modified).unwrap_or_default() >= max_age);
        if is_build_log && expired {
            match fs::remove_file(&path).await {
                Ok(()) => removed += 1,
                Err(e) => error!(path = %path.display(), "remove expired build log: {e}"),
            }
        }
    }
    if removed > 0 {
        info!(removed, "removed expired build log files");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    async fn only_expired_build_logs_are_removed() {
        let dir = tempdir().unwrap();
        let id = Uuid::new_v4();
        let build_logs = [format!("{id}_err.log"), format!("{id}_out.log")];
        for name in build_logs.iter().chain([&"notes.txt".to_string()]) {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        let day = std::time::Duration::from_secs(86_400);
        let now = std::time::SystemTime::now();

        remove_expired_logs_in_dir(dir.path(), day, now).await;
        assert!(build_logs.iter().all(|name| dir.path().join(name).exists()));

        remove_expired_logs_in_dir(dir.path(), day, now + day * 2).await;
        assert!(build_logs
            .iter()
            .all(|name| !dir.path().join(name).exists()));
        assert!(dir.path().join("notes.txt").exists());
    }

    #[tokio::test]
    async fn test_log_file_operations() {
        let temp_dir = tempdir().unwrap();
        let file_name = Uuid::new_v4().to_string();
        let rpc = "https://private.example/key=secret";
        write_logs_in_dir(
            &format!("warning from {rpc}"),
            &format!("connecting to {rpc}"),
            &file_name,
            rpc,
            false,
            temp_dir.path(),
        )
        .await
        .unwrap();
        let err_path = get_log_path(&file_name, "err", temp_dir.path());
        let out_path = get_log_path(&file_name, "out", temp_dir.path());
        assert_eq!(
            fs::read_to_string(&err_path).unwrap(),
            format!("warning from {SOLANA_MAINNET_RPC}")
        );
        assert_eq!(
            fs::read_to_string(&out_path).unwrap(),
            format!("connecting to {SOLANA_MAINNET_RPC}")
        );
    }

    #[test]
    fn test_sanitize_log_content() {
        let rpc_url = "https://secret-rpc.example.com/key=abc";
        let test_content = format!("Using RPC URL: {rpc_url}");
        let expected = format!("Using RPC URL: {SOLANA_MAINNET_RPC}");
        assert_eq!(
            sanitize_log_content(&test_content, rpc_url, false),
            expected
        );

        let unchanged = "Build successful without RPC URL references";
        assert_eq!(sanitize_log_content(unchanged, rpc_url, false), unchanged);
    }

    #[test]
    fn truncated_url_cut_through_api_key() {
        let rpc_url =
            "https://mainnet.helius-rpc.com/?api-key=01234567-89ab-cdef-0123-456789abcdef";
        let log = "456789abcdef and then the failure";

        let scrubbed = sanitize_log_content(log, rpc_url, true);
        assert_eq!(scrubbed, " and then the failure");
        assert!(!scrubbed.contains("api-key"));
        assert!(!scrubbed.contains("helius-rpc"));
        assert!(!scrubbed.contains("456789abcdef"));
    }

    #[test]
    fn every_partial_url_boundary_is_scrubbed_including_utf8_splits() {
        for rpc in [
            "https://private.example/key=secret-h",
            "https://private.example/key=café-token",
        ] {
            for cut in 1..rpc.len() {
                let suffix = String::from_utf8_lossy(&rpc.as_bytes()[cut..]);
                let log = format!("{suffix} trailing complete {rpc}");
                assert_eq!(
                    sanitize_log_content(&log, rpc, true),
                    format!(" trailing complete {SOLANA_MAINNET_RPC}"),
                    "cut at byte {cut}"
                );
                assert_eq!(
                    sanitize_log_content(&suffix, rpc, true),
                    "",
                    "whole retained suffix at cut {cut}"
                );
            }
            assert_eq!(sanitize_log_content(rpc, rpc, true), SOLANA_MAINNET_RPC);
        }
        for truncated in [false, true] {
            assert_eq!(
                sanitize_log_content("ordinary output", "", truncated),
                "ordinary output"
            );
        }
    }

    #[tokio::test]
    async fn captured_rpc_fragments_never_reach_stdout_or_stderr_log_files() {
        use std::{process::Stdio, time::Duration};
        let rpc = "https://private.example/key=café-token";
        for (script, stream) in [
            ("printf '%s' \"$1\"", "out"),
            ("printf '%s' \"$1\" >&2", "err"),
        ] {
            for cut in [rpc.find('é').unwrap() + 1, rpc.find("token").unwrap() + 3] {
                let text = format!("connecting {rpc}");
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", script, "redaction-test", &text])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let keep = rpc.len() - cut;
                let output = tokio::time::timeout(
                    Duration::from_secs(5),
                    crate::build::output::run(&mut cmd, keep, Duration::from_secs(60)),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(output.truncated);
                let captured = if stream == "out" {
                    output.stdout.as_slice()
                } else {
                    output.stderr.as_slice()
                };
                assert_eq!(captured, &rpc.as_bytes()[cut..]);
                let dir = tempdir().unwrap();
                let id = Uuid::new_v4().to_string();
                write_logs_in_dir(
                    &String::from_utf8_lossy(&output.stderr),
                    &String::from_utf8_lossy(&output.stdout),
                    &id,
                    rpc,
                    output.truncated,
                    dir.path(),
                )
                .await
                .unwrap();
                for kind in ["out", "err"] {
                    let content = fs::read_to_string(get_log_path(&id, kind, dir.path())).unwrap();
                    if kind == stream {
                        assert!(
                            !content.contains("api-key")
                                && !content.contains("private.example")
                                && !content.contains("café")
                                && !content.contains("token")
                                && !content.contains("secret"),
                            "leaked rpc fragment in {kind}: {content:?}"
                        );
                    } else {
                        assert_eq!(content, "");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn log_writer_rejects_paths_before_writing_any_files() {
        let dir = tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        let error = write_logs_in_dir("stderr", "stdout", "../escape", "", false, &logs)
            .await
            .unwrap_err();
        assert!(matches!(error, ApiError::BadRequest(_)));
        assert_eq!(fs::read_dir(&logs).unwrap().count(), 0);
        assert!(!dir.path().join("escape_out.log").exists());
    }
}
