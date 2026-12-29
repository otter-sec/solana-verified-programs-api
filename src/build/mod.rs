//! Spawning and lifecycle of `solana-verify` builds.

mod images;
pub mod logs;
mod output;
pub mod workspace;

use crate::{
    api::responses::VerificationWebhookPayload,
    build::logs as build_logs,
    db::{DbClient, JobStatus, NewBuild},
    errors::{ApiError, Result},
    onchain::{is_program_data_missing, snapshot_programs},
    state::AppState,
    types::Address,
};
use chrono::Utc;
use solana_client::nonblocking::rpc_client::RpcClient;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;
use tracing::{error, info};
use uuid::Uuid;

const MAX_BUILD_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
const LOG_PERSIST_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_SUMMARY_CHARS: usize = 1024;
const WORKSPACE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Workspaces younger than the build timeout plus this margin may still belong to a running build.
const CLEANUP_GRACE: Duration = Duration::from_secs(5 * 60);

const WEBHOOK_RETRIES: u32 = 3;
const WEBHOOK_RETRY_DELAY: Duration = Duration::from_millis(2000);

/// What [`run_build`] parsed from `solana-verify`'s output. `is_verified` is
/// false if either hash is missing.
#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub on_chain_hash: String,
    pub executable_hash: String,
    pub is_verified: bool,
}

/// Runs `solana-verify verify-from-repo` once and parses the output. On
/// failure, writes the logs to disk. Does not update the `builds` row --
/// see [`execute`] for the full lifecycle.
pub async fn run_build(
    build_id: Uuid,
    params: &NewBuild,
    db: &DbClient,
    rpc_url: &str,
    timeout: Duration,
) -> Result<VerifyOutcome> {
    let params = validate_build_params(params)?;
    let log_id = Uuid::new_v4().to_string();
    info!(
        program = %params.program_id,
        build_id = %build_id,
        "starting solana-verify"
    );

    let workspace = workspace::Workspace::create(Path::new(workspace::WORK_ROOT), build_id).await?;
    let mut cmd = build_command(&params, rpc_url);
    cmd.current_dir(workspace.path());
    let result = async {
        let output = output::run(&mut cmd, MAX_BUILD_OUTPUT_BYTES, timeout).await?;
        finish_build(build_id, &params, db, rpc_url, &log_id, &output).await
    }
    .await;
    if tokio::time::timeout(WORKSPACE_CLEANUP_TIMEOUT, workspace.remove())
        .await
        .is_err()
    {
        error!(%build_id, "timed out removing build workspace, periodic cleanup will retry");
    }
    result
}

/// Persists logs for a failed build, or parses the hashes of a successful one.
async fn finish_build(
    build_id: Uuid,
    params: &NewBuild,
    db: &DbClient,
    rpc_url: &str,
    log_id: &str,
    output: &output::BuildOutput,
) -> Result<VerifyOutcome> {
    let stdout = String::from_utf8_lossy(&output.stdout);

    if let Some(error) = output_failure(output, rpc_url) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let persist = async {
            if let Err(e) =
                build_logs::write_logs(&stderr, &stdout, log_id, rpc_url, output.truncated).await
            {
                error!("write build logs: {}", e);
            }
            if let Err(e) = db
                .insert_build_log(build_id, &params.program_id, log_id)
                .await
            {
                error!("insert build log row: {}", e);
            }
        };

        if tokio::time::timeout(LOG_PERSIST_TIMEOUT, persist)
            .await
            .is_err()
        {
            error!(%build_id, "timed out persisting build logs");
        }
        return Err(error);
    }

    let on_chain_hash =
        extract_hash_with_prefix(&stdout, "On-chain Program Hash:").unwrap_or_default();
    let executable_hash =
        extract_hash_with_prefix(&stdout, "Executable Program Hash from repo:").unwrap_or_default();

    Ok(VerifyOutcome {
        is_verified: !executable_hash.is_empty() && on_chain_hash == executable_hash,
        on_chain_hash,
        executable_hash,
    })
}

// TODO: drive solana-verify in-process if it gains a library API; the
// binary is currently the only way to run `verify-from-repo`, so we shell
// out and parse its stdout via `extract_hash_with_prefix`.
fn build_command(p: &NewBuild, rpc_url: &str) -> Command {
    let mut cmd = Command::new("solana-verify");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .arg("verify-from-repo")
        .arg("--url")
        .arg(rpc_url)
        .arg("--program-id")
        .arg(p.program_id.to_string())
        .arg("--current-dir")
        .arg(&p.repository);
    if let Some(c) = &p.commit_hash {
        cmd.arg("--commit-hash").arg(c);
    }
    if let Some(lib) = &p.lib_name {
        cmd.arg("--library-name").arg(lib);
    }
    if let Some(image) = &p.base_docker_image {
        cmd.arg("--base-image").arg(image);
    }
    if let Some(sbf_args) = &p.cargo_build_sbf_args {
        cmd.arg(format!("--cargo-build-sbf-args={sbf_args}"));
    }
    if let Some(mp) = &p.mount_path {
        cmd.arg("--mount-path").arg(mp);
    }
    if let Some(wp) = &p.workspace_path {
        cmd.arg("--workspace-path").arg(wp);
    }
    if p.bpf_flag {
        cmd.arg("--bpf");
    }
    if let Some(a) = &p.arch {
        cmd.arg("--arch").arg(a);
    }
    if let Some(args) = &p.cargo_args {
        if !args.is_empty() {
            cmd.arg("--").args(args);
        }
    }
    cmd
}

/// End-to-end async build. What gets `tokio::spawn`ed by the verify handlers.
pub async fn execute(
    build_id: Uuid,
    params: NewBuild,
    state: AppState,
    webhook_url: Option<String>,
) {
    let program_id = params.program_id;
    let result = run_build(
        build_id,
        &params,
        &state.db,
        &state.rpc_url,
        state.build_timeout,
    )
    .await;
    let payload = match &result {
        Ok(out) => {
            finalize_completed(&state.db, &state.rpc, build_id, out, &program_id).await;
            VerificationWebhookPayload {
                request_id: build_id.to_string(),
                status: JobStatus::Completed,
                is_verified: Some(out.is_verified),
                program_id: Some(program_id),
                on_chain_hash: Some(out.on_chain_hash.clone()),
                executable_hash: Some(out.executable_hash.clone()),
                verified_at: Some(Utc::now().naive_utc()),
                error: None,
            }
        }
        Err(e) => {
            if let Err(err) = state.db.mark_build_failed(build_id, &e.to_string()).await {
                error!("mark failed: {}", err);
            }
            VerificationWebhookPayload {
                request_id: build_id.to_string(),
                status: JobStatus::Failed,
                is_verified: None,
                program_id: Some(program_id),
                on_chain_hash: None,
                executable_hash: None,
                verified_at: None,
                error: Some(e.to_string()),
            }
        }
    };

    if let Err(e) = &result {
        // If the upgrade buffer is missing, treat the program as closed.
        if is_program_data_missing(&state.rpc, &program_id.to_string()).await {
            if let Err(err) = state.db.mark_closed(&program_id).await {
                error!("mark_closed after failed build: {}", err);
            }
        }
        error!("build {} failed: {}", build_id, e);
    }

    if let Some(url) = webhook_url {
        post_webhook(&url, &payload).await;
    }
}

/// Marks the build completed and refreshes `program_state` from chain.
/// Shared by the async [`execute`] and `verify_sync` post-build paths.
pub async fn finalize_completed(
    db: &DbClient,
    rpc: &RpcClient,
    build_id: Uuid,
    outcome: &VerifyOutcome,
    program_id: &Address,
) {
    if let Err(e) = db
        .mark_build_completed(build_id, program_id, &outcome.executable_hash)
        .await
    {
        error!("mark completed: {}", e);
    }
    let pid = *program_id.as_pubkey();
    let snapshots = match snapshot_programs(rpc, &[pid]).await {
        Ok(s) => s,
        Err(e) => {
            error!("snapshot {}: {}", program_id, e);
            return;
        }
    };
    if let Some(snap) = snapshots.get(&pid) {
        if let Err(e) = db.upsert_program_state(program_id, snap).await {
            error!("upsert state {}: {}", program_id, e);
        }
    }
}

async fn post_webhook(url: &str, payload: &VerificationWebhookPayload) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            error!("reqwest build: {}", e);
            return;
        }
    };
    for attempt in 0..WEBHOOK_RETRIES {
        match client.post(url).json(payload).send().await {
            Ok(r) if r.status().is_success() => return,
            Ok(r) => error!("webhook {} returned {}", url, r.status()),
            Err(e) => error!("webhook {} send failed: {}", url, e),
        }
        if attempt + 1 < WEBHOOK_RETRIES {
            tokio::time::sleep(WEBHOOK_RETRY_DELAY).await;
        }
    }
}

/// Pulls a hash off a `Prefix: <hash>` line in `solana-verify`'s stdout.
fn extract_hash_with_prefix(output: &str, prefix: &str) -> Option<String> {
    output
        .lines()
        .find(|line| line.starts_with(prefix))
        .map(|line| line.trim_start_matches(prefix.trim()).trim().to_owned())
}

/// Rejects absolute paths and any `..` components. Only `CurDir` / `Normal` allowed.
pub fn sanitize_relative_path(path: &str) -> Result<String> {
    let path = path.trim();
    let p = Path::new(path);
    if p.is_absolute()
        || matches!(
            p.components().next(),
            Some(Component::RootDir | Component::Prefix(_))
        )
    {
        return Err(ApiError::BadRequest("path must be relative".to_string()));
    }

    let mut normal = PathBuf::new();
    for component in p.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normal.push(part),
            Component::ParentDir => {
                return Err(ApiError::BadRequest(
                    "path must not contain '..'".to_string(),
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ApiError::BadRequest("path must be relative".to_string()));
            }
        }
    }

    Ok(normal.to_string_lossy().into_owned())
}

/// Pins approved images and normalizes repository-relative build paths.
pub fn validate_build_params(params: &NewBuild) -> Result<NewBuild> {
    let mut params = params.clone();
    params.base_docker_image = params
        .base_docker_image
        .as_deref()
        .map(images::resolve)
        .transpose()?;
    if let Some(mp) = params.mount_path.take() {
        let sanitized = sanitize_relative_path(&mp)?;
        params.mount_path = (!sanitized.is_empty()).then_some(sanitized);
    }
    if let Some(wp) = params.workspace_path.take() {
        let sanitized = sanitize_relative_path(&wp)?;
        params.workspace_path = (!sanitized.is_empty()).then_some(sanitized);
    }

    let legacy_mount_path = params.mount_path.take();
    if params.workspace_path.is_none() {
        params.workspace_path = legacy_mount_path;
    }
    Ok(params)
}

/// Periodically removes expired build workspaces, leftover build containers
/// and failed-build logs older than `log_retention`.
pub fn spawn_cleanup(db: DbClient, build_timeout: Duration, log_retention: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CLEANUP_INTERVAL);
        loop {
            ticker.tick().await;
            workspace::collect_garbage(
                Path::new(workspace::WORK_ROOT),
                build_timeout + CLEANUP_GRACE,
            )
            .await;
            build_logs::remove_expired_logs(log_retention).await;
            match db.delete_expired_build_logs(log_retention).await {
                Ok(0) => {}
                Ok(n) => info!("deleted {} expired build log rows", n),
                Err(e) => error!("delete expired build log rows: {}", e),
            }
        }
    });
}

fn output_failure(output: &output::BuildOutput, rpc_url: &str) -> Option<ApiError> {
    if let Some(limit) = output.timed_out_after {
        return Some(ApiError::Build(format!(
            "build timed out after {} seconds and was stopped; captured logs are partial",
            limit.as_secs()
        )));
    }
    if output.truncated {
        return Some(ApiError::Build(format!("build output exceeded {MAX_BUILD_OUTPUT_BYTES} byte limit (solana-verify exited with {}); captured logs are truncated", output.status)));
    }
    (!output.status.success()).then(|| {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let sanitized = build_logs::sanitize_log_content(&stdout, rpc_url, false);
        let char_count = sanitized.chars().count();
        let summary: String = sanitized
            .chars()
            .skip(char_count.saturating_sub(ERROR_SUMMARY_CHARS))
            .collect();

        ApiError::Build(format!(
            "solana-verify exited with {}: {summary}",
            output.status
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn capture_script(script: &str, args: &[&str]) -> output::BuildOutput {
        capture_script_with_deadline(script, args, Duration::from_secs(60)).await
    }

    async fn capture_script_with_deadline(
        script: &str,
        args: &[&str],
        deadline: Duration,
    ) -> output::BuildOutput {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script, "verification-test"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        tokio::time::timeout(
            Duration::from_secs(5),
            output::run(&mut cmd, MAX_BUILD_OUTPUT_BYTES, deadline),
        )
        .await
        .expect("test process must finish")
        .unwrap()
    }

    #[tokio::test]
    async fn timed_out_build_fails_even_with_matching_hashes() {
        let hash = "a".repeat(64);
        let rpc = "https://private.example/key=secret";
        let output = capture_script_with_deadline(
            "printf 'On-chain Program Hash: %s\nExecutable Program Hash from repo: %s\n%s\n' \"$1\" \"$1\" \"$2\"; exec sleep 30",
            &[&hash, rpc],
            Duration::from_millis(300),
        )
        .await;
        assert!(output.timed_out_after.is_some());
        let error = output_failure(&output, rpc).unwrap().to_string();
        assert!(error.contains("timed out after"), "{error}");
        assert!(!error.contains("key=secret"));
    }

    #[test]
    fn build_runs_in_the_api_owned_working_directory() {
        let command = build_command(&sample_build(), "http://localhost:8899");
        assert!(command
            .as_std()
            .get_args()
            .any(|arg| arg == "--current-dir"));
    }

    #[tokio::test]
    async fn successful_process_with_matching_hashes_is_rejected_when_truncated() {
        let hash = "a".repeat(64);
        let bytes = MAX_BUILD_OUTPUT_BYTES.to_string();
        let output = capture_script(
            "head -c \"$2\" /dev/zero; printf '\nOn-chain Program Hash: %s\nExecutable Program Hash from repo: %s\n' \"$1\" \"$1\"; exit 0",
            &[&hash, &bytes],
        )
        .await;
        assert!(output.status.success());
        assert!(output.truncated);
        assert_eq!(
            output.stdout.len() + output.stderr.len(),
            MAX_BUILD_OUTPUT_BYTES
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            extract_hash_with_prefix(&stdout, "On-chain Program Hash:"),
            Some(hash.clone())
        );
        assert_eq!(
            extract_hash_with_prefix(&stdout, "Executable Program Hash from repo:"),
            Some(hash)
        );
        let error = output_failure(&output, "https://rpc.example")
            .unwrap()
            .to_string();
        assert!(error.contains("truncated"));
        assert!(error.contains("exit status: 0"));
    }

    #[tokio::test]
    async fn stdout_failure_summary_redacts_before_unicode_character_limit() {
        let rpc = "https://private.example/key=secret";
        let prefix = "é".repeat(ERROR_SUMMARY_CHARS - 25);
        let text = format!("{prefix}{rpc}");
        let output = capture_script("printf '%s' \"$1\"; exit 5", &[&text]).await;
        assert!(!output.truncated);
        let error = output_failure(&output, rpc).unwrap().to_string();
        assert!(error.contains("exit status: 5"));
        assert!(error.ends_with("https://api.mainnet-beta.solana.com"));
        assert!(!error.contains("private.example"));
        assert!(!error.contains("key=secret"));
        assert!(error.chars().count() <= ERROR_SUMMARY_CHARS + 100);

        let success = capture_script("printf 'normal output'; exit 0", &[]).await;
        assert!(output_failure(&success, rpc).is_none());
    }

    #[test]
    fn extracts_prefixed_hash() {
        let output = "Program Hash: abc123\nRandom text";
        assert_eq!(
            extract_hash_with_prefix(output, "Program Hash:"),
            Some("abc123".to_string())
        );
    }

    #[test]
    fn accepts_relative_paths() {
        assert_eq!(
            sanitize_relative_path("programs/foo").unwrap(),
            "programs/foo"
        );
        assert_eq!(
            sanitize_relative_path("./programs/foo").unwrap(),
            "programs/foo"
        );
        assert_eq!(sanitize_relative_path("foo/./bar").unwrap(), "foo/bar");
        assert_eq!(sanitize_relative_path("").unwrap(), "");
        assert_eq!(sanitize_relative_path(".").unwrap(), "");
    }

    fn sample_build() -> NewBuild {
        NewBuild {
            repository: "https://github.com/example/repo".into(),
            commit_hash: None,
            program_id: Address(solana_pubkey::Pubkey::default()),
            lib_name: None,
            base_docker_image: None,
            mount_path: None,
            workspace_path: None,
            cargo_args: None,
            cargo_build_sbf_args: None,
            bpf_flag: false,
            arch: None,
            signer: None,
        }
    }

    #[test]
    fn rejects_unapproved_images_including_digest_references() {
        for image in [
            "example/builder:latest",
            "example/builder@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "ellipsislabs/solana:1.16.10",
            "solanafoundation/solana-verifiable-build:latest",
            "quay.io/ottersec/other:v1.2.2",
            "ghcr.io/fragmetric-labs/solana-anchor:v0.32.1",
            "",
        ] {
            let params = NewBuild {
                base_docker_image: Some(image.into()),
                ..sample_build()
            };
            assert!(matches!(
                validate_build_params(&params),
                Err(ApiError::BadRequest(_))
            ), "accepted custom image: {image}");
        }
    }

    #[test]
    fn approved_tag_is_pinned_before_it_reaches_the_cli() {
        let params = validate_build_params(&NewBuild {
            base_docker_image: Some("solanafoundation/solana-verifiable-build:4.1.0".into()),
            ..sample_build()
        })
        .unwrap();
        let image = params.base_docker_image.as_deref().unwrap();
        assert!(image.starts_with("solanafoundation/solana-verifiable-build@sha256:"));
        let command = build_command(&params, "http://localhost:8899");
        let args: Vec<_> = command.as_std().get_args().collect();
        let index = args.iter().position(|arg| *arg == "--base-image").unwrap();
        assert_eq!(args[index + 1], image);
        assert_eq!(
            validate_build_params(&params).unwrap().base_docker_image,
            params.base_docker_image
        );
    }

    #[test]
    fn trusted_org_images_are_accepted_as_given() {
        for image in [
            "solanafoundation/anchor:v0.31.1",
            "quay.io/ottersec/anchor:v1.2.2",
        ] {
            let params = validate_build_params(&NewBuild {
                base_docker_image: Some(image.into()),
                ..sample_build()
            })
            .unwrap();
            assert_eq!(params.base_docker_image.as_deref(), Some(image));
        }
    }

    #[test]
    fn default_build_leaves_image_selection_to_verifier() {
        let params = validate_build_params(&sample_build()).unwrap();
        let command = build_command(&params, "http://localhost:8899");
        assert!(params.base_docker_image.is_none());
        assert!(command.get_kill_on_drop());
        assert!(!command.as_std().get_args().any(|arg| arg == "--base-image"));
    }

    #[test]
    fn discards_empty_paths() {
        let sanitized = validate_build_params(&NewBuild {
            mount_path: Some(".".into()),
            workspace_path: Some("".into()),
            ..sample_build()
        })
        .unwrap();
        assert_eq!(sanitized.mount_path, None);
        assert_eq!(sanitized.workspace_path, None);
    }

    #[test]
    fn remaps_mount_path_to_workspace_when_unset() {
        let sanitized = validate_build_params(&NewBuild {
            mount_path: Some("./programs/foo".into()),
            ..sample_build()
        })
        .unwrap();
        assert_eq!(sanitized.mount_path, None);
        assert_eq!(sanitized.workspace_path.as_deref(), Some("programs/foo"));
    }

    #[test]
    fn keeps_workspace_and_drops_mount_when_both_set() {
        let sanitized = validate_build_params(&NewBuild {
            mount_path: Some("programs/foo".into()),
            workspace_path: Some("packages/bar".into()),
            ..sample_build()
        })
        .unwrap();
        assert_eq!(sanitized.mount_path, None);
        assert_eq!(sanitized.workspace_path.as_deref(), Some("packages/bar"));
    }

    #[test]
    fn rejects_absolute_paths() {
        assert!(sanitize_relative_path("/etc/passwd").is_err());
        assert!(sanitize_relative_path("/").is_err());
    }

    #[test]
    fn rejects_parent_dir_components() {
        assert!(sanitize_relative_path("..").is_err());
        assert!(sanitize_relative_path("../").is_err());
        assert!(sanitize_relative_path("../../").is_err());
        assert!(sanitize_relative_path("a/../b").is_err());
        assert!(sanitize_relative_path("a/b/../c").is_err());
        assert!(sanitize_relative_path("a/../../").is_err());
        assert!(sanitize_relative_path("./../../").is_err());
        assert!(sanitize_relative_path("foo/../../../etc").is_err());
    }
}
