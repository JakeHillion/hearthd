//! A kiosk's template, and what it asks for.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use axum::body::Bytes;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

/// The fields asked for of one name, each as the path to it. An empty path
/// is everything.
pub type Paths = BTreeSet<Vec<String>>;

pub struct Template {
    /// The file as it was read, which is what `hash` is of.
    pub body: Bytes,
    /// SHA-256 of the body, in hex.
    pub hash: String,
    /// What the template binds, by the name each path starts with.
    pub bindings: BTreeMap<String, Paths>,
}

impl Template {
    pub fn parse(body: Vec<u8>) -> serde_json::Result<Self> {
        let document = serde_json::from_slice(&body)?;
        let mut bindings = BTreeMap::new();
        collect(&document, &mut bindings);
        Ok(Self {
            hash: format!("{:x}", Sha256::digest(&body)),
            body: body.into(),
            bindings,
        })
    }
}

/// Gather every binding in `value`: an object whose only key is `$` or `$@`.
fn collect(value: &Value, bindings: &mut BTreeMap<String, Paths>) {
    match value {
        Value::Object(object) => {
            if let Some(path) = binding(object) {
                let mut segments = path.split('.').map(str::to_string);
                let name = segments.next().unwrap_or_default();
                bindings.entry(name).or_default().insert(segments.collect());
                return;
            }
            object.values().for_each(|value| collect(value, bindings));
        }
        Value::Array(array) => array.iter().for_each(|value| collect(value, bindings)),
        _ => {}
    }
}

fn binding(object: &serde_json::Map<String, Value>) -> Option<&str> {
    if object.len() != 1 {
        return None;
    }
    object.get("$").or_else(|| object.get("$@"))?.as_str()
}
