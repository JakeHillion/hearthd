//! hearthd voice. A kiosk that hears its wake word streams its microphone
//! here; hearthd transcribes the command that follows through a Wyoming
//! speech-to-text server and gives the kiosk the text to act on.

mod api;
mod config;
mod endpoint;
mod exchange;
mod resample;
#[cfg(test)]
mod tests;
mod wyoming;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

pub use api::router;
pub use config::Config;
use exchange::Exchange;
use uuid::Uuid;
use wyoming::Transcriber;

/// How long a kiosk can still ask about an exchange that is over.
const RETENTION: Duration = Duration::from_secs(60);

pub struct Voice {
    transcriber: Transcriber,
    silence: Duration,
    exchanges: Mutex<HashMap<Uuid, Arc<Exchange>>>,
}

impl Voice {
    pub fn new(config: &Config) -> Arc<Self> {
        Self::with_transcriber(
            Transcriber::Tcp {
                host: config.transcriber.host.clone(),
                port: config.transcriber.port,
            },
            Duration::from_millis(config.end_of_speech_silence_ms),
        )
    }

    fn with_transcriber(transcriber: Transcriber, silence: Duration) -> Arc<Self> {
        Arc::new(Self {
            transcriber,
            silence,
            exchanges: Mutex::default(),
        })
    }

    /// Start an exchange for a kiosk whose microphone samples at `rate`.
    fn begin(self: &Arc<Self>, rate: u32) -> Uuid {
        let id = Uuid::new_v4();
        let (exchange, audio) = Exchange::new(rate, self.silence);
        let exchange = Arc::new(exchange);
        self.exchanges.lock().unwrap().insert(id, exchange.clone());
        let voice = self.clone();
        tokio::spawn(async move {
            exchange.transcribe(&voice.transcriber, audio).await;
            tokio::time::sleep(RETENTION).await;
            voice.exchanges.lock().unwrap().remove(&id);
        });
        id
    }

    fn exchange(&self, id: Uuid) -> Option<Arc<Exchange>> {
        self.exchanges.lock().unwrap().get(&id).cloned()
    }
}
