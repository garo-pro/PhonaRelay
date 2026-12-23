//! The background peer: keeps the connection to the server and does the work.
//!
//! One job at a time: while a job (or a benchmark) runs, offers are declined
//! with "busy". Text arrives encrypted for this device only, is decrypted into
//! memory and handed to the worker process. The speech goes back sentence by
//! sentence, encrypted with the job's audio key. Voices come from the server and
//! are downloaded in the background.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use phonarelay_protocol::PROTOCOL_VERSION;
use phonarelay_protocol::crypto::{self, PeerKeypair, SessionKeys};
use phonarelay_protocol::frames::{AUDIO_CHUNK_SIZE, AudioChunk, pcm_to_bytes};
use phonarelay_protocol::messages::{
    Backend, BenchmarkRequest, BenchmarkResult, DECLINE_BUSY, DECLINE_VOICE_MISSING, PeerMessage, ServerMessage,
    decode_sealed, encode_sealed,
};
use phonarelay_protocol::speech::{self, SpeechResult, SpeechTask};
use phonarelay_protocol::voices::VoiceSpec;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::{ClientConfig, Paths, UpdateSettings};
use crate::engine::EngineDevice;
use crate::ipc::{self, SharedStatus};
use crate::tones::{self, Tone};
use crate::updater::StagedUpdate;
use crate::voices::{self, SyncEvent, VoiceServer, VoiceStore};
use crate::worker::{Compute, MAX_LOADED_VOICES, WorkerError, WorkerHandle};

/// Why the agent stopped.
#[derive(Debug)]
pub enum AgentExit {
    /// The token is invalid or was revoked: setup must run again.
    NeedsEnrollment,
    /// An update was applied; restart the executable.
    Restart,
    /// The user or the system asked the client to stop.
    Shutdown,
}

/// How a single connection ended.
enum SessionEnd {
    Disconnected(String),
    Reconnect(String),
    Unauthorized,
    Exit(AgentExit),
}

/// Consecutive worker failures on a GPU backend before falling back to the CPU.
const MAX_GPU_FAILURES: u32 = 3;
const PING_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

enum Internal {
    JobDone {
        job_id: Uuid,
        /// The last message about the job. It is sent only when the job is over here too:
        /// the server answers it with the next offer, which must not find this device busy.
        report: Option<PeerMessage>,
        worker_failed: bool,
        succeeded: bool,
    },
    BenchmarkDone(BenchmarkRequest, anyhow::Result<BenchmarkResult>),
}

/// Decrypted text and the job's keys, handed from the connection to the job task.
type TextDelivery = (SpeechTask, SessionKeys);

struct CurrentJob {
    id: Uuid,
    cancel: CancellationToken,
    text_tx: Option<oneshot::Sender<TextDelivery>>,
}

pub struct Agent {
    paths: Paths,
    config: ClientConfig,
    keys: PeerKeypair,
    store: VoiceStore,
    status: SharedStatus,
    worker: Arc<Mutex<Option<WorkerHandle>>>,
    devices: Vec<EngineDevice>,
    gpu_failures: u32,
    settings_tx: watch::Sender<UpdateSettings>,
    staged_rx: mpsc::Receiver<StagedUpdate>,
    staged: Option<StagedUpdate>,
    commands_rx: mpsc::Receiver<ipc::Command>,
}

impl Agent {
    pub fn new(
        paths: Paths,
        config: ClientConfig,
        status: SharedStatus,
        settings_tx: watch::Sender<UpdateSettings>,
        staged_rx: mpsc::Receiver<StagedUpdate>,
        commands_rx: mpsc::Receiver<ipc::Command>,
    ) -> anyhow::Result<Self> {
        let keys = paths.load_or_create_keypair()?;
        Ok(Self {
            store: VoiceStore::new(paths.voices_dir.clone()),
            paths,
            config,
            keys,
            status,
            worker: Arc::new(Mutex::new(None)),
            devices: Vec::new(),
            gpu_failures: 0,
            settings_tx,
            staged_rx,
            staged: None,
            commands_rx,
        })
    }

    fn set_status(&self, f: impl FnOnce(&mut ipc::AgentStatus)) {
        f(&mut self.status.lock().unwrap());
    }

    /// Runs until the agent has to stop. Reconnects with backoff.
    pub async fn run(mut self) -> AgentExit {
        self.devices = crate::worker::detect_devices().await.unwrap_or_else(|e| {
            warn!("device detection failed: {e:#}");
            Vec::new()
        });

        let mut backoff = Duration::from_secs(1);
        loop {
            let started = Instant::now();
            let end = self.session().await;
            self.set_status(|s| s.connected = false);
            match end {
                SessionEnd::Exit(exit) => {
                    self.stop_worker().await;
                    return exit;
                }
                SessionEnd::Unauthorized => {
                    error!("the server no longer accepts this device's token; setup has to run again");
                    self.stop_worker().await;
                    return AgentExit::NeedsEnrollment;
                }
                SessionEnd::Reconnect(reason) => {
                    info!(%reason, "reconnecting");
                    backoff = Duration::from_secs(1);
                    continue;
                }
                SessionEnd::Disconnected(reason) => {
                    if started.elapsed() > Duration::from_secs(60) {
                        backoff = Duration::from_secs(1);
                    }
                    warn!(%reason, retry_in = backoff.as_secs(), "connection lost");
                    self.set_status(|s| s.last_error = Some(reason));
                }
            }
            // Wait, but keep handling commands and updates meanwhile.
            let deadline = tokio::time::sleep(backoff);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    () = &mut deadline => break,
                    Some(cmd) = self.commands_rx.recv() => { let _ = self.handle_command(cmd); }
                    Some(staged) = self.staged_rx.recv() => {
                        // Not connected means not working: apply right away.
                        if let Some(exit) = self.apply_update(staged).await {
                            return exit;
                        }
                    }
                }
            }
            backoff = (backoff * 2).min(Duration::from_secs(60));
        }
    }

    async fn stop_worker(&self) {
        if let Some(worker) = self.worker.lock().await.take() {
            worker.shutdown().await;
        }
    }

    /// Reloads the configuration. Returns a reason to reconnect if needed.
    fn handle_command(&mut self, command: ipc::Command) -> Option<String> {
        match command {
            ipc::Command::Reload => match ClientConfig::load(&self.paths.config_file) {
                Ok(new) => {
                    let reconnect = new.server_url != self.config.server_url
                        || new.backend != self.config.backend
                        || new.device_name != self.config.device_name
                        || new.preload_voices != self.config.preload_voices
                        || new.credentials.as_ref().map(|c| &c.token)
                            != self.config.credentials.as_ref().map(|c| &c.token);
                    let _ = self.settings_tx.send(new.updates.clone());
                    tones::configure(&new.tones);
                    info!("configuration reloaded");
                    self.config = new;
                    reconnect.then(|| "configuration changed".to_string())
                }
                Err(e) => {
                    warn!("reloading the configuration failed: {e:#}");
                    None
                }
            },
        }
    }

    async fn apply_update(&mut self, staged: StagedUpdate) -> Option<AgentExit> {
        self.stop_worker().await;
        match crate::updater::apply(&staged, &self.paths.install_dir) {
            Ok(()) => Some(AgentExit::Restart),
            Err(e) => {
                error!("applying the update failed: {e:#}");
                None
            }
        }
    }

    fn compute(&self) -> Compute {
        Compute {
            backend: self.config.backend,
            device: crate::detect::best_gpu(&self.devices).map_or(0, |d| d.index),
            threads: self.config.threads,
        }
    }

    /// Takes over the server's list of voices: deletes what is gone and queues
    /// the missing ones, the benchmark voice first.
    fn update_voices(
        &self,
        offered: &[VoiceSpec],
        benchmark: Option<&BenchmarkRequest>,
        wanted: &watch::Sender<Vec<VoiceSpec>>,
    ) {
        // An empty list is more likely a server problem than a reason to delete everything.
        if !offered.is_empty() {
            self.store.prune(offered);
        }
        let mut list: Vec<VoiceSpec> = benchmark.map(|b| b.voice.clone()).into_iter().collect();
        if self.config.preload_voices {
            list.extend(
                offered
                    .iter()
                    .filter(|v| !list.contains(v))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
        } else {
            // Keep what was asked for before, as long as the server still has it.
            let earlier = wanted.borrow().clone();
            list.extend(earlier.into_iter().filter(|v| offered.contains(v)));
        }
        wanted.send_replace(list);
        self.count_voices(offered);
    }

    fn count_voices(&self, offered: &[VoiceSpec]) {
        let ready = self.store.available(offered).len();
        self.set_status(|s| {
            s.voices_total = offered.len();
            s.voices_ready = ready;
        });
    }

    async fn session(&mut self) -> SessionEnd {
        let Some(credentials) = self.config.credentials.clone() else {
            return SessionEnd::Unauthorized;
        };
        let url = match self.config.connect_url() {
            Ok(u) => u,
            Err(e) => return SessionEnd::Disconnected(format!("{e:#}")),
        };
        let mut request = match url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => return SessionEnd::Disconnected(e.to_string()),
        };
        let Ok(auth) = HeaderValue::from_str(&format!("Bearer {}", credentials.token)) else {
            return SessionEnd::Unauthorized;
        };
        request.headers_mut().insert("Authorization", auth);
        if let Ok(ua) = HeaderValue::from_str(&crate::net::user_agent()) {
            request.headers_mut().insert("User-Agent", ua);
        }
        let tls = match crate::net::tls_config(self.config.ca_certificate.as_deref()) {
            Ok(t) => t,
            Err(e) => return SessionEnd::Disconnected(format!("{e:#}")),
        };
        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(8 << 20);
        ws_config.max_frame_size = Some(8 << 20);
        let connect = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(ws_config),
            // Send every message right away (TCP_NODELAY).
            true,
            Some(tokio_tungstenite::Connector::Rustls(tls)),
        );
        let (socket, _) = match tokio::time::timeout(Duration::from_secs(30), connect).await {
            Err(_) => return SessionEnd::Disconnected("connecting timed out".into()),
            Ok(Err(WsError::Http(response))) if response.status() == StatusCode::UNAUTHORIZED => {
                return SessionEnd::Unauthorized;
            }
            Ok(Err(e)) => return SessionEnd::Disconnected(e.to_string()),
            Ok(Ok(s)) => s,
        };
        let (mut sink, mut stream) = socket.split();

        // Hello / welcome.
        let device = crate::detect::device_info(&self.devices, self.config.backend);
        let accelerator = device.accelerator.clone();
        let hello = PeerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            device,
            // The server's list is not known yet; the real report follows the welcome.
            voices: Vec::new(),
            busy: false,
            coded_audio: true,
            wants_score: true,
        };
        if sink.send(json_message(&hello)).await.is_err() {
            return SessionEnd::Disconnected("sending hello failed".into());
        }
        let welcome = match tokio::time::timeout(Duration::from_secs(15), stream.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<ServerMessage>(&text).ok(),
            Ok(Some(Ok(Message::Close(frame)))) => {
                return SessionEnd::Disconnected(format!("server closed the connection: {frame:?}"));
            }
            _ => None,
        };
        let Some(ServerMessage::Welcome {
            peer_id,
            server_version,
            voices: mut offered,
            benchmark,
            score,
        }) = welcome
        else {
            return SessionEnd::Disconnected(
                "no welcome from the server (it may be older than this client; update the server)".into(),
            );
        };
        info!(%peer_id, %server_version, backend = %self.config.backend, %accelerator, "connected to the server");
        let server = self.config.server_url.clone();
        let backend = self.config.backend.to_string();
        self.set_status(|s| {
            s.connected = true;
            s.server = server;
            s.backend = backend;
            s.accelerator = accelerator;
            s.last_error = None;
            // An older server sends no score; then one measured earlier stays valid
            // unless the server asks for a new benchmark.
            if score.is_some() || benchmark.is_some() {
                s.score = score;
            }
        });

        // Outgoing messages go through one channel so job tasks can send too.
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = out_rx.recv().await {
                let closing = matches!(message, Message::Close(_));
                if sink.send(message).await.is_err() || closing {
                    break;
                }
            }
            let _ = sink.close().await;
        });

        let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<Internal>();
        let mut current: Option<CurrentJob> = None;
        let mut benchmarking = false;
        let mut pending_benchmark = benchmark;

        // Voices are downloaded one after another while the connection lasts.
        let voice_server = match VoiceServer::new(&self.config) {
            Ok(s) => s,
            Err(e) => return SessionEnd::Disconnected(format!("{e:#}")),
        };
        let (wanted_tx, wanted_rx) = watch::channel(Vec::new());
        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<SyncEvent>();
        tokio::spawn(voices::sync(self.store.clone(), voice_server, wanted_rx, sync_tx));
        self.update_voices(&offered, pending_benchmark.as_ref(), &wanted_tx);
        let report_voices = |store: &VoiceStore, offered: &[VoiceSpec]| {
            let _ = out_tx.send(json_message(&PeerMessage::Voices {
                voices: store.available(offered),
            }));
        };
        report_voices(&self.store, &offered);
        self.spawn_prepare(&offered);

        let mut ping = tokio::time::interval(PING_INTERVAL);
        let end = loop {
            // Start a pending benchmark when idle and its voice is there.
            if !benchmarking
                && current.is_none()
                && let Some(request) = pending_benchmark.take_if(|r| self.store.has(&r.voice))
            {
                benchmarking = true;
                self.set_status(|s| s.working = true);
                self.spawn_benchmark(request, internal_tx.clone());
            }
            // Apply a staged update as soon as nothing is running.
            if self.staged.is_some() && !benchmarking && current.is_none() {
                let _ = out_tx.send(Message::Close(None));
                break SessionEnd::Exit(AgentExit::Restart);
            }

            tokio::select! {
                incoming = tokio::time::timeout(IDLE_TIMEOUT, stream.next()) => {
                    let message = match incoming {
                        Err(_) => break SessionEnd::Disconnected("the server stopped responding".into()),
                        Ok(None) => break SessionEnd::Disconnected("the server closed the connection".into()),
                        Ok(Some(Err(e))) => break SessionEnd::Disconnected(e.to_string()),
                        Ok(Some(Ok(m))) => m,
                    };
                    match message {
                        Message::Text(text) => {
                            let msg = match serde_json::from_str::<ServerMessage>(&text) {
                                Ok(m) => m,
                                Err(e) => { warn!("invalid server message: {e}"); continue; }
                            };
                            match msg {
                                ServerMessage::Offer { job_id, voice, text_chars } => {
                                    let busy = current.is_some() || benchmarking || self.staged.is_some();
                                    let reply = |accept: bool, reason: Option<&str>| PeerMessage::OfferReply {
                                        job_id, accept, reason: reason.map(str::to_string),
                                    };
                                    if busy {
                                        let _ = out_tx.send(json_message(&reply(false, Some(DECLINE_BUSY))));
                                        continue;
                                    }
                                    if !self.store.has(&voice) {
                                        let _ = out_tx.send(json_message(&reply(false, Some(DECLINE_VOICE_MISSING))));
                                        // Download this one next.
                                        wanted_tx.send_if_modified(|list| {
                                            if list.first() == Some(&voice) {
                                                return false;
                                            }
                                            list.retain(|v| *v != voice);
                                            list.insert(0, voice);
                                            true
                                        });
                                        continue;
                                    }
                                    let _ = out_tx.send(json_message(&reply(true, None)));
                                    debug!(%job_id, text_chars, voice = %voice.name, "job accepted");
                                    tones::play(Tone::JobReceived);
                                    let cancel = CancellationToken::new();
                                    let (text_tx, text_rx) = oneshot::channel();
                                    current = Some(CurrentJob { id: job_id, cancel: cancel.clone(), text_tx: Some(text_tx) });
                                    self.set_status(|s| s.working = true);
                                    self.spawn_job(JobSpec {
                                        job_id,
                                        model_path: self.store.model_path(&voice),
                                        config_path: self.store.config_path(&voice),
                                        cancel,
                                        text_rx,
                                        out_tx: out_tx.clone(),
                                        internal_tx: internal_tx.clone(),
                                    });
                                }
                                ServerMessage::Text { job_id, ephemeral_public_key, sealed } => {
                                    let Some(job) = current.as_mut().filter(|j| j.id == job_id) else {
                                        warn!(%job_id, "text for an unknown job");
                                        continue;
                                    };
                                    match open_text(&self.keys, job_id, &ephemeral_public_key, &sealed) {
                                        Ok(delivery) => {
                                            if let Some(tx) = job.text_tx.take() {
                                                let _ = tx.send(delivery);
                                            }
                                        }
                                        Err(e) => fail_job(&out_tx, job, &format!("{e:#}")),
                                    }
                                }
                                ServerMessage::Cancel { job_id } => {
                                    if let Some(job) = current.as_ref().filter(|j| j.id == job_id) {
                                        info!(%job_id, "job cancelled by the server");
                                        job.cancel.cancel();
                                    }
                                }
                                ServerMessage::Score { score } => self.set_status(|s| s.score = Some(score)),
                                ServerMessage::RunBenchmark { request } => {
                                    // The score so far was measured with another voice.
                                    self.set_status(|s| s.score = None);
                                    pending_benchmark = Some(request);
                                    self.update_voices(&offered, pending_benchmark.as_ref(), &wanted_tx);
                                }
                                ServerMessage::Revoked => break SessionEnd::Unauthorized,
                                ServerMessage::Voices { voices } | ServerMessage::Welcome { voices, .. } => {
                                    info!(voices = voices.len(), "the server's voices changed");
                                    offered = voices;
                                    self.update_voices(&offered, pending_benchmark.as_ref(), &wanted_tx);
                                    report_voices(&self.store, &offered);
                                    self.spawn_prepare(&offered);
                                }
                            }
                        }
                        Message::Close(frame) => break SessionEnd::Disconnected(format!("closed by the server: {frame:?}")),
                        _ => {}
                    }
                }
                Some(event) = internal_rx.recv() => match event {
                    Internal::JobDone { job_id, report, worker_failed, succeeded } => {
                        if current.as_ref().is_some_and(|j| j.id == job_id) {
                            current = None;
                        }
                        if let Some(report) = report {
                            let _ = out_tx.send(json_message(&report));
                        }
                        if worker_failed {
                            self.spawn_prepare(&offered);
                        }
                        if succeeded {
                            tones::play(Tone::JobFinished);
                        }
                        self.set_status(|s| { s.working = benchmarking; if succeeded { s.jobs_done += 1; } });
                        if let Some(end) = self.track_worker_health(worker_failed, succeeded) {
                            break end;
                        }
                    }
                    Internal::BenchmarkDone(request, result) => {
                        benchmarking = false;
                        self.set_status(|s| s.working = current.is_some());
                        match result {
                            Ok(result) => {
                                let speed = result.speed();
                                info!(voice = %result.voice, backend = %result.backend, speed = format!("{speed:.1}"), "benchmark finished");
                                self.set_status(|s| s.score = Some(speed));
                                let _ = out_tx.send(json_message(&PeerMessage::Benchmark { result }));
                                if let Some(end) = self.track_worker_health(false, true) { break end; }
                            }
                            Err(e) => {
                                warn!("benchmark failed: {e:#}");
                                if let Some(end) = self.track_worker_health(true, false) { break end; }
                                if self.config.backend != Backend::Cpu {
                                    // Try again; repeated failures switch to the CPU.
                                    pending_benchmark.get_or_insert(request);
                                }
                            }
                        }
                    }
                },
                Some(event) = sync_rx.recv() => match event {
                    SyncEvent::Ready => {
                        self.count_voices(&offered);
                        report_voices(&self.store, &offered);
                        self.spawn_prepare(&offered);
                    }
                    SyncEvent::Failed(voice, error) => {
                        warn!(voice = %voice.name, "voice download failed, trying again later: {error}");
                        self.set_status(|s| s.last_error = Some(format!("downloading voice {} failed", voice.name)));
                    }
                },
                Some(command) = self.commands_rx.recv() => {
                    if let Some(reason) = self.handle_command(command) {
                        if let Some(job) = &current { job.cancel.cancel(); }
                        break SessionEnd::Reconnect(reason);
                    }
                }
                Some(staged) = self.staged_rx.recv() => {
                    info!(update = %staged.description, "update ready; it is installed when the current work is done");
                    tones::play(Tone::UpdateDownloaded);
                    let description = staged.description.clone();
                    self.set_status(|s| s.pending_update = Some(description));
                    self.staged = Some(staged);
                }
                _ = ping.tick() => {
                    let _ = out_tx.send(Message::Ping(Vec::new().into()));
                }
            }
        };

        if let Some(job) = current {
            job.cancel.cancel();
        }
        drop(out_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;

        if matches!(end, SessionEnd::Exit(AgentExit::Restart))
            && let Some(staged) = self.staged.take()
        {
            return match self.apply_update(staged).await {
                Some(exit) => SessionEnd::Exit(exit),
                None => SessionEnd::Reconnect("update failed".into()),
            };
        }
        end
    }

    /// Counts worker failures; after several on a GPU backend, falls back to the CPU.
    fn track_worker_health(&mut self, failed: bool, succeeded: bool) -> Option<SessionEnd> {
        if succeeded {
            self.gpu_failures = 0;
            return None;
        }
        if !failed || self.config.backend == Backend::Cpu {
            return None;
        }
        self.gpu_failures += 1;
        if self.gpu_failures < MAX_GPU_FAILURES {
            return None;
        }
        warn!(backend = %self.config.backend, failures = self.gpu_failures, "the GPU backend keeps failing; switching to the CPU");
        self.config.backend = Backend::Cpu;
        self.gpu_failures = 0;
        if let Err(e) = self.config.save(&self.paths.config_file) {
            warn!("saving the configuration failed: {e:#}");
        }
        self.set_status(|s| s.last_error = Some("the GPU kept failing; switched to the CPU".into()));
        Some(SessionEnd::Reconnect("backend changed to CPU".into()))
    }

    fn spawn_benchmark(&self, request: BenchmarkRequest, internal: mpsc::UnboundedSender<Internal>) {
        let worker = self.worker.clone();
        let store = self.store.clone();
        let compute = self.compute();
        tokio::spawn(async move {
            let mut guard = worker.lock().await;
            let result = match ensure_worker(&mut guard, compute).await {
                Ok(handle) => crate::benchmark::measure(handle, &store, &request.voice).await,
                Err(e) => Err(e),
            };
            if result.is_err() {
                // A failed run may have left the worker in a bad state.
                if let Some(w) = guard.take() {
                    w.shutdown().await;
                }
            }
            drop(guard);
            let _ = internal.send(Internal::BenchmarkDone(request, result));
        });
    }

    /// Loads the voices that are on disk, so that no job has to wait for it.
    fn spawn_prepare(&self, offered: &[VoiceSpec]) {
        let voices: Vec<_> = offered
            .iter()
            .filter(|v| self.store.has(v))
            .take(MAX_LOADED_VOICES)
            .map(|v| (v.name.clone(), self.store.model_path(v), self.store.config_path(v)))
            .collect();
        let worker = self.worker.clone();
        let compute = self.compute();
        tokio::spawn(async move {
            for (name, model, config) in voices {
                // Jobs that arrive meanwhile get their turn between two voices.
                let mut guard = worker.lock().await;
                let result = match ensure_worker(&mut guard, compute).await {
                    Ok(handle) if handle.prepared.contains(&model) => continue,
                    Ok(handle) => {
                        let result = handle.prepare(&model, &config, &CancellationToken::new()).await;
                        handle.prepared.insert(model);
                        result.map_err(anyhow::Error::from)
                    }
                    Err(e) => Err(e),
                };
                match result {
                    Ok(ms) => info!(voice = %name, ms, "voice ready"),
                    Err(e) => {
                        warn!(voice = %name, "preparing the voice failed: {e:#}");
                        // The next job starts a new worker and reports if that fails too.
                        guard.take();
                        return;
                    }
                }
            }
        });
    }

    fn spawn_job(&self, job: JobSpec) {
        tokio::spawn(run_job(job, self.worker.clone(), self.compute()));
    }
}

struct JobSpec {
    job_id: Uuid,
    model_path: std::path::PathBuf,
    config_path: std::path::PathBuf,
    cancel: CancellationToken,
    text_rx: oneshot::Receiver<TextDelivery>,
    out_tx: mpsc::UnboundedSender<Message>,
    internal_tx: mpsc::UnboundedSender<Internal>,
}

fn json_message<T: serde::Serialize>(msg: &T) -> Message {
    Message::Text(serde_json::to_string(msg).expect("messages serialize").into())
}

fn fail_job(out_tx: &mpsc::UnboundedSender<Message>, job: &mut CurrentJob, error: &str) {
    warn!(job_id = %job.id, %error, "job failed");
    let _ = out_tx.send(json_message(&PeerMessage::JobFailed {
        job_id: job.id,
        error: error.to_string(),
        retryable: true,
    }));
    job.cancel.cancel();
    job.text_tx = None;
}

/// Decrypts the text of a job.
fn open_text(
    keys: &PeerKeypair,
    job_id: Uuid,
    ephemeral_public_key: &str,
    sealed: &str,
) -> anyhow::Result<TextDelivery> {
    let ephemeral = crypto::decode_key(ephemeral_public_key).context("key exchange failed")?;
    let session = keys.open_session(ephemeral, job_id).context("key exchange failed")?;
    let sealed = decode_sealed(sealed).context("the text is not valid base64")?;
    let plain = Zeroizing::new(
        session
            .open_text(0, true, &sealed)
            .context("decrypting the text failed")?,
    );
    let task = serde_json::from_slice(&plain).context("the text message is invalid")?;
    Ok((task, session))
}

/// Encrypts the audio of one job and sends it to the server.
struct AudioSender<'a> {
    job_id: Uuid,
    keys: SessionKeys,
    /// The server understands compressed audio.
    coded: bool,
    out_tx: &'a mpsc::UnboundedSender<Message>,
    seq: u32,
    sample_rate: u32,
    sample_count: u64,
    failed: bool,
}

impl AudioSender<'_> {
    fn send(&mut self, sample_rate: u32, pcm: &[i16]) {
        self.sample_rate = sample_rate;
        self.sample_count += pcm.len() as u64;
        for chunk in pcm.chunks(AUDIO_CHUNK_SIZE / 2) {
            let chunk = Zeroizing::new(if self.coded {
                speech::encode_audio(chunk)
            } else {
                pcm_to_bytes(chunk)
            });
            let Ok(ciphertext) = self.keys.seal_audio(self.seq, false, &chunk) else {
                self.failed = true;
                return;
            };
            let frame = AudioChunk {
                job_id: self.job_id,
                seq: self.seq,
                last: false,
                ciphertext,
            };
            let _ = self.out_tx.send(Message::Binary(frame.encode().into()));
            self.seq += 1;
        }
    }

    fn finish(self, processing_ms: u64, first_audio_ms: Option<u64>) -> anyhow::Result<PeerMessage> {
        anyhow::ensure!(!self.failed, "encryption failed");
        let result = SpeechResult {
            sample_rate: self.sample_rate,
            sample_count: self.sample_count,
            processing_ms,
            first_audio_ms,
        };
        let sealed = self.keys.seal_audio(self.seq, true, &serde_json::to_vec(&result)?)?;
        Ok(PeerMessage::JobFinished {
            job_id: self.job_id,
            seq: self.seq,
            sealed: encode_sealed(&sealed),
        })
    }
}

/// Makes sure the worker runs on the right device.
async fn ensure_worker(guard: &mut Option<WorkerHandle>, compute: Compute) -> anyhow::Result<&mut WorkerHandle> {
    if guard.as_ref().is_none_or(|w| w.compute != compute) {
        if let Some(old) = guard.take() {
            old.shutdown().await;
        }
        *guard = Some(
            WorkerHandle::start(compute)
                .await
                .context("starting the speech worker")?,
        );
    }
    Ok(guard.as_mut().expect("worker was just started"))
}

async fn run_job(job: JobSpec, worker: Arc<Mutex<Option<WorkerHandle>>>, compute: Compute) {
    let JobSpec {
        job_id,
        model_path,
        config_path,
        cancel,
        text_rx,
        out_tx,
        internal_tx,
    } = job;
    let failed = |error: String| {
        Some(PeerMessage::JobFailed {
            job_id,
            error,
            retryable: true,
        })
    };
    let mut report = None;
    let mut worker_failed = false;
    let mut succeeded = false;

    let mut guard = worker.lock().await;
    let handle = match ensure_worker(&mut guard, compute).await {
        Ok(h) => Some(h),
        Err(e) => {
            report = failed(format!("{e:#}"));
            worker_failed = true;
            None
        }
    };

    if let Some(handle) = handle {
        let text = tokio::select! {
            text = text_rx => text.ok(),
            () = cancel.cancelled() => None,
            () = tokio::time::sleep(Duration::from_secs(60)) => None,
        };
        if let Some((task, keys)) = text {
            let text_ready = Instant::now();
            let mut first_audio_ms = None;
            let mut sender = AudioSender {
                job_id,
                keys,
                coded: task.coded_audio,
                out_tx: &out_tx,
                seq: 0,
                sample_rate: 0,
                sample_count: 0,
                failed: false,
            };
            let result = handle
                .speak(&model_path, &config_path, &task, &cancel, |rate, pcm| {
                    first_audio_ms.get_or_insert_with(|| text_ready.elapsed().as_millis() as u64);
                    sender.send(rate, pcm);
                })
                .await;
            match result {
                Ok(processing_ms) => {
                    let samples = sender.sample_count;
                    match sender.finish(processing_ms, first_audio_ms) {
                        Ok(message) => {
                            report = Some(message);
                            info!(%job_id, processing_ms, samples, "job finished");
                            succeeded = true;
                        }
                        Err(e) => report = failed(format!("sealing the result failed: {e:#}")),
                    }
                }
                Err(WorkerError::Cancelled) => debug!(%job_id, "job cancelled"),
                Err(WorkerError::Crashed) => {
                    warn!(%job_id, "the worker process crashed");
                    guard.take();
                    worker_failed = true;
                    report = failed("the speech worker crashed".into());
                }
                Err(WorkerError::Failed(message)) => {
                    warn!(%job_id, %message, "speaking failed");
                    worker_failed = true;
                    report = failed(message);
                }
            }
        }
    }
    drop(guard);
    let _ = internal_tx.send(Internal::JobDone {
        job_id,
        report,
        worker_failed,
        succeeded,
    });
}
