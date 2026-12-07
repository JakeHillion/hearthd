//! The voice endpoints, against a speech-to-text server that answers with
//! how much audio it was sent.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use serde_json::Value;
use serde_json::json;
use tokio::io::BufReader;
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tower::ServiceExt;

use super::RETENTION;
use super::Voice;
use super::wyoming;
use super::wyoming::Transcriber;

const RATE: usize = 48_000;

/// Serve one speech-to-text connection. A streaming server also reports
/// after every chunk of audio.
async fn transcribe(connection: DuplexStream, streaming: bool) {
    let (reader, mut writer) = tokio::io::split(connection);
    let mut reader = BufReader::new(reader);
    let mut samples = 0;
    while let Some(event) = wyoming::read_event(&mut reader).await.unwrap() {
        let count = |samples: usize| json!({ "text": format!("{samples} samples") });
        match event.kind.as_str() {
            "audio-chunk" => {
                samples += event.payload.len() / 2;
                if streaming {
                    wyoming::write_event(&mut writer, "transcript-chunk", count(samples), &[])
                        .await
                        .unwrap();
                }
            }
            "audio-stop" => {
                wyoming::write_event(&mut writer, "transcript", count(samples), &[])
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }
}

/// Serve one connection as a speech-to-text server that decides for itself
/// when the command has ended, half a second in.
async fn transcribe_half_a_second(connection: DuplexStream) {
    let (reader, mut writer) = tokio::io::split(connection);
    let mut reader = BufReader::new(reader);
    let mut samples = 0;
    while let Some(event) = wyoming::read_event(&mut reader).await.unwrap() {
        if event.kind != "audio-chunk" {
            continue;
        }
        let answered = samples >= 8_000;
        samples += event.payload.len() / 2;
        if !answered && samples >= 8_000 {
            let text = json!({ "text": format!("{samples} samples") });
            wyoming::write_event(&mut writer, "transcript", text, &[])
                .await
                .unwrap();
        }
    }
}

pub(super) fn service(streaming: bool) -> Router {
    serving(move |connection| transcribe(connection, streaming))
}

/// The voice endpoints, against speech-to-text connections served by
/// `serve`.
fn serving<Serving>(serve: impl Fn(DuplexStream) -> Serving + Send + 'static) -> Router
where
    Serving: Future<Output = ()> + Send + 'static,
{
    let (connections, mut accepted) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(connection) = accepted.recv().await {
            tokio::spawn(serve(connection));
        }
    });
    let silence = Duration::from_millis(700);
    mounted(Voice::with_transcriber(
        Transcriber::Memory(connections),
        silence,
    ))
}

/// The voice endpoints where hearthd serves them.
fn mounted(voice: Arc<Voice>) -> Router {
    Router::new().nest("/v1/voice", super::router(voice))
}

pub(super) async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    body: Body,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Open an exchange and return its path.
async fn begin(app: &Router) -> String {
    let body = Body::from(json!({ "sampleRate": RATE }).to_string());
    let (status, body) = request(app, "POST", "/v1/voice", body).await;
    assert_eq!(status, StatusCode::CREATED);
    format!("/v1/voice/{}", body["id"].as_str().unwrap())
}

fn speech(samples: usize) -> Vec<i16> {
    (0..samples)
        .map(|n| {
            let phase = 2.0 * std::f64::consts::PI * 1_000.0 * n as f64 / RATE as f64;
            (8_000.0 * phase.sin()) as i16
        })
        .collect()
}

fn quiet(samples: usize) -> Vec<i16> {
    vec![0; samples]
}

async fn upload(
    app: &Router,
    exchange: &str,
    first: usize,
    samples: &[i16],
) -> (StatusCode, Value) {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let uri = format!("{exchange}/audio/{first}");
    request(app, "PUT", &uri, Body::from(bytes)).await
}

/// Upload a wake word, a second of command and then quiet until hearthd
/// calls the command over. Returns every answer.
async fn speak(app: &Router, exchange: &str) -> Vec<Value> {
    let mut answers = Vec::new();
    let mut sent = 0;
    let mut send = async |samples: Vec<i16>| {
        // A kiosk uploads each quarter second as it finishes recording it.
        if sent > 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let (status, answer) = upload(app, exchange, sent, &samples).await;
        assert_eq!(status, StatusCode::OK);
        sent += samples.len();
        answers.push(answer.clone());
        answer
    };
    send(speech(2 * RATE)).await;
    for _ in 0..4 {
        assert_eq!(send(speech(RATE / 4)).await["status"], "listening");
    }
    while send(quiet(RATE / 4)).await["status"] == "listening" {}
    answers
}

/// The 16 kHz samples the transcriber reported, from `"<n> samples"`.
fn transcribed(answer: &Value) -> usize {
    let text = answer["text"].as_str().unwrap();
    text.strip_suffix(" samples").unwrap().parse().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_command_is_transcribed_without_the_audio_before_it() {
    let app = service(true);
    let exchange = begin(&app).await;
    let answers = speak(&app, &exchange).await;

    assert_eq!(
        answers[0],
        json!({ "status": "listening", "text": "", "code": null })
    );
    // A second of speech, then 700 ms of silence in 250 ms uploads.
    assert_eq!(answers.len(), 1 + 4 + 3);
    assert_eq!(answers.last().unwrap()["status"], "finishing");
    let partials: Vec<usize> = answers[2..].iter().map(transcribed).collect();
    assert!(partials.is_sorted_by(|a, b| a < b), "{partials:?}");

    let (status, last) = request(&app, "GET", &exchange, Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(last["status"], "final");
    // A second of speech and the 700 ms of silence that ended it, to the
    // 100 ms frame that silence is judged in.
    let command = 17 * 1_600;
    assert!(transcribed(&last).abs_diff(command) < 1_600, "{last}");

    // The answer is the same however often it is asked for.
    assert_eq!(request(&app, "GET", &exchange, Body::empty()).await.1, last);
    let (status, repeat) = upload(&app, &exchange, 0, &speech(2 * RATE)).await;
    assert_eq!((status, repeat), (StatusCode::OK, last));
}

#[tokio::test(start_paused = true)]
async fn a_transcriber_that_cannot_stream_only_answers_at_the_end() {
    let app = service(false);
    let exchange = begin(&app).await;
    for answer in speak(&app, &exchange).await {
        assert_eq!(answer["text"], "");
    }
    let (_, last) = request(&app, "GET", &exchange, Body::empty()).await;
    assert_eq!(last["status"], "final");
    assert!(transcribed(&last) > 0);
}

#[tokio::test(start_paused = true)]
async fn a_transcriber_can_end_the_command_before_hearthd_does() {
    let app = serving(transcribe_half_a_second);
    let exchange = begin(&app).await;
    upload(&app, &exchange, 0, &speech(2 * RATE)).await;
    let mut sent = 2 * RATE;
    let mut answer = Value::Null;
    // Two seconds of speech, with no silence for hearthd to end it on.
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        answer = upload(&app, &exchange, sent, &speech(RATE / 4)).await.1;
        sent += RATE / 4;
        if answer["status"] != "listening" {
            break;
        }
    }
    assert_eq!(answer["status"], "final", "{answer}");
    let (_, outcome) = request(&app, "GET", &exchange, Body::empty()).await;
    assert_eq!(outcome, answer);
}

#[tokio::test(start_paused = true)]
async fn uploads_must_follow_one_another() {
    let app = service(true);
    let exchange = begin(&app).await;
    let status = async |first, samples| upload(&app, &exchange, first, &quiet(samples)).await.0;
    assert_eq!(status(100, 100).await, StatusCode::CONFLICT);
    assert_eq!(status(0, 1_000).await, StatusCode::OK);
    assert_eq!(status(1_000, 500).await, StatusCode::OK);
    assert_eq!(status(1_000, 500).await, StatusCode::OK);
    assert_eq!(status(0, 1_000).await, StatusCode::OK);
    assert_eq!(status(1_200, 500).await, StatusCode::CONFLICT);
    assert_eq!(status(1_501, 100).await, StatusCode::CONFLICT);
    assert_eq!(status(1_500, 100).await, StatusCode::OK);

    let half_a_sample = Body::from(vec![0_u8; 3]);
    let uri = format!("{exchange}/audio/1600");
    assert_eq!(
        request(&app, "PUT", &uri, half_a_sample).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_transcriber_fails_the_exchange() {
    let (connections, accepted) = mpsc::unbounded_channel();
    drop(accepted);
    let app = mounted(Voice::with_transcriber(
        Transcriber::Memory(connections),
        Duration::from_millis(700),
    ));
    let exchange = begin(&app).await;
    let (_, last) = request(&app, "GET", &exchange, Body::empty()).await;
    assert_eq!(
        last,
        json!({ "status": "failed", "text": "", "code": null })
    );
    let (status, answer) = upload(&app, &exchange, 0, &speech(RATE)).await;
    assert_eq!((status, answer), (StatusCode::OK, last));
}

#[tokio::test(start_paused = true)]
async fn a_kiosk_that_stops_uploading_fails_its_exchange() {
    let app = service(true);
    let exchange = begin(&app).await;
    upload(&app, &exchange, 0, &speech(2 * RATE)).await;
    upload(&app, &exchange, 2 * RATE, &speech(RATE / 4)).await;
    let (_, last) = request(&app, "GET", &exchange, Body::empty()).await;
    assert_eq!(last["status"], "failed");
}

#[tokio::test(start_paused = true)]
async fn an_exchange_is_forgotten_a_minute_after_it_ends() {
    let app = service(true);
    let exchange = begin(&app).await;
    speak(&app, &exchange).await;
    let ask = async || request(&app, "GET", &exchange, Body::empty()).await.0;
    assert_eq!(ask().await, StatusCode::OK);
    tokio::time::sleep(RETENTION - Duration::from_secs(1)).await;
    assert_eq!(ask().await, StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(ask().await, StatusCode::NOT_FOUND);

    let unknown = format!("/v1/voice/{}", uuid::Uuid::new_v4());
    assert_eq!(
        request(&app, "GET", &unknown, Body::empty()).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(start_paused = true)]
async fn a_plausible_sample_rate_is_required() {
    let app = service(true);
    let begin = async |body: Value| {
        let body = Body::from(body.to_string());
        request(&app, "POST", "/v1/voice", body).await.0
    };
    assert_eq!(begin(json!({})).await, StatusCode::UNPROCESSABLE_ENTITY);
    for rate in [0, 4_000, u32::MAX] {
        let status = begin(json!({ "sampleRate": rate })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
