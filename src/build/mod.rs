//! Spawning and lifecycle of `solana-verify` builds.

mod images;
pub mod logs;

use crate::{
    api::responses::VerificationWebhookPayload,
    build::logs as build_logs,
    db::{DbClient, JobStatus, NewBuild},
    errors::{ApiError, Result},
    onchain::{is_program_data_missing, snapshot_programs},
    state::AppState,
    types::{is_public_ip, Address, WebhookUrl},
};
use chrono::Utc;
use solana_client::nonblocking::rpc_client::RpcClient;
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command};
use tracing::{error, info};
use uuid::Uuid;

const WEBHOOK_RETRIES: u32 = 3;
const WEBHOOK_RETRY_DELAY: Duration = Duration::from_millis(2000);

/// The only variables `solana-verify` inherits.
/// Everything else stays in the API process
const BUILD_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "DOCKER_HOST",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "DOCKER_CONFIG",
    "DOCKER_DEFAULT_PLATFORM",
    "SVB_DOCKER_MEMORY_LIMIT",
    "SVB_DOCKER_CPU_LIMIT",
];

/// Git settings for the clone `solana-verify` runs on the API host: symlinks
/// are checked out as plain files and only https remotes are allowed
const BUILD_GIT_CONFIG: &[(&str, &str)] = &[
    ("core.symlinks", "false"),
    ("protocol.allow", "never"),
    ("protocol.https.allow", "always"),
];

const ALLOWED_REPOSITORY_HOSTS: &[&str] =
    &["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"];

const SUPPORTED_ARCHES: &[&str] = &["v0", "v1", "v2", "v3"];

/// What [`run_build`] read from `solana-verify --verify-json`. `is_verified`
/// is false if either hash is missing or `matched` is false.
#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub on_chain_hash: String,
    pub executable_hash: String,
    pub is_verified: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyJson {
    executable_hash: String,
    on_chain_hash: String,
    matched: bool,
}

/// Runs `solana-verify verify-from-repo` once and reads the trusted
/// `--verify-json` result. On failure, writes the logs to disk. Does not
/// update the `builds` row -- see [`execute`] for the full lifecycle.
pub async fn run_build(
    build_id: Uuid,
    params: &NewBuild,
    db: &DbClient,
    rpc_url: &str,
) -> Result<VerifyOutcome> {
    let params = validate_build_params(params)?;
    let log_id = Uuid::new_v4().to_string();
    info!(
        program = %params.program_id,
        build_id = %build_id,
        "starting solana-verify"
    );

    // Private host dir. Path is outside the
    // build container mount; CLI must create the file exclusively.
    let verify_dir = tempfile::Builder::new()
        .prefix(&format!("solana-verify-{build_id}-"))
        .tempdir()
        .map_err(|e| ApiError::Build(format!("create verify-json dir: {e}")))?;
    let verify_json_path = verify_dir.path().join("result.json");

    let mut cmd = build_command(&params, rpc_url, Some(&verify_json_path));
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::Build(format!("spawn solana-verify: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(b"n\n")
            .await
            .map_err(|e| ApiError::Build(format!("write to solana-verify stdin: {e}")))?;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| ApiError::Build(format!("wait solana-verify: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        persist_build_logs(
            db,
            build_id,
            &params.program_id,
            &log_id,
            rpc_url,
            &stderr,
            &stdout,
        )
        .await;
        return Err(ApiError::Build(stdout));
    }

    let outcome = match read_verify_json(&verify_json_path) {
        Ok(outcome) => outcome,
        Err(e) => {
            persist_build_logs(
                db,
                build_id,
                &params.program_id,
                &log_id,
                rpc_url,
                &stderr,
                &stdout,
            )
            .await;
            return Err(ApiError::Build(format!(
                "missing/invalid --verify-json result at {}: {e} (upgrade solana-verify)",
                verify_json_path.display()
            )));
        }
    };
    // verify_dir drop cleans the private directory.
    Ok(outcome)
}

async fn persist_build_logs(
    db: &DbClient,
    build_id: Uuid,
    program_id: &Address,
    log_id: &str,
    rpc_url: &str,
    stderr: &str,
    stdout: &str,
) {
    if let Err(e) = build_logs::write_logs(stderr, stdout, log_id, rpc_url).await {
        error!("write build logs: {}", e);
    }
    if let Err(e) = db.insert_build_log(build_id, program_id, log_id).await {
        error!("insert build log row: {}", e);
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F'))
}

fn read_verify_json(path: &Path) -> std::result::Result<VerifyOutcome, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let parsed: VerifyJson = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if !is_sha256_hex(&parsed.executable_hash) || !is_sha256_hex(&parsed.on_chain_hash) {
        return Err("verify json hashes must be 64 lowercase/uppercase hex characters".into());
    }
    Ok(VerifyOutcome {
        // Fail closed if the CLI claims a match but the hashes disagree.
        is_verified: parsed.matched && parsed.executable_hash == parsed.on_chain_hash,
        on_chain_hash: parsed.on_chain_hash,
        executable_hash: parsed.executable_hash,
    })
}

fn build_command(p: &NewBuild, rpc_url: &str, verify_json: Option<&std::path::Path>) -> Command {
    let mut cmd = Command::new("solana-verify");
    restrict_build_env(&mut cmd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("verify-from-repo")
        .arg("--url")
        .arg(rpc_url)
        .arg("--program-id")
        .arg(p.program_id.to_string())
        .arg(&p.repository);
    if let Some(path) = verify_json {
        cmd.arg("--verify-json").arg(path);
    }
    // `--flag=value` keeps values starting with `-` from being parsed as another flag
    if let Some(c) = &p.commit_hash {
        cmd.arg(format!("--commit-hash={c}"));
    }
    if let Some(lib) = &p.lib_name {
        cmd.arg(format!("--library-name={lib}"));
    }
    if let Some(image) = &p.base_docker_image {
        cmd.arg("--base-image").arg(image);
    }
    if let Some(sbf_args) = &p.cargo_build_sbf_args {
        cmd.arg(format!("--cargo-build-sbf-args={sbf_args}"));
    }
    if let Some(mp) = &p.mount_path {
        cmd.arg(format!("--mount-path={mp}"));
    }
    if let Some(wp) = &p.workspace_path {
        cmd.arg(format!("--workspace-path={wp}"));
    }
    if p.bpf_flag {
        cmd.arg("--bpf");
    }
    if let Some(a) = &p.arch {
        cmd.arg(format!("--arch={a}"));
    }
    if let Some(args) = &p.cargo_args {
        if !args.is_empty() {
            cmd.arg("--").args(args);
        }
    }
    cmd
}

fn restrict_build_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in BUILD_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("GIT_CONFIG_COUNT", BUILD_GIT_CONFIG.len().to_string());
    for (i, (key, value)) in BUILD_GIT_CONFIG.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
            .env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
}

/// End-to-end async build. What gets `tokio::spawn`ed by the verify handlers.
pub async fn execute(
    build_id: Uuid,
    params: NewBuild,
    state: AppState,
    webhook_url: Option<String>,
) {
    let program_id = params.program_id;
    let result = run_build(build_id, &params, &state.db, &state.rpc_url).await;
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

struct PublicDnsResolver;

fn resolved_addresses_are_public(addrs: &[std::net::SocketAddr]) -> bool {
    !addrs.is_empty() && addrs.iter().all(|addr| is_public_ip(addr.ip()))
}

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !resolved_addresses_are_public(&addrs) {
                return Err(
                    format!("webhook host {host} does not resolve to a public address").into(),
                );
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

struct WebhookClient {
    inner: reqwest::Client,
}

impl WebhookClient {
    async fn send(
        &self,
        url: &str,
        payload: &VerificationWebhookPayload,
    ) -> std::result::Result<reqwest::Response, String> {
        url.parse::<WebhookUrl>()
            .map_err(|_| format!("webhook {url} rejected: destination is not allowed"))?;
        self.inner
            .post(url)
            .json(payload)
            .send()
            .await
            .map_err(|e| format!("webhook {url} send failed: {e}"))
    }
}

fn webhook_client() -> reqwest::Result<WebhookClient> {
    let inner = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(PublicDnsResolver)
        .build()?;
    Ok(WebhookClient { inner })
}

async fn post_webhook(url: &str, payload: &VerificationWebhookPayload) {
    let client = match webhook_client() {
        Ok(c) => c,
        Err(e) => {
            error!("reqwest build: {}", e);
            return;
        }
    };
    if url.parse::<WebhookUrl>().is_err() {
        error!("webhook {} rejected: destination is not allowed", url);
        return;
    }
    for attempt in 0..WEBHOOK_RETRIES {
        match client.send(url, payload).await {
            Ok(r) if r.status().is_success() => return,
            Ok(r) => error!("webhook {} returned {}", url, r.status()),
            Err(e) => error!("{}", e),
        }
        if attempt + 1 < WEBHOOK_RETRIES {
            tokio::time::sleep(WEBHOOK_RETRY_DELAY).await;
        }
    }
}

/// Pulls a hash off a `Prefix: <hash>` line in `solana-verify`'s stdout.
/// Rejects absolute paths, any `..` components and components that start with
/// `-` or use characters other than ASCII letters, digits, `.`, `_` and `-`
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
            Component::Normal(part) if !is_safe_path_component(&part.to_string_lossy()) => {
                return Err(ApiError::BadRequest(
                    "path components may only use letters, digits, '.', '_' and '-', and must not start with '-'"
                        .to_string(),
                ));
            }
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

fn is_safe_path_component(part: &str) -> bool {
    !part.starts_with('-')
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn validate_repository_url(repository: &str) -> Result<()> {
    let invalid = || {
        ApiError::BadRequest(format!(
            "repository must be an https URL on {} without credentials or a port",
            ALLOWED_REPOSITORY_HOSTS.join(", ")
        ))
    };
    // git gets the raw string, so reject anything the URL parser would normalize
    if !repository.starts_with("https://")
        || repository
            .chars()
            .any(|c| !c.is_ascii_graphic() || matches!(c, '\\' | '?' | '#' | '%'))
    {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(repository).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !url
            .host_str()
            .is_some_and(|host| ALLOWED_REPOSITORY_HOSTS.contains(&host))
    {
        return Err(invalid());
    }
    Ok(())
}

fn is_valid_lib_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Pins approved images and normalizes repository-relative build paths.
pub fn validate_build_params(params: &NewBuild) -> Result<NewBuild> {
    let mut params = params.clone();
    validate_repository_url(&params.repository)?;
    if params
        .commit_hash
        .as_deref()
        .is_some_and(|c| c.trim_start().starts_with('-'))
    {
        return Err(ApiError::BadRequest(
            "commit hash must not start with '-'".to_string(),
        ));
    }
    if params
        .lib_name
        .as_deref()
        .is_some_and(|lib| !is_valid_lib_name(lib))
    {
        return Err(ApiError::BadRequest(
            "library name may only use letters, digits and '_'".to_string(),
        ));
    }
    if params
        .arch
        .as_deref()
        .is_some_and(|arch| !SUPPORTED_ARCHES.contains(&arch))
    {
        return Err(ApiError::BadRequest(format!(
            "arch must be one of {}",
            SUPPORTED_ARCHES.join(", ")
        )));
    }
    // solana-verify runs `cargo vendor` on the API host when it sees --offline
    if params
        .cargo_args
        .iter()
        .flatten()
        .any(|arg| arg == "--offline")
    {
        return Err(ApiError::BadRequest(
            "--offline is not supported in cargo args".to_string(),
        ));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::Resolve;

    #[tokio::test]
    async fn webhook_dns_rejects_hosts_resolving_to_loopback() {
        let name = "localhost".parse().unwrap();
        assert!(PublicDnsResolver.resolve(name).await.is_err());
    }

    #[test]
    fn webhook_dns_rejects_mixed_public_and_private_addresses() {
        let public = "8.8.8.8:443".parse().unwrap();
        let private = "10.0.0.1:443".parse().unwrap();
        let loopback = "127.0.0.1:443".parse().unwrap();
        let protocol_assignment = "[2001:100::1]:443".parse().unwrap();

        assert!(resolved_addresses_are_public(&[public]));
        assert!(!resolved_addresses_are_public(&[public, private]));
        assert!(!resolved_addresses_are_public(&[public, loopback]));
        assert!(!resolved_addresses_are_public(&[
            public,
            protocol_assignment
        ]));
        assert!(!resolved_addresses_are_public(&[]));
    }

    #[tokio::test]
    async fn webhook_client_rejects_private_ip_without_url_validation() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(path("/callback"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = webhook_client().unwrap();
        let payload = VerificationWebhookPayload {
            request_id: String::new(),
            status: JobStatus::Completed,
            is_verified: None,
            program_id: None,
            on_chain_hash: None,
            executable_hash: None,
            verified_at: None,
            error: None,
        };
        for url in [
            format!("{}/callback", server.uri()),
            "https://127.0.0.1/callback".to_string(),
            "https://10.0.0.1/callback".to_string(),
            "https://[::1]/callback".to_string(),
            "http://8.8.8.8/callback".to_string(),
        ] {
            assert!(
                client.send(&url, &payload).await.is_err(),
                "{url} should be rejected"
            );
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn webhook_client_does_not_follow_307_or_308_redirects() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [307, 308] {
            let server = MockServer::start().await;
            let target = format!("{}/target", server.uri());
            Mock::given(method("POST"))
                .and(path("/redirect"))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("Location", target.as_str()),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(path("/target"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;

            // The local test server uses a loopback address, which the webhook
            // sender rejects. Use the configured client directly to check that
            // it does not follow redirects.
            let response = webhook_client()
                .unwrap()
                .inner
                .post(format!("{}/redirect", server.uri()))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
            server.verify().await;
        }
    }

    #[tokio::test]
    async fn build_env_only_passes_allowlisted_variables() {
        let mut cmd = Command::new("env");
        restrict_build_env(&mut cmd);
        let output = cmd.output().await.unwrap();
        assert!(output.status.success());
        let env = String::from_utf8(output.stdout).unwrap();
        let keys: Vec<&str> = env
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, _)| k)
            .collect();

        // cargo sets CARGO_MANIFEST_DIR for the test process.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(!keys.contains(&"CARGO_MANIFEST_DIR"));
        for key in &keys {
            assert!(
                BUILD_ENV_ALLOWLIST.contains(key) || key.starts_with("GIT_CONFIG_"),
                "unexpected variable passed to the build: {key}"
            );
        }
        assert!(env.contains("GIT_CONFIG_KEY_0=core.symlinks"));
        assert!(env.contains("GIT_CONFIG_VALUE_0=false"));
    }

    #[tokio::test]
    async fn build_clone_checks_out_symlinks_as_plain_files() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "SECRET_VALUE").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::os::unix::fs::symlink(&secret, repo.join("Cargo.lock")).unwrap();

        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "Cargo.lock"]);
        git(&["commit", "-qm", "symlink"]);

        let clone = dir.path().join("clone");
        let mut cmd = Command::new("git");
        restrict_build_env(&mut cmd);
        let n = BUILD_GIT_CONFIG.len();
        let status = cmd
            .env("GIT_CONFIG_COUNT", (n + 1).to_string())
            .env(format!("GIT_CONFIG_KEY_{n}"), "protocol.file.allow")
            .env(format!("GIT_CONFIG_VALUE_{n}"), "always")
            .arg("clone")
            .arg("-q")
            .arg(&repo)
            .arg(&clone)
            .status()
            .await
            .unwrap();
        assert!(status.success());

        let lock = clone.join("Cargo.lock");
        assert!(!std::fs::symlink_metadata(&lock).unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            secret.to_string_lossy()
        );
    }

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn write_json(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn verify_decision_comes_from_json_not_stdout_shape() {
        // Forged stdout lines are never consulted; only the JSON file is.
        // A mismatching genuine artifact must stay unverified even if a wrapper
        // would have printed matching "Executable Program Hash" / "On-chain" lines.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        write_json(
            &path,
            &format!(
                r#"{{"executable_hash":"{HASH_A}","on_chain_hash":"{HASH_B}","matched":false}}"#
            ),
        );
        let outcome = read_verify_json(&path).unwrap();
        assert!(!outcome.is_verified);
        assert_eq!(outcome.executable_hash, HASH_A);
        assert_eq!(outcome.on_chain_hash, HASH_B);
    }

    #[test]
    fn verify_json_match_requires_equal_hex_hashes_and_matched_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        write_json(
            &path,
            &format!(
                r#"{{"executable_hash":"{HASH_A}","on_chain_hash":"{HASH_A}","matched":true}}"#
            ),
        );
        assert!(read_verify_json(&path).unwrap().is_verified);

        write_json(
            &path,
            &format!(
                r#"{{"executable_hash":"{HASH_A}","on_chain_hash":"{HASH_B}","matched":true}}"#
            ),
        );
        assert!(!read_verify_json(&path).unwrap().is_verified);
    }

    #[test]
    fn verify_json_rejects_missing_malformed_and_non_hex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        assert!(read_verify_json(&path).is_err());

        write_json(&path, "{not json");
        assert!(read_verify_json(&path).is_err());

        write_json(
            &path,
            r#"{"executable_hash":"abcd","on_chain_hash":"abcd","matched":true}"#,
        );
        assert!(read_verify_json(&path).is_err());

        write_json(
            &path,
            &format!(
                r#"{{"executable_hash":"{HASH_A}","on_chain_hash":"{HASH_A}","matched":true,"extra":1}}"#
            ),
        );
        assert!(read_verify_json(&path).is_err());
    }

    #[test]
    fn build_command_passes_verify_json_path() {
        let params = sample_build();
        let path = std::path::Path::new("/tmp/verify-result.json");
        let command = build_command(&params, "http://localhost:8899", Some(path));
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let index = args.iter().position(|arg| arg == "--verify-json").unwrap();
        assert_eq!(args[index + 1], path.to_string_lossy());
        // Hosted verifies always pass a path; stdout is not the trust channel.
        assert!(args.contains(&"--verify-json".to_string()));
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
        let command = build_command(&params, "http://localhost:8899", None);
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
        let command = build_command(&params, "http://localhost:8899", None);
        assert!(params.base_docker_image.is_none());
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
    fn rejects_unsafe_path_components() {
        for path in [
            "-y",
            "--config=/tmp/config.yml",
            "--mount-path=/etc",
            "./--remote",
            "programs/-x",
            "programs/foo bar",
            "programs/a;b",
            "programs/$(x)",
            "programs/é",
        ] {
            assert!(sanitize_relative_path(path).is_err(), "accepted {path}");
            let params = NewBuild {
                workspace_path: Some(path.into()),
                ..sample_build()
            };
            assert!(validate_build_params(&params).is_err(), "accepted {path}");
        }
        assert_eq!(
            sanitize_relative_path("programs/a-b").unwrap(),
            "programs/a-b"
        );
        assert_eq!(
            sanitize_relative_path("./programs/my_prog.v2").unwrap(),
            "programs/my_prog.v2"
        );
    }

    #[test]
    fn rejects_flag_like_repository_and_commit_hash() {
        for value in ["--config=/tmp/config.yml", " -y"] {
            let repository = NewBuild {
                repository: value.into(),
                ..sample_build()
            };
            assert!(
                validate_build_params(&repository).is_err(),
                "accepted {value}"
            );
            let commit = NewBuild {
                commit_hash: Some(value.into()),
                ..sample_build()
            };
            assert!(validate_build_params(&commit).is_err(), "accepted {value}");
        }
        for commit_hash in ["abc1234", "v1.2.3", "main"] {
            let params = NewBuild {
                commit_hash: Some(commit_hash.into()),
                ..sample_build()
            };
            assert!(
                validate_build_params(&params).is_ok(),
                "rejected {commit_hash}"
            );
        }
    }

    #[test]
    fn repository_must_be_https_on_an_allowed_host() {
        for repository in [
            "http://github.com/x/y",
            "ssh://git@github.com/x/y",
            "git://github.com/x/y",
            "file:///tmp/repo",
            "/tmp/repo",
            "git@github.com:x/y.git",
            "https://user:pw@github.com/x/y",
            "https://token@github.com/x/y",
            "https://github.com:8443/x/y",
            "",
            "https://example.com/x/y",
            "https://github.com.example.com/x/y",
            "https://127.0.0.1/x/y",
            "https://10.0.0.1/x/y",
            "https://[::1]/x/y",
            "https://169.254.169.254/latest",
            "https://github.com\\@example.com/x/y",
            "https:\\\\github.com/x/y",
            " https://github.com/x/y",
            "https://github.com/x/y\n",
            "https://git\thub.com/x/y",
            "https://github.com/x/y\0",
            "https://github.com?@example.com/x/y",
            "https://github.com#@example.com/x/y",
            "https://github%2ecom/x/y",
            "https://ｇithub.com/x/y",
            "https:github.com/x/y",
            "https:/github.com/x/y",
            "HTTPS://github.com/x/y",
        ] {
            let params = NewBuild {
                repository: repository.into(),
                ..sample_build()
            };
            assert!(
                validate_build_params(&params).is_err(),
                "accepted {repository}"
            );
        }
        for repository in [
            "https://github.com/x/y",
            "https://gitlab.com/a/b.git",
            "https://github.com:443/x/y",
            "https://GitHub.com/x/y",
            "https://bitbucket.org/a/b",
            "https://codeberg.org/a/b",
        ] {
            let params = NewBuild {
                repository: repository.into(),
                ..sample_build()
            };
            assert!(
                validate_build_params(&params).is_ok(),
                "rejected {repository}"
            );
        }
    }

    #[test]
    fn build_values_are_passed_as_single_arguments() {
        let params = validate_build_params(&NewBuild {
            commit_hash: Some("abc1234".into()),
            lib_name: Some("my_program".into()),
            workspace_path: Some("programs/foo".into()),
            arch: Some("v1".into()),
            ..sample_build()
        })
        .unwrap();
        let command = build_command(&params, "http://localhost:8899", None);
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        for expected in [
            "--commit-hash=abc1234",
            "--library-name=my_program",
            "--workspace-path=programs/foo",
            "--arch=v1",
        ] {
            assert!(args.contains(&expected), "missing {expected} in {args:?}");
        }
    }

    #[tokio::test]
    async fn build_git_only_allows_https_remotes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap();
        assert!(status.success());

        let file_url = format!("file://{}", repo.display());
        for (i, source) in [repo.to_string_lossy().into_owned(), file_url]
            .into_iter()
            .enumerate()
        {
            let mut cmd = Command::new("git");
            restrict_build_env(&mut cmd);
            let output = cmd
                .arg("clone")
                .arg("-q")
                .arg(&source)
                .arg(dir.path().join(format!("clone{i}")))
                .output()
                .await
                .unwrap();
            assert!(!output.status.success(), "cloned {source}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("not allowed"),
                "unexpected error for {source}"
            );
        }
    }

    #[test]
    fn rejects_invalid_lib_name_arch_and_offline_cargo_arg() {
        for lib_name in ["", "-y", "my-program", "a b", "lib/name", "name;rm"] {
            let params = NewBuild {
                lib_name: Some(lib_name.into()),
                ..sample_build()
            };
            assert!(
                validate_build_params(&params).is_err(),
                "accepted lib {lib_name:?}"
            );
        }
        for arch in ["", "v4", "V1", "--remote", "sbf"] {
            let params = NewBuild {
                arch: Some(arch.into()),
                ..sample_build()
            };
            assert!(
                validate_build_params(&params).is_err(),
                "accepted arch {arch:?}"
            );
        }
        let offline = NewBuild {
            cargo_args: Some(vec!["--locked".into(), "--offline".into()]),
            ..sample_build()
        };
        assert!(validate_build_params(&offline).is_err());

        let valid = NewBuild {
            lib_name: Some("My_Program2".into()),
            arch: Some("v3".into()),
            cargo_args: Some(vec![
                "--locked".into(),
                "--features".into(),
                "mainnet".into(),
            ]),
            ..sample_build()
        };
        assert!(validate_build_params(&valid).is_ok());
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
