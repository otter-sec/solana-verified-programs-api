//! Periodic refresh of `program_state` rows -- the slow path; webhooks are
//! the fast path. Each cycle covers every row in `program_state` via batched
//! `getMultipleAccounts` calls, and re-verifies (up to a per-cycle cap) any
//! program whose on-chain hash drifted since the last sweep -- the backstop
//! for upgrades the `/pda` webhook missed.

use crate::{
    api::responses::{BackgroundJobHealth, BackgroundJobStatus},
    build::{
        self,
        admission::{self, Admission},
    },
    db::NewBuild,
    errors::{ApiError, Result},
    onchain::{get_otter_verify_params, snapshot_programs},
    state::AppState,
    types::Address,
};
use solana_pubkey::Pubkey;
use std::{str::FromStr, sync::atomic::Ordering, time::Duration};
use tracing::{error, info};

/// Spawns the sweep task. Runs for the process's lifetime.
pub fn spawn(state: AppState) {
    let interval_seconds = state.sweep_interval_seconds;
    tokio::spawn(async move {
        let interval = Duration::from_secs(interval_seconds);
        let mut ticker = tokio::time::interval(interval);
        // If a sweep cycle outlasts the interval, don't fire catch-up ticks
        // back-to-back -- wait the full interval after it finishes.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        info!("sweep loop started, interval={interval_seconds}s");
        loop {
            ticker.tick().await;
            match run_once(&state).await {
                // Stamp liveness only on a completed cycle, so a dead or stuck
                // sweep actually trips `/health/background-jobs`.
                Ok(()) => state
                    .last_sweep_at
                    .store(chrono::Utc::now().timestamp(), Ordering::Relaxed),
                Err(e) => error!("sweep cycle: {}", e),
            }
        }
    });
}

/// Health view for the `/health/background-jobs` endpoint, derived from the
/// sweep's own liveness timestamp (`AppState::last_sweep_at`) rather than
/// `program_state.last_checked` -- the latter is bumped by every verify and
/// webhook write, so it would report a dead sweep as healthy.
pub fn health(state: &AppState) -> BackgroundJobHealth {
    // Unix-seconds of the last completed sweep; `0` = none since startup.
    let last_sweep_time = state.last_sweep_at.load(Ordering::Relaxed);
    if last_sweep_time == 0 {
        return BackgroundJobHealth {
            status: BackgroundJobStatus::Unknown,
            last_program_check: None,
            message: "no sweep cycle has completed since startup".into(),
        };
    }
    let last_check =
        chrono::DateTime::from_timestamp_secs(last_sweep_time).map(|dt| dt.naive_utc());
    let lag = chrono::Utc::now().timestamp() - last_sweep_time;
    let interval = state.sweep_interval_seconds as i64;
    if lag > interval * 2 {
        BackgroundJobHealth {
            status: BackgroundJobStatus::Inactive,
            last_program_check: last_check,
            message: format!("Last sweep completed {lag}s ago, expected interval {interval}s"),
        }
    } else {
        BackgroundJobHealth {
            status: BackgroundJobStatus::Active,
            last_program_check: last_check,
            message: "Background sweep running normally".into(),
        }
    }
}

/// Executes a single sweep cycle: pulls the program IDs that need
/// refreshing, fetches their on-chain state, and upserts the results
/// into `program_state`. `spawn` runs this on a timer.
pub async fn run_once(state: &AppState) -> Result<()> {
    let db = &state.db;
    let ids = db.sweep_program_ids().await?;
    if ids.is_empty() {
        return Ok(());
    }
    let pubkeys: Vec<Pubkey> = ids
        .iter()
        .filter_map(|s| Pubkey::from_str(s).ok())
        .collect();
    info!("sweep: refreshing {} programs", pubkeys.len());

    // `upsert_program_state` sets `pending_reverify` whenever a program's
    // hash drifts; the drain below consumes that queue.
    let snapshots = snapshot_programs(&state.rpc, &pubkeys).await?;
    for (pid, snap) in &snapshots {
        if let Err(e) = db.upsert_program_state(&Address(*pid), snap).await {
            error!("upsert state for {}: {}", pid, e);
        }
    }
    info!("sweep: applied {} snapshots", snapshots.len());

    drain_reverify_queue(state).await;
    Ok(())
}

/// Drains up to `max_reverifies_per_sweep` drift-flagged programs. Overflow
/// stays flagged for the next cycle, as does everything left once the build
/// slots are full. Otherwise the flag is cleared per program once
/// handled, so a still-broken program isn't re-examined until it drifts again.
async fn drain_reverify_queue(state: &AppState) {
    if state.build_slots.available_permits() == 0 {
        return;
    }
    let cap = state.max_reverifies_per_sweep as i64;
    let candidates = match state.db.pending_reverify_candidates(cap).await {
        Ok(c) => c,
        Err(e) => {
            error!("sweep: load reverify candidates: {}", e);
            return;
        }
    };

    for (program_id, authority) in candidates {
        match reverify_one(state, &program_id, authority).await {
            Err(ApiError::NoBuildCapacity) => break,
            Err(error) => error!("sweep: reverify {}: {}", program_id, error),
            Ok(()) => {}
        }
        // Clear on any other outcome -- only a fresh drift re-queues it.
        if let Err(e) = state.db.clear_pending_reverify(&program_id).await {
            error!("sweep: clear pending for {}: {}", program_id, e);
        }
    }
}

/// Fetches the program's current Otter Verify PDA and, unless an identical
/// build already exists (any status -- so failures aren't retried), kicks a
/// fresh verify through the same `execute` path as the verify endpoints.
async fn reverify_one(
    state: &AppState,
    program_id: &Address,
    authority: Option<String>,
) -> Result<()> {
    // signer=None -> tries the authority, then the whitelisted SIGNER_KEYS.
    let (otter_params, _) =
        match get_otter_verify_params(&state.rpc, &program_id.to_string(), None, authority).await {
            Ok(v) => v,
            Err(e) => {
                // No trusted PDA to build from -- nothing to do, not an error.
                info!("sweep: no usable PDA for {}, skipping: {}", program_id, e);
                return Ok(());
            }
        };

    let new_build = match build::validate_build_params(&NewBuild::from(&otter_params)) {
        Ok(b) => b,
        // The PDA asks for something hosted verify won't build (e.g. an
        // unapproved image) -- expected, not a sweep failure.
        Err(ApiError::BadRequest(reason)) => {
            info!(
                "sweep: PDA for {} not buildable, skipping: {}",
                program_id, reason
            );
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    // Failed builds count as duplicates, so they aren't retried.
    let admission = admission::start(state.clone(), new_build, true, |state, params, id| {
        build::execute(id, params, state, None)
    })
    .await?;
    if let Admission::Started { build_id, .. } = admission {
        info!("sweep: re-verifying {} (build {})", program_id, build_id);
    }
    Ok(())
}
