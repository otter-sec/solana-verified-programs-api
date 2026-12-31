//! Postgres data layer. Two tables of substance: `builds` (one row per
//! verification attempt -- job + result merged) and `program_state` (one
//! cached row per program). Queries are runtime-checked -- `sqlx::query`
//! (no `!`) + `FromRow` derive -- so `SELECT *` works and there's no
//! offline cache to keep in sync with migrations.

use crate::{
    api::responses::{
        build_repository_url, ExtendedStatusResponse, StatusResponse, VerificationResponse,
        VerificationResponseWithSigner, VerifiedProgramStatusResponse,
    },
    errors::{ApiError, Result},
    onchain::{trusted_signers, OtterBuildParams, ProgramOnchainState},
    types::Address,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgPoolOptions, PgConnection, PgPool, Postgres, Transaction};
use std::time::Duration;
use tracing::info;
use uuid::Uuid;

/// Lifecycle state of a verification job. Backed by the postgres
/// `build_status` ENUM type (see `migrations/0001_init.sql`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "build_status", rename_all = "snake_case")]
pub enum JobStatus {
    InProgress,
    Completed,
    Failed,
}

pub const PER_PAGE: i64 = 20;

/// Postgres error code for an expired `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

#[derive(Clone)]
pub struct DbClient {
    pool: PgPool,
    /// Cached `/status` response bodies, keyed by program. Every mutating
    /// path (`upsert_program_state`, `unverify_program`, `mark_closed`,
    /// `mark_build_completed`) invalidates the entry; the TTL is just a
    /// safety net for missed invalidations.
    verify_cache: moka::future::Cache<Address, String>,
}

impl DbClient {
    /// Opens a bounded connection pool against `url`. `verify_cache_ttl`
    /// should be `sweep_interval_seconds`: every sweep cycle upserts every
    /// `program_state` row, which invalidates the matching cache entry, so
    /// a longer TTL would never fire and a shorter one just adds DB load
    /// between sweeps.
    pub async fn connect(
        url: &str,
        max_connections: u32,
        verify_cache_ttl: Duration,
    ) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(30))
            .connect(url)
            .await?;
        let verify_cache = moka::future::Cache::builder()
            .max_capacity(10_000)
            .time_to_live(verify_cache_ttl)
            .build();
        Ok(Self { pool, verify_cache })
    }

    /// Runs all pending embedded migrations.
    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .map_err(|e| ApiError::Custom(format!("migration: {e}")))?;
        info!("migrations applied");
        Ok(())
    }

    /// `SELECT 1` for the health endpoint.
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Raw pool for tests' ad-hoc queries; production code uses the typed methods above.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct BuildRow {
    pub id: Uuid,
    pub repository: String,
    pub commit_hash: Option<String>,
    pub program_id: Address,
    pub lib_name: Option<String>,
    pub base_docker_image: Option<String>,
    pub mount_path: Option<String>,
    pub workspace_path: Option<String>,
    pub cargo_args: Option<Vec<String>>,
    pub bpf_flag: bool,
    pub arch: Option<String>,
    pub signer: Option<Address>,
    pub status: JobStatus,
    pub executable_hash: Option<String>,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// A completed build for a given executable hash, with `matches_deployed`
/// (hash == the program's on-chain hash) computed in the join.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ResolvedBuildRow {
    pub id: Uuid,
    pub program_id: Address,
    pub signer: Option<Address>,
    pub repository: String,
    pub commit_hash: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
    pub matches_deployed: bool,
    pub trusted: bool,
}

/// Subset of `program_state` callers actually read. `authority` and
/// `last_checked` exist on the row but aren't surfaced anywhere yet.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProgramStateRow {
    pub on_chain_hash: Option<String>,
    pub is_frozen: bool,
    pub is_closed: bool,
}

/// Projection of just the columns `check_is_verified` reads to build a
/// response. Both sides of the LATERAL join can miss, so everything is
/// nullable.
#[derive(sqlx::FromRow)]
struct VerificationRow {
    on_chain_hash: Option<String>,
    is_frozen: Option<bool>,
    is_closed: Option<bool>,
    executable_hash: Option<String>,
    repository: Option<String>,
    commit_hash: Option<String>,
    completed_at: Option<DateTime<Utc>>,
}

/// Identifying parameters for a build, before insertion.
#[derive(Debug, Clone)]
pub struct NewBuild {
    pub repository: String,
    pub commit_hash: Option<String>,
    pub program_id: Address,
    pub lib_name: Option<String>,
    pub base_docker_image: Option<String>,
    pub mount_path: Option<String>,
    pub workspace_path: Option<String>,
    pub cargo_args: Option<Vec<String>>,
    /// Passed to `solana-verify` as `--cargo-build-sbf-args=...`. Sourced from
    /// the on-chain PDA only; not persisted, so it's `None` on re-verification.
    pub cargo_build_sbf_args: Option<String>,
    pub bpf_flag: bool,
    pub arch: Option<String>,
    pub signer: Option<Address>,
}

impl From<&OtterBuildParams> for NewBuild {
    fn from(p: &OtterBuildParams) -> Self {
        NewBuild {
            repository: p.git_url.clone(),
            commit_hash: Some(p.commit.clone()),
            program_id: Address(p.address),
            lib_name: p.get_library_name(),
            base_docker_image: p.get_base_image(),
            mount_path: p.get_mount_path(),
            workspace_path: p.get_workspace_path(),
            cargo_args: p.get_cargo_args(),
            cargo_build_sbf_args: p.get_cargo_build_sbf_args(),
            bpf_flag: p.is_bpf(),
            arch: p.get_arch(),
            signer: Some(Address(p.signer)),
        }
    }
}

/// Inserts an `in_progress` build row and returns its UUID.
pub(crate) async fn insert_build(conn: &mut PgConnection, b: &NewBuild) -> Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO builds (
            id, repository, commit_hash, program_id, lib_name,
            base_docker_image, mount_path, workspace_path, cargo_args, bpf_flag, arch,
            signer, status
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(id)
    .bind(&b.repository)
    .bind(&b.commit_hash)
    .bind(b.program_id)
    .bind(&b.lib_name)
    .bind(&b.base_docker_image)
    .bind(&b.mount_path)
    .bind(&b.workspace_path)
    .bind(&b.cargo_args)
    .bind(b.bpf_flag)
    .bind(&b.arch)
    .bind(b.signer)
    .bind(JobStatus::InProgress)
    .execute(conn)
    .await?;
    Ok(id)
}

/// Most recent build with identical params. `include_failed = false` ignores
/// failed rows (they're retryable); `true` counts every status.
pub(crate) async fn latest_build_for_params(
    conn: &mut PgConnection,
    b: &NewBuild,
    include_failed: bool,
) -> Result<Option<BuildRow>> {
    Ok(sqlx::query_as::<_, BuildRow>(
        "SELECT * FROM builds
         WHERE program_id = $1
           AND repository = $2
           AND (commit_hash       IS NOT DISTINCT FROM $3)
           AND (lib_name          IS NOT DISTINCT FROM $4)
           AND (base_docker_image IS NOT DISTINCT FROM $5)
           AND (mount_path        IS NOT DISTINCT FROM $6)
           AND (workspace_path    IS NOT DISTINCT FROM $7)
           AND (cargo_args        IS NOT DISTINCT FROM $8)
           AND bpf_flag = $9
           AND (arch              IS NOT DISTINCT FROM $10)
           AND (signer            IS NOT DISTINCT FROM $11)
           AND ($12 OR status <> 'failed')
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(b.program_id)
    .bind(&b.repository)
    .bind(&b.commit_hash)
    .bind(&b.lib_name)
    .bind(&b.base_docker_image)
    .bind(&b.mount_path)
    .bind(&b.workspace_path)
    .bind(&b.cargo_args)
    .bind(b.bpf_flag)
    .bind(&b.arch)
    .bind(b.signer)
    .bind(include_failed)
    .fetch_optional(conn)
    .await?)
}

impl DbClient {
    /// Inserts a build without duplicate or capacity checks; requests go
    /// through [`crate::build::admission::start`].
    pub async fn insert_build(&self, b: &NewBuild) -> Result<Uuid> {
        let mut conn = self.pool.acquire().await?;
        insert_build(&mut conn, b).await
    }

    /// Opens a transaction that blocks other build admissions for the same
    /// program until it ends. Gives up with [`ApiError::NoBuildCapacity`] after
    /// 5 seconds so waiting requests can't hold pool connections indefinitely.
    pub(crate) async fn lock_program_builds(
        &self,
        program_id: &Address,
    ) -> Result<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(program_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| match e.as_database_error().and_then(|d| d.code()) {
                Some(code) if code == LOCK_NOT_AVAILABLE => ApiError::NoBuildCapacity,
                _ => e.into(),
            })?;
        Ok(tx)
    }

    /// Transitions a build to `completed`, records its executable hash, and
    /// invalidates the `program_id`'s cached `/status` response.
    pub async fn mark_build_completed(
        &self,
        id: Uuid,
        program_id: &Address,
        executable_hash: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE builds SET status = $1, executable_hash = $2, completed_at = NOW() WHERE id = $3",
        )
        .bind(JobStatus::Completed)
        .bind(executable_hash)
        .bind(id)
        .execute(&self.pool)
        .await?;
        self.verify_cache.invalidate(program_id).await;
        Ok(())
    }

    /// Transitions a build to `failed` with the given error message.
    pub async fn mark_build_failed(&self, id: Uuid, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE builds SET status = $1, error_message = $2, completed_at = NOW() WHERE id = $3",
        )
        .bind(JobStatus::Failed)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Marks a build failed only while it is still `in_progress`, so a crashed
    /// task can't overwrite a result that was already saved.
    pub async fn fail_unfinished_build(&self, id: Uuid, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE builds SET status = $1, error_message = $2, completed_at = NOW()
             WHERE id = $3 AND status = 'in_progress'",
        )
        .bind(JobStatus::Failed)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Marks every `in_progress` row as `failed`. Called at startup so
    /// builds whose owning task died with a previous process don't sit
    /// blocking the dedupe filter forever. Returns the number of rows
    /// flipped.
    pub async fn fail_orphan_builds(&self) -> Result<u64> {
        let rows = sqlx::query(
            "UPDATE builds
             SET status = 'failed',
                 error_message = 'orphaned by server restart',
                 completed_at = NOW()
             WHERE status = 'in_progress'",
        )
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(rows)
    }

    /// Fetches a build by id.
    pub async fn get_build(&self, id: Uuid) -> Result<Option<BuildRow>> {
        Ok(
            sqlx::query_as::<_, BuildRow>("SELECT * FROM builds WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Whether the program has any completed build -- i.e. it's one we've
    /// verified before and should keep state for.
    pub async fn has_completed_build(&self, program_id: &Address) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM builds WHERE program_id = $1 AND status = 'completed')",
        )
        .bind(program_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Up to `limit` programs the sweep flagged as drifted (`pending_reverify`)
    /// and that are still buildable. Oldest-checked first, so a capped burst
    /// drains over successive cycles. Returns `(program_id, authority)` --
    /// authority seeds the Otter Verify PDA lookup.
    pub async fn pending_reverify_candidates(
        &self,
        limit: i64,
    ) -> Result<Vec<(Address, Option<String>)>> {
        Ok(sqlx::query_as(
            "SELECT program_id, authority FROM program_state
             WHERE pending_reverify AND NOT is_closed AND NOT is_frozen
             ORDER BY last_checked ASC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Every completed build with this executable hash, each flagged with
    /// `matches_deployed` and `trusted`. One query: index lookup + `LEFT JOIN
    /// program_state`, no per-build round-trip.
    ///
    /// `matches_deployed` is false for a closed program (the stale cached hash
    /// can't be "deployed" anywhere). `trusted` mirrors the verified-ness check:
    /// signer is null, whitelisted, or the program's authority.
    pub async fn resolve_executable_hash(&self, hash: &str) -> Result<Vec<ResolvedBuildRow>> {
        let trusted = trusted_signers();
        Ok(sqlx::query_as::<_, ResolvedBuildRow>(
            "SELECT b.id, b.program_id, b.signer, b.repository, b.commit_hash, b.completed_at,
                    COALESCE(ps.on_chain_hash = b.executable_hash AND NOT ps.is_closed, false)
                        AS matches_deployed,
                    (b.signer IS NULL
                     OR b.signer = ANY($2)
                     OR b.signer IS NOT DISTINCT FROM ps.authority) AS trusted
             FROM builds b
             LEFT JOIN program_state ps ON ps.program_id = b.program_id
             WHERE b.executable_hash = $1 AND b.status = 'completed'
             ORDER BY b.completed_at DESC",
        )
        .bind(hash)
        .bind(&trusted)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Clears the `pending_reverify` flag once the sweep has acted on a
    /// program (kicked a build, or decided there was nothing to do). It only
    /// comes back via a fresh drift in [`upsert_program_state`].
    pub async fn clear_pending_reverify(&self, program_id: &Address) -> Result<()> {
        sqlx::query("UPDATE program_state SET pending_reverify = FALSE WHERE program_id = $1")
            .bind(program_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// One row per signer, preferring their build whose `executable_hash`
    /// matches the on-chain hash (verified), else the most recent. Hash-less
    /// builds are skipped. The returned rows are ordered with verified builds
    /// first, then by signer for stable output.
    pub async fn get_all_verification_info(
        &self,
        program_id: Address,
    ) -> Result<Vec<VerificationResponseWithSigner>> {
        let state = self.get_program_state(&program_id).await?;
        let on_chain_hash = state.as_ref().and_then(|s| s.on_chain_hash.clone());
        let builds = sqlx::query_as::<_, BuildRow>(
            "WITH selected_builds AS (
                 SELECT DISTINCT ON (signer) * FROM builds
                 WHERE program_id = $1 AND status = 'completed'
                   AND executable_hash IS NOT NULL
                 ORDER BY signer,
                          COALESCE(executable_hash = $2::text, false) DESC,
                          completed_at DESC NULLS LAST
             )
             SELECT * FROM selected_builds
             ORDER BY COALESCE(executable_hash = $2::text, false) DESC,
                      signer",
        )
        .bind(program_id)
        .bind(&on_chain_hash)
        .fetch_all(&self.pool)
        .await?;

        Ok(builds
            .into_iter()
            .map(|b| VerificationResponseWithSigner {
                signer: b.signer,
                verification_response: VerificationResponse::from_state_and_build(
                    state.as_ref(),
                    Some(&b),
                ),
            })
            .collect())
    }

    /// Serialized `GET /status/{program_id}` response body. Joins
    /// `program_state` (cached on-chain hash + frozen/closed flags) with the
    /// best matching completed build in a single `LEFT JOIN LATERAL`, then
    /// renders an `ExtendedStatusResponse` directly to JSON. Result cached
    /// in-process; cache invalidated on every write that affects the row.
    ///
    /// Builds are restricted to a trusted signer: `SIGNER_KEYS`,
    /// `system_program::ID`, the program's current upgrade authority
    /// (matched live via `program_state.authority`), or NULL. Without
    /// this filter, an untrusted signer with a build that reproduces
    /// the on-chain hash could surface its own `repo_url` / `commit`.
    pub async fn check_is_verified(&self, program_id: Address) -> Result<String> {
        self.verify_cache
            .try_get_with(program_id, async move {
                let trusted = trusted_signers();
                let row: VerificationRow = sqlx::query_as(
                    "SELECT ps.on_chain_hash, ps.is_frozen, ps.is_closed,
                            b.executable_hash, b.repository, b.commit_hash, b.completed_at
                     FROM (VALUES ($1::text)) AS v(program_id)
                     LEFT JOIN program_state ps ON ps.program_id = v.program_id
                     LEFT JOIN LATERAL (
                         SELECT executable_hash, repository, commit_hash, completed_at
                         FROM builds
                         WHERE program_id = v.program_id AND status = 'completed'
                           AND (signer IS NULL
                                OR signer = ANY($2)
                                OR signer IS NOT DISTINCT FROM ps.authority)
                         ORDER BY (executable_hash IS NOT DISTINCT FROM ps.on_chain_hash) DESC,
                                  completed_at DESC
                         LIMIT 1
                     ) b ON TRUE",
                )
                .bind(program_id)
                .bind(&trusted)
                .fetch_one(&self.pool)
                .await?;

                let on_chain_hash = row.on_chain_hash.unwrap_or_default();
                let is_closed = row.is_closed.unwrap_or(false);
                let is_verified = !on_chain_hash.is_empty()
                    && row.executable_hash.as_deref() == Some(on_chain_hash.as_str())
                    && !is_closed;
                let message = if is_verified {
                    "On chain program verified"
                } else {
                    "On chain program not verified"
                };
                let response = ExtendedStatusResponse {
                    status: StatusResponse {
                        is_verified,
                        message: message.to_string(),
                        on_chain_hash,
                        executable_hash: row.executable_hash.unwrap_or_default(),
                        repo_url: row
                            .repository
                            .as_deref()
                            .map(|r| build_repository_url(r, row.commit_hash.as_deref()))
                            .unwrap_or_default(),
                        commit: row.commit_hash.unwrap_or_default(),
                        last_verified_at: row.completed_at.map(|t| t.naive_utc()),
                    },
                    is_frozen: row.is_frozen.unwrap_or(false),
                    is_closed,
                };
                serde_json::to_string(&response)
                    .map_err(|e| ApiError::Custom(format!("encode /status body: {e}")))
            })
            .await
            .map_err(|e| ApiError::Custom(format!("check_is_verified: {e}")))
    }

    /// The cached `on_chain_hash` for `program_id`, or `None` when there's
    /// no `program_state` row (or the column is NULL).
    pub async fn cached_on_chain_hash(&self, program_id: &Address) -> Result<Option<String>> {
        Ok(self
            .get_program_state(program_id)
            .await?
            .and_then(|s| s.on_chain_hash))
    }

    /// Cached on-chain state for a program.
    pub async fn get_program_state(&self, program_id: &Address) -> Result<Option<ProgramStateRow>> {
        Ok(sqlx::query_as::<_, ProgramStateRow>(
            "SELECT on_chain_hash, is_frozen, is_closed FROM program_state WHERE program_id = $1",
        )
        .bind(program_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Full refresh from a snapshot. A `None` hash or authority keeps the
    /// stored value rather than clobbering it -- the sweep can't re-derive a
    /// burned authority, only the verify path does.
    ///
    /// Flips `pending_reverify` TRUE when the incoming hash actually differs
    /// from the stored one -- that's the sweep's drift signal, drained by
    /// [`pending_reverify_candidates`]. New rows leave it at its FALSE
    /// default, so a program's first sighting doesn't queue a reverify.
    pub async fn upsert_program_state(
        &self,
        program_id: &Address,
        state: &ProgramOnchainState,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO program_state
                (program_id, on_chain_hash, authority, is_frozen, is_closed, last_checked)
             VALUES ($1, $2, $3, $4, $5, NOW())
             ON CONFLICT (program_id) DO UPDATE
             SET on_chain_hash = COALESCE(EXCLUDED.on_chain_hash, program_state.on_chain_hash),
                 authority     = COALESCE(EXCLUDED.authority, program_state.authority),
                 is_frozen     = EXCLUDED.is_frozen,
                 is_closed     = EXCLUDED.is_closed,
                 last_checked  = NOW(),
                 pending_reverify = program_state.pending_reverify
                     OR (EXCLUDED.on_chain_hash IS NOT NULL
                         AND EXCLUDED.on_chain_hash IS DISTINCT FROM program_state.on_chain_hash)",
        )
        .bind(program_id)
        .bind(&state.executable_hash)
        .bind(&state.authority)
        .bind(state.is_frozen)
        .bind(state.is_closed)
        .execute(&self.pool)
        .await?;
        self.verify_cache.invalidate(program_id).await;
        Ok(())
    }

    /// Updates the cached on-chain hash for a program after an upgrade, and
    /// sets `pending_reverify` directly: this advances the stored hash, so the
    /// sweep's own drift check wouldn't catch it -- the flag is the backstop.
    pub async fn unverify_program(&self, program_id: &Address, on_chain_hash: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO program_state (program_id, on_chain_hash, last_checked, pending_reverify)
             VALUES ($1, $2, NOW(), TRUE)
             ON CONFLICT (program_id) DO UPDATE
             SET on_chain_hash = EXCLUDED.on_chain_hash,
                 last_checked = NOW(),
                 pending_reverify = TRUE",
        )
        .bind(program_id)
        .bind(on_chain_hash)
        .execute(&self.pool)
        .await?;
        self.verify_cache.invalidate(program_id).await;
        Ok(())
    }

    /// Records a program as closed and clears its authority.
    pub async fn mark_closed(&self, program_id: &Address) -> Result<()> {
        sqlx::query(
            "INSERT INTO program_state (program_id, is_closed, last_checked)
             VALUES ($1, TRUE, NOW())
             ON CONFLICT (program_id) DO UPDATE
             SET is_closed = TRUE, authority = NULL, last_checked = NOW()",
        )
        .bind(program_id)
        .execute(&self.pool)
        .await?;
        self.verify_cache.invalidate(program_id).await;
        Ok(())
    }

    /// One page of currently-verified program IDs plus the total count.
    /// `search` (empty disables filtering) is matched against both
    /// `program_id` and `repository`. `COUNT(*) OVER ()` gives the total
    /// in the same round-trip as the page. Signer filter matches
    /// [`Self::check_is_verified`] / [`Self::get_verification_status_all`].
    pub async fn get_verified_program_ids_page(
        &self,
        page: i64,
        search: Option<&str>,
    ) -> Result<(Vec<String>, i64)> {
        let page = page.max(1);
        let offset = (page - 1) * PER_PAGE;
        let search = search.unwrap_or("").trim();
        let pattern = format!("%{search}%");
        let trusted = trusted_signers();

        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT program_id, COUNT(*) OVER ()
             FROM (
                 SELECT DISTINCT b.program_id
                 FROM builds b
                 LEFT JOIN program_state ps ON ps.program_id = b.program_id
                 WHERE b.status = 'completed'
                   AND b.executable_hash IS NOT NULL
                   AND b.executable_hash = ps.on_chain_hash
                   AND NOT COALESCE(ps.is_closed, FALSE)
                   AND (b.signer IS NULL
                        OR b.signer = ANY($5)
                        OR b.signer IS NOT DISTINCT FROM ps.authority)
                   AND ($1 = '' OR b.program_id ILIKE $2 OR b.repository ILIKE $2)
             ) q
             ORDER BY program_id
             LIMIT $3 OFFSET $4",
        )
        .bind(search)
        .bind(&pattern)
        .bind(PER_PAGE)
        .bind(offset)
        .bind(&trusted)
        .fetch_all(&self.pool)
        .await?;

        let total = rows.first().map_or(0, |(_, n)| *n);
        let ids = rows.into_iter().map(|(id, _)| id).collect();
        Ok((ids, total))
    }

    /// Latest trusted-signer completed build for every currently-verified
    /// program. The `JOIN program_state` predicates and the signer filter
    /// enforce verified-ness in SQL, so each row maps straight to the response.
    pub async fn get_verification_status_all(&self) -> Result<Vec<VerifiedProgramStatusResponse>> {
        let trusted = trusted_signers();
        let builds = sqlx::query_as::<_, BuildRow>(
            "SELECT DISTINCT ON (b.program_id) b.*
             FROM builds b
             JOIN program_state ps ON ps.program_id = b.program_id
               AND ps.on_chain_hash = b.executable_hash
               AND NOT ps.is_closed
             WHERE b.status = 'completed'
               AND (b.signer IS NULL
                    OR b.signer = ANY($1)
                    OR b.signer IS NOT DISTINCT FROM ps.authority)
             ORDER BY b.program_id, b.completed_at DESC",
        )
        .bind(&trusted)
        .fetch_all(&self.pool)
        .await?;

        Ok(builds.into_iter().map(Into::into).collect())
    }

    /// Every program ID the sweep should refresh: existing `program_state`
    /// rows, plus completed builds (so a program with a build but no state
    /// row yet -- e.g. after a dropped webhook -- gets bootstrapped).
    /// Ordered oldest-first so a partial cycle still drains the staleness.
    pub async fn sweep_program_ids(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT program_id FROM (
                 SELECT ps.program_id, ps.last_checked
                 FROM program_state ps
                 UNION
                 SELECT b.program_id, NULL::timestamptz AS last_checked
                 FROM (SELECT DISTINCT program_id FROM builds WHERE status = 'completed') b
                 WHERE NOT EXISTS (SELECT 1 FROM program_state ps WHERE ps.program_id = b.program_id)
             ) q
             ORDER BY last_checked ASC NULLS FIRST",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Records the on-disk log filename for a failed build.
    pub async fn insert_build_log(
        &self,
        build_id: Uuid,
        program_id: &Address,
        file_name: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO build_logs (id, program_id, file_name) VALUES ($1, $2, $3)
             ON CONFLICT (id) DO UPDATE SET file_name = EXCLUDED.file_name",
        )
        .bind(build_id)
        .bind(program_id)
        .bind(file_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Looks up the on-disk log filename for a build.
    pub async fn get_build_log_file(&self, build_id: Uuid) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT file_name FROM build_logs WHERE id = $1 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(build_id)
        .fetch_optional(&self.pool)
        .await?)
    }
}
