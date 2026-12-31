mod common;

use axum::http::StatusCode;
use common::rpc::{build_pda, compute_program_hash, MockRpc};
use common::{boot_with_rpc, get, post};
use verified_programs_api::{
    build,
    db::{DbClient, NewBuild},
    errors::ApiError,
    onchain::ProgramOnchainState,
    state::AppState,
    sweep,
    types::Address,
};

async fn assert_no_builds(db: &DbClient) {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM builds")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn verification_endpoints_reject_pda_image_overrides_before_insertion() {
    for endpoint in ["/verify", "/verify-with-signer", "/verify_sync"] {
        for (flag, image) in [
            ("--base-image", "example/builder:latest"),
            ("-b", "example/builder@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ] {
            let rpc = MockRpc::start().await;
            let params = build_pda(&rpc, &[flag, image]).await;
            let (app, db, _pg) = boot_with_rpc(&rpc.uri()).await;
            let payload = serde_json::json!({
                "program_id": params.address.to_string(),
                "signer": params.signer.to_string(),
            });
            let (status, body) = post(app, endpoint, &payload.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint}: {body}");
            assert!(body["error"].as_str().unwrap().contains("Build image is not approved"));
            assert_no_builds(&db).await;
        }
    }
}

#[tokio::test]
async fn sweep_rejects_custom_image_before_insertion() {
    let rpc = MockRpc::start().await;
    let params = build_pda(&rpc, &["--base-image", "example/builder:latest"]).await;
    let (_, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    let program = Address(params.address);
    db.upsert_program_state(
        &program,
        &ProgramOnchainState {
            authority: Some(params.signer.to_string()),
            is_frozen: false,
            is_closed: false,
            executable_hash: Some("old hash".into()),
        },
    )
    .await
    .unwrap();
    let state = AppState::new(db.clone(), &rpc.uri(), "test-secret", 300, 1, 2);
    sweep::run_once(&state).await.unwrap();
    assert_eq!(rpc.method_call_count("getAccountInfo").await, 1);
    assert_no_builds(&db).await;
}

#[tokio::test]
async fn execution_rejects_custom_image_even_when_setup_is_bypassed() {
    let rpc = MockRpc::start().await;
    let params = build_pda(&rpc, &["--base-image", ""]).await;
    let (_, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    let result = build::run_build(
        uuid::Uuid::new_v4(),
        &NewBuild::from(&params),
        &db,
        &rpc.uri(),
    )
    .await;
    assert!(matches!(result, Err(ApiError::BadRequest(_))));
    assert_eq!(rpc.request_count().await, 0);
    assert_no_builds(&db).await;
}

#[tokio::test]
async fn pda_worker_build_path_rejects_custom_image_before_insertion() {
    let rpc = MockRpc::start().await;
    let params = build_pda(&rpc, &["-b", "example/builder:latest"]).await;
    let (_, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    let state = AppState::new(db.clone(), &rpc.uri(), "test-secret", 300, 1, 2);
    let (status, _) = verified_programs_api::api::handlers::async_verify::process_verification(
        state,
        NewBuild::from(&params),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rpc.request_count().await, 0);
    assert_no_builds(&db).await;
}

#[tokio::test]
async fn existing_completed_builds_stay_verified_even_with_legacy_images() {
    for image in [
        None,
        Some("example/builder:latest"),
        Some("ellipsislabs/solana:1.16.10"),
        Some("ghcr.io/fragmetric-labs/solana-anchor:v0.32.1"),
        Some("quay.io/ottersec/anchor:v1.2.2"),
        Some("solanafoundation/anchor:v0.31.1"),
    ] {
        let rpc = MockRpc::start().await;
        let args = image
            .map(|image| vec!["--base-image", image])
            .unwrap_or_default();
        let params = build_pda(&rpc, &args).await;
        let (app, db, _pg) = boot_with_rpc(&rpc.uri()).await;
        let program = Address(params.address);
        let hash = compute_program_hash(b"deployed program");
        db.upsert_program_state(
            &program,
            &ProgramOnchainState {
                authority: Some(params.signer.to_string()),
                is_frozen: false,
                is_closed: false,
                executable_hash: Some(hash.clone()),
            },
        )
        .await
        .unwrap();
        let build_id = db.insert_build(&NewBuild::from(&params)).await.unwrap();
        db.mark_build_completed(build_id, &program, &hash)
            .await
            .unwrap();

        let (status, body) = get(app.clone(), &format!("/status/{program}")).await;
        assert_eq!(status, StatusCode::OK, "{image:?}");
        assert_eq!(body["is_verified"], true, "{image:?}");

        let (_, resolved) = get(app.clone(), &format!("/resolve-hash/{hash}")).await;
        assert_eq!(resolved["builds"][0]["trusted"], true, "{image:?}");

        let (_, list) = get(app.clone(), "/verified-programs").await;
        assert_eq!(list["meta"]["total"], 1, "{image:?}");

        let (_, by_signer) = get(app.clone(), &format!("/status-all/{program}")).await;
        assert_eq!(by_signer.as_array().unwrap().len(), 1, "{image:?}");
        assert_eq!(by_signer[0]["is_verified"], true, "{image:?}");

        let (_, all) = get(app, "/verified-programs-status").await;
        assert!(
            all["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["program_id"] == program.to_string()),
            "{image:?}"
        );
    }
}

#[tokio::test]
async fn new_verifies_reject_disallowed_images_including_ellipsis() {
    for endpoint in ["/verify", "/verify-with-signer", "/verify_sync"] {
        for image in [
            "example/builder:latest",
            "ellipsislabs/solana:1.16.10",
            "quay.io/ottersec/other:v1.2.2",
            "ghcr.io/fragmetric-labs/solana-anchor:v0.32.1",
        ] {
            let rpc = MockRpc::start().await;
            let params = build_pda(&rpc, &["--base-image", image]).await;
            let (app, db, _pg) = boot_with_rpc(&rpc.uri()).await;
            let payload = serde_json::json!({
                "program_id": params.address.to_string(),
                "signer": params.signer.to_string(),
            });
            let (status, body) = post(app, endpoint, &payload.to_string()).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{endpoint} {image}: {body}"
            );
            assert!(body["error"].as_str().unwrap().contains("not approved"));
            assert_no_builds(&db).await;
        }
    }
}

#[tokio::test]
async fn new_async_verifies_accept_trusted_org_images() {
    for image in [
        "solanafoundation/anchor:v0.31.1",
        "quay.io/ottersec/anchor:v1.2.2",
    ] {
        let rpc = MockRpc::start().await;
        let params = build_pda(&rpc, &["--base-image", image]).await;
        let (app, db, _pg) = boot_with_rpc(&rpc.uri()).await;
        let payload = serde_json::json!({
            "program_id": params.address.to_string(),
            "signer": params.signer.to_string(),
        });
        let (status, body) = post(app, "/verify", &payload.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{image}: {body}");
        assert_eq!(body["status"], "in_progress", "{image}");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM builds")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 1, "{image}");
    }
}
