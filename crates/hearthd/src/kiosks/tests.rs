//! The kiosk endpoints, over a running engine.

use std::error::Error;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use serde_json::json;
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;
use crate::Config;
use crate::engine::Integration;
use crate::engine::IntegrationSender;
use crate::engine::ToIntegrationMessage;
use crate::matter::Cluster;
use crate::matter::Endpoint;
use crate::matter::LevelControlCluster;
use crate::matter::LocalKey;
use crate::matter::ModeOption;
use crate::matter::ModeSelectCluster;
use crate::matter::Node;
use crate::matter::OnOffCluster;

/// Announces its nodes and does nothing else.
struct House(Vec<Node>);

#[async_trait]
impl Integration for House {
    fn name(&self) -> &str {
        "house"
    }

    async fn setup(&mut self, tx: IntegrationSender) -> Result<(), Box<dyn Error + Send>> {
        for node in self.0.drain(..) {
            tx.node_added(node).await.unwrap();
        }
        Ok(())
    }

    async fn handle_message(
        &mut self,
        _msg: ToIntegrationMessage,
    ) -> Result<(), Box<dyn Error + Send>> {
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), Box<dyn Error + Send>> {
        Ok(())
    }
}

fn lamp(key: &str, name: &str) -> Node {
    let clusters = [
        Cluster::OnOff(OnOffCluster { on_off: true }),
        Cluster::LevelControl(LevelControlCluster {
            current_level: Some(180),
        }),
    ];
    let endpoint = Endpoint {
        clusters: clusters
            .into_iter()
            .map(|cluster| (cluster.name().to_string(), cluster))
            .collect(),
        ..Endpoint::default()
    };
    Node {
        key: LocalKey::from(key),
        name: Some(name.to_string()),
        endpoints: [(1, endpoint)].into(),
    }
}

fn heater(key: &str, name: &str) -> Node {
    let supported_modes = ["Off", "Eco", "Boost"]
        .into_iter()
        .zip(0..)
        .map(|(label, mode)| ModeOption {
            label: label.to_string(),
            mode,
        })
        .collect();
    let cluster = Cluster::ModeSelect(ModeSelectCluster {
        supported_modes,
        ..ModeSelectCluster::default()
    });
    let endpoint = Endpoint {
        clusters: [(cluster.name().to_string(), cluster)].into(),
        ..Endpoint::default()
    };
    Node {
        key: LocalKey::from(key),
        name: Some(name.to_string()),
        endpoints: [(1, endpoint)].into(),
    }
}

const CONFIG: &str = r#"
[aliases]
bedroom_lamp = { integration = "house", key = "light/1" }
porch_light = { integration = "house", key = "light/missing" }
"#;

/// As [`house`], once every node has been announced.
async fn kiosks(templates: &[(&str, &str)]) -> (Arc<Kiosks>, TempDir) {
    let (kiosks, dir) = house(templates);
    run(&kiosks.engine).await;
    (kiosks, dir)
}

/// Run `engine` until every node has been announced.
async fn run(engine: &Arc<Engine>) {
    let running = engine.clone();
    tokio::spawn(async move { running.run().await });
    while engine.state_snapshot().nodes.len() < NODES {
        tokio::task::yield_now().await;
    }
}

const NODES: usize = 5;

/// The kiosks of a house with a bedroom lamp, a hall light, two nodes called
/// "Twin" and a heater, each with one of `templates`. Its engine is not running.
fn house(templates: &[(&str, &str)]) -> (Arc<Kiosks>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = CONFIG.to_string();
    for (name, template) in templates {
        let path = dir.path().join(format!("{name}.json"));
        std::fs::write(&path, template).unwrap();
        config += &format!("[kiosks.{name}]\ntemplate = {path:?}\n");
    }
    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, config).unwrap();
    let (config, _) = Config::from_files(&[config_path]).unwrap();

    let mut engine = Engine::new();
    engine.load_aliases(&config.aliases);
    let nodes: [Node; NODES] = [
        lamp("light/1", "Lamp"),
        lamp("light/2", "Hall Light"),
        lamp("light/3", "Twin"),
        lamp("light/4", "Twin"),
        heater("heater/1", "Heater"),
    ];
    engine.register_integration("house".to_string(), Box::new(House(nodes.into())));
    (Kiosks::new(Arc::new(engine), &config), dir)
}

async fn get(kiosks: &Arc<Kiosks>, uri: &str) -> (StatusCode, Vec<u8>) {
    let app = Router::new().nest("/v1/kiosks", router(kiosks.clone()));
    let request = Request::get(uri).body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

async fn state(kiosks: &Arc<Kiosks>, name: &str) -> Value {
    let (status, body) = get(kiosks, &format!("/v1/kiosks/{name}/state")).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

fn problems(kiosks: &Kiosks, name: &str) -> Vec<String> {
    let kiosk = kiosks.kiosks[name].as_ref().unwrap();
    kiosk.problems.lock().unwrap().iter().cloned().collect()
}

#[tokio::test]
async fn every_configured_kiosk_is_listed_by_name() {
    let (kiosks, _dir) = kiosks(&[("hallway", "{"), ("desk", "{}"), ("bedroom", "{}")]).await;

    let (status, body) = get(&kiosks, "/v1/kiosks").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"kiosks": [{"name": "bedroom"}, {"name": "desk"}, {"name": "hallway"}]})
    );
}

#[tokio::test]
async fn a_kiosk_is_sent_only_what_its_template_binds() {
    let template = r#"{"root": {"children": [
        {"on": {"$": "bedroom_lamp.endpoints.1.clusters.OnOff.on_off"}},
        {"level": {"$": "bedroom_lamp.endpoints.1.clusters.LevelControl.current_level"}},
        {"light": {"$@": "hall_light"}},
        {"literal": {"$": 1}, "also": {"$": "twin", "literal": true}}
    ]}}"#;
    let (kiosks, _dir) = kiosks(&[("bedroom", template)]).await;

    let answer = state(&kiosks, "bedroom").await;
    assert_eq!(answer["refresh_interval"], 10);
    assert_eq!(
        answer["state"],
        json!({
            "bedroom_lamp": {"endpoints": {"1": {"clusters": {
                "OnOff": {"on_off": true},
                "LevelControl": {"current_level": 180},
            }}}},
            "hall_light": serde_json::to_value(lamp("light/2", "Hall Light")).unwrap(),
        })
    );
    assert!(problems(&kiosks, "bedroom").is_empty());
}

#[tokio::test]
async fn an_item_of_an_array_is_bound_by_its_index() {
    let modes = "heater.endpoints.1.clusters.ModeSelect.supported_modes";
    let template = json!([
        {"$": format!("{modes}.1.label")},
        {"$": format!("{modes}.2.label")},
        {"$": format!("{modes}.2.mode")},
        {"$": format!("{modes}.3.label")},
        {"$": format!("{modes}.label")},
    ]);
    let whole = json!([{"$": format!("{modes}.1.label")}, {"$": modes}]);
    let templates = [template.to_string(), whole.to_string()];
    let (kiosks, _dir) = kiosks(&[("bedroom", &templates[0]), ("desk", &templates[1])]).await;

    let modes = "/state/heater/endpoints/1/clusters/ModeSelect/supported_modes";
    assert_eq!(
        state(&kiosks, "bedroom").await.pointer(modes),
        Some(&json!([null, {"label": "Eco"}, {"label": "Boost", "mode": 2}]))
    );
    let problems = problems(&kiosks, "bedroom");
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].ends_with("supported_modes.3.label"));
    assert!(problems[1].ends_with("supported_modes.label"));

    assert_eq!(
        state(&kiosks, "desk").await.pointer(modes),
        Some(&json!([
            {"label": "Off", "mode": 0},
            {"label": "Eco", "mode": 1},
            {"label": "Boost", "mode": 2},
        ]))
    );
}

#[tokio::test]
async fn a_binding_that_finds_nothing_costs_only_itself() {
    let template = r#"[
        {"$": "bedroom_lamp.endpoints.1.clusters.OnOff.on_off"},
        {"$": "bedroom_lamp.endpoints.1.clusters.OnOff.of_off"},
        {"$": "porch_light.endpoints"},
        {"$@": "twin"},
        {"$": "nowhere"}
    ]"#;
    let (kiosks, _dir) = kiosks(&[("bedroom", template)]).await;

    let answer = state(&kiosks, "bedroom").await;
    assert_eq!(
        answer["state"],
        json!({
            "bedroom_lamp": {"endpoints": {"1": {"clusters": {"OnOff": {"on_off": true}}}}},
            "porch_light": null,
            "twin": null,
            "nowhere": null,
        })
    );
    let problems = problems(&kiosks, "bedroom");
    assert_eq!(problems.len(), 4, "{problems:?}");
    for problem in [
        "bedroom_lamp has no endpoints.1.clusters.OnOff.of_off",
        "which has not been announced",
        "twin names more than one node",
        "unknown node: nowhere",
    ] {
        assert!(problems.iter().any(|p| p.contains(problem)), "{problems:?}");
    }
}

#[tokio::test]
async fn a_problem_is_logged_when_it_starts_and_when_it_ends() {
    let (kiosks, dir) = house(&[("bedroom", r#"{"$": "bedroom_lamp"}"#)]);
    let path = dir.path().join("log");
    let log = Arc::new(std::fs::File::create(&path).unwrap());
    let subscriber = tracing_subscriber::fmt().with_writer(log).finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    for _ in 0..3 {
        state(&kiosks, "bedroom").await;
    }
    run(&kiosks.engine).await;
    for _ in 0..3 {
        state(&kiosks, "bedroom").await;
    }

    let log = std::fs::read_to_string(path).unwrap();
    let about: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("kiosk bedroom"))
        .collect();
    assert_eq!(about.len(), 2, "{log}");
    assert!(about[0].contains("WARN") && about[0].contains("has not been announced"));
    assert!(about[1].contains("INFO") && about[1].contains("no longer the case"));
}

#[tokio::test]
async fn a_template_is_served_byte_for_byte_by_its_hash() {
    let template = "{ \"root\" :  {} }\n";
    let (kiosks, _dir) = kiosks(&[("bedroom", template)]).await;

    let answer = state(&kiosks, "bedroom").await;
    let hash = answer["template"].as_str().unwrap();
    assert_eq!(
        hash,
        "5f1ac4afbe2287b41723d1b51a44a045df26e906f4eb7151a364dbe5b68cde51"
    );
    let (status, body) = get(&kiosks, &format!("/v1/kiosks/template/{hash}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, template.as_bytes());

    let (status, _) = get(&kiosks, "/v1/kiosks/template/0000").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_template_that_does_not_load_costs_only_its_own_kiosk() {
    let (kiosks, _dir) = kiosks(&[("bedroom", "{}"), ("hallway", "{")]).await;

    state(&kiosks, "bedroom").await;
    let (status, body) = get(&kiosks, "/v1/kiosks/hallway/state").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["message"],
        "the template for hallway could not be loaded"
    );
    let (status, _) = get(&kiosks, "/v1/kiosks/loft/state").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
