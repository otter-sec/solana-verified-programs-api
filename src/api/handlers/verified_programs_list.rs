use crate::api::responses::{PaginationMeta, VerifiedProgramListResponse, VerifiedProgramsQuery};
use crate::db::{DbClient, PER_PAGE};
use crate::types::Address;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use std::str::FromStr;
use tracing::{error, info};

fn is_repository_url(s: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(s) else {
        return false;
    };
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => {
            let bare_host = host.trim_start_matches('[').trim_end_matches(']');
            host == "localhost"
                || bare_host == "::1"
                || bare_host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// Search query must parse as either a Solana address or a repository URL.
/// Empty input is allowed -- it disables filtering.
fn validate_search(s: &str) -> Result<(), &'static str> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(());
    }
    if Address::from_str(s).is_ok() || is_repository_url(s) {
        return Ok(());
    }
    Err("Search must be a valid Solana address or a valid URL")
}

/// Handler for retrieving a list of all verified programs
///
/// # Endpoint: GET /verified-programs
///
/// # Returns
/// * `(StatusCode, Json<VerifiedProgramListResponse>)` - Status code and list of verified program addresses
///
/// On success, returns OK status with the list of program IDs
/// On failure, still returns an empty list but logs the error
pub(crate) async fn get_verified_programs_list(
    State(db): State<DbClient>,
    Query(query): Query<VerifiedProgramsQuery>,
) -> (StatusCode, Json<VerifiedProgramListResponse>) {
    info!("Fetching list of verified programs");
    get_verified_programs_list_paginated(State(db), Path(1), Query(query)).await
}

/// Handler for retrieving a paginated list of verified programs
///
/// # Endpoint: GET /verified-programs/{page}
///
/// # Returns
/// * `(StatusCode, Json<VerifiedProgramListResponse>)` - Status code and list of verified program addresses
pub(crate) async fn get_verified_programs_list_paginated(
    State(db): State<DbClient>,
    Path(page): Path<i64>,
    Query(query): Query<VerifiedProgramsQuery>,
) -> (StatusCode, Json<VerifiedProgramListResponse>) {
    let page = page.max(1);

    let search: Option<&str> = query.search.as_deref();

    if let Some(s) = search {
        if let Err(msg) = validate_search(s) {
            return (
                StatusCode::BAD_REQUEST,
                Json(VerifiedProgramListResponse {
                    meta: PaginationMeta {
                        total: 0,
                        page,
                        total_pages: 0,
                        items_per_page: PER_PAGE,
                        has_next_page: false,
                        has_prev_page: false,
                    },
                    verified_programs: vec![],
                    error: Some(msg.to_string()),
                }),
            );
        }
    }

    let (verified_programs, total) = match db.get_verified_program_ids_page(page, search).await {
        Ok(result) => result,
        Err(err) => {
            error!("Failed to fetch verified programs: {}", err);
            return (
                StatusCode::OK,
                Json(VerifiedProgramListResponse {
                    meta: PaginationMeta {
                        total: 0,
                        page,
                        total_pages: 0,
                        items_per_page: PER_PAGE,
                        has_next_page: false,
                        has_prev_page: false,
                    },
                    verified_programs: vec![],
                    error: None,
                }),
            );
        }
    };

    let total_pages = (total + PER_PAGE - 1) / PER_PAGE;

    (
        StatusCode::OK,
        Json(VerifiedProgramListResponse {
            meta: PaginationMeta {
                total,
                page,
                total_pages,
                items_per_page: PER_PAGE,
                has_next_page: page < total_pages,
                has_prev_page: page > 1,
            },
            verified_programs,
            error: None,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_accepts_only_loopback_http_hosts() {
        assert!(validate_search("http://localhost/repo").is_ok());
        assert!(validate_search("http://127.0.0.1/repo").is_ok());
        assert!(validate_search("http://127.0.0.2/repo").is_ok());
        assert!(validate_search("http://[::1]/repo").is_ok());
        assert!(validate_search("http://127.example.com/repo").is_err());
        assert!(validate_search("http://github.com/x/y").is_err());
        assert!(validate_search("https://github.com/x/y").is_ok());
        assert!(validate_search("").is_ok());
    }
}
