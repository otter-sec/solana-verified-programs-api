//! Admission must reject overload before inserting jobs, for every verify route.

mod common;

use axum::http::StatusCode;
use common::rpc::{account_value, encode_otter_pda, MockRpc};
use common::{boot_with_rpc, post, AUTH_SECRET};
use solana_pubkey::Pubkey;
use verified_programs_api::{
    api::routes::initialize_router,
    onchain::otter::OTTER_VERIFY_PROGRAM_ID,
    state::{AppState, MAX_CONCURRENT_BUILDS},
};

#[tokio::test]
async fn full_capacity_rejects_all_verify_routes_without_creating_jobs() {
    let rpc = MockRpc::start().await;
    let program = Pubkey::new_unique();
    let signer = Pubkey::new_unique();
    rpc.expect_get_multiple_accounts(vec![None]).await;
    rpc.expect_get_account_info(Some(account_value(
        &OTTER_VERIFY_PROGRAM_ID,
        &encode_otter_pda(
            &program,
            &signer,
            "",
            "https://github.com/example/program",
            "deadbeef",
            &[],
            0,
        ),
        1_000_000,
    )))
    .await;
    let (_, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    let state = AppState::new(db.clone(), &rpc.uri(), AUTH_SECRET, 300, 5);
    let _permits = state
        .build_slots
        .clone()
        .acquire_many_owned(MAX_CONCURRENT_BUILDS as u32)
        .await
        .unwrap();
    let body = format!(r#"{{"program_id":"{program}","signer":"{signer}"}}"#);
    for route in ["/verify", "/verify-with-signer", "/verify_sync"] {
        let (status, response) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            post(initialize_router(state.clone()), route, &body),
        )
        .await
        .expect("overload must not queue a waiting request");
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{route}: {response}"
        );
        assert!(response["error"].as_str().unwrap().contains("capacity"));
    }
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM builds")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0, "overload must not leave in-progress rows");
}

#[tokio::test]
async fn cancelling_sync_request_does_not_cancel_its_owned_job() {
    let rpc = MockRpc::start().await;
    let program = Pubkey::new_unique();
    let signer = Pubkey::new_unique();
    rpc.expect_get_multiple_accounts(vec![None]).await;
    rpc.expect_get_account_info(Some(account_value(
        &OTTER_VERIFY_PROGRAM_ID,
        &encode_otter_pda(
            &program,
            &signer,
            "",
            "https://github.com/example/program",
            "deadbeef",
            &[],
            0,
        ),
        1_000_000,
    )))
    .await;
    let (_, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    // Block insertion at an observable point, then fail it so the test never
    // invokes an installed CLI or performs network builds.
    sqlx::raw_sql(sqlx::AssertSqlSafe(String::from(
        r#"
        CREATE FUNCTION block_build_insert() RETURNS trigger AS $$
        BEGIN
            PERFORM pg_advisory_xact_lock(12345);
            RAISE EXCEPTION 'test insertion failure';
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER block_build_insert BEFORE INSERT ON builds
        FOR EACH ROW EXECUTE FUNCTION block_build_insert();
    "#,
    )))
    .execute(db.pool())
    .await
    .unwrap();
    let mut gate = db.pool().acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(12345)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let state = AppState::new(db.clone(), &rpc.uri(), AUTH_SECRET, 300, 5);
    let slots = state.build_slots.clone();
    let app = initialize_router(state);
    let body = format!(r#"{{"program_id":"{program}"}}"#);
    let request = tokio::spawn(async move { post(app, "/verify_sync", &body).await });
    assert!(common::wait_until(std::time::Duration::from_secs(5), || async {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event = 'advisory')")
            .fetch_one(db.pool()).await.unwrap()
    }).await, "owned job must reach blocked insert");
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(
        slots.available_permits(),
        MAX_CONCURRENT_BUILDS - 1,
        "request cancellation must not drop the job's permit"
    );
    sqlx::query("SELECT pg_advisory_unlock(12345)")
        .execute(&mut *gate)
        .await
        .unwrap();
    assert!(
        common::wait_until(std::time::Duration::from_secs(5), || async {
            slots.available_permits() == MAX_CONCURRENT_BUILDS
        })
        .await,
        "detached job must finish after the insert failure"
    );
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM builds")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
}
