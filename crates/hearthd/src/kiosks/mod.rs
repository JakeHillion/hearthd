//! hearthd kiosks. Each kiosk draws a dashboard from a template that hearthd
//! gives it, filled in with the state of the nodes the template binds.

mod api;
mod config;
mod template;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::sync::Mutex;

pub use api::router;
pub use config::Config;
use serde_json::Map;
use serde_json::Value;
use template::Template;
use tokio::sync::watch;

use crate::Engine;
use crate::State;

pub struct Kiosks {
    engine: Arc<Engine>,
    /// By name; `None` where the template could not be loaded.
    kiosks: HashMap<String, Option<Kiosk>>,
    /// Whether requests being held are to be answered now.
    closing: watch::Sender<bool>,
}

struct Kiosk {
    template: Template,
    /// What was wrong with the bindings when last asked, so that each
    /// problem is logged when it starts and ends and not on every request.
    problems: Mutex<BTreeSet<String>>,
}

impl Kiosks {
    /// Load every kiosk's template. One that cannot be loaded costs only its
    /// own kiosk.
    pub fn new(engine: Arc<Engine>, config: &crate::Config) -> Arc<Self> {
        let kiosks = config
            .kiosks
            .iter()
            .map(|(name, config)| {
                let kiosk = match load(&config.template) {
                    Ok(template) => Some(Kiosk {
                        template,
                        problems: Mutex::default(),
                    }),
                    Err(error) => {
                        tracing::warn!(
                            "kiosk {name} has no dashboard: failed to load its template {}: {error}",
                            config.template
                        );
                        None
                    }
                };
                (name.clone(), kiosk)
            })
            .collect();
        Arc::new(Self {
            engine,
            kiosks,
            closing: watch::Sender::default(),
        })
    }

    /// Stop holding requests, as the server waits for them all to be answered
    /// before it shuts down.
    pub fn close(&self) {
        self.closing.send_replace(true);
    }
}

impl Kiosk {
    /// What the template of this kiosk, called `name`, binds in
    /// `engine_state`, logging any change in what is wrong with it.
    fn state(&self, name: &str, engine_state: &State) -> Map<String, Value> {
        let (state, problems) = self.template.bound(engine_state);
        let mut known = self.problems.lock().unwrap();
        for problem in problems.difference(&known) {
            tracing::warn!("kiosk {name}: {problem}");
        }
        for problem in known.difference(&problems) {
            tracing::info!("kiosk {name}: no longer the case: {problem}");
        }
        *known = problems;
        state
    }
}

impl Template {
    /// What the template binds in `engine_state`, and what is wrong with its
    /// bindings.
    fn bound(&self, engine_state: &State) -> (Map<String, Value>, BTreeSet<String>) {
        let mut problems = BTreeSet::new();
        let state = self
            .bindings
            .iter()
            .map(|(name, paths)| {
                let mut selected = Value::Null;
                match node(engine_state, name) {
                    Ok(value) => {
                        for path in paths {
                            let found = path.iter().try_fold(&value, |at, field| get(at, field));
                            let Some(found) = found else {
                                problems.insert(format!("{name} has no {}", path.join(".")));
                                continue;
                            };
                            slot(&value, path, &mut selected).clone_from(found);
                        }
                    }
                    Err(error) => {
                        problems.insert(error.to_string());
                    }
                }
                (name.clone(), selected)
            })
            .collect();
        (state, problems)
    }
}

/// What `value` holds at `segment`: a field of an object, or an index into an
/// array.
fn get<'a>(value: &'a Value, segment: &str) -> Option<&'a Value> {
    match value {
        Value::Array(items) => items.get(segment.parse::<usize>().ok()?),
        _ => value.get(segment),
    }
}

/// The place in `selected` for what `value` holds at `path`, which must exist.
/// An array keeps its length, with `null` for the items not selected, so that
/// the path leads to the same item in both.
fn slot<'a>(mut value: &Value, path: &[String], mut selected: &'a mut Value) -> &'a mut Value {
    for segment in path {
        selected = match value {
            Value::Array(items) => {
                if selected.is_null() {
                    *selected = Value::Array(vec![Value::Null; items.len()]);
                }
                &mut selected[segment.parse::<usize>().unwrap()]
            }
            _ => &mut selected[segment],
        };
        value = get(value, segment).unwrap();
    }
    selected
}

fn node(state: &State, name: &str) -> Result<Value, Box<dyn Error>> {
    let node_id = state.resolve(name)?;
    let node = state
        .nodes
        .get(&node_id)
        .ok_or_else(|| format!("{name} is node {node_id}, which has not been announced"))?;
    Ok(serde_json::to_value(node)?)
}

fn load(path: &str) -> Result<Template, Box<dyn Error>> {
    Ok(Template::parse(std::fs::read(path)?)?)
}
