//! REST coordination for kiosks that detected a wake word. Each kiosk holds its
//! own exchange UUID. Turn UUIDs identify emissions without exposing peer IDs.
mod timeline;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use axum::routing::put;
use serde::Deserialize;
use serde::Serialize;
use timeline::Alignment;
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

const JOIN_WINDOW: Duration = Duration::from_millis(250);
const SELF_TIMEOUT: Duration = Duration::from_secs(2);
const LISTENER_GRACE: Duration = Duration::from_millis(500);
const POLL_TIMEOUT: Duration = Duration::from_secs(1);
const RETENTION: Duration = Duration::from_secs(60);
const MAX_MEMBERS: usize = 16;
const MAX_EXCHANGES: usize = 1024;

pub(super) fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/v1/voice", post(start))
        .route("/v1/voice/{id}/coordination", get(poll))
        .route(
            "/v1/voice/{id}/coordination/emissions/{turn}",
            put(emission),
        )
        .route(
            "/v1/voice/{id}/coordination/observations/{turn}",
            put(observation),
        )
        .layer(DefaultBodyLimit::max(8 * 1024))
        .with_state(Arc::new(Mutex::new(Registry::default())))
}

type Service = Arc<Mutex<Registry>>;
type ApiResult<T> = Result<T, StatusCode>;

#[derive(Default)]
struct Registry {
    open: Option<Arc<Cohort>>,
    microphone_channel: Arc<tokio::sync::Mutex<()>>,
    exchanges: HashMap<Uuid, (usize, Arc<Cohort>)>,
}

struct Cohort {
    group: Mutex<Group>,
    changes: watch::Sender<()>,
}

struct Group {
    members: Vec<Member>,
    phase: Phase,
    deadline: Instant,
    issued: Instant,
}

struct Member {
    id: Uuid,
    turn: Uuid,
    // Indexed by emitter, including this listener's own emitter turn.
    heard: [Option<u64>; MAX_MEMBERS],
}

enum Phase {
    Joining,
    Waiting,
    Emitting(usize),
    Draining(usize),
    Done(Vec<Alignment>),
}

#[derive(Deserialize)]
struct Start {
    #[serde(default)]
    coordinate: bool,
}

#[derive(Serialize)]
struct Exchange {
    uuid: Uuid,
}

async fn start(
    State(service): State<Service>,
    Json(request): Json<Start>,
) -> ApiResult<(StatusCode, Json<Exchange>)> {
    let mut registry = service.lock().unwrap();
    if registry.exchanges.len() >= MAX_EXCHANGES {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let now = Instant::now();
    let uuid = Uuid::new_v4();
    let member = Member {
        id: uuid,
        turn: Uuid::new_v4(),
        heard: [None; MAX_MEMBERS],
    };
    if let Some(open) = registry.open.clone().filter(|_| request.coordinate) {
        let mut group = open.group.lock().unwrap();
        if matches!(group.phase, Phase::Joining) && now < group.deadline {
            let index = group.members.len();
            if index >= MAX_MEMBERS {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            group.members.push(member);
            registry.exchanges.insert(uuid, (index, open.clone()));
            return Ok((StatusCode::CREATED, Json(Exchange { uuid })));
        }
    }
    let cohort = Arc::new(Cohort {
        group: Mutex::new(Group {
            members: vec![member],
            phase: if request.coordinate {
                Phase::Joining
            } else {
                Phase::Done(vec![Alignment::singleton()])
            },
            deadline: now + JOIN_WINDOW,
            issued: now,
        }),
        changes: watch::channel(()).0,
    });
    registry.exchanges.insert(uuid, (0, cohort.clone()));
    if request.coordinate {
        registry.open = Some(cohort.clone());
    }
    tokio::spawn(drive(
        cohort,
        service.clone(),
        registry.microphone_channel.clone(),
    ));
    Ok((StatusCode::CREATED, Json(Exchange { uuid })))
}

impl Group {
    fn advance(&mut self, now: Instant) -> bool {
        match self.phase {
            Phase::Joining if now >= self.deadline => {
                if self.members.len() == 1 {
                    self.phase = Phase::Done(vec![Alignment::singleton()]);
                } else {
                    self.phase = Phase::Waiting;
                }
            }
            Phase::Emitting(i) | Phase::Draining(i) => {
                if now < self.deadline && !self.members.iter().all(|m| m.heard[i].is_some()) {
                    return false;
                }
                if i + 1 == self.members.len() {
                    self.phase = Phase::Done(timeline::align(&self.members));
                } else {
                    self.phase = Phase::Emitting(i + 1);
                    self.issued = now;
                    self.deadline = now + SELF_TIMEOUT;
                }
            }
            _ => return false,
        }
        true
    }

    fn revision(&self) -> usize {
        match self.phase {
            Phase::Joining | Phase::Waiting => 0,
            Phase::Emitting(i) | Phase::Draining(i) => i + 1,
            Phase::Done(_) => self.members.len() + 1,
        }
    }
}

async fn drive(cohort: Arc<Cohort>, service: Service, channel: Arc<tokio::sync::Mutex<()>>) {
    // Identical waveforms from two overlapping groups would be indistinguishable.
    // Serialize the turns only; registration and solo exchanges remain independent.
    let mut permit = None;
    let mut updates = cohort.changes.subscribe();
    loop {
        let deadline = {
            let mut group = cohort.group.lock().unwrap();
            if group.advance(Instant::now()) {
                cohort.changes.send_modify(|_| {});
            }
            if matches!(group.phase, Phase::Done(_)) {
                break;
            }
            match group.phase {
                Phase::Waiting => None,
                _ => Some(group.deadline),
            }
        };
        let Some(deadline) = deadline else {
            permit = Some(channel.lock().await);
            let now = Instant::now();
            let mut group = cohort.group.lock().unwrap();
            group.phase = Phase::Emitting(0);
            group.issued = now;
            group.deadline = now + SELF_TIMEOUT;
            cohort.changes.send_modify(|_| {});
            continue;
        };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {},
            _ = updates.changed() => {},
        }
    }
    drop(permit);
    tokio::time::sleep(RETENTION).await;
    let mut registry = service.lock().unwrap();
    for member in &cohort.group.lock().unwrap().members {
        registry.exchanges.remove(&member.id);
    }
    if registry
        .open
        .as_ref()
        .is_some_and(|open| Arc::ptr_eq(open, &cohort))
    {
        registry.open = None;
    }
}

#[derive(Default, Deserialize)]
struct Cursor {
    #[serde(default)]
    after: usize,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Instruction {
    Turn {
        revision: usize,
        turn: Uuid,
        emit: bool,
        #[serde(rename = "ageMs")]
        age_ms: u64,
        #[serde(rename = "waitMs")]
        wait_ms: u64,
    },
    Final {
        revision: usize,
        #[serde(flatten)]
        alignment: Alignment,
    },
}

fn lookup(service: &Service, id: Uuid) -> ApiResult<(usize, Arc<Cohort>)> {
    service
        .lock()
        .unwrap()
        .exchanges
        .get(&id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)
}

async fn poll(
    State(service): State<Service>,
    Path(id): Path<Uuid>,
    Query(cursor): Query<Cursor>,
) -> ApiResult<Response> {
    let (index, cohort) = lookup(&service, id)?;
    let mut updates = cohort.changes.subscribe();
    let received = Instant::now();
    let timeout = received + POLL_TIMEOUT;
    loop {
        {
            let group = cohort.group.lock().unwrap();
            let revision = group.revision();
            if cursor.after > revision {
                return Err(StatusCode::BAD_REQUEST);
            }
            let instruction = match &group.phase {
                Phase::Done(results) => Some(Instruction::Final {
                    revision,
                    alignment: results[index],
                }),
                Phase::Emitting(i) if revision > cursor.after => Some(Instruction::Turn {
                    revision,
                    turn: group.members[*i].turn,
                    emit: *i == index,
                    age_ms: group.issued.elapsed().as_millis() as u64,
                    wait_ms: received.elapsed().as_millis() as u64,
                }),
                _ => None,
            };
            if let Some(instruction) = instruction {
                return Ok(([(CACHE_CONTROL, "no-store")], Json(instruction)).into_response());
            }
        }
        if tokio::time::timeout_at(timeout, updates.changed())
            .await
            .is_err()
        {
            return Ok((StatusCode::NO_CONTENT, [(CACHE_CONTROL, "no-store")]).into_response());
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Report {
    Heard { sample: u64 },
    Failed { status: Failure },
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Failure {
    Failed,
}

async fn emission(
    State(service): State<Service>,
    Path((id, turn)): Path<(Uuid, Uuid)>,
    Json(report): Json<Report>,
) -> ApiResult<StatusCode> {
    submit(&service, id, turn, true, report)
}

async fn observation(
    State(service): State<Service>,
    Path((id, turn)): Path<(Uuid, Uuid)>,
    Json(report): Json<Report>,
) -> ApiResult<StatusCode> {
    submit(&service, id, turn, false, report)
}

fn submit(
    service: &Service,
    id: Uuid,
    turn: Uuid,
    own: bool,
    report: Report,
) -> ApiResult<StatusCode> {
    let (listener, cohort) = lookup(service, id)?;
    let mut group = cohort.group.lock().unwrap();
    let emitter = group
        .members
        .iter()
        .position(|m| m.turn == turn)
        .ok_or(StatusCode::NOT_FOUND)?;
    if own != (emitter == listener) {
        return Err(StatusCode::CONFLICT);
    }
    match group.phase {
        Phase::Done(_) => return Ok(StatusCode::NO_CONTENT),
        Phase::Draining(i) if i >= emitter => return Ok(StatusCode::NO_CONTENT),
        Phase::Emitting(i) if i > emitter => return Ok(StatusCode::NO_CONTENT),
        Phase::Emitting(i) if i == emitter => {}
        _ => return Err(StatusCode::CONFLICT),
    }
    let now = Instant::now();
    // Enforce deadlines even when the driver's timer has not been scheduled yet.
    if now >= group.deadline {
        if group.advance(now) {
            cohort.changes.send_modify(|_| {});
        }
        return Ok(StatusCode::NO_CONTENT);
    }
    let member = &mut group.members[listener];
    match report {
        Report::Failed {
            status: Failure::Failed,
        } if own && member.heard[emitter].is_none() => {
            // A failed self-recording can follow a queued playback. Stop accepting
            // this turn's reports, but keep its original deadline before the
            // next identical waveform can be emitted.
            group.phase = Phase::Draining(emitter);
        }
        Report::Failed { .. } => return Err(StatusCode::CONFLICT),
        Report::Heard { sample } => {
            if member.heard[..emitter]
                .iter()
                .flatten()
                .any(|prior| *prior >= sample)
            {
                return Err(StatusCode::UNPROCESSABLE_ENTITY);
            }
            if let Some(before) = member.heard[emitter] {
                return if before == sample {
                    Ok(StatusCode::NO_CONTENT)
                } else {
                    Err(StatusCode::CONFLICT)
                };
            }
            member.heard[emitter] = Some(sample);
            if own {
                group.deadline = now + LISTENER_GRACE;
            }
            group.advance(now);
        }
    }
    cohort.changes.send_modify(|_| {});
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::body::to_bytes;
    use axum::http::Request;
    use serde_json::Value;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    async fn request(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16_384).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create(app: &Router, coordinate: bool) -> String {
        let (status, body) =
            request(app, "POST", "/v1/voice", json!({"coordinate":coordinate})).await;
        assert_eq!(status, StatusCode::CREATED);
        format!("/v1/voice/{}/coordination", body["uuid"].as_str().unwrap())
    }

    async fn get(app: &Router, uri: &str, after: usize) -> Value {
        let (status, body) =
            request(app, "GET", &format!("{uri}?after={after}"), Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn put(app: &Router, uri: &str, turn: &Value, own: bool, report: Value) -> StatusCode {
        let kind = if own { "emissions" } else { "observations" };
        request(
            app,
            "PUT",
            &format!("{uri}/{kind}/{}", turn.as_str().unwrap()),
            report,
        )
        .await
        .0
    }

    #[tokio::test(start_paused = true)]
    async fn optional_and_solo_exchanges_have_private_origins_and_expire() {
        let app = router();
        let a = create(&app, true).await;
        let b = create(&app, false).await;
        let ar = get(&app, &a, 0).await;
        let br = get(&app, &b, 0).await;
        for r in [&ar, &br] {
            assert_eq!(r["status"], "complete");
            assert_eq!(r["offsetSamples"], 0.0);
            assert!(r["timelineId"].as_str().unwrap().parse::<Uuid>().is_ok());
        }
        assert_ne!(ar["timelineId"], br["timelineId"]);
        tokio::time::advance(RETENTION + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            request(&app, "GET", &a, Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reciprocal_samples_return_a_sticky_shared_timeline() {
        let app = router();
        let a = create(&app, true).await;
        let b = create(&app, true).await;
        let first = get(&app, &a, 0).await;
        let other = get(&app, &b, 0).await;
        assert_eq!(first["emit"], true);
        assert_eq!(other["emit"], false);
        assert_eq!(other["turn"], first["turn"]);
        let turn = &first["turn"];
        assert_eq!(
            put(&app, &b, turn, true, json!({"sample":1120})).await,
            StatusCode::CONFLICT
        );
        for _ in 0..2 {
            assert_eq!(
                put(&app, &b, turn, false, json!({"sample":1120})).await,
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(
            put(&app, &b, turn, false, json!({"sample":1119})).await,
            StatusCode::CONFLICT
        );
        let now = Instant::now();
        assert_eq!(
            put(&app, &a, turn, true, json!({"sample":1000})).await,
            StatusCode::NO_CONTENT
        );
        let second = get(&app, &b, 1).await;
        assert_eq!(second["emit"], true);
        assert_eq!(Instant::now(), now);
        assert_eq!(
            put(&app, &a, turn, true, json!({"sample":1000})).await,
            StatusCode::NO_CONTENT
        );
        let turn = &second["turn"];
        assert_eq!(
            put(&app, &a, turn, false, json!({"sample":900})).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            put(&app, &b, turn, true, json!({"sample":2100})).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(&app, &a, turn, false, json!({"sample":2020})).await,
            StatusCode::NO_CONTENT
        );
        let ar = get(&app, &a, 2).await;
        let br = get(&app, &b, 2).await;
        assert_eq!(ar["status"], "complete");
        assert_eq!(br["status"], "complete");
        assert_eq!(ar["timelineId"], br["timelineId"]);
        assert_eq!(ar["offsetSamples"], 0.0);
        assert_eq!(br["offsetSamples"], 100.0);
        assert_eq!(get(&app, &b, 3).await, br);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_listener_grace_keeps_disconnected_timelines_separate() {
        let app = router();
        let a = create(&app, true).await;
        let b = create(&app, true).await;
        let first = get(&app, &a, 0).await;
        assert_eq!(
            put(&app, &a, &first["turn"], true, json!({"sample":500})).await,
            StatusCode::NO_CONTENT
        );
        let now = Instant::now();
        let second = get(&app, &b, 1).await;
        assert!(Instant::now() >= now + LISTENER_GRACE);
        assert_eq!(
            put(&app, &b, &first["turn"], false, json!({"sample":600})).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(&app, &a, &second["turn"], false, json!({"sample":1490})).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(&app, &b, &second["turn"], true, json!({"sample":1500})).await,
            StatusCode::NO_CONTENT
        );
        let ar = get(&app, &a, 2).await;
        let br = get(&app, &b, 2).await;
        assert_eq!(ar["offsetSamples"], 0.0);
        assert_eq!(br["offsetSamples"], 0.0);
        assert_ne!(ar["timelineId"], br["timelineId"]);
    }

    #[tokio::test(start_paused = true)]
    async fn emitter_failure_preserves_pairs_before_and_after_its_turn() {
        for failed in [0, 2] {
            for explicit_failure in [false, true] {
                let app = router();
                let devices = [
                    create(&app, true).await,
                    create(&app, true).await,
                    create(&app, true).await,
                ];
                for (i, emitter) in devices.iter().enumerate() {
                    let state = get(&app, emitter, i).await;
                    assert_eq!(state["revision"], i + 1);
                    assert_eq!(state["emit"], true);
                    let turn = &state["turn"];
                    if i == failed {
                        if explicit_failure {
                            assert_eq!(
                                put(&app, emitter, turn, true, json!({"status":"failed"})).await,
                                StatusCode::NO_CONTENT
                            );
                            // A late retry for a closed turn cannot restore its self timestamp.
                            assert_eq!(
                                put(&app, emitter, turn, true, json!({"sample":5000})).await,
                                StatusCode::NO_CONTENT
                            );
                        }
                        assert_eq!(
                            request(
                                &app,
                                "GET",
                                &format!("{emitter}?after={}", i + 1),
                                Value::Null
                            )
                            .await
                            .0,
                            StatusCode::NO_CONTENT
                        );
                        tokio::time::advance(SELF_TIMEOUT - POLL_TIMEOUT).await;
                        tokio::task::yield_now().await;
                    } else {
                        // The broken recorder does not participate in the remaining turns.
                        for (j, listener) in
                            devices.iter().enumerate().filter(|(j, _)| *j != failed)
                        {
                            let sample = i * 1000 + j * 200 + 100;
                            assert_eq!(
                                put(&app, listener, turn, i == j, json!({"sample":sample})).await,
                                StatusCode::NO_CONTENT
                            );
                        }
                    }
                }
                let mut shared = None;
                for (i, device) in devices.iter().enumerate() {
                    let result = get(&app, device, 3).await;
                    if i == failed {
                        assert_eq!(result, json!({"revision":4,"status":"failed"}));
                    } else if let Some(ref timeline) = shared {
                        assert_eq!(&result["timelineId"], timeline);
                        assert_eq!(result["offsetSamples"], 200.0);
                    } else {
                        assert_eq!(result["status"], "complete");
                        assert_eq!(result["offsetSamples"], 0.0);
                        shared = Some(result["timelineId"].clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod simultaneous {
    use axum::body::to_bytes;
    use serde_json::Value;

    use super::*;

    async fn read_turn(service: &Service, id: Uuid) -> Value {
        let r = poll(State(service.clone()), Path(id), Query(Cursor::default()))
            .await
            .unwrap();
        serde_json::from_slice(&to_bytes(r.into_body(), 1024).await.unwrap()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn later_groups_share_only_the_acoustic_channel() {
        let service = Arc::new(Mutex::new(Registry::default()));
        let mut ids = vec![];
        for _ in 0..2 {
            ids.push(
                start(State(service.clone()), Json(Start { coordinate: true }))
                    .await
                    .unwrap()
                    .1
                    .uuid,
            );
        }
        let first = read_turn(&service, ids[0]).await;
        assert_eq!(first["emit"], true);
        assert_eq!(first["ageMs"], 0);
        assert_eq!(first["waitMs"], 250);
        for _ in 0..2 {
            ids.push(
                start(State(service.clone()), Json(Start { coordinate: true }))
                    .await
                    .unwrap()
                    .1
                    .uuid,
            );
        }
        tokio::time::advance(JOIN_WINDOW).await;
        tokio::task::yield_now().await;
        assert!(matches!(
            lookup(&service, ids[2])
                .unwrap()
                .1
                .group
                .lock()
                .unwrap()
                .phase,
            Phase::Waiting
        ));
        let singleton = start(State(service.clone()), Json(Start { coordinate: true }))
            .await
            .unwrap()
            .1
            .uuid;
        assert_eq!(read_turn(&service, singleton).await["status"], "complete");
        let turn = first["turn"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            submit(
                &service,
                ids[0],
                turn,
                true,
                Report::Failed {
                    status: Failure::Failed
                }
            ),
            Ok(StatusCode::NO_CONTENT)
        );
        tokio::time::advance(SELF_TIMEOUT).await;
        tokio::task::yield_now().await;
        let second = read_turn(&service, ids[1]).await;
        assert_eq!(second["emit"], true);
        let turn = second["turn"].as_str().unwrap().parse().unwrap();
        for (i, &id) in ids[..2].iter().enumerate() {
            assert_eq!(
                submit(&service, id, turn, i == 1, Report::Heard { sample: 1000 }),
                Ok(StatusCode::NO_CONTENT)
            );
        }
        let next = read_turn(&service, ids[2]).await;
        assert_eq!(next["emit"], true);
        assert_eq!(next["ageMs"], 0);
    }
}
