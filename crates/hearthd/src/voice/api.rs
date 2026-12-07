//! The HTTP side of hearthd voice.
//!
//! - `POST /v1/voice` with `{"sampleRate": 48000}` opens an exchange when a
//!   kiosk's wake word fires, and answers `201` with `{"id": "<uuid>"}`.
//! - `PUT /v1/voice/{id}/audio/{firstSample}` uploads raw 16-bit
//!   little-endian mono audio at that rate. The first upload is
//!   `/audio/0` and is the audio from before the wake word was detected;
//!   each later one starts where the last ended. Anything else is a `409`,
//!   except a repeat of audio already received. A kiosk whose clock is
//!   disciplined to the same NTP server as the others adds
//!   `?capturedAt=<ns>&clockError=<ns>`: when the upload's first sample was
//!   captured, in nanoseconds since the Unix epoch, and how far out that may
//!   be.
//! - `POST /v1/voice/{id}/codes/{code}` says the kiosk has started looping
//!   the code it was asked for as `{code}`, and answers `204`.
//! - `GET /v1/voice/{id}` is held until the exchange is over.
//!
//! Uploads and the `GET` answer with the exchange's status, the transcript
//! so far, and `code`. While `code` is `{"id": "<uuid>", "index": k}` the
//! kiosk loops code `k`, starting again when the id changes, until `code` is
//! `null` or the exchange is over for it. The status is one of:
//!
//! - `listening`: keep uploading.
//! - `lost`: another kiosk is closer and answers. Stop.
//! - `finishing`: the command has ended. Stop uploading and `GET` the result.
//! - `final`: `text` is the whole command, for this kiosk to act on.
//! - `failed`: the command could not be transcribed.

use std::ops::RangeInclusive;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::routing::post;
use axum::routing::put;
use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

use super::Voice;
use super::exchange::Exchange;
use super::exchange::Report;
use super::exchange::Stamp;

pub fn router(voice: Arc<Voice>) -> Router {
    Router::new()
        .route("/", post(begin))
        .route("/{id}", get(outcome))
        .route("/{id}/audio/{first_sample}", put(audio))
        .route("/{id}/codes/{code}", post(started))
        .with_state(voice)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Begin {
    sample_rate: u32,
}

#[derive(Serialize)]
struct Begun {
    id: Uuid,
}

/// The sample rates a microphone could plausibly have. The resampler's
/// filters are sized from the rate, so it cannot be taken on trust.
const SAMPLE_RATES: RangeInclusive<u32> = 8_000..=192_000;

async fn begin(
    State(voice): State<Arc<Voice>>,
    Json(request): Json<Begin>,
) -> Result<(StatusCode, Json<Begun>), StatusCode> {
    if !SAMPLE_RATES.contains(&request.sample_rate) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = voice.begin(request.sample_rate);
    tracing::debug!(exchange = %id, rate = request.sample_rate, "voice exchange opened");
    Ok((StatusCode::CREATED, Json(Begun { id })))
}

fn exchange(voice: &Voice, id: Uuid) -> Result<Arc<Exchange>, StatusCode> {
    voice.exchange(id).ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Captured {
    captured_at: Option<i64>,
    clock_error: Option<u64>,
}

async fn audio(
    State(voice): State<Arc<Voice>>,
    Path((id, first_sample)): Path<(Uuid, usize)>,
    Query(captured): Query<Captured>,
    body: Bytes,
) -> Result<Json<Report>, StatusCode> {
    let exchange = exchange(&voice, id)?;
    let (samples, odd) = body.as_chunks::<2>();
    if !odd.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let samples: Vec<i16> = samples.iter().map(|&s| i16::from_le_bytes(s)).collect();
    let stamp = captured.captured_at.map(|at| Stamp {
        sample: first_sample,
        nanos: at,
        error: captured.clock_error.unwrap_or(0),
    });
    match exchange.receive(first_sample, &samples, stamp) {
        Ok(report) => Ok(Json(report)),
        Err(_) => Err(StatusCode::CONFLICT),
    }
}

async fn outcome(
    State(voice): State<Arc<Voice>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Report>, StatusCode> {
    Ok(Json(exchange(&voice, id)?.outcome().await))
}

async fn started(
    State(voice): State<Arc<Voice>>,
    Path((id, code)): Path<(Uuid, Uuid)>,
) -> StatusCode {
    match voice.exchange(id) {
        Some(exchange) if exchange.started(code) => StatusCode::NO_CONTENT,
        _ => StatusCode::NOT_FOUND,
    }
}
