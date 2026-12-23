//! Peer index and job dispatching.
//!
//! The scheduler keeps every connected peer with its score and state. Incoming
//! jobs are split into work items (one per part) and queued. The dispatcher hands
//! each item to the free peer with the highest speech score:
//!
//! 1. it sends an offer ("are you there?") and, encrypted for exactly this peer, the
//!    text right behind it: waiting for the answer first would cost a round trip,
//! 2. moves on to another peer unless this one accepts,
//! 3. collects the audio and puts the parts together in order,
//! 4. retries on another peer if the peer declines, times out or disconnects.
//!
//! A peer works on at most one item at a time.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use phonarelay_protocol::crypto::{self, SessionKeys};
use phonarelay_protocol::frames::{AudioChunk, bytes_to_pcm};
use phonarelay_protocol::messages::{
    BenchmarkRequest, BenchmarkResult, DECLINE_BUSY, DECLINE_VOICE_MISSING, DeviceInfo, ServerMessage, decode_sealed,
    encode_sealed,
};
use phonarelay_protocol::speech::{self, SpeechOptions, SpeechResult, SpeechTask, duration_ms};
use phonarelay_protocol::voices::VoiceSpec;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::ServerConfig;
use crate::db::{Db, PartRecord, Write};
use crate::library::Library;

/// How long a peer that declined with "busy" is skipped.
const BUSY_COOLDOWN: Duration = Duration::from_secs(2);

/// The same for a peer that finished a job just before. It is not really busy: older
/// clients reported a job as done slightly before they were free again themselves.
const FINISHING_COOLDOWN: Duration = Duration::from_millis(15);
const FINISHING: Duration = Duration::from_millis(500);

/// Something to send to a peer's WebSocket.
#[derive(Debug)]
pub enum Outbound {
    Json(ServerMessage),
    Close,
}

/// A peer's answer to an offer.
#[derive(Debug, Clone)]
pub struct OfferAnswer {
    pub accept: bool,
    pub reason: Option<String>,
}

/// What a peer reports while working on an item.
#[derive(Debug)]
pub enum PartEvent {
    Audio(Vec<i16>),
    Finished(SpeechResult),
    Failed { error: String, retryable: bool },
}

/// An item a peer is currently working on.
pub struct ActiveJob {
    keys: Arc<SessionKeys>,
    last_seq: Mutex<Option<u32>>,
    /// The peer sends its audio with a format byte, see [`speech::encode_audio`].
    coded: bool,
    events: mpsc::UnboundedSender<PartEvent>,
}

/// One live connection of a peer.
pub struct PeerConn {
    pub id: Uuid,
    pub name: String,
    pub public_key: [u8; 32],
    pub tx: mpsc::Sender<Outbound>,
    pub closed: CancellationToken,
    /// The peer can send compressed audio.
    pub coded_audio: bool,
    /// The peer shows its score and wants to hear about changes.
    pub wants_score: bool,
    pending_offers: Mutex<HashMap<Uuid, oneshot::Sender<OfferAnswer>>>,
    active: Mutex<HashMap<Uuid, Arc<ActiveJob>>>,
}

/// Errors while handling a peer's result messages.
#[derive(Debug, thiserror::Error)]
pub enum ResultError {
    #[error("unknown job")]
    UnknownJob,
    #[error("invalid encoding")]
    Encoding,
    #[error("malformed audio frame")]
    Frame,
    #[error("unexpected sequence number")]
    Sequence,
    #[error(transparent)]
    Crypto(#[from] crypto::CryptoError),
    #[error("invalid payload: {0}")]
    Payload(#[from] serde_json::Error),
}

impl PeerConn {
    pub fn new(id: Uuid, name: String, public_key: [u8; 32], tx: mpsc::Sender<Outbound>) -> Self {
        Self {
            id,
            name,
            public_key,
            tx,
            closed: CancellationToken::new(),
            coded_audio: false,
            wants_score: false,
            pending_offers: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
        }
    }

    /// Sends an offer with the text behind it and waits for the answer.
    async fn offer(&self, messages: [ServerMessage; 2], job_id: Uuid, timeout: Duration) -> Option<OfferAnswer> {
        let (tx, rx) = oneshot::channel();
        self.pending_offers.lock().unwrap().insert(job_id, tx);
        let answer = async {
            for message in messages {
                self.tx.send(Outbound::Json(message)).await.ok()?;
            }
            tokio::select! {
                answer = rx => answer.ok(),
                () = self.closed.cancelled() => None,
                () = tokio::time::sleep(timeout) => None,
            }
        }
        .await;
        self.pending_offers.lock().unwrap().remove(&job_id);
        answer
    }

    /// Called by the WebSocket handler for an `offer_reply`.
    pub fn resolve_offer(&self, job_id: Uuid, answer: OfferAnswer) {
        if let Some(tx) = self.pending_offers.lock().unwrap().remove(&job_id) {
            let _ = tx.send(answer);
        }
    }

    fn register(&self, job_id: Uuid, job: Arc<ActiveJob>) {
        self.active.lock().unwrap().insert(job_id, job);
    }

    fn unregister(&self, job_id: Uuid) {
        self.active.lock().unwrap().remove(&job_id);
    }

    fn active_job(&self, job_id: Uuid) -> Result<Arc<ActiveJob>, ResultError> {
        self.active
            .lock()
            .unwrap()
            .get(&job_id)
            .cloned()
            .ok_or(ResultError::UnknownJob)
    }

    fn open(
        &self,
        job_id: Uuid,
        seq: u32,
        last: bool,
        sealed: &[u8],
    ) -> Result<(Arc<ActiveJob>, Vec<u8>), ResultError> {
        let job = self.active_job(job_id)?;
        let plain = {
            let mut last_seq = job.last_seq.lock().unwrap();
            // Without a gap, so no piece of the audio can go missing unnoticed.
            if seq != last_seq.map_or(0, |l| l + 1) {
                return Err(ResultError::Sequence);
            }
            let plain = job.keys.open_audio(seq, last, sealed)?;
            *last_seq = Some(seq);
            plain
        };
        Ok((job, plain))
    }

    /// Called by the WebSocket handler for a binary frame: a piece of speech.
    pub fn handle_audio(&self, frame: &[u8]) -> Result<(), ResultError> {
        let chunk = AudioChunk::decode(frame)
            .filter(|c| !c.last)
            .ok_or(ResultError::Frame)?;
        let (job, plain) = match self.open(chunk.job_id, chunk.seq, false, &chunk.ciphertext) {
            Ok(opened) => opened,
            // Audio that was on its way when the job was cancelled.
            Err(ResultError::UnknownJob) => return Ok(()),
            Err(e) => {
                self.handle_failed(chunk.job_id, format!("invalid audio: {e}"), true);
                return Err(e);
            }
        };
        let pcm = if job.coded {
            speech::decode_audio(&plain)
        } else {
            Some(bytes_to_pcm(&plain))
        };
        let Some(pcm) = pcm else {
            self.handle_failed(chunk.job_id, "invalid audio: unknown format".into(), true);
            return Err(ResultError::Frame);
        };
        let _ = job.events.send(PartEvent::Audio(pcm));
        Ok(())
    }

    /// Called by the WebSocket handler for the final report.
    pub fn handle_finished(&self, job_id: Uuid, seq: u32, sealed: &str) -> Result<(), ResultError> {
        let bytes = decode_sealed(sealed).ok_or(ResultError::Encoding)?;
        let (job, plain) = self.open(job_id, seq, true, &bytes)?;
        let result: SpeechResult = serde_json::from_slice(&plain)?;
        let _ = job.events.send(PartEvent::Finished(result));
        Ok(())
    }

    /// Called by the WebSocket handler when the peer reports a failure.
    pub fn handle_failed(&self, job_id: Uuid, error: String, retryable: bool) {
        if let Ok(job) = self.active_job(job_id) {
            let _ = job.events.send(PartEvent::Failed { error, retryable });
        }
    }
}

/// Live events of a job, consumed by the API handler.
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    Assigned {
        part: usize,
        peer: String,
    },
    PartDone {
        part: usize,
        audio_ms: u64,
    },
    /// The next piece of the audio, in order. Only for jobs with `stream`.
    Audio(Vec<i16>),
}

/// The finished audio of a job.
#[derive(Debug, Default)]
pub struct Speech {
    /// Empty for jobs with `stream`: their audio was sent as events.
    pub pcm: Vec<i16>,
    pub samples: u64,
}

/// Puts the audio of all parts together in the order of the text, whatever order
/// the peers finish in.
#[derive(Default)]
struct Assembly {
    parts: Vec<PartAudio>,
    /// The first part that is not complete yet.
    front: usize,
    /// Samples of the front part that were already passed on.
    passed_on: usize,
    samples: u64,
}

#[derive(Default, Clone)]
struct PartAudio {
    /// Audio that was not passed on yet.
    pending: Vec<i16>,
    /// Audio to drop because an earlier attempt already delivered it.
    skip: usize,
    done: bool,
}

type Outcome = Result<Speech, String>;

/// Restricts which peers may take a job (chosen by the API caller).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerFilter {
    /// Peer ids or names the job is meant for.
    pub only: Vec<String>,
    /// With `only`: fall back to any peer when none of them is connected or all declined.
    pub prefer: bool,
    /// Peer ids or names that must never get the job.
    pub exclude: Vec<String>,
}

impl PeerFilter {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.only.is_empty() && self.exclude.is_empty()
    }

    /// Whether the job must run on one of the listed peers (no fallback).
    fn requires(&self) -> bool {
        !self.only.is_empty() && !self.prefer
    }

    fn matches(entry: &str, id: Uuid, name: &str) -> bool {
        entry.eq_ignore_ascii_case(&id.to_string()) || entry == name || entry.eq_ignore_ascii_case(name)
    }

    fn excluded(&self, id: Uuid, name: &str) -> bool {
        self.exclude.iter().any(|e| Self::matches(e, id, name))
    }

    fn listed(&self, id: Uuid, name: &str) -> bool {
        self.only.iter().any(|e| Self::matches(e, id, name))
    }

    /// Whether a peer may be used at all (ignoring the `prefer` fallback).
    fn allows(&self, id: Uuid, name: &str) -> bool {
        !self.excluded(id, name) && (self.only.is_empty() || self.listed(id, name))
    }

    /// Whether a peer could end up with the job, counting the `prefer` fallback.
    fn may_use(&self, id: Uuid, name: &str) -> bool {
        if self.prefer {
            !self.excluded(id, name)
        } else {
            self.allows(id, name)
        }
    }
}

/// Where the time of a job went, for the caller's `Server-Timing` header.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Timings {
    /// From the request to the offer: waiting for a free peer.
    pub queue: Option<Duration>,
    /// From the offer to the first audio.
    pub first_audio: Option<Duration>,
    /// From the offer to the end of the audio.
    pub peer: Option<Duration>,
    /// The part of `peer` that the peer itself needed to speak. The rest is the network.
    pub engine: Option<Duration>,
}

/// What to say and how.
#[derive(Debug, Clone)]
pub struct JobSpec {
    pub voice: VoiceSpec,
    pub options: SpeechOptions,
    /// The text, cut into the parts that may be spoken by different peers.
    pub parts: Vec<String>,
    /// Pass the audio on while it is produced instead of collecting it.
    pub stream: bool,
    pub peers: PeerFilter,
}

/// A request to say a text.
pub struct Job {
    pub id: Uuid,
    pub voice: VoiceSpec,
    pub options: SpeechOptions,
    pub parts: Vec<String>,
    pub text_chars: u64,
    pub created: Instant,
    pub cancel: CancellationToken,
    pub peers: PeerFilter,
    stream: bool,
    assembly: Mutex<Assembly>,
    events: mpsc::UnboundedSender<JobEvent>,
    outcome: Mutex<Option<oneshot::Sender<Outcome>>>,
    first_assigned: Mutex<Option<Instant>>,
    timings: Mutex<Timings>,
}

/// Handles the caller keeps for a submitted job.
pub struct JobHandle {
    pub job: Arc<Job>,
    pub events: mpsc::UnboundedReceiver<JobEvent>,
    pub outcome: oneshot::Receiver<Outcome>,
}

impl Job {
    pub fn create(spec: JobSpec) -> JobHandle {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let job = Arc::new(Self {
            id: Uuid::new_v4(),
            voice: spec.voice,
            options: spec.options,
            text_chars: spec.parts.iter().map(|p| p.chars().count() as u64).sum(),
            assembly: Mutex::new(Assembly {
                parts: vec![PartAudio::default(); spec.parts.len()],
                ..Assembly::default()
            }),
            parts: spec.parts,
            created: Instant::now(),
            cancel: CancellationToken::new(),
            peers: spec.peers,
            stream: spec.stream,
            events: events_tx,
            outcome: Mutex::new(Some(outcome_tx)),
            first_assigned: Mutex::new(None),
            timings: Mutex::new(Timings::default()),
        });
        JobHandle {
            job,
            events: events_rx,
            outcome: outcome_rx,
        }
    }

    pub fn is_done(&self) -> bool {
        self.cancel.is_cancelled() || self.outcome.lock().unwrap().is_none()
    }

    /// Time from submission until the first part was accepted by a peer.
    pub fn queue_time(&self) -> Option<Duration> {
        self.first_assigned
            .lock()
            .unwrap()
            .map(|t| t.duration_since(self.created))
    }

    /// Where the time went so far. Of a split job, the part that took longest counts.
    pub fn timings(&self) -> Timings {
        *self.timings.lock().unwrap()
    }

    fn mark_assigned(&self, part: usize, peer: &str) {
        self.first_assigned.lock().unwrap().get_or_insert_with(Instant::now);
        let _ = self.events.send(JobEvent::Assigned {
            part,
            peer: peer.to_string(),
        });
    }

    /// Starts an attempt at a part. Audio of an earlier, failed attempt is dropped. What a
    /// streaming caller already heard of it cannot be taken back; the new attempt
    /// continues at the same position.
    fn begin_part(&self, part: usize) {
        let mut assembly = self.assembly.lock().unwrap();
        let skip = if self.stream && assembly.front == part {
            assembly.passed_on
        } else {
            0
        };
        assembly.parts[part] = PartAudio {
            skip,
            ..PartAudio::default()
        };
    }

    fn add_audio(&self, part: usize, mut pcm: Vec<i16>) {
        let mut assembly = self.assembly.lock().unwrap();
        let audio = &mut assembly.parts[part];
        let skipped = audio.skip.min(pcm.len());
        audio.skip -= skipped;
        pcm.drain(..skipped);
        if audio.pending.is_empty() {
            audio.pending = pcm;
        } else {
            audio.pending.append(&mut pcm);
        }
        self.pass_on(&mut assembly);
    }

    fn complete_part(&self, part: usize, audio_ms: u64) {
        let mut assembly = self.assembly.lock().unwrap();
        assembly.parts[part].done = true;
        let _ = self.events.send(JobEvent::PartDone { part, audio_ms });
        self.pass_on(&mut assembly);
        if assembly.front < assembly.parts.len() {
            return;
        }
        let speech = Speech {
            samples: assembly.samples,
            pcm: if self.stream {
                Vec::new()
            } else {
                std::mem::take(&mut assembly.parts[0].pending)
            },
        };
        if let Some(tx) = self.outcome.lock().unwrap().take() {
            let _ = tx.send(Ok(speech));
        }
    }

    /// Moves on everything that is complete up to the first gap: to the caller when
    /// streaming, else behind the audio collected in part 0.
    fn pass_on(&self, assembly: &mut Assembly) {
        while assembly.front < assembly.parts.len() {
            let front = assembly.front;
            let done = assembly.parts[front].done;
            if !self.stream && !done {
                return;
            }
            let mut audio = std::mem::take(&mut assembly.parts[front].pending);
            assembly.passed_on += audio.len();
            if done && front + 1 < assembly.parts.len() {
                // The pause a single peer would have made between these sentences.
                let pause = u64::from(self.voice.sample_rate) * u64::from(self.options.sentence_silence_ms) / 1000;
                audio.resize(audio.len() + pause as usize, 0);
            }
            assembly.samples += audio.len() as u64;
            if !self.stream {
                if front == 0 {
                    assembly.parts[0].pending = audio;
                } else {
                    assembly.parts[0].pending.append(&mut audio);
                }
            } else if !audio.is_empty() {
                let _ = self.events.send(JobEvent::Audio(audio));
            }
            if !done {
                return;
            }
            assembly.front += 1;
            assembly.passed_on = 0;
        }
    }

    /// Finishes a job of one part as if a peer had sent these pieces.
    #[cfg(test)]
    pub fn speak_for_test(&self, pieces: &[&[i16]]) {
        self.begin_part(0);
        for piece in pieces {
            self.add_audio(0, piece.to_vec());
        }
        self.complete_part(0, 1);
    }

    /// Fails the whole job and stops its other parts.
    pub fn fail(&self, error: String) {
        if let Some(tx) = self.outcome.lock().unwrap().take() {
            let _ = tx.send(Err(error));
        }
        self.cancel.cancel();
    }
}

/// One part of a job waiting for or running on a peer.
struct WorkItem {
    key: Uuid,
    job: Arc<Job>,
    part: usize,
    tried: Mutex<HashSet<Uuid>>,
    attempts: AtomicU32,
    enqueued_at: Instant,
    /// Why the last peer did not finish this part (shown when no peer is left).
    last_error: Mutex<Option<String>>,
}

struct PeerSlot {
    conn: Arc<PeerConn>,
    device: DeviceInfo,
    score: Option<f64>,
    score_voice: Option<String>,
    /// Model hashes of the voices the peer has.
    voices: HashSet<String>,
    busy: bool,
    /// The peer said it is busy (benchmark); ask again after this.
    busy_until: Option<Instant>,
    /// When the last job of the peer ended.
    released: Option<Instant>,
    assigned: Option<Uuid>,
}

impl PeerSlot {
    fn rank(&self) -> f64 {
        self.score.unwrap_or(0.0)
    }

    fn is_free(&self) -> bool {
        self.assigned.is_none()
            && !self.busy
            && self.busy_until.is_none_or(|t| Instant::now() >= t)
            && !self.conn.closed.is_cancelled()
    }

    fn has_voice(&self, voice: &VoiceSpec) -> bool {
        self.voices.contains(&voice.model_sha256)
    }
}

#[derive(Default)]
struct State {
    peers: HashMap<Uuid, PeerSlot>,
    queue: VecDeque<Arc<WorkItem>>,
}

/// A snapshot of a connected peer for status output.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerStatus {
    pub id: Uuid,
    pub name: String,
    pub accelerator: String,
    pub backend: String,
    pub score: Option<f64>,
    pub working: bool,
    /// Voices the peer has downloaded.
    pub voices: Vec<String>,
}

/// The peer index and dispatcher.
pub struct Scheduler {
    config: Arc<ServerConfig>,
    db: Arc<Db>,
    library: Arc<Library>,
    state: Mutex<State>,
    wake: Notify,
}

impl Scheduler {
    pub fn new(config: Arc<ServerConfig>, db: Arc<Db>, library: Arc<Library>) -> Arc<Self> {
        Arc::new(Self {
            config,
            db,
            library,
            state: Mutex::new(State::default()),
            wake: Notify::new(),
        })
    }

    /// Registers a peer after its hello. Replaces an older connection of the same peer.
    /// Returns the benchmark request to send, if the peer has no valid score.
    pub fn add_peer(
        &self,
        conn: Arc<PeerConn>,
        device: DeviceInfo,
        voices: Vec<String>,
        busy: bool,
        stored_score: Option<f64>,
        stored_score_voice: Option<String>,
    ) -> Option<BenchmarkRequest> {
        // Scores are only comparable when they were measured with the same voice.
        let benchmark = self.library.benchmark_voice();
        let score_valid = stored_score.is_some()
            && stored_score_voice.is_some()
            && benchmark
                .as_ref()
                .is_none_or(|b| stored_score_voice.as_ref() == Some(&b.name));

        let slot = PeerSlot {
            conn: conn.clone(),
            device,
            score: score_valid.then_some(stored_score).flatten(),
            score_voice: score_valid.then_some(stored_score_voice).flatten(),
            voices: voices.into_iter().collect(),
            busy,
            busy_until: None,
            released: None,
            assigned: None,
        };
        let old = self.state.lock().unwrap().peers.insert(conn.id, slot);
        if let Some(old) = old {
            info!(peer = %conn.id, "replacing older connection of the same peer");
            old.conn.closed.cancel();
            let _ = old.conn.tx.try_send(Outbound::Close);
        }
        self.wake.notify_one();

        benchmark
            .filter(|_| !score_valid)
            .map(|voice| BenchmarkRequest { voice })
    }

    /// The library changed: tells every peer which voices to have. If the benchmark voice
    /// is a different one now, all peers are measured again.
    pub fn voices_changed(&self) {
        let voices = self.library.specs();
        let benchmark = self.library.benchmark_voice();
        let mut state = self.state.lock().unwrap();
        for slot in state.peers.values_mut() {
            let mut messages = vec![ServerMessage::Voices { voices: voices.clone() }];
            if let Some(voice) = &benchmark
                && slot.score_voice.as_ref() != Some(&voice.name)
            {
                slot.score = None;
                slot.score_voice = None;
                messages.push(ServerMessage::RunBenchmark {
                    request: BenchmarkRequest { voice: voice.clone() },
                });
            }
            let conn = slot.conn.clone();
            tokio::spawn(async move {
                for message in messages {
                    let _ = conn.tx.send(Outbound::Json(message)).await;
                }
            });
        }
        drop(state);
        self.wake.notify_one();
    }

    /// Removes a peer when its connection ends (only if it is still the same connection).
    pub fn remove_peer(&self, conn: &Arc<PeerConn>) {
        let mut state = self.state.lock().unwrap();
        if state.peers.get(&conn.id).is_some_and(|s| Arc::ptr_eq(&s.conn, conn)) {
            state.peers.remove(&conn.id);
        }
        drop(state);
        self.wake.notify_one();
    }

    /// The peer reported a new set of voices on disk.
    /// The benchmark request from the welcome stays pending on the peer until
    /// the voice is there, so no new request is needed here.
    pub fn update_voices(&self, peer_id: Uuid, voices: Vec<String>) {
        if let Some(slot) = self.state.lock().unwrap().peers.get_mut(&peer_id) {
            slot.voices = voices.into_iter().collect();
        }
        self.wake.notify_one();
    }

    /// The peer finished a benchmark: its speed becomes the score.
    pub fn update_benchmark(&self, peer_id: Uuid, result: BenchmarkResult) {
        if self.library.benchmark_voice().is_none_or(|b| b.name != result.voice) {
            debug!(peer = %peer_id, voice = %result.voice, "ignoring a benchmark with another voice");
            return;
        }
        let score = result.speed();
        {
            let mut state = self.state.lock().unwrap();
            let Some(slot) = state.peers.get_mut(&peer_id) else {
                return;
            };
            slot.score = Some(score);
            slot.score_voice = Some(result.voice.clone());
        }
        info!(peer = %peer_id, voice = %result.voice, backend = %result.backend, score = format!("{score:.1}"), "benchmark received");
        if let Err(e) = self.db.update_peer_score(peer_id, score, &result.voice) {
            warn!("storing score failed: {e:#}");
        }
        self.wake.notify_one();
    }

    /// Number of free peers that could take a job with this voice right now.
    pub fn idle_peers_for(&self, voice: &VoiceSpec, filter: &PeerFilter) -> usize {
        self.state
            .lock()
            .unwrap()
            .peers
            .values()
            .filter(|s| s.is_free() && s.has_voice(voice) && filter.may_use(s.conn.id, &s.conn.name))
            .count()
    }

    /// The valid score of a connected peer.
    pub fn peer_score(&self, peer_id: Uuid) -> Option<f64> {
        self.state.lock().unwrap().peers.get(&peer_id).and_then(|s| s.score)
    }

    /// Number of connected peers.
    pub fn peer_count(&self) -> usize {
        self.state.lock().unwrap().peers.len()
    }

    /// Status of all connected peers.
    pub fn peer_statuses(&self) -> Vec<PeerStatus> {
        let known = self.library.specs();
        let state = self.state.lock().unwrap();
        let mut list: Vec<PeerStatus> = state
            .peers
            .values()
            .map(|s| PeerStatus {
                id: s.conn.id,
                name: s.conn.name.clone(),
                accelerator: s.device.accelerator.clone(),
                backend: s.device.backend.to_string(),
                score: s.score,
                working: s.assigned.is_some(),
                voices: known
                    .iter()
                    .filter(|v| s.has_voice(v))
                    .map(|v| v.name.clone())
                    .collect(),
            })
            .collect();
        list.sort_by(|a, b| b.score.unwrap_or(0.0).total_cmp(&a.score.unwrap_or(0.0)));
        list
    }

    /// Queues all parts of a job.
    pub fn submit(&self, job: Arc<Job>) {
        let mut state = self.state.lock().unwrap();
        for part in 0..job.parts.len() {
            state.queue.push_back(Arc::new(WorkItem {
                key: Uuid::new_v4(),
                job: job.clone(),
                part,
                tried: Mutex::new(HashSet::new()),
                attempts: AtomicU32::new(0),
                enqueued_at: Instant::now(),
                last_error: Mutex::new(None),
            }));
        }
        drop(state);
        self.wake.notify_one();
    }

    /// Runs the dispatcher forever.
    pub async fn run(self: Arc<Self>) {
        loop {
            let pause = self.dispatch_once();
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    /// Hands out what can be handed out. Returns when to look again if nothing happens.
    fn dispatch_once(self: &Arc<Self>) -> Duration {
        let queue_timeout = Duration::from_secs(self.config.scheduling.queue_timeout_secs);
        let mut state = self.state.lock().unwrap();
        let mut index = 0;
        while index < state.queue.len() {
            let item = state.queue[index].clone();
            if item.job.is_done() {
                state.queue.remove(index);
                continue;
            }
            if item.enqueued_at.elapsed() > queue_timeout {
                state.queue.remove(index);
                let connected = state.peers.len();
                warn!(job = %item.job.id, part = item.part, connected, "no peer became available in time");
                item.job.fail(format!(
                    "no peer was able to take the job within {} seconds ({connected} peers connected)",
                    queue_timeout.as_secs()
                ));
                continue;
            }
            if let Some(reason) = Self::unsatisfiable(&state, &item) {
                state.queue.remove(index);
                warn!(job = %item.job.id, part = item.part, %reason, "requested peer cannot take the job");
                item.job.fail(reason);
                continue;
            }
            if let Some(peer_id) = Self::pick_peer(&state, &item) {
                let slot = state.peers.get_mut(&peer_id).expect("picked peer exists");
                slot.assigned = Some(item.key);
                let conn = slot.conn.clone();
                state.queue.remove(index);
                let this = self.clone();
                tokio::spawn(async move { this.run_item(item, conn).await });
                continue;
            }
            index += 1;
        }
        let longest = Duration::from_secs(1);
        if state.queue.is_empty() {
            return longest;
        }
        // Peers that said they are busy are free again without any other sign.
        let now = Instant::now();
        state
            .peers
            .values()
            .filter_map(|s| s.busy_until?.checked_duration_since(now))
            .min()
            .map_or(longest, |wait| wait.min(longest) + Duration::from_millis(1))
    }

    /// A job restricted to certain peers cannot proceed once all of them declined
    /// or failed it: there is no point in waiting for the queue timeout. A listed
    /// peer that is not connected (yet) keeps the job waiting.
    fn unsatisfiable(state: &State, item: &WorkItem) -> Option<String> {
        let filter = &item.job.peers;
        if !filter.requires() {
            return None;
        }
        let tried = item.tried.lock().unwrap();
        let exhausted = filter.only.iter().all(|entry| {
            let mut matching = state
                .peers
                .values()
                .filter(|s| PeerFilter::matches(entry, s.conn.id, &s.conn.name))
                .peekable();
            matching.peek().is_some()
                && matching.all(|s| filter.excluded(s.conn.id, &s.conn.name) || tried.contains(&s.conn.id))
        });
        exhausted.then(|| {
            let mut reason = format!(
                "the requested peer ({}) could not process the job",
                filter.only.join(", ")
            );
            if let Some(error) = item.last_error.lock().unwrap().as_deref() {
                reason.push_str(": ");
                reason.push_str(error);
            }
            reason
        })
    }

    fn pick_peer(state: &State, item: &WorkItem) -> Option<Uuid> {
        let filter = &item.job.peers;
        let tried = item.tried.lock().unwrap();
        // With `prefer`, listed peers go first; everybody else as soon as none of them
        // can take the job right now (offline, busy, without the voice or tried).
        if filter.prefer && !filter.only.is_empty() {
            let preferred = state
                .peers
                .values()
                .filter(|s| {
                    filter.listed(s.conn.id, &s.conn.name)
                        && !filter.excluded(s.conn.id, &s.conn.name)
                        && s.is_free()
                        && s.has_voice(&item.job.voice)
                        && !tried.contains(&s.conn.id)
                })
                .max_by(|a, b| a.rank().total_cmp(&b.rank()));
            if let Some(preferred) = preferred {
                return Some(preferred.conn.id);
            }
            return Self::best(state, item, &tried, |s| !filter.excluded(s.conn.id, &s.conn.name));
        }
        Self::best(state, item, &tried, |s| filter.allows(s.conn.id, &s.conn.name))
    }

    fn best(
        state: &State,
        item: &WorkItem,
        tried: &HashSet<Uuid>,
        allowed: impl Fn(&PeerSlot) -> bool,
    ) -> Option<Uuid> {
        // A peer without the voice is already downloading it: every peer fetches all voices.
        state
            .peers
            .values()
            .filter(|s| allowed(s) && s.is_free() && s.has_voice(&item.job.voice) && !tried.contains(&s.conn.id))
            .max_by(|a, b| a.rank().total_cmp(&b.rank()))
            .map(|s| s.conn.id)
    }

    fn release(&self, peer_id: Uuid, item: &WorkItem) {
        let mut state = self.state.lock().unwrap();
        if let Some(slot) = state.peers.get_mut(&peer_id)
            && slot.assigned == Some(item.key)
        {
            slot.assigned = None;
            slot.released = Some(Instant::now());
        }
        drop(state);
        self.wake.notify_one();
    }

    fn requeue(&self, item: Arc<WorkItem>) {
        self.state.lock().unwrap().queue.push_front(item);
        self.wake.notify_one();
    }

    fn mark_busy(&self, peer_id: Uuid) {
        if let Some(slot) = self.state.lock().unwrap().peers.get_mut(&peer_id) {
            let finishing = slot.released.is_some_and(|t| t.elapsed() < FINISHING);
            slot.busy_until = Some(Instant::now() + if finishing { FINISHING_COOLDOWN } else { BUSY_COOLDOWN });
        }
    }

    /// The peer turned out not to have a voice (any more); it reports again once it does.
    fn mark_missing(&self, peer_id: Uuid, voice: &VoiceSpec) {
        if let Some(slot) = self.state.lock().unwrap().peers.get_mut(&peer_id) {
            slot.voices.remove(&voice.model_sha256);
        }
    }

    fn update_score_from_job(&self, peer_id: Uuid, voice: &str, audio_ms: u64, processing_ms: u64) {
        if audio_ms < 5_000 || processing_ms == 0 {
            return; // Too short to say anything about speed.
        }
        let observed = audio_ms as f64 / processing_ms as f64;
        let score = {
            let mut state = self.state.lock().unwrap();
            let Some(slot) = state.peers.get_mut(&peer_id) else {
                return;
            };
            // Only learn from jobs that used the voice the score refers to.
            if slot.score_voice.as_deref() != Some(voice) {
                return;
            }
            let score = slot.score.map_or(observed, |old| 0.8 * old + 0.2 * observed);
            slot.score = Some(score);
            if slot.conn.wants_score {
                // Only for display: when the channel is full, the next job brings a newer one.
                let _ = slot.conn.tx.try_send(Outbound::Json(ServerMessage::Score { score }));
            }
            score
        };
        self.db.later(Write::Score {
            peer: peer_id,
            score,
            voice: voice.to_string(),
        });
    }

    async fn run_item(self: Arc<Self>, item: Arc<WorkItem>, conn: Arc<PeerConn>) {
        let job = item.job.clone();
        let text_chars = job.parts[item.part].chars().count() as u64;
        let wire_id = Uuid::new_v4();
        let mut record = PartRecord {
            id: wire_id,
            job_id: job.id,
            peer_id: Some(conn.id),
            status: "failed",
            text_chars,
            audio_ms: 0,
            offer_ms: None,
            processing_ms: None,
            first_audio_ms: None,
            error: None,
        };

        let (messages, events) = match self.compose(&item, &conn, wire_id) {
            Ok(composed) => composed,
            Err(e) => {
                record.error = Some(e.to_string());
                self.finish_record(record);
                self.release(conn.id, &item);
                job.fail(format!("speaking failed: {e}"));
                return;
            }
        };

        // 1. Offer: "are you there and free?", with the text right behind it.
        let offer_started = Instant::now();
        job.timings
            .lock()
            .unwrap()
            .queue
            .get_or_insert_with(|| item.enqueued_at.elapsed());
        let timeout = Duration::from_secs(self.config.scheduling.offer_timeout_secs);
        let answer = conn.offer(messages, wire_id, timeout).await;
        record.offer_ms = Some(offer_started.elapsed().as_millis() as u64);

        match answer {
            Some(OfferAnswer { accept: true, .. }) => {}
            Some(OfferAnswer { reason, .. }) => {
                conn.unregister(wire_id);
                let reason = reason.unwrap_or_default();
                debug!(peer = %conn.name, %reason, "offer declined");
                if reason == DECLINE_VOICE_MISSING {
                    self.mark_missing(conn.id, &job.voice);
                } else if reason == DECLINE_BUSY {
                    // Busy is temporary (benchmark, another server's view): ask again soon.
                    self.mark_busy(conn.id);
                } else {
                    item.tried.lock().unwrap().insert(conn.id);
                }
                *item.last_error.lock().unwrap() = Some(format!("{} declined the job ({reason})", conn.name));
                record.status = "declined";
                record.error = Some(reason);
                self.finish_record(record);
                self.release(conn.id, &item);
                self.requeue(item);
                return;
            }
            None => {
                info!(peer = %conn.name, "peer did not answer the offer in time");
                conn.unregister(wire_id);
                // It has the text, and must not speak it late.
                let _ = conn
                    .tx
                    .try_send(Outbound::Json(ServerMessage::Cancel { job_id: wire_id }));
                *item.last_error.lock().unwrap() = Some(format!("{} did not answer the offer in time", conn.name));
                if job.peers.requires() {
                    // A slow answer is no refusal: ask the required peer again after a pause.
                    self.mark_busy(conn.id);
                } else {
                    item.tried.lock().unwrap().insert(conn.id);
                }
                record.status = "offer_timeout";
                self.finish_record(record);
                self.release(conn.id, &item);
                self.requeue(item);
                return;
            }
        }
        if job.is_done() {
            conn.unregister(wire_id);
            let _ = conn
                .tx
                .try_send(Outbound::Json(ServerMessage::Cancel { job_id: wire_id }));
            self.release(conn.id, &item);
            return;
        }
        job.mark_assigned(item.part, &conn.name);
        info!(job = %job.id, part = item.part, peer = %conn.name, text_chars, "job part assigned");

        let outcome = self.collect(&item, &conn, wire_id, offer_started, events).await;

        conn.unregister(wire_id);
        match outcome {
            Ok(result) => {
                record.status = "done";
                record.processing_ms = Some(result.processing_ms);
                record.first_audio_ms = result.first_audio_ms;
                let audio_ms = duration_ms(result.sample_count, result.sample_rate);
                record.audio_ms = audio_ms;
                {
                    let mut timings = job.timings.lock().unwrap();
                    let peer = offer_started.elapsed();
                    if timings.peer.is_none_or(|p| p < peer) {
                        timings.peer = Some(peer);
                        timings.engine = Some(Duration::from_millis(result.processing_ms));
                    }
                }
                // The caller and the next job come first, the statistics after them.
                job.complete_part(item.part, audio_ms);
                self.release(conn.id, &item);
                self.finish_record(record);
                self.update_score_from_job(conn.id, &job.voice.name, audio_ms, result.processing_ms);
            }
            Err(ItemFailure::Cancelled) => {
                record.status = "cancelled";
                self.finish_record(record);
                self.release(conn.id, &item);
            }
            Err(ItemFailure::Failed { error, retryable }) => {
                warn!(job = %job.id, part = item.part, peer = %conn.name, %error, retryable, "job part failed");
                record.error = Some(error.clone());
                self.finish_record(record);
                let attempts = item.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                let retry = retryable && attempts < self.config.scheduling.max_attempts;
                // A required peer gets its retries too; others move on to the next peer.
                if !(retry && job.peers.requires()) {
                    item.tried.lock().unwrap().insert(conn.id);
                }
                *item.last_error.lock().unwrap() = Some(format!("{} failed: {error}", conn.name));
                self.release(conn.id, &item);
                if retry {
                    self.requeue(item);
                } else {
                    job.fail(format!("speaking failed: {error}"));
                }
            }
        }
    }

    /// Prepares an attempt: the offer, the text encrypted for this peer, and where the
    /// peer's audio will arrive.
    fn compose(
        &self,
        item: &WorkItem,
        conn: &PeerConn,
        wire_id: Uuid,
    ) -> anyhow::Result<([ServerMessage; 2], mpsc::UnboundedReceiver<PartEvent>)> {
        let job = &item.job;
        let (ephemeral, keys) = crypto::create_session(conn.public_key, wire_id)?;
        let task = SpeechTask {
            text: job.parts[item.part].clone(),
            options: job.options.clone(),
            stream: job.stream,
            coded_audio: conn.coded_audio,
        };
        let json = zeroize::Zeroizing::new(serde_json::to_vec(&task)?);
        let sealed = keys.seal_text(0, true, &json)?;
        let offer = ServerMessage::Offer {
            job_id: wire_id,
            voice: job.voice.clone(),
            text_chars: job.parts[item.part].chars().count() as u64,
        };
        let text = ServerMessage::Text {
            job_id: wire_id,
            ephemeral_public_key: crypto::encode_key(&ephemeral),
            sealed: encode_sealed(&sealed),
        };
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        conn.register(
            wire_id,
            Arc::new(ActiveJob {
                keys: Arc::new(keys),
                last_seq: Mutex::new(None),
                coded: conn.coded_audio,
                events: events_tx,
            }),
        );
        Ok(([offer, text], events_rx))
    }

    /// Collects the audio of an accepted part. A peer that gets stuck stops sending long
    /// before any limit for the whole part could tell.
    async fn collect(
        &self,
        item: &WorkItem,
        conn: &Arc<PeerConn>,
        wire_id: Uuid,
        started: Instant,
        mut events_rx: mpsc::UnboundedReceiver<PartEvent>,
    ) -> Result<SpeechResult, ItemFailure> {
        let job = &item.job;
        let failed = |error: String| ItemFailure::Failed { error, retryable: true };
        let disconnected = || failed("peer disconnected".into());
        job.begin_part(item.part);
        let stall = Duration::from_secs(self.config.scheduling.stall_timeout_secs);
        let rate = u64::from(job.voice.sample_rate);
        let pace = f64::from(job.options.length_scale.unwrap_or(1.0).max(1.0));
        let chars = job.parts[item.part].chars().count() as f64;
        // Nobody speaks slower than a character per second; more audio than that is a fault.
        let max_samples = ((600.0 + chars * pace) * rate as f64) as u64
            + chars as u64 * u64::from(job.options.sentence_silence_ms) * rate / 1000;
        let mut received = 0u64;
        let mut deadline = tokio::time::Instant::now() + stall;
        let cancel = || {
            let _ = conn
                .tx
                .try_send(Outbound::Json(ServerMessage::Cancel { job_id: wire_id }));
        };
        loop {
            tokio::select! {
                event = events_rx.recv() => match event {
                    Some(PartEvent::Audio(pcm)) => {
                        received += pcm.len() as u64;
                        if received > max_samples {
                            cancel();
                            return Err(failed("the peer sent far more audio than the text can have".into()));
                        }
                        deadline = tokio::time::Instant::now() + stall;
                        job.timings
                            .lock()
                            .unwrap()
                            .first_audio
                            .get_or_insert_with(|| started.elapsed());
                        job.add_audio(item.part, pcm);
                    }
                    Some(PartEvent::Finished(result)) => {
                        if result.sample_count != received {
                            return Err(failed(format!("audio is missing ({received} of {} samples)", result.sample_count)));
                        }
                        if received > 0 && result.sample_rate != job.voice.sample_rate {
                            return Err(failed(format!("unexpected sample rate {}", result.sample_rate)));
                        }
                        return Ok(result);
                    }
                    Some(PartEvent::Failed { error, retryable }) => return Err(ItemFailure::Failed { error, retryable }),
                    None => return Err(disconnected()),
                },
                () = conn.closed.cancelled() => return Err(disconnected()),
                () = job.cancel.cancelled() => {
                    cancel();
                    return Err(ItemFailure::Cancelled);
                }
                () = tokio::time::sleep_until(deadline) => {
                    cancel();
                    return Err(failed(format!("peer sent nothing for {} seconds", stall.as_secs())));
                }
            }
        }
    }

    fn finish_record(&self, record: PartRecord) {
        self.db.later(Write::Part(record));
    }
}

enum ItemFailure {
    Cancelled,
    Failed { error: String, retryable: bool },
}

#[cfg(test)]
mod tests {
    use super::*;
    use phonarelay_protocol::crypto::PeerKeypair;
    use phonarelay_protocol::frames::pcm_to_bytes;
    use phonarelay_protocol::messages::Backend;

    use crate::library::tests::test_library;

    fn test_config() -> Arc<ServerConfig> {
        let mut config: ServerConfig = toml::from_str(crate::config::EXAMPLE_CONFIG).unwrap();
        config.scheduling.offer_timeout_secs = 1;
        Arc::new(config)
    }

    fn scheduler_with(config: Arc<ServerConfig>) -> Arc<Scheduler> {
        let (dir, library) = test_library();
        // The files are not needed after the library was read.
        drop(dir);
        Scheduler::new(config, Arc::new(Db::open_in_memory().unwrap()), library)
    }

    fn voice(scheduler: &Scheduler) -> VoiceSpec {
        scheduler.library.find("tiny").unwrap().spec.clone()
    }

    fn job(scheduler: &Scheduler, parts: &[&str], stream: bool, peers: PeerFilter) -> JobHandle {
        Job::create(JobSpec {
            voice: voice(scheduler),
            options: SpeechOptions {
                sentence_silence_ms: 1000,
                ..SpeechOptions::default()
            },
            parts: parts.iter().map(|p| p.to_string()).collect(),
            stream,
            peers,
        })
    }

    fn device() -> DeviceInfo {
        DeviceInfo {
            hostname: "test".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            cpu_name: "cpu".into(),
            cpu_threads: 8,
            memory_total: 0,
            gpus: vec![],
            backend: Backend::Cpu,
            accelerator: "cpu".into(),
        }
    }

    /// A fake peer that answers offers and "speaks" one sample per
    /// character, each with the character's code as value.
    fn spawn_fake_peer(
        scheduler: &Arc<Scheduler>,
        score: f64,
        accept: bool,
    ) -> (Arc<PeerConn>, tokio::task::JoinHandle<u32>) {
        spawn_fake_peer_with(scheduler, score, accept, false)
    }

    fn spawn_fake_peer_with(
        scheduler: &Arc<Scheduler>,
        score: f64,
        accept: bool,
        coded_audio: bool,
    ) -> (Arc<PeerConn>, tokio::task::JoinHandle<u32>) {
        let keys = PeerKeypair::generate();
        let (tx, mut rx) = mpsc::channel(64);
        let mut conn = PeerConn::new(Uuid::new_v4(), format!("peer-{score}"), keys.public_bytes(), tx);
        conn.coded_audio = coded_audio;
        let conn = Arc::new(conn);
        scheduler.add_peer(
            conn.clone(),
            device(),
            vec![voice(scheduler).model_sha256],
            false,
            Some(score),
            Some("tiny".into()),
        );
        let peer = conn.clone();
        let handle = tokio::spawn(async move {
            let mut jobs_done = 0;
            while let Some(msg) = rx.recv().await {
                match msg {
                    Outbound::Json(ServerMessage::Offer { job_id, .. }) => {
                        peer.resolve_offer(
                            job_id,
                            OfferAnswer {
                                accept,
                                reason: (!accept).then(|| "declined".into()),
                            },
                        );
                    }
                    Outbound::Json(ServerMessage::Text {
                        job_id,
                        ephemeral_public_key,
                        sealed,
                    }) if accept => {
                        let eph = crypto::decode_key(&ephemeral_public_key).unwrap();
                        let keys = keys.open_session(eph, job_id).unwrap();
                        let json = keys.open_text(0, true, &decode_sealed(&sealed).unwrap()).unwrap();
                        let task: SpeechTask = serde_json::from_slice(&json).unwrap();
                        assert_eq!(task.coded_audio, coded_audio);
                        let pcm: Vec<i16> = task.text.chars().map(|c| c as i16).collect();
                        let mut seq = 0;
                        for piece in pcm.chunks(4) {
                            let piece = if task.coded_audio {
                                speech::encode_audio(piece)
                            } else {
                                pcm_to_bytes(piece)
                            };
                            let frame = AudioChunk {
                                job_id,
                                seq,
                                last: false,
                                ciphertext: keys.seal_audio(seq, false, &piece).unwrap(),
                            };
                            peer.handle_audio(&frame.encode()).unwrap();
                            seq += 1;
                        }
                        let result = SpeechResult {
                            sample_rate: 22_050,
                            sample_count: pcm.len() as u64,
                            processing_ms: 10,
                            first_audio_ms: Some(5),
                        };
                        let sealed = keys
                            .seal_audio(seq, true, &serde_json::to_vec(&result).unwrap())
                            .unwrap();
                        peer.handle_finished(job_id, seq, &encode_sealed(&sealed)).unwrap();
                        jobs_done += 1;
                    }
                    Outbound::Close => break,
                    _ => {}
                }
            }
            jobs_done
        });
        (conn, handle)
    }

    async fn finish(outcome: oneshot::Receiver<Outcome>) -> Outcome {
        tokio::time::timeout(Duration::from_secs(10), outcome)
            .await
            .unwrap()
            .unwrap()
    }

    /// Audio of the fake peers as text; a second of silence as a bar.
    fn said(pcm: &[i16]) -> String {
        let text: String = pcm.iter().map(|s| char::from(*s as u8)).collect();
        text.replace(&"\0".repeat(22_050), "|")
    }

    #[tokio::test]
    async fn highest_score_gets_the_job_and_results_are_encrypted_end_to_end() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());

        let (slow, slow_handle) = spawn_fake_peer(&scheduler, 2.0, true);
        let (fast, fast_handle) = spawn_fake_peer(&scheduler, 20.0, true);

        let handle = job(&scheduler, &["Hello there."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        let speech = finish(handle.outcome).await.unwrap();
        assert_eq!(said(&speech.pcm), "Hello there.");
        assert_eq!(speech.samples, 12);

        let _ = slow.tx.send(Outbound::Close).await;
        let _ = fast.tx.send(Outbound::Close).await;
        assert_eq!(fast_handle.await.unwrap(), 1);
        assert_eq!(slow_handle.await.unwrap(), 0);
    }

    async fn run_filtered(scheduler: &Arc<Scheduler>, filter: PeerFilter) -> Outcome {
        let handle = job(scheduler, &["Hello there."], false, filter);
        scheduler.submit(handle.job.clone());
        finish(handle.outcome).await
    }

    #[tokio::test]
    async fn restricted_jobs_only_run_on_the_requested_peer() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (slow, slow_handle) = spawn_fake_peer(&scheduler, 2.0, true);
        let (fast, fast_handle) = spawn_fake_peer(&scheduler, 20.0, true);

        let only_slow = PeerFilter {
            only: vec![slow.name.clone()],
            ..PeerFilter::default()
        };
        run_filtered(&scheduler, only_slow).await.unwrap();
        let exclude_fast = PeerFilter {
            exclude: vec![fast.id.to_string()],
            ..PeerFilter::default()
        };
        run_filtered(&scheduler, exclude_fast).await.unwrap();

        let _ = slow.tx.send(Outbound::Close).await;
        let _ = fast.tx.send(Outbound::Close).await;
        assert_eq!(slow_handle.await.unwrap(), 2);
        assert_eq!(fast_handle.await.unwrap(), 0);
    }

    #[tokio::test]
    async fn required_peer_that_declines_fails_the_job_without_using_others() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (grumpy, _) = spawn_fake_peer(&scheduler, 1.0, false);
        let (good, good_handle) = spawn_fake_peer(&scheduler, 50.0, true);

        let require = PeerFilter {
            only: vec![grumpy.name.clone()],
            ..PeerFilter::default()
        };
        let err = run_filtered(&scheduler, require).await.unwrap_err();
        assert!(err.contains("requested peer"), "{err}");

        // `prefer` falls back to the other peer once the preferred one declined.
        let prefer = PeerFilter {
            only: vec![grumpy.name.clone()],
            prefer: true,
            ..PeerFilter::default()
        };
        run_filtered(&scheduler, prefer).await.unwrap();
        let _ = good.tx.send(Outbound::Close).await;
        assert_eq!(good_handle.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn required_peers_that_are_not_connected_keep_the_job_waiting() {
        let mut config = (*test_config()).clone();
        config.scheduling.queue_timeout_secs = 2;
        let scheduler = scheduler_with(Arc::new(config));
        tokio::spawn(scheduler.clone().run());
        let (grumpy, _) = spawn_fake_peer(&scheduler, 1.0, false);

        let require = PeerFilter {
            only: vec![grumpy.name.clone(), "reconnecting-peer".into()],
            ..PeerFilter::default()
        };
        let err = run_filtered(&scheduler, require).await.unwrap_err();
        assert!(err.contains("within 2 seconds"), "{err}");
    }

    #[tokio::test]
    async fn required_peer_gets_retries_and_the_caller_sees_why_it_failed() {
        let mut config = (*test_config()).clone();
        config.scheduling.max_attempts = 2;
        let scheduler = scheduler_with(Arc::new(config));
        tokio::spawn(scheduler.clone().run());
        let (tx, mut rx) = mpsc::channel(64);
        let conn = Arc::new(PeerConn::new(
            Uuid::new_v4(),
            "flaky".into(),
            PeerKeypair::generate().public_bytes(),
            tx,
        ));
        scheduler.add_peer(
            conn.clone(),
            device(),
            vec![voice(&scheduler).model_sha256],
            false,
            Some(1.0),
            Some("tiny".into()),
        );
        let offers = Arc::new(AtomicU32::new(0));
        let (peer, counter) = (conn.clone(), offers.clone());
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Outbound::Json(ServerMessage::Offer { job_id, .. }) = msg {
                    counter.fetch_add(1, Ordering::SeqCst);
                    peer.resolve_offer(
                        job_id,
                        OfferAnswer {
                            accept: true,
                            reason: None,
                        },
                    );
                    let peer = peer.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        if let Some(job) = peer.active.lock().unwrap().values().next() {
                            let _ = job.events.send(PartEvent::Failed {
                                error: "connection lost".into(),
                                retryable: true,
                            });
                        }
                    });
                }
            }
        });

        let require = PeerFilter {
            only: vec!["flaky".into()],
            ..PeerFilter::default()
        };
        let err = run_filtered(&scheduler, require).await.unwrap_err();
        assert!(err.contains("connection lost"), "{err}");
        assert_eq!(offers.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn declining_required_peer_reason_reaches_the_caller() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (grumpy, _) = spawn_fake_peer(&scheduler, 1.0, false);
        let require = PeerFilter {
            only: vec![grumpy.name.clone()],
            ..PeerFilter::default()
        };
        let err = run_filtered(&scheduler, require).await.unwrap_err();
        assert!(err.contains("declined the job (declined)"), "{err}");
    }

    #[tokio::test]
    async fn idle_peer_count_includes_the_prefer_fallback() {
        let scheduler = scheduler_with(test_config());
        let (a, _) = spawn_fake_peer(&scheduler, 1.0, true);
        let (b, _) = spawn_fake_peer(&scheduler, 2.0, true);
        let _ = spawn_fake_peer(&scheduler, 3.0, true);
        let voice = voice(&scheduler);
        let require = PeerFilter {
            only: vec!["offline-box".into()],
            exclude: vec![a.name.clone()],
            ..PeerFilter::default()
        };
        assert_eq!(scheduler.idle_peers_for(&voice, &require), 0);
        let prefer = PeerFilter {
            prefer: true,
            ..require
        };
        assert_eq!(scheduler.idle_peers_for(&voice, &prefer), 2);
        let only_b = PeerFilter {
            only: vec![b.name.clone()],
            ..PeerFilter::default()
        };
        assert_eq!(scheduler.idle_peers_for(&voice, &only_b), 1);
    }

    #[tokio::test]
    async fn preferred_peer_that_is_busy_falls_back_to_a_free_peer() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (preferred, preferred_handle) = spawn_fake_peer(&scheduler, 50.0, true);
        let (other, other_handle) = spawn_fake_peer(&scheduler, 1.0, true);
        scheduler
            .state
            .lock()
            .unwrap()
            .peers
            .get_mut(&preferred.id)
            .unwrap()
            .busy = true;

        let prefer = PeerFilter {
            only: vec![preferred.name.clone()],
            prefer: true,
            ..PeerFilter::default()
        };
        run_filtered(&scheduler, prefer).await.unwrap();

        let _ = preferred.tx.send(Outbound::Close).await;
        let _ = other.tx.send(Outbound::Close).await;
        assert_eq!(preferred_handle.await.unwrap(), 0);
        assert_eq!(other_handle.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn declined_offers_move_to_the_next_peer_and_parts_are_joined_in_order() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());

        let (_grumpy, _) = spawn_fake_peer(&scheduler, 50.0, false);
        let (_a, _) = spawn_fake_peer(&scheduler, 10.0, true);
        let (_b, _) = spawn_fake_peer(&scheduler, 9.0, true);

        let mut handle = job(&scheduler, &["First part.", "Second."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        let speech = finish(handle.outcome).await.unwrap();
        assert_eq!(said(&speech.pcm), "First part.|Second.");

        let mut assigned = 0;
        while let Ok(event) = handle.events.try_recv() {
            if let JobEvent::Assigned { peer, .. } = event {
                assert_ne!(peer, "peer-50");
                assigned += 1;
            }
        }
        assert_eq!(assigned, 2);
    }

    #[tokio::test]
    async fn busy_peers_are_asked_again() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        // The only peer declines with "busy" first and accepts afterwards.
        let keys = PeerKeypair::generate();
        let (tx, mut rx) = mpsc::channel(64);
        let conn = Arc::new(PeerConn::new(Uuid::new_v4(), "moody".into(), keys.public_bytes(), tx));
        scheduler.add_peer(
            conn.clone(),
            device(),
            vec![voice(&scheduler).model_sha256],
            false,
            Some(1.0),
            Some("tiny".into()),
        );
        let peer = conn.clone();
        tokio::spawn(async move {
            let mut offers = 0;
            while let Some(msg) = rx.recv().await {
                if let Outbound::Json(ServerMessage::Offer { job_id, .. }) = msg {
                    offers += 1;
                    if offers == 1 {
                        peer.resolve_offer(
                            job_id,
                            OfferAnswer {
                                accept: false,
                                reason: Some(DECLINE_BUSY.into()),
                            },
                        );
                    } else {
                        peer.resolve_offer(
                            job_id,
                            OfferAnswer {
                                accept: true,
                                reason: None,
                            },
                        );
                        let failure = PartEvent::Failed {
                            error: "done testing".into(),
                            retryable: false,
                        };
                        // Give the scheduler a moment to register the job, then end it.
                        let peer = peer.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            if let Some(job) = peer.active.lock().unwrap().values().next() {
                                let _ = job.events.send(failure);
                            }
                        });
                    }
                }
            }
        });
        let handle = job(&scheduler, &["Hello."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        let outcome = finish(handle.outcome).await;
        // Reached the second offer: the job ran (and was failed on purpose).
        assert!(outcome.unwrap_err().contains("done testing"));
    }

    #[tokio::test]
    async fn compressed_audio_is_used_when_the_peer_knows_it() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (_peer, _) = spawn_fake_peer_with(&scheduler, 5.0, true, true);
        let handle = job(&scheduler, &["Hello there."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        assert_eq!(said(&finish(handle.outcome).await.unwrap().pcm), "Hello there.");
        let timings = handle.job.timings();
        assert_eq!(timings.engine, Some(Duration::from_millis(10)));
        assert!(timings.queue.is_some() && timings.first_audio.is_some() && timings.first_audio <= timings.peer);
    }

    #[tokio::test]
    async fn the_text_does_not_wait_for_the_answer_to_the_offer() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (tx, mut rx) = mpsc::channel(64);
        let conn = Arc::new(PeerConn::new(
            Uuid::new_v4(),
            "silent".into(),
            PeerKeypair::generate().public_bytes(),
            tx,
        ));
        let voices = vec![voice(&scheduler).model_sha256];
        scheduler.add_peer(conn.clone(), device(), voices, false, Some(1.0), Some("tiny".into()));
        let handle = job(&scheduler, &["Hello."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        let Some(Outbound::Json(ServerMessage::Offer { job_id: offered, .. })) = rx.recv().await else {
            panic!("no offer");
        };
        let Some(Outbound::Json(ServerMessage::Text { job_id, .. })) = rx.recv().await else {
            panic!("no text");
        };
        assert_eq!(job_id, offered);
        // A peer that never answers must not start late either.
        let Some(Outbound::Json(ServerMessage::Cancel { job_id })) = rx.recv().await else {
            panic!("no cancellation");
        };
        assert_eq!(job_id, offered);
        assert!(conn.active.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_peer_that_just_finished_is_asked_again_at_once() {
        let scheduler = scheduler_with(test_config());
        let (peer, _) = spawn_fake_peer(&scheduler, 5.0, true);
        let busy_for = |released: Option<Instant>| {
            scheduler
                .state
                .lock()
                .unwrap()
                .peers
                .get_mut(&peer.id)
                .unwrap()
                .released = released;
            scheduler.mark_busy(peer.id);
            let until = scheduler.state.lock().unwrap().peers[&peer.id].busy_until.unwrap();
            until.duration_since(Instant::now())
        };
        assert!(busy_for(None) > Duration::from_secs(1));
        assert!(busy_for(Some(Instant::now())) <= FINISHING_COOLDOWN);

        // The dispatcher looks again when the pause is over, not a second later.
        let handle = job(&scheduler, &["Hello."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        assert!(scheduler.dispatch_once() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn queue_timeout_fails_the_job() {
        let mut config = (*test_config()).clone();
        config.scheduling.queue_timeout_secs = 0;
        let scheduler = scheduler_with(Arc::new(config));
        tokio::spawn(scheduler.clone().run());
        let handle = job(&scheduler, &["Hello."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        let outcome = finish(handle.outcome).await;
        assert!(outcome.unwrap_err().contains("no peer"));
    }

    fn streamed(events: &mut mpsc::UnboundedReceiver<JobEvent>) -> String {
        let mut pcm = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let JobEvent::Audio(piece) = event {
                pcm.extend(piece);
            }
        }
        said(&pcm)
    }

    fn codes(text: &str) -> Vec<i16> {
        text.chars().map(|c| c as i16).collect()
    }

    #[tokio::test]
    async fn streamed_audio_stays_in_order_and_is_never_repeated() {
        let scheduler = scheduler_with(test_config());
        let mut handle = job(&scheduler, &["one", "two", "three"], true, PeerFilter::default());
        let job = &handle.job;
        for part in 0..3 {
            job.begin_part(part);
        }
        // The second part is ready first and has to wait.
        job.add_audio(1, codes("two"));
        job.complete_part(1, 1);
        assert_eq!(streamed(&mut handle.events), "");
        job.add_audio(0, codes("on"));
        assert_eq!(streamed(&mut handle.events), "on");
        // The first part fails and is spoken again: only the rest is new.
        job.begin_part(0);
        job.add_audio(0, codes("o"));
        job.add_audio(0, codes("ne"));
        assert_eq!(streamed(&mut handle.events), "e");
        job.complete_part(0, 1);
        assert_eq!(streamed(&mut handle.events), "|two|");
        job.add_audio(2, codes("three"));
        assert_eq!(streamed(&mut handle.events), "three");
        job.complete_part(2, 1);
        let speech = finish(handle.outcome).await.unwrap();
        assert!(speech.pcm.is_empty());
        assert_eq!(speech.samples, 11 + 2 * 22_050);
    }

    #[tokio::test]
    async fn collected_audio_only_contains_the_last_attempt() {
        let scheduler = scheduler_with(test_config());
        let handle = job(&scheduler, &["one", "two"], false, PeerFilter::default());
        let job = &handle.job;
        job.begin_part(0);
        job.begin_part(1);
        job.add_audio(0, codes("bro"));
        job.begin_part(0);
        job.add_audio(1, codes("two"));
        job.complete_part(1, 1);
        job.add_audio(0, codes("one"));
        job.complete_part(0, 1);
        assert_eq!(said(&finish(handle.outcome).await.unwrap().pcm), "one|two");
    }

    #[tokio::test]
    async fn missing_or_tampered_audio_is_rejected() {
        let scheduler = scheduler_with(test_config());
        let (tx, _rx) = mpsc::channel(4);
        let peer_keys = PeerKeypair::generate();
        let conn = PeerConn::new(Uuid::new_v4(), "p".into(), peer_keys.public_bytes(), tx);
        let id = Uuid::new_v4();
        let (eph, keys) = crypto::create_session(conn.public_key, id).unwrap();
        let theirs = peer_keys.open_session(eph, id).unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        conn.register(
            id,
            Arc::new(ActiveJob {
                keys: Arc::new(keys),
                last_seq: Mutex::new(None),
                coded: false,
                events,
            }),
        );
        let frame = |seq: u32| {
            AudioChunk {
                job_id: id,
                seq,
                last: false,
                ciphertext: theirs.seal_audio(seq, false, &[1, 0]).unwrap(),
            }
            .encode()
        };
        conn.handle_audio(&frame(0)).unwrap();
        assert!(matches!(conn.handle_audio(&frame(0)), Err(ResultError::Sequence)));
        assert!(matches!(conn.handle_audio(&frame(2)), Err(ResultError::Sequence)));
        let mut tampered = frame(1);
        *tampered.last_mut().unwrap() ^= 1;
        assert!(matches!(conn.handle_audio(&tampered), Err(ResultError::Crypto(_))));
        conn.handle_audio(&frame(1)).unwrap();
        assert!(matches!(received.try_recv(), Ok(PartEvent::Audio(pcm)) if pcm == [1]));
        assert!(matches!(
            received.try_recv(),
            Ok(PartEvent::Failed { retryable: true, .. })
        ));
        drop(scheduler);
    }

    #[tokio::test]
    async fn peers_without_the_voice_wait_until_they_have_it() {
        let scheduler = scheduler_with(test_config());
        tokio::spawn(scheduler.clone().run());
        let (peer, _) = spawn_fake_peer(&scheduler, 5.0, true);
        scheduler.update_voices(peer.id, vec![]);
        let handle = job(&scheduler, &["Hello."], false, PeerFilter::default());
        scheduler.submit(handle.job.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!handle.job.is_done());
        scheduler.update_voices(peer.id, vec![voice(&scheduler).model_sha256]);
        assert_eq!(said(&finish(handle.outcome).await.unwrap().pcm), "Hello.");
    }

    #[tokio::test]
    async fn peers_learn_their_stored_and_refined_score() {
        let scheduler = scheduler_with(test_config());
        for wants_score in [true, false] {
            let (tx, mut rx) = mpsc::channel(4);
            let mut conn = PeerConn::new(Uuid::new_v4(), "p".into(), [9; 32], tx);
            conn.wants_score = wants_score;
            let conn = Arc::new(conn);
            let request = scheduler.add_peer(conn.clone(), device(), vec![], false, Some(10.0), Some("tiny".into()));
            assert!(request.is_none());
            assert_eq!(scheduler.peer_score(conn.id), Some(10.0));

            scheduler.update_score_from_job(conn.id, "tiny", 20_000, 1_000);
            assert_eq!(scheduler.peer_score(conn.id), Some(12.0));
            match rx.try_recv() {
                Ok(Outbound::Json(ServerMessage::Score { score })) => assert!(wants_score && score == 12.0),
                Ok(_) => panic!("unexpected message"),
                Err(_) => assert!(!wants_score),
            }
        }
    }

    #[tokio::test]
    async fn new_voices_are_announced_and_a_new_benchmark_voice_is_measured() {
        let (dir, library) = test_library();
        let scheduler = Scheduler::new(test_config(), Arc::new(Db::open_in_memory().unwrap()), library);
        let (tx, mut rx) = mpsc::channel(16);
        let conn = Arc::new(PeerConn::new(Uuid::new_v4(), "p".into(), [9; 32], tx));
        let request = scheduler.add_peer(conn, device(), vec![], false, Some(3.0), Some("tiny".into()));
        assert!(request.is_none(), "the stored score is still valid");

        std::fs::remove_file(dir.path().join("tiny.onnx")).unwrap();
        assert!(scheduler.library.refresh().unwrap());
        scheduler.voices_changed();
        assert!(matches!(
            rx.recv().await,
            Some(Outbound::Json(ServerMessage::Voices { voices })) if voices.len() == 1
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Outbound::Json(ServerMessage::RunBenchmark { request })) if request.voice.name == "other"
        ));
        assert_eq!(scheduler.peer_statuses()[0].score, None);
    }
}
