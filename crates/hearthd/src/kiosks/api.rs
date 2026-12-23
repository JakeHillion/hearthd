//! The HTTP side of kiosks.
//!
//! - `GET /v1/kiosks` answers with `kiosks`, the `name` of every kiosk in the
//!   configuration, for a new device to be told which it is.
//! - `GET /v1/kiosks/{name}/state` answers with `template`, the hash of the
//!   kiosk's template; `refresh_interval`, how many seconds to wait before
//!   asking again; and `state`, what the template binds. The answer has an
//!   `ETag`. Asked with it as `If-None-Match` and with `Prefer: wait=60`,
//!   hearthd holds the request until the answer is a different one, or answers
//!   304 once that many seconds have passed. A kiosk that asks this way can ask
//!   again as soon as it is answered.
//! - `GET /v1/kiosks/template/{hash}` answers with the template of that
//!   hash, byte for byte, so that a kiosk can check it against the hash.
//!
//! A binding is `{"$": "<path>"}` or `{"$@": "<path>"}` anywhere in a
//! template. The path starts with a name, as `/v1/nodes/{name}` takes it,
//! and carries on into that node as `/v1/state` shows it, so
//! `hallway_light.endpoints.1.clusters.OnOff.on_off` is whether a light is
//! on, and an item of an array goes by its index, from 0. `state` is keyed by
//! name and holds only what is bound. A name that is no announced node is
//! `null` there, a field its node lacks is left out, and an array with only
//! some of its items bound has `null` for the others.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::Path;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::http::header::ETAG;
use axum::http::header::IF_NONE_MATCH;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::time::sleep;

use super::Kiosks;
use crate::api::failure;

/// How often kiosks that do not have their requests held ask for their state,
/// in seconds.
const REFRESH_INTERVAL: u32 = 10;

/// The longest a request is held.
const MAX_WAIT: Duration = Duration::from_secs(60);

pub fn router(kiosks: Arc<Kiosks>) -> Router {
    Router::new()
        .route("/", get(list))
        .route("/{name}/state", get(state))
        .route("/template/{hash}", get(template))
        .with_state(kiosks)
}

fn not_found(message: String) -> Response {
    failure(StatusCode::NOT_FOUND, message)
}

#[derive(Serialize)]
struct ListResponse<'a> {
    kiosks: Vec<ListedKiosk<'a>>,
}

#[derive(Serialize)]
struct ListedKiosk<'a> {
    name: &'a str,
}

async fn list(State(kiosks): State<Arc<Kiosks>>) -> Response {
    tracing::debug!("Handling /v1/kiosks request");
    let mut names: Vec<&str> = kiosks.kiosks.keys().map(String::as_str).collect();
    names.sort_unstable();
    let kiosks = names.into_iter().map(|name| ListedKiosk { name }).collect();
    Json(ListResponse { kiosks }).into_response()
}

#[derive(Serialize)]
struct StateResponse {
    template: String,
    refresh_interval: u32,
    state: Map<String, Value>,
}

/// The comma-separated items of every `name` header.
fn items<'a>(headers: &'a HeaderMap, name: &str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(name)
        .into_iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
}

/// How long `Prefer: wait=<seconds>` asks for a request to be held.
fn wait(headers: &HeaderMap) -> Duration {
    items(headers, "prefer")
        .find_map(|preference| preference.strip_prefix("wait=")?.parse().ok())
        .map_or(Duration::ZERO, Duration::from_secs)
        .min(MAX_WAIT)
}

async fn state(
    State(kiosks): State<Arc<Kiosks>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    tracing::debug!("Handling /v1/kiosks/{name}/state request");
    let Some(kiosk) = kiosks.kiosks.get(&name) else {
        return not_found(format!("unknown kiosk: {name}"));
    };
    let Some(kiosk) = kiosk else {
        return not_found(format!("the template for {name} could not be loaded"));
    };

    let mut engine_state = kiosks.engine.follow_state();
    let mut closing = kiosks.closing.subscribe();
    let timeout = sleep(wait(&headers));
    tokio::pin!(timeout);
    loop {
        let current = engine_state.borrow_and_update().clone();
        let response = StateResponse {
            template: kiosk.template.hash.clone(),
            refresh_interval: REFRESH_INTERVAL,
            state: kiosk.state(&name, &current),
        };
        let body = match serde_json::to_vec(&response) {
            Ok(body) => body,
            Err(error) => {
                return failure(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
            }
        };
        let tag = format!("\"{:x}\"", Sha256::digest(&body));
        if !items(&headers, IF_NONE_MATCH.as_str()).any(|seen| seen == tag) {
            let headers = [(CONTENT_TYPE, "application/json"), (ETAG, tag.as_str())];
            return (headers, body).into_response();
        }
        tokio::select! {
            Ok(()) = engine_state.changed() => {}
            _ = &mut timeout => return (StatusCode::NOT_MODIFIED, [(ETAG, tag)]).into_response(),
            _ = closing.wait_for(|closing| *closing) => {
                return (StatusCode::NOT_MODIFIED, [(ETAG, tag)]).into_response();
            }
        }
    }
}

async fn template(State(kiosks): State<Arc<Kiosks>>, Path(hash): Path<String>) -> Response {
    tracing::debug!("Handling /v1/kiosks/template/{hash} request");
    let mut loaded = kiosks.kiosks.values().flatten();
    match loaded.find(|kiosk| kiosk.template.hash == hash) {
        Some(kiosk) => {
            let body = kiosk.template.body.clone();
            ([(CONTENT_TYPE, "application/json")], body).into_response()
        }
        None => not_found(format!("no kiosk has the template {hash}")),
    }
}
