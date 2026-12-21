use std::sync::Arc;

use crate::Engine;

/// The parts of a running hearthd that the HTTP API exposes.
pub struct Services {
    pub engine: Arc<Engine>,
}

impl Services {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
    }
}
