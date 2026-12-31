//! Build admission: the concurrent build limit, atomic deduplication, and what
//! each entry point does when every slot is taken.

mod common;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use common::rpc::{build_pda, otter_verify_pda, MockRpc};
use common::{get, pg_for_test, post_with_auth, wait_until, AUTH_SECRET, RPC_URL};
use solana_pubkey::Pubkey;
use sqlx::{Postgres, Transaction};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use testcontainers_modules::{postgres::Postgres as PostgresImage, testcontainers::ContainerAsync};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
};
use tower::ServiceExt;
use verified_programs_api::{
    api::{handlers::async_verify::process_verification, routes::initialize_router},
    build::admission::{self, Admission},
    db::{DbClient, JobStatus, NewBuild},
    errors::ApiError,
    onchain::OTTER_VERIFY_PROGRAM_ID,
    state::AppState,
    sweep,
    types::Address,
};

async fn boot(rpc_url: &str) -> (AppState, Option<ContainerAsync<PostgresImage>>) {
    let (url, pg) = pg_for_test().await;
    let db = DbClient::connect(&url, 12, Duration::from_secs(300))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    (new_instance(&db, rpc_url), pg)
}

fn new_instance(db: &DbClient, rpc_url: &str) -> AppState {
    AppState::new(db.clone(), rpc_url, AUTH_SECRET, 300, 5, 2)
}

fn new_build() -> NewBuild {
    NewBuild {
        repository: "https://github.com/test/program".into(),
        commit_hash: Some("deadbeef".into()),
        program_id: Address(Pubkey::new_unique()),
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

async fn build_count(db: &DbClient) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM builds")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

async fn is_pending(db: &DbClient, program_id: &Address) -> bool {
    sqlx::query_scalar("SELECT pending_reverify FROM program_state WHERE program_id = $1")
        .bind(program_id)
        .fetch_optional(db.pool())
        .await
        .unwrap()
        .unwrap_or(false)
}

async fn lock_program(db: &DbClient, program_id: &Address) -> Transaction<'static, Postgres> {
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(program_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn wait_for_blocked_requests(db: &DbClient, expected: i64) {
    let blocked = wait_until(Duration::from_secs(5), || async {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database
             WHERE l.locktype = 'advisory' AND NOT l.granted AND d.datname = current_database()",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        waiting == expected
    })
    .await;
    assert!(blocked, "expected {expected} requests to wait for the lock");
}

/// Starts a build whose job runs until `finish` has a permit for it.
async fn start_blocked(
    state: AppState,
    params: NewBuild,
    finish: Arc<Semaphore>,
) -> Result<Admission<()>, ApiError> {
    admission::start(state, params, false, |_, _, _| async move {
        finish.acquire().await.unwrap().forget();
    })
    .await
}

#[tokio::test]
async fn concurrent_unique_requests_stay_within_the_limit() {
    let (state, _pg) = boot(RPC_URL).await;
    let finish = Arc::new(Semaphore::new(0));
    let mut requests = JoinSet::new();
    for _ in 0..20 {
        requests.spawn(start_blocked(state.clone(), new_build(), finish.clone()));
    }

    let mut jobs = Vec::new();
    for result in requests.join_all().await {
        match result {
            Ok(Admission::Started { job, .. }) => jobs.push(job),
            Ok(Admission::Duplicate(_)) => panic!("unique build reported as duplicate"),
            Err(e) => assert!(matches!(e, ApiError::NoBuildCapacity), "{e}"),
        }
    }
    assert_eq!(jobs.len(), 2);
    assert_eq!(build_count(&state.db).await, 2);

    finish.add_permits(jobs.len());
    for job in jobs {
        job.await.unwrap();
    }
    assert_eq!(state.build_slots.available_permits(), 2);
    assert!(matches!(
        start_blocked(state, new_build(), finish).await,
        Ok(Admission::Started { .. })
    ));
}

#[tokio::test]
async fn concurrent_duplicates_start_one_build_across_instances() {
    let (first, _pg) = boot(RPC_URL).await;
    let second = new_instance(&first.db, RPC_URL);
    let params = new_build();
    let finish = Arc::new(Semaphore::new(0));
    let lock = lock_program(&first.db, &params.program_id).await;
    let mut requests = JoinSet::new();
    for i in 0..4 {
        let state = if i % 2 == 0 { &first } else { &second };
        requests.spawn(start_blocked(state.clone(), params.clone(), finish.clone()));
    }
    wait_for_blocked_requests(&first.db, 4).await;
    lock.commit().await.unwrap();

    let mut started = 0;
    let mut ids = HashSet::new();
    for result in requests.join_all().await {
        match result.unwrap() {
            Admission::Started { build_id, .. } => {
                started += 1;
                ids.insert(build_id);
            }
            Admission::Duplicate(existing) => {
                ids.insert(existing.id);
            }
        }
    }
    assert_eq!(started, 1);
    assert_eq!(ids.len(), 1);
    assert_eq!(build_count(&first.db).await, 1);
}

#[tokio::test]
async fn failed_builds_are_retried_only_when_not_counted_as_duplicates() {
    let (state, _pg) = boot(RPC_URL).await;
    let params = new_build();
    let failed = state.db.insert_build(&params).await.unwrap();
    state.db.mark_build_failed(failed, "failed").await.unwrap();

    let sweep = admission::start(state.clone(), params.clone(), true, |_, _, _| async {}).await;
    assert!(matches!(sweep, Ok(Admission::Duplicate(b)) if b.id == failed));
    let request = admission::start(state, params, false, |_, _, _| async {}).await;
    assert!(matches!(request, Ok(Admission::Started { .. })));
}

#[tokio::test]
async fn disconnect_during_admission_still_runs_the_build() {
    let (state, _pg) = boot(RPC_URL).await;
    let params = new_build();
    let lock = lock_program(&state.db, &params.program_id).await;
    let ran = Arc::new(Notify::new());
    let job_ran = ran.clone();
    let request = admission::start(state.clone(), params, false, |_, _, _| async move {
        job_ran.notify_one();
    });
    assert!(tokio::time::timeout(Duration::from_millis(200), request)
        .await
        .is_err());
    wait_for_blocked_requests(&state.db, 1).await;
    assert_eq!(build_count(&state.db).await, 0);

    lock.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), ran.notified())
        .await
        .expect("build should run after the client disconnects");
    assert_eq!(build_count(&state.db).await, 1);
}

#[tokio::test]
async fn admission_lock_timeout_returns_503_without_blocking_reads() {
    let (state, _pg) = boot(RPC_URL).await;
    let params = new_build();
    let program_id = params.program_id;
    let lock = lock_program(&state.db, &program_id).await;
    let request = tokio::spawn(process_verification(state.clone(), params, None));
    wait_for_blocked_requests(&state.db, 1).await;

    let app = initialize_router(state.clone());
    let (status, _) = get(app, &format!("/status/{program_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!request.is_finished());

    let (status, _) = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("lock wait should time out")
        .unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(build_count(&state.db).await, 0);
    assert_eq!(state.build_slots.available_permits(), 2);
    lock.rollback().await.unwrap();
}

#[tokio::test]
async fn contended_admissions_leave_reads_fast() {
    let (state, _pg) = boot(RPC_URL).await;
    let params = new_build();
    let lock = lock_program(&state.db, &params.program_id).await;
    let mut requests = JoinSet::new();
    for _ in 0..40 {
        let state = state.clone();
        let params = params.clone();
        requests.spawn(async move { process_verification(state, params, None).await });
    }
    wait_for_blocked_requests(&state.db, 4).await;

    let app = initialize_router(state.clone());
    let mut latencies = Vec::new();
    for _ in 0..40 {
        let started = Instant::now();
        let (status, _) = get(app.clone(), &format!("/status/{}", Pubkey::new_unique())).await;
        assert_eq!(status, StatusCode::OK);
        latencies.push(started.elapsed());
    }
    latencies.sort();
    let p95 = latencies[latencies.len() * 95 / 100];
    assert!(p95 < Duration::from_millis(500), "p95 was {p95:?}");

    lock.commit().await.unwrap();
    let mut accepted = 0;
    let mut rejected = 0;
    for (status, _) in requests.join_all().await {
        match status {
            StatusCode::OK => accepted += 1,
            StatusCode::SERVICE_UNAVAILABLE => rejected += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!(accepted, 4);
    assert_eq!(rejected, 36);
    // Failed builds can be retried, so only unfinished ones must stay unique.
    let unfinished: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM builds WHERE status <> 'failed'")
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert!(unfinished <= 1, "{unfinished} unfinished builds");
}

#[tokio::test]
async fn panicked_build_is_failed_and_can_be_retried() {
    let (state, _pg) = boot(RPC_URL).await;
    let params = new_build();
    let Admission::Started { build_id, job } =
        admission::start(state.clone(), params.clone(), false, |_, _, _| async {
            panic!("build task panic")
        })
        .await
        .unwrap()
    else {
        panic!("expected a new build");
    };
    assert!(job.await.is_err());

    let row = state.db.get_build(build_id).await.unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(state.build_slots.available_permits(), 2);

    let retry = admission::start(state, params, false, |_, _, _| async {}).await;
    assert!(matches!(retry, Ok(Admission::Started { build_id: id, .. }) if id != build_id));
}

#[tokio::test]
async fn full_capacity_returns_503_with_retry_after() {
    for endpoint in ["/verify", "/verify-with-signer", "/verify_sync"] {
        let rpc = MockRpc::start().await;
        let params = build_pda(&rpc, &[]).await;
        let (state, _pg) = boot(&rpc.uri()).await;
        let _occupied = state.build_slots.clone().acquire_many_owned(2).await;
        let payload = serde_json::json!({
            "program_id": params.address.to_string(),
            "signer": params.signer.to_string(),
        });
        let send = || {
            let request = Request::post(endpoint)
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-real-ip", "127.0.0.1")
                .body(Body::from(payload.to_string()))
                .unwrap();
            initialize_router(state.clone()).oneshot(request)
        };

        let response = send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{endpoint}"
        );
        assert_eq!(response.headers()[header::RETRY_AFTER], "60", "{endpoint}");
        assert_eq!(build_count(&state.db).await, 0, "{endpoint}");

        state
            .db
            .insert_build(&NewBuild::from(&params))
            .await
            .unwrap();
        let response = send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{endpoint}");
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        assert_eq!(build_count(&state.db).await, 1, "{endpoint}");
    }
}

#[tokio::test]
async fn pda_event_at_full_capacity_is_built_by_a_later_sweep() {
    let rpc = MockRpc::start().await;
    let params = build_pda(&rpc, &[]).await;
    let program_id = Address(params.address);
    let (state, _pg) = boot(&rpc.uri()).await;
    let occupied = state.build_slots.clone().acquire_many_owned(2).await;
    let pda = otter_verify_pda(&params.signer, &params.address);
    let payload = serde_json::json!([{
        "instructions": [{
            "accounts": [pda.to_string(), "filler", program_id.to_string()],
            "data": "",
            "programId": OTTER_VERIFY_PROGRAM_ID.to_string(),
        }]
    }]);

    let app = initialize_router(state.clone());
    let (status, _) = post_with_auth(app, "/pda", AUTH_SECRET, &payload.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        wait_until(Duration::from_secs(5), || is_pending(
            &state.db,
            &program_id
        ))
        .await
    );
    sweep::run_once(&state).await.unwrap();
    assert!(is_pending(&state.db, &program_id).await);
    assert_eq!(build_count(&state.db).await, 0);

    drop(occupied);
    sweep::run_once(&state).await.unwrap();
    assert!(!is_pending(&state.db, &program_id).await);
    assert_eq!(build_count(&state.db).await, 1);
}

#[tokio::test]
async fn status_stays_fast_at_full_capacity() {
    let (state, _pg) = boot(RPC_URL).await;
    let _occupied = state.build_slots.clone().acquire_many_owned(2).await;
    let app = initialize_router(state.clone());

    let mut rejected = JoinSet::new();
    let mut reads = JoinSet::new();
    for _ in 0..150 {
        rejected.spawn(process_verification(state.clone(), new_build(), None));
        let request = Request::get(format!("/status/{}", Pubkey::new_unique()))
            .header("x-real-ip", "127.0.0.1")
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        reads.spawn(async move {
            let started = Instant::now();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            started.elapsed()
        });
    }

    let mut latencies = reads.join_all().await;
    latencies.sort();
    let p95 = latencies[latencies.len() * 95 / 100];
    println!("/status p95 at full capacity: {p95:?}");
    assert!(p95 < Duration::from_millis(500), "p95 was {p95:?}");
    for (status, _) in rejected.join_all().await {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
