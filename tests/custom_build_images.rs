mod common;

use axum::http::StatusCode;
use common::rpc::{
    account_value, compute_program_hash, encode_otter_pda, program_account_bytes,
    program_data_account_bytes, program_data_pda, MockRpc,
};
use common::{boot_with_rpc, get, post};
use solana_pubkey::Pubkey;
use solana_sdk_ids::bpf_loader_upgradeable;
use verified_programs_api::{
    build,
    db::{DbClient, NewBuild},
    errors::ApiError,
    onchain::{OtterBuildParams, ProgramOnchainState, OTTER_VERIFY_PROGRAM_ID},
    state::AppState,
    sweep,
    types::Address,
};

async fn build_pda(rpc: &MockRpc, args: &[&str]) -> OtterBuildParams {
    let program = Pubkey::new_unique();
    let authority = Pubkey::new_unique();
    let program_data = program_data_pda(&program);
    rpc.expect_get_multiple_accounts_for(
        &[program],
        vec![Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_account_bytes(&program_data),
            1_000_000,
        ))],
    )
    .await;
    rpc.expect_get_multiple_accounts_for(
        &[program_data],
        vec![Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_data_account_bytes(0, Some(&authority), b"deployed program"),
            1_000_000,
        ))],
    )
    .await;
    rpc.expect_get_account_info_for(
        &program_data,
        Some(account_value(
            &bpf_loader_upgradeable::ID,
            &program_data_account_bytes(0, Some(&authority), b"deployed program"),
            1_000_000,
        )),
    )
    .await;
    let pda = Pubkey::find_program_address(
        &[b"otter_verify", authority.as_ref(), program.as_ref()],
        &OTTER_VERIFY_PROGRAM_ID,
    )
    .0;
    let bytes = encode_otter_pda(
        &program,
        &authority,
        "",
        "https://github.com/example/program",
        "0123456789012345678901234567890123456789",
        args,
        0,
    );
    rpc.expect_get_account_info_for(
        &pda,
        Some(account_value(&OTTER_VERIFY_PROGRAM_ID, &bytes, 1_000_000)),
    )
    .await;
    borsh::from_slice(&bytes[8..]).unwrap()
}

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
    let state = AppState::new(db.clone(), &rpc.uri(), "test-secret", 300, 1);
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
    let state = AppState::new(db.clone(), &rpc.uri(), "test-secret", 300, 1);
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

const TAG_4_1_0: &str = "solanafoundation/solana-verifiable-build:4.1.0";
const DIGEST_4_1_0: &str = "docker.io/solanafoundation/solana-verifiable-build@sha256:6468b89ae21d87b8eb002f894ac3f3442dbd8bcf5ea93414051e96e00d03b5ab";

/// How the seeded completed build row was stored.
#[derive(Clone, Copy, PartialEq)]
enum Stored {
    /// Pinned by `validate_build_params`, as current code stores it.
    Validated,
    /// Raw PDA value, as rows stored before images were validated.
    Raw,
}

#[tokio::test]
async fn unapproved_image_builds_are_untrusted_and_approved_images_can_be_rechecked() {
    for endpoint in ["/verify", "/verify-with-signer", "/verify_sync"] {
        for (image, stored, trusted) in [
            (None, Stored::Validated, true),
            (Some("example/builder:latest"), Stored::Raw, false),
            (Some(TAG_4_1_0), Stored::Validated, true),
            (Some(DIGEST_4_1_0), Stored::Validated, true),
            // Historical tag-based row: still trusted, though a new request
            // pins to the digest and would not reuse it.
            (Some(TAG_4_1_0), Stored::Raw, true),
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
            let raw_build = NewBuild::from(&params);
            let saved_build = match stored {
                Stored::Raw => raw_build,
                Stored::Validated => build::validate_build_params(&raw_build).unwrap(),
            };
            let build_id = db.insert_build(&saved_build).await.unwrap();
            db.mark_build_completed(build_id, &program, &hash)
                .await
                .unwrap();

            let (status, before) = get(app.clone(), &format!("/status/{program}")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(before["is_verified"], trusted, "{image:?}");

            // A raw historical tag row doesn't match the pinned request, so
            // posting would start a real build; only the trust views matter.
            if stored == Stored::Validated || !trusted {
                let payload = serde_json::json!({
                    "program_id": program.to_string(),
                    "signer": params.signer.to_string(),
                });
                let (status, body) = post(app.clone(), endpoint, &payload.to_string()).await;
                if trusted {
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert_eq!(body["request_id"], build_id.to_string());
                    assert_eq!(body["status"], "completed");
                } else {
                    assert_eq!(status, StatusCode::BAD_REQUEST);
                }
            }

            let (_, after) = get(app.clone(), &format!("/status/{program}")).await;
            assert_eq!(before, after);
            let (_, resolved) = get(app.clone(), &format!("/resolve-hash/{hash}")).await;
            assert_eq!(resolved["builds"].as_array().unwrap().len(), 1);
            assert_eq!(resolved["builds"][0]["matches_deployed"], true);
            assert_eq!(resolved["builds"][0]["trusted"], trusted, "{image:?}");

            let (_, list) = get(app.clone(), "/verified-programs").await;
            assert_eq!(list["meta"]["total"], u64::from(trusted), "{image:?}");
            let (status, by_signer) = get(app.clone(), &format!("/status-all/{program}")).await;
            assert_eq!(status, StatusCode::OK);
            let entries = by_signer.as_array().unwrap();
            assert_eq!(entries.len(), usize::from(trusted), "{image:?}");
            if trusted {
                assert_eq!(entries[0]["is_verified"], true);
                assert_eq!(entries[0]["signer"], params.signer.to_string());
            }

            let (_, all) = get(app, "/verified-programs-status").await;
            let listed = all["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["program_id"] == program.to_string());
            assert_eq!(listed, trusted, "{image:?}");

            let stored_row = db.get_build(build_id).await.unwrap().unwrap();
            assert_eq!(
                stored_row.status,
                verified_programs_api::db::JobStatus::Completed
            );
            assert_eq!(stored_row.base_docker_image, saved_build.base_docker_image);
            assert_eq!(stored_row.executable_hash.as_deref(), Some(hash.as_str()));
        }
    }
}

#[tokio::test]
async fn status_all_excludes_unapproved_images_before_selecting_per_signer() {
    let rpc = MockRpc::start().await;
    let params = build_pda(&rpc, &[]).await;
    let (app, db, _pg) = boot_with_rpc(&rpc.uri()).await;
    let program = Address(params.address);
    let on_chain_hash = compute_program_hash(b"deployed program");
    db.upsert_program_state(
        &program,
        &ProgramOnchainState {
            authority: Some(params.signer.to_string()),
            is_frozen: false,
            is_closed: false,
            executable_hash: Some(on_chain_hash.clone()),
        },
    )
    .await
    .unwrap();

    let approved = NewBuild::from(&params);
    let approved_id = db.insert_build(&approved).await.unwrap();
    let old_hash = "b".repeat(64);
    db.mark_build_completed(approved_id, &program, &old_hash)
        .await
        .unwrap();
    let forged = NewBuild {
        repository: "https://github.com/example/forged".into(),
        base_docker_image: Some("example/builder:latest".into()),
        ..approved.clone()
    };
    let forged_id = db.insert_build(&forged).await.unwrap();
    db.mark_build_completed(forged_id, &program, &on_chain_hash)
        .await
        .unwrap();

    let (status, body) = get(app, &format!("/status-all/{program}")).await;
    assert_eq!(status, StatusCode::OK);
    let entries = body.as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["is_verified"], false);
    assert_eq!(entries[0]["executable_hash"], old_hash);
    assert!(entries[0]["repo_url"]
        .as_str()
        .unwrap()
        .starts_with(&approved.repository));
}
