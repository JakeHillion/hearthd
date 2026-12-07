//! hearthd voice. A kiosk that hears its wake word streams its microphone
//! here; hearthd transcribes the command that follows through a Wyoming
//! speech-to-text server and gives the kiosk the text to act on. When
//! several kiosks hear the same words, only the closest is given it.

mod api;
mod arrival;
mod code;
mod cohort;
mod config;
mod endpoint;
mod exchange;
mod resample;
#[cfg(test)]
mod room;
mod schedule;
#[cfg(test)]
mod sounds;
#[cfg(test)]
mod tests;
mod timeline;
mod wyoming;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

pub use api::router;
use cohort::Cohort;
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
    /// The cohort that kiosks waking now would join.
    gathering: Mutex<Option<Arc<Cohort>>>,
    /// Held by the one cohort whose kiosks may play codes.
    playing: tokio::sync::Mutex<()>,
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
            gathering: Mutex::default(),
            playing: tokio::sync::Mutex::default(),
        })
    }

    /// Start an exchange for a kiosk whose microphone samples at `rate`.
    fn begin(self: &Arc<Self>, rate: u32) -> Uuid {
        let id = Uuid::new_v4();
        let (exchange, audio) = Exchange::new(id, rate, self.silence);
        let exchange = Arc::new(exchange);
        self.exchanges.lock().unwrap().insert(id, exchange.clone());
        self.gather(&exchange);
        let voice = self.clone();
        tokio::spawn(async move {
            exchange.transcribe(&voice.transcriber, audio).await;
            tokio::time::sleep(RETENTION).await;
            voice.exchanges.lock().unwrap().remove(&id);
        });
        id
    }

    /// Put a kiosk that has just woken with the others that woke with it.
    fn gather(self: &Arc<Self>, exchange: &Arc<Exchange>) {
        let mut gathering = self.gathering.lock().unwrap();
        if gathering
            .as_ref()
            .is_some_and(|cohort| cohort.join(exchange))
        {
            return;
        }
        let cohort = Arc::new(Cohort::open(exchange.clone()));
        *gathering = Some(cohort.clone());
        let voice = self.clone();
        tokio::spawn(async move { cohort.settle(&voice.playing).await });
    }

    fn exchange(&self, id: Uuid) -> Option<Arc<Exchange>> {
        self.exchanges.lock().unwrap().get(&id).cloned()
    }
}
