use std::sync::Arc;

use crate::Config;
use crate::Engine;
#[cfg(feature = "voice")]
use crate::voice::Voice;

/// The parts of a running hearthd that the HTTP API exposes.
pub struct Services {
    pub engine: Arc<Engine>,
    #[cfg(feature = "voice")]
    pub voice: Option<Arc<Voice>>,
}

impl Services {
    #[cfg_attr(not(feature = "voice"), expect(unused_variables))]
    pub fn new(engine: Arc<Engine>, config: &Config) -> Self {
        Self {
            engine,
            #[cfg(feature = "voice")]
            voice: config.voice.as_ref().map(Voice::new),
        }
    }
}
