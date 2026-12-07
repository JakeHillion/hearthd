//! One kiosk's side of a voice command, from its wake word to the transcript.

use std::future::Future;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::endpoint::Endpoint;
use super::resample::Resampler;
use super::wyoming;
use super::wyoming::Transcriber;
use super::wyoming::Transcript;

/// A kiosk that stops uploading mid-command has gone away.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the transcriber may take over any one step: accepting audio, or
/// producing the final transcript once it has it all.
const TRANSCRIBER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    /// The command is still being spoken; the kiosk keeps uploading.
    Listening,
    /// The command has ended and the final transcript is on its way.
    Finishing,
    /// `text` is the whole command.
    Final,
    Failed,
}

/// What a kiosk is told about its exchange.
#[derive(Clone, Serialize)]
pub(super) struct Report {
    pub(super) status: Status,
    /// The transcript so far. Each report's text replaces the last.
    pub(super) text: String,
}

/// An upload that does not start where the previous one ended.
pub(super) struct Gap;

pub(super) struct Exchange {
    intake: Mutex<Intake>,
    report: watch::Sender<Report>,
}

struct Intake {
    /// Samples received so far, at the kiosk's rate.
    received: usize,
    resampler: Resampler,
    endpoint: Endpoint,
    /// The command's audio at 16 kHz, on its way to the transcriber. Closed
    /// once the command has ended.
    command: Option<mpsc::UnboundedSender<Vec<i16>>>,
}

impl Exchange {
    /// The exchange, and the command audio that [`Exchange::transcribe`]
    /// takes.
    pub(super) fn new(rate: u32, silence: Duration) -> (Self, mpsc::UnboundedReceiver<Vec<i16>>) {
        let (command, audio) = mpsc::unbounded_channel();
        let exchange = Self {
            intake: Mutex::new(Intake {
                received: 0,
                resampler: Resampler::new(rate),
                endpoint: Endpoint::new(silence),
                command: Some(command),
            }),
            report: watch::Sender::new(Report {
                status: Status::Listening,
                text: String::new(),
            }),
        };
        (exchange, audio)
    }

    pub(super) fn report(&self) -> Report {
        self.report.borrow().clone()
    }

    /// The report once the exchange is over for the kiosk.
    pub(super) async fn outcome(&self) -> Report {
        let mut reports = self.report.subscribe();
        let settled = |report: &Report| matches!(report.status, Status::Final | Status::Failed);
        // The sender is `self`, so it cannot have gone.
        let outcome = reports.wait_for(settled).await.unwrap();
        outcome.clone()
    }

    /// Take an upload that starts at sample `first`. The upload that starts
    /// at zero is the audio from before the wake word was detected; the
    /// command is everything after it.
    pub(super) fn receive(&self, first: usize, samples: &[i16]) -> Result<Report, Gap> {
        let mut intake = self.intake.lock().unwrap();
        let end = first.checked_add(samples.len()).ok_or(Gap)?;
        if first > intake.received || (first < intake.received && end > intake.received) {
            return Err(Gap);
        }
        if first == intake.received {
            intake.received = end;
            intake.take(first == 0, samples);
            if intake.command.is_none() {
                self.report.send_if_modified(|report| {
                    let ended = report.status == Status::Listening;
                    if ended {
                        report.status = Status::Finishing;
                    }
                    ended
                });
            }
        }
        Ok(self.report())
    }

    /// Send the command's audio to the transcriber and publish what it
    /// hears, until the exchange is over.
    pub(super) async fn transcribe(
        &self,
        transcriber: &Transcriber,
        audio: mpsc::UnboundedReceiver<Vec<i16>>,
    ) {
        let outcome = self.converse(transcriber, audio).await;
        // Whatever arrives after a failure has nowhere to go.
        self.intake.lock().unwrap().command = None;
        self.report.send_modify(|report| match outcome {
            Ok(text) => {
                report.status = Status::Final;
                report.text = text;
            }
            Err(error) => {
                tracing::warn!("voice exchange failed: {error}");
                report.status = Status::Failed;
            }
        });
    }

    async fn converse(
        &self,
        transcriber: &Transcriber,
        mut audio: mpsc::UnboundedReceiver<Vec<i16>>,
    ) -> io::Result<String> {
        let (reader, mut writer) = transcriber.connect().await?;
        patiently(wyoming::begin(&mut writer)).await?;
        let mut transcripts = Transcripts::read(reader);
        let mut upload_due = Instant::now() + UPLOAD_TIMEOUT;
        loop {
            tokio::select! {
                samples = audio.recv() => match samples {
                    Some(samples) => {
                        patiently(wyoming::audio(&mut writer, &samples)).await?;
                        upload_due = Instant::now() + UPLOAD_TIMEOUT;
                    }
                    None => break,
                },
                // A transcriber that judges the end of the command itself
                // can finish before hearthd does.
                transcript = transcripts.next() => match transcript? {
                    Transcript::Final(text) => return Ok(text),
                    partial => self.publish(partial),
                },
                () = tokio::time::sleep_until(upload_due) => {
                    return Err(io::Error::other("the kiosk stopped uploading"));
                }
            }
        }
        patiently(wyoming::end(&mut writer)).await?;
        let last = async {
            loop {
                match transcripts.next().await? {
                    Transcript::Final(text) => return Ok::<_, io::Error>(text),
                    partial => self.publish(partial),
                }
            }
        };
        patiently(last).await
    }

    fn publish(&self, transcript: Transcript) {
        let (Transcript::Partial(text) | Transcript::Final(text)) = transcript;
        self.report.send_modify(|report| report.text = text);
    }
}

impl Intake {
    fn take(&mut self, before_command: bool, samples: &[i16]) {
        let Some(command) = &self.command else {
            return;
        };
        let mut speech = Vec::new();
        self.resampler.process(samples, &mut speech);
        if before_command {
            self.endpoint.prime(&speech);
            return;
        }
        let ended = self.endpoint.push(&speech);
        if let Some(command_end) = ended {
            speech.truncate(command_end);
        }
        // The transcriber's side only closes when the exchange has failed.
        let _ = command.send(speech);
        if ended.is_some() {
            self.command = None;
        }
    }
}

/// Give the transcriber [`TRANSCRIBER_TIMEOUT`] over `step`.
async fn patiently<T>(step: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(TRANSCRIBER_TIMEOUT, step).await?
}

/// The transcripts a speech-to-text server sends, read on a task of their
/// own so that waiting for the next one can be abandoned and resumed.
struct Transcripts {
    received: mpsc::UnboundedReceiver<io::Result<Transcript>>,
    reader: JoinHandle<()>,
}

impl Transcripts {
    fn read(mut reader: wyoming::Reader) -> Self {
        let (sender, received) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            loop {
                let transcript = match wyoming::read_event(&mut reader).await {
                    Ok(Some(event)) => match event.transcript() {
                        Some(transcript) => Ok(transcript),
                        None => continue,
                    },
                    Ok(None) => Err(io::ErrorKind::UnexpectedEof.into()),
                    Err(error) => Err(error),
                };
                let over = transcript.is_err();
                if sender.send(transcript).is_err() || over {
                    return;
                }
            }
        });
        Self { received, reader }
    }

    async fn next(&mut self) -> io::Result<Transcript> {
        match self.received.recv().await {
            Some(transcript) => transcript,
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

impl Drop for Transcripts {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
