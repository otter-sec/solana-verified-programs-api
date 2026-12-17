use crate::{
    db::NewBuild,
    errors::{ApiError, Result},
    state::AppState,
};
use std::{future::Future, sync::Arc};
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};
use uuid::Uuid;

pub(crate) fn try_admit(slots: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit> {
    slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::NoBuildCapacity)
}

pub(crate) fn spawn_admitted<F>(permit: OwnedSemaphorePermit, job: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(async move {
        let _permit = permit;
        job.await
    })
}

pub(crate) async fn start_admitted(
    state: AppState,
    params: NewBuild,
    webhook_url: Option<String>,
    permit: OwnedSemaphorePermit,
) -> Result<Uuid> {
    let (ready, accepted) = oneshot::channel();
    spawn_admitted(permit, async move {
        let id = match state.db.insert_build(&params).await {
            Ok(id) => id,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let _ = ready.send(Ok(id));
        super::execute(id, params, state, webhook_url).await;
    });
    accepted
        .await
        .map_err(|error| ApiError::Custom(format!("start build task: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn shared_capacity_rejects_a_third_job_without_queuing_it() {
        let slots = Arc::new(Semaphore::new(2));
        let mut jobs = Vec::new();
        let mut finishers = Vec::new();
        for shared in [slots.clone(), slots.clone()] {
            let (started, running) = oneshot::channel();
            let (finish, finished) = oneshot::channel();
            jobs.push(spawn_admitted(try_admit(&shared).unwrap(), async move {
                started.send(()).unwrap();
                finished.await.unwrap();
            }));
            running.await.unwrap();
            finishers.push(finish);
        }
        let error = try_admit(&slots).unwrap_err();
        assert!(matches!(error, ApiError::NoBuildCapacity));
        assert_eq!(error.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        for finish in finishers {
            finish.send(()).unwrap();
        }
        for job in jobs {
            job.await.unwrap();
        }
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn disconnect_before_setup_finishes_does_not_cancel_or_release_the_job() {
        let slots = Arc::new(Semaphore::new(1));
        let (setup, setup_finished) = oneshot::channel();
        let (started, running) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let waiter = spawn_admitted(try_admit(&slots).unwrap(), async move {
            setup_finished.await.unwrap();
            started.send(()).unwrap();
            finished.await.unwrap();
        });
        drop(waiter);
        assert!(matches!(try_admit(&slots), Err(ApiError::NoBuildCapacity)));
        setup.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(try_admit(&slots), Err(ApiError::NoBuildCapacity)));
        finish.send(()).unwrap();
        let permit = tokio::time::timeout(Duration::from_secs(2), slots.clone().acquire_owned())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn success_and_failure_both_recycle_the_slot() {
        let slots = Arc::new(Semaphore::new(1));
        for fail in [true, true, false, true, false] {
            let job = spawn_admitted(try_admit(&slots).unwrap(), async move {
                if fail {
                    Err("verification failed")
                } else {
                    Ok(())
                }
            });
            assert_eq!(job.await.unwrap().is_err(), fail);
            assert_eq!(slots.available_permits(), 1);
        }
    }
}
