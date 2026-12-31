use crate::state::AppState;
use axum::http::Request;
use axum::response::IntoResponse;
use axum::{
    error_handling::HandleErrorLayer,
    http::{header, HeaderValue, Method, StatusCode},
    middleware::map_response,
    response::Response,
    routing::{get, post},
    BoxError, Router,
};
use std::sync::Arc;
use std::time::Duration;
use tower::{buffer::BufferLayer, limit::RateLimitLayer, ServiceBuilder};
use tower_governor::{
    governor::GovernorConfigBuilder, key_extractor::SmartIpKeyExtractor, GovernorLayer,
};
use tower_http::validate_request::ValidateRequestHeaderLayer;
use tower_http::{
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};
use tracing::{warn, Span};

use crate::api::handlers::index::{index, landing_page};
use crate::api::handlers::*;

const RETRY_AFTER_SECONDS: HeaderValue = HeaderValue::from_static("60");

async fn add_retry_after(mut response: Response) -> Response {
    if response.status() == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, RETRY_AFTER_SECONDS);
    }
    response
}

pub fn initialize_router(state: AppState) -> Router {
    let error_handler = || {
        ServiceBuilder::new().layer(HandleErrorLayer::new(|err: BoxError| async move {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Unhandled error: {err}"),
            )
        }))
    };

    let global_rate_limit = |req_per_sec: u64| {
        ServiceBuilder::new()
            .layer(error_handler())
            .layer(BufferLayer::new(1024))
            .layer(RateLimitLayer::new(req_per_sec, Duration::from_secs(1)))
    };

    let rate_limit_per_ip = |period: Duration, burst: u32| {
        let config = Arc::new(
            GovernorConfigBuilder::default()
                .period(period)
                .burst_size(burst)
                .use_headers()
                .key_extractor(SmartIpKeyExtractor)
                .finish()
                .unwrap(),
        );

        GovernorLayer::new(config)
    };

    let cors = |method: Method| {
        ServiceBuilder::new().layer(CorsLayer::new().allow_methods(method).allow_origin(Any))
    };

    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(|request: &Request<_>| {
            let uri = request.uri();
            let method = request.method();
            tracing::debug_span!(
                "http_request",
                method = %method,
                uri = %uri,
                path = uri.path(),
            )
        })
        .on_request(|request: &Request<_>, _span: &Span| {
            tracing::debug!(
                method = %request.method(),
                path = request.uri().path(),
                "started processing request"
            );
        })
        .on_response(
            |response: &Response, latency: std::time::Duration, _span: &Span| {
                tracing::debug!(
                    latency = ?latency,
                    status = response.status().as_u16(),
                    "finished processing request"
                );
            },
        );

    // The `Response` struct is ~130 bytes and required to be returned here, so we have
    // to allow this clippy lint.
    #[allow(clippy::result_large_err)]
    let webhook_auth_layer = {
        let auth_secret = state.auth_secret.clone();
        ServiceBuilder::new().layer(ValidateRequestHeaderLayer::custom(
            move |request: &mut Request<_>| {
                if !is_authorized(request.headers(), &auth_secret) {
                    warn!("Unauthorized webhook attempt");
                    Err((
                        StatusCode::UNAUTHORIZED,
                        "Missing or invalid authorization header",
                    )
                        .into_response())
                } else {
                    Ok(())
                }
            },
        ))
    };

    // We separate routers to prevent layers from bleeding through to other routes!

    // Verification routes (stricter rate limits).
    let verify_routes = Router::new()
        .route("/verify", post(process_async_verification))
        .route(
            "/verify-with-signer",
            post(process_async_verification_with_signer),
        )
        .route("/verify_sync", post(process_sync_verification))
        .layer(map_response(add_retry_after))
        .layer(
            global_rate_limit(5)
                .layer(CompressionLayer::new().zstd(true))
                .layer(rate_limit_per_ip(Duration::from_secs(30), 1))
                .layer(cors(Method::POST)),
        );

    // Public read routes (looser rate limits).
    let read_routes = Router::new()
        .route("/status-all/{address}", get(get_verification_status_all))
        .route("/status/{address}", get(get_verification_status))
        .route("/resolve-hash/{hash}", get(resolve_hash::resolve))
        .route("/job/{job_id}", get(get_job_status))
        .route("/logs/{build_id}", get(get_build_logs))
        .route("/verified-programs", get(get_verified_programs_list))
        .route(
            "/verified-programs/{page}",
            get(get_verified_programs_list_paginated),
        )
        .route(
            "/verified-programs-status",
            get(get_verified_programs_status),
        )
        .layer(
            global_rate_limit(10000)
                .layer(CompressionLayer::new().zstd(true))
                // ~100 req/s per IP, burst 200 (was burst 100 then ~1/s refill).
                .layer(rate_limit_per_ip(Duration::from_millis(10), 200))
                .layer(cors(Method::GET)),
        );

    // Webhook routes require the auth header and carry no rate limits.
    let webhook_routes = Router::new()
        .route("/unverify", post(handle_unverify))
        .route("/pda", post(handle_pda_updates_creations))
        .layer(webhook_auth_layer);

    // Unmetered base routes. Brand assets sit here rather than behind the read
    // governor so a cold first paint fetching several fonts at once is not
    // rate limited.
    let base_routes = Router::new()
        .route("/", get(|| async { landing_page() }))
        .route("/assets/{file}", get(assets::serve))
        .route("/api", get(|| async { index() }))
        .route("/health", get(health_check))
        .route("/health/background-jobs", get(background_job_status))
        .layer(CompressionLayer::new().zstd(true));

    Router::new()
        .merge(verify_routes)
        .merge(read_routes)
        .merge(webhook_routes)
        .merge(base_routes)
        .layer(trace_layer)
        .with_state(state)
}
