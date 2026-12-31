//! The single entry point for starting builds. Rejects duplicates and enforces
//! the concurrent build limit.

use crate::{
    db::{self, BuildRow, NewBuild},
    errors::{ApiError, Result},
    state::AppState,
};
use std::future::Future;
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle};
use tracing::error;
use uuid::Uuid;

const STOPPED: &str = "build task stopped unexpectedly";

pub enum Admission<T> {
    Started { build_id: Uuid, job: JoinHandle<T> },
    Duplicate(Box<BuildRow>),
}

/// Inserts a build and runs `job` for it, unless an identical build exists or
/// every build slot is taken. `include_failed` makes failed builds count as
/// duplicates.
///
/// Everything runs in detached tasks, so a client disconnect can't leave a row
/// without a job or free the slot early.
pub async fn start<F, Fut>(
    state: AppState,
    params: NewBuild,
    include_failed: bool,
    job: F,
) -> Result<Admission<Fut::Output>>
where
    F: FnOnce(AppState, NewBuild, Uuid) -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    tokio::spawn(async move {
        let (build_id, permit) = match reserve(&state, &params, include_failed).await? {
            Reservation::New(build_id, permit) => (build_id, permit),
            Reservation::Duplicate(existing) => return Ok(Admission::Duplicate(existing)),
        };
        let job = tokio::spawn(run_job(state, params, build_id, permit, job));
        Ok(Admission::Started { build_id, job })
    })
    .await
    .map_err(|e| ApiError::Custom(format!("start build task: {e}")))?
}

async fn run_job<F, Fut>(
    state: AppState,
    params: NewBuild,
    build_id: Uuid,
    permit: OwnedSemaphorePermit,
    job: F,
) -> Fut::Output
where
    F: FnOnce(AppState, NewBuild, Uuid) -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let _permit = permit;
    let db = state.db.clone();
    let task = tokio::spawn(job(state, params, build_id));
    match task.await {
        Ok(output) => output,
        Err(err) => {
            fail_stopped(&db, build_id).await;
            if err.is_panic() {
                std::panic::resume_unwind(err.into_panic());
            }
            panic!("{STOPPED}");
        }
    }
}

async fn fail_stopped(db: &crate::db::DbClient, build_id: Uuid) {
    if let Err(e) = db.fail_unfinished_build(build_id, STOPPED).await {
        error!("mark stopped build {build_id} failed: {e}");
    }
}

enum Reservation {
    New(Uuid, OwnedSemaphorePermit),
    Duplicate(Box<BuildRow>),
}

async fn reserve(state: &AppState, params: &NewBuild, include_failed: bool) -> Result<Reservation> {
    let _admission = state
        .admission_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::NoBuildCapacity)?;
    let mut tx = state.db.lock_program_builds(&params.program_id).await?;
    if let Some(existing) = db::latest_build_for_params(&mut tx, params, include_failed).await? {
        return Ok(Reservation::Duplicate(Box::new(existing)));
    }
    let permit = state
        .build_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::NoBuildCapacity)?;
    let build_id = db::insert_build(&mut tx, params).await?;
    tx.commit().await?;
    Ok(Reservation::New(build_id, permit))
}
