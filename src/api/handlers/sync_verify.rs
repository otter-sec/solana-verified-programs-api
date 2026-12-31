use super::async_verify::SolanaProgramBuildParams;
use super::verify_helpers::{
    admission_error_response, create_internal_error, duplicate_response, setup_verification,
};
use crate::{
    api::responses::{build_repository_url, ApiResponse, ErrorResponse, Status, StatusResponse},
    build::{
        self,
        admission::{self, Admission},
    },
    db::NewBuild,
    state::AppState,
};
use axum::{extract::State, http::StatusCode, Json};
use chrono::Utc;
use tracing::{error, info};
use uuid::Uuid;

/// `POST /verify_sync` -- verify synchronously and respond with the result.
pub(crate) async fn process_sync_verification(
    State(state): State<AppState>,
    Json(payload): Json<SolanaProgramBuildParams>,
) -> (StatusCode, Json<ApiResponse>) {
    info!(
        "Starting synchronous verification for program: {}",
        payload.program_id
    );

    match setup_verification(&state, &payload.program_id, None).await {
        Ok(params) => process_verification_sync(state, params).await,
        Err(error_response) => error_response,
    }
}

/// Processes the verification request synchronously
async fn process_verification_sync(
    state: AppState,
    params: NewBuild,
) -> (StatusCode, Json<ApiResponse>) {
    let params = match build::validate_build_params(&params) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    ErrorResponse {
                        status: Status::Error,
                        error: e.to_string(),
                    }
                    .into(),
                ),
            );
        }
    };

    let job = match admission::start(state, params, false, run_verification).await {
        Ok(Admission::Started { job, .. }) => job,
        Ok(Admission::Duplicate(existing)) => return duplicate_response(&existing),
        Err(e) => return admission_error_response(&e),
    };
    job.await.unwrap_or_else(|e| {
        error!("Verification task failed: {}", e);
        create_internal_error()
    })
}

async fn run_verification(
    state: AppState,
    params: NewBuild,
    uuid: Uuid,
) -> (StatusCode, Json<ApiResponse>) {
    match build::run_build(uuid, &params, &state.db, &state.rpc_url).await {
        Ok(outcome) => {
            build::finalize_completed(&state.db, &state.rpc, uuid, &outcome, &params.program_id)
                .await;
            info!(
                "Verification completed for program: {} (verified: {})",
                params.program_id, outcome.is_verified
            );

            (
                StatusCode::OK,
                Json(
                    StatusResponse {
                        is_verified: outcome.is_verified,
                        message: if outcome.is_verified {
                            "On chain program verified"
                        } else {
                            "On chain program not verified"
                        }
                        .to_string(),
                        on_chain_hash: outcome.on_chain_hash,
                        executable_hash: outcome.executable_hash,
                        last_verified_at: Some(Utc::now().naive_utc()),
                        repo_url: build_repository_url(
                            &params.repository,
                            params.commit_hash.as_deref(),
                        ),
                        commit: params.commit_hash.clone().unwrap_or_default(),
                    }
                    .into(),
                ),
            )
        }
        Err(err) => {
            error!("Verification failed: {:?}", err);
            if let Err(e) = state.db.mark_build_failed(uuid, &err.to_string()).await {
                error!("Failed to mark build as failed: {:?}", e);
            }
            create_internal_error()
        }
    }
}
