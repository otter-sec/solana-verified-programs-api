mod common;

use axum::http::StatusCode;
use common::{pg_for_test, RPC_URL};
use solana_pubkey::Pubkey;
use std::time::Duration;
use verified_programs_api::{
    api::handlers::async_verify::process_verification,
    db::{DbClient, NewBuild},
    state::AppState,
    types::Address,
};

#[tokio::test]
async fn saturated_requests_do_not_insert_builds_or_consume_more_capacity() {
    let (url, _pg) = pg_for_test().await;
    let db = DbClient::connect(&url, 5, Duration::from_secs(300))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let state = AppState::new(db.clone(), RPC_URL, "test", 300, 5, 2);
    let slots = state.build_slots.clone();
    let _occupied = slots.clone().acquire_many_owned(2).await.unwrap();
    for _ in 0..3 {
        let params = NewBuild {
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
        };
        let (status, body) = process_verification(state.clone(), params, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let body = serde_json::to_value(body.0).unwrap();
        assert!(body["error"].as_str().unwrap().contains("capacity"));
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM builds")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(slots.available_permits(), 0);
}
