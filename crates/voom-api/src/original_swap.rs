//! Routes for the agent that moves originals and their converted files (ADR 0184). A repeated
//! report changes nothing, so no idempotency record is kept.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;
use voom_control_plane::ControlPlane;
use voom_control_plane::file::{OriginalSwapReport, OriginalSwapsOpenRequest};
use voom_core::ids::OriginalSwapId;

use crate::commit::{
    configured_control_plane, credentials_error_response, json_body, json_body_error_response,
    not_configured_response, parse_request_body, request_credentials,
};
use crate::{AppState, bad_args_response, ok_response, voom_route_error_response};

const OPEN_COMMAND: &str = "original.swap.open";
const REPORT_COMMAND: &str = "original.swap.report";

pub(crate) fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/v1/original-swap/open", post(open))
        .route("/v1/original-swap/{swap_id}/report", post(report))
}

async fn open(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<JsonValue>, JsonRejection>,
) -> Response {
    let (control_plane, token, request) =
        match accept::<OriginalSwapsOpenRequest>(OPEN_COMMAND, state, &headers, body) {
            Ok(accepted) => accepted,
            Err(response) => return *response,
        };
    match control_plane
        .remote_open_original_swaps(&token, &request)
        .await
    {
        Ok(outcome) => ok_response(OPEN_COMMAND, outcome),
        Err(error) => voom_route_error_response(OPEN_COMMAND, &error),
    }
}

async fn report(
    State(state): State<AppState>,
    path: Result<Path<u64>, PathRejection>,
    headers: HeaderMap,
    body: Result<Json<JsonValue>, JsonRejection>,
) -> Response {
    let (control_plane, token, request) =
        match accept::<OriginalSwapReport>(REPORT_COMMAND, state, &headers, body) {
            Ok(accepted) => accepted,
            Err(response) => return *response,
        };
    let id = match path {
        Ok(Path(id)) => OriginalSwapId(id),
        Err(error) => {
            return bad_args_response(REPORT_COMMAND, format!("invalid swap id: {error}"));
        }
    };
    match control_plane
        .remote_report_original_swap(&token, id, request)
        .await
    {
        Ok(outcome) => ok_response(REPORT_COMMAND, outcome),
        Err(error) => voom_route_error_response(REPORT_COMMAND, &error),
    }
}

/// The configured control plane, the caller's token and the request, or the answer that refuses.
fn accept<T: DeserializeOwned>(
    command: &'static str,
    state: AppState,
    headers: &HeaderMap,
    body: Result<Json<JsonValue>, JsonRejection>,
) -> Result<(ControlPlane, SecretString, T), Box<Response>> {
    let (token, _) = request_credentials(headers)
        .map_err(|error| Box::new(credentials_error_response(command, error)))?;
    let control_plane = configured_control_plane(state)
        .ok_or_else(|| Box::new(not_configured_response(command)))?;
    let body =
        json_body(body).map_err(|error| Box::new(json_body_error_response(command, error)))?;
    let request = parse_request_body(&body)
        .map_err(|message| Box::new(bad_args_response(command, message)))?;
    Ok((control_plane, token, request))
}

#[cfg(test)]
#[path = "original_swap_test.rs"]
mod tests;
