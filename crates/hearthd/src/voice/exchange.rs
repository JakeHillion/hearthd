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
use uuid::Uuid;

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
    /// The kiosk keeps uploading: the command is still being spoken, or
    /// hearthd is still working out which kiosk answers it.
    Listening,
    /// Another kiosk answers this command.
    Lost,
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
    /// Set while the kiosk is to loop a code.
    pub(super) code: Option<Cue>,
}

/// A code for a kiosk to loop, and the id it says it has started by.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Cue {
    pub(super) id: Uuid,
    pub(super) index: usize,
}

/// Whether this is the kiosk that answers the command.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    Undecided,
    Won,
    Lost,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transcription {
    Listening,
    Finishing,
    Done,
    Failed,
}

struct Progress {
    transcription: Transcription,
    standing: Standing,
    text: String,
    code: Option<Cue>,
    /// Whether the kiosk has said it is looping `code`.
    playing: bool,
    /// Whether the kiosk is yet to be told to stop the code it was looping.
    stopping: bool,
}

impl Progress {
    fn report(&self) -> Report {
        let status = match (self.transcription, self.standing) {
            (Transcription::Failed, _) => Status::Failed,
            (_, Standing::Lost) => Status::Lost,
            // Until the kiosks are told apart, each one's uploads are still
            // needed, whether or not its command has ended.
            (_, Standing::Undecided) | (Transcription::Listening, _) => Status::Listening,
            (Transcription::Finishing, Standing::Won) => Status::Finishing,
            (Transcription::Done, Standing::Won) => Status::Final,
        };
        let text = match status {
            Status::Lost => String::new(),
            _ => self.text.clone(),
        };
        Report {
            status,
            text,
            code: self.code,
        }
    }
}

/// An upload that does not start where the previous one ended.
pub(super) struct Gap;

/// When a sample of a recording was captured, on the NTP time kiosks
/// discipline their clocks to.
#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub(super) sample: usize,
    /// Nanoseconds since the Unix epoch.
    pub(super) nanos: i64,
    /// How far out `nanos` may be.
    pub(super) error: u64,
}

pub(super) struct Exchange {
    id: Uuid,
    rate: u32,
    intake: Mutex<Intake>,
    progress: watch::Sender<Progress>,
}

struct Intake {
    /// Samples received so far, at the kiosk's rate.
    received: usize,
    resampler: Resampler,
    endpoint: Endpoint,
    /// The command's audio at 16 kHz, on its way to the transcriber. Closed
    /// once the command has ended.
    command: Option<mpsc::UnboundedSender<Vec<i16>>>,
    /// How many samples had been uploaded when the kiosk was last told to
    /// stop its code: everything after may be quiet.
    quiet: usize,
    /// The latest upload's [`Stamp`], if the kiosk gives them.
    stamp: Option<Stamp>,
    /// Kept until the kiosks have been told apart.
    recording: Option<Recording>,
    // TODO: remove me. Everything the kiosk uploads, for analysis.
    dump: Option<std::fs::File>,
}

/// What a kiosk has uploaded.
#[derive(Default)]
struct Recording {
    /// Everything, at the kiosk's rate.
    audio: Vec<i16>,
    /// The same at 16 kHz, up to the end of the command.
    speech: Vec<i16>,
    /// Where in `speech` the audio from before the command ends.
    wake_word_end: usize,
}

/// A kiosk's recording at 16 kHz, and where in it the audio from before the
/// command ends, which is just after the wake word.
#[derive(Default)]
pub(super) struct WakeWord {
    pub(super) speech: Vec<i16>,
    pub(super) end: usize,
}

impl Exchange {
    /// The exchange, and the command audio that [`Exchange::transcribe`]
    /// takes.
    pub(super) fn new(
        id: Uuid,
        rate: u32,
        silence: Duration,
    ) -> (Self, mpsc::UnboundedReceiver<Vec<i16>>) {
        let (command, audio) = mpsc::unbounded_channel();
        let exchange = Self {
            id,
            rate,
            intake: Mutex::new(Intake {
                received: 0,
                resampler: Resampler::new(rate),
                endpoint: Endpoint::new(silence),
                command: Some(command),
                quiet: 0,
                stamp: None,
                recording: Some(Recording::default()),
                // TODO: remove me.
                dump: dump(id, rate),
            }),
            progress: watch::Sender::new(Progress {
                transcription: Transcription::Listening,
                standing: Standing::Undecided,
                text: String::new(),
                code: None,
                playing: false,
                stopping: false,
            }),
        };
        (exchange, audio)
    }

    pub(super) fn id(&self) -> Uuid {
        self.id
    }

    pub(super) fn rate(&self) -> u32 {
        self.rate
    }

    pub(super) fn report(&self) -> Report {
        self.progress.borrow().report()
    }

    /// The report once the exchange is over for the kiosk.
    pub(super) async fn outcome(&self) -> Report {
        let over = |status| matches!(status, Status::Final | Status::Lost | Status::Failed);
        self.wait(|progress| over(progress.report().status)).await;
        self.report()
    }

    async fn wait(&self, mut met: impl FnMut(&Progress) -> bool) {
        let mut progress = self.progress.subscribe();
        // The sender is `self`, so it cannot have gone.
        drop(progress.wait_for(|progress| met(progress)).await);
    }

    /// Take an upload that starts at sample `first`. The upload that starts
    /// at zero is the audio from before the wake word was detected; the
    /// command is everything after it.
    pub(super) fn receive(
        &self,
        first: usize,
        samples: &[i16],
        stamp: Option<Stamp>,
    ) -> Result<Report, Gap> {
        let mut intake = self.intake.lock().unwrap();
        let end = first.checked_add(samples.len()).ok_or(Gap)?;
        if first > intake.received || (first < intake.received && end > intake.received) {
            return Err(Gap);
        }
        if first == intake.received {
            // TODO: remove me.
            if let Some(file) = &mut intake.dump {
                let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                if let Err(error) = std::io::Write::write_all(file, &bytes) {
                    tracing::warn!(exchange = %self.id, "voice dump failed: {error}");
                }
            }
            intake.received = end;
            intake.stamp = stamp.or(intake.stamp);
            intake.take(first == 0, samples);
            if intake.command.is_none() {
                self.progress.send_if_modified(|progress| {
                    let ended = progress.transcription == Transcription::Listening;
                    if ended {
                        progress.transcription = Transcription::Finishing;
                    }
                    ended
                });
            }
        }
        let mut report = None;
        let mut told = false;
        self.progress.send_if_modified(|progress| {
            report = Some(progress.report());
            told = progress.stopping;
            progress.stopping = false;
            false
        });
        // This answer tells the kiosk to stop, so what it uploads next is
        // the first that may be quiet.
        if told {
            intake.quiet = intake.received;
        }
        Ok(report.unwrap())
    }

    /// Send the command's audio to the transcriber and publish what it
    /// hears, until the exchange is over or another kiosk is to answer.
    pub(super) async fn transcribe(
        &self,
        transcriber: &Transcriber,
        audio: mpsc::UnboundedReceiver<Vec<i16>>,
    ) {
        let outcome = tokio::select! {
            outcome = self.converse(transcriber, audio) => Some(outcome),
            () = self.wait(|progress| progress.standing == Standing::Lost) => None,
        };
        // Whatever arrives from now on has nowhere to go.
        self.intake.lock().unwrap().command = None;
        self.progress.send_modify(|progress| match outcome {
            Some(Ok(text)) => {
                progress.transcription = Transcription::Done;
                progress.text = text;
            }
            Some(Err(error)) => {
                tracing::warn!(exchange = %self.id, "voice exchange failed: {error}");
                progress.transcription = Transcription::Failed;
            }
            None => {}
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
        self.progress.send_modify(|progress| progress.text = text);
    }

    pub(super) fn failed(&self) -> bool {
        self.progress.borrow().transcription == Transcription::Failed
    }

    /// How many samples had been uploaded when the kiosk was last told to
    /// stop its code, unless it is yet to be told.
    pub(super) fn quiet_from(&self) -> Option<usize> {
        let intake = self.intake.lock().unwrap();
        (!self.progress.borrow().stopping).then_some(intake.quiet)
    }

    /// When the recording's first sample was captured, in nanoseconds of NTP
    /// time, and how far out that may be, from the latest upload's stamp.
    pub(super) fn began(&self) -> Option<(f64, u64)> {
        let stamp = self.intake.lock().unwrap().stamp?;
        let since = stamp.sample as f64 * 1e9 / f64::from(self.rate);
        Some((stamp.nanos as f64 - since, stamp.error))
    }

    /// How many samples have been uploaded.
    pub(super) fn received(&self) -> usize {
        self.intake.lock().unwrap().received
    }

    /// What has been uploaded since sample `mark`, at the kiosk's rate.
    /// Nothing once the kiosks have been told apart, or before `mark` has
    /// been uploaded.
    pub(super) fn recorded_since(&self, mark: usize) -> Vec<i16> {
        let intake = self.intake.lock().unwrap();
        let recording = intake.recording.as_ref();
        let since = recording.and_then(|recording| recording.audio.get(mark..));
        since.map_or_else(Vec::new, <[i16]>::to_vec)
    }

    /// The part of the recording that holds the wake word. Nothing once the
    /// kiosks have been told apart.
    pub(super) fn wake_word(&self) -> WakeWord {
        let intake = self.intake.lock().unwrap();
        let recording = intake.recording.as_ref();
        recording.map_or_else(WakeWord::default, |recording| WakeWord {
            speech: recording.speech.clone(),
            end: recording.wake_word_end,
        })
    }

    /// Ask the kiosk to loop code `index`, and give it `patience` to say
    /// that it has started. One that does not is asked to stop.
    pub(super) async fn play(&self, index: usize, patience: Duration) -> bool {
        let id = Uuid::new_v4();
        self.progress.send_modify(|progress| {
            progress.code = Some(Cue { id, index });
            progress.playing = false;
        });
        let started = self.wait(|progress| progress.playing);
        let started = tokio::time::timeout(patience, started).await.is_ok();
        if !started {
            self.silence();
        }
        started
    }

    /// The kiosk says it has started looping the code it was given as `id`.
    pub(super) fn started(&self, id: Uuid) -> bool {
        let mut asked = false;
        self.progress.send_if_modified(|progress| {
            asked = progress.code.is_some_and(|code| code.id == id);
            let changed = asked && !progress.playing;
            progress.playing |= asked;
            changed
        });
        asked
    }

    /// Ask the kiosk to stop looping its code.
    pub(super) fn silence(&self) {
        self.progress.send_if_modified(|progress| {
            let playing = progress.code.is_some();
            progress.code = None;
            progress.playing = false;
            progress.stopping |= playing;
            playing
        });
    }

    pub(super) fn decide(&self, standing: Standing) {
        // TODO: remove me.
        let decided = match standing {
            Standing::Undecided => "undecided",
            Standing::Won => "won",
            Standing::Lost => "lost",
        };
        tracing::info!(exchange = %self.id, decided, "voice debug: decided");
        self.intake.lock().unwrap().recording = None;
        self.progress
            .send_modify(|progress| progress.standing = standing);
    }
}

// TODO: remove me. Leaks a file per exchange in hearthd's /tmp, holding
// every sample the kiosk uploads as raw 16-bit little-endian mono.
fn dump(id: Uuid, rate: u32) -> Option<std::fs::File> {
    if cfg!(test) {
        return None;
    }
    let path = std::env::temp_dir().join(format!("hearthd-voice-{id}-{rate}hz.s16le"));
    match std::fs::File::create(&path) {
        Ok(file) => {
            tracing::info!(exchange = %id, path = %path.display(), "voice debug: dumping uploads");
            Some(file)
        }
        Err(error) => {
            tracing::warn!(exchange = %id, "voice dump failed: {error}");
            None
        }
    }
}

impl Intake {
    fn take(&mut self, before_command: bool, samples: &[i16]) {
        if let Some(recording) = &mut self.recording {
            recording.audio.extend_from_slice(samples);
        }
        let Some(command) = &self.command else {
            return;
        };
        let mut speech = Vec::new();
        self.resampler.process(samples, &mut speech);
        if let Some(recording) = &mut self.recording {
            recording.speech.extend_from_slice(&speech);
            if before_command {
                recording.wake_word_end = recording.speech.len();
            }
        }
        if before_command {
            self.endpoint.prime(&speech);
            return;
        }
        let ended = self.endpoint.push(&speech);
        if let Some(command_end) = ended {
            speech.truncate(command_end);
        }
        // Nothing is listening once the exchange has failed or lost.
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
