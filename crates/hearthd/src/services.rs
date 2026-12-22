use std::sync::Arc;

use crate::Config;
use crate::Engine;
use crate::kiosks::Kiosks;
#[cfg(feature = "voice")]
use crate::voice::Voice;

/// The parts of a running hearthd that the HTTP API exposes.
pub struct Services {
    pub engine: Arc<Engine>,
    pub kiosks: Arc<Kiosks>,
    #[cfg(feature = "voice")]
    pub voice: Option<Arc<Voice>>,
}

impl Services {
    pub fn new(engine: Arc<Engine>, config: &Config) -> Self {
        Self {
            kiosks: Kiosks::new(engine.clone(), config),
            engine,
            #[cfg(feature = "voice")]
            voice: config.voice.as_ref().map(Voice::new),
        }
    }
}
