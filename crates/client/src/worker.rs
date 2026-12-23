//! The speech worker process.
//!
//! All native code (Piper, onnxruntime, GPU drivers) runs in a separate process started
//! from the same executable (`phonarelay-client worker ...`). If a driver
//! crashes, only the worker dies; the client stays connected, reports the failure
//! and starts a new worker.
//!
//! Parent and worker talk over stdin/stdout with frames of
//! `[kind: u8][length: u32 LE][payload]`, kind 1 = JSON, kind 2 = audio (sample
//! rate as u32 LE, then 16-bit PCM). Text and audio are passed through the pipes
//! only and never written to disk.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use phonarelay_protocol::frames::{bytes_to_pcm, pcm_to_bytes};
use phonarelay_protocol::messages::Backend;
use phonarelay_protocol::speech::{SpeechOptions, SpeechTask};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use crate::engine::{Engine, EngineDevice, Piece, Voice, WARNING};

const KIND_JSON: u8 = 1;
const KIND_AUDIO: u8 = 2;
const MAX_FRAME: usize = 1 << 30;

/// Voices kept in memory. Loading one takes about a second.
pub const MAX_LOADED_VOICES: usize = 4;

/// Separates pieces of text that are spoken as independent utterances.
const UTTERANCE_BREAK: &str = "\n\n";

/// What does the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compute {
    pub backend: Backend,
    /// Index of the GPU, see [`EngineDevice::index`].
    pub device: u32,
    /// CPU threads (0 = automatic).
    pub threads: u32,
}

/// Requests from the parent.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerRequest {
    Speak {
        model: PathBuf,
        config: PathBuf,
        task: SpeechTask,
    },
    /// Load a voice and speak something nobody hears, so its first job is as fast as any other.
    Prepare {
        model: PathBuf,
        config: PathBuf,
    },
    Cancel,
    Shutdown,
}

/// Events from the worker.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WorkerEvent {
    Ready {
        piper_version: String,
        load_ms: u64,
    },
    /// Everything was spoken. Loading the voice does not count as processing.
    Done {
        processing_ms: u64,
    },
    Error {
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Worker side (runs in the child process, synchronous)
// ---------------------------------------------------------------------------

/// One buffer, so the other side is not woken up for the header alone.
fn frame(kind: u8, payload: &[&[u8]]) -> Zeroizing<Vec<u8>> {
    let len: usize = payload.iter().map(|p| p.len()).sum();
    let mut frame = Zeroizing::new(Vec::with_capacity(5 + len));
    frame.push(kind);
    frame.extend_from_slice(&(len as u32).to_le_bytes());
    for part in payload {
        frame.extend_from_slice(part);
    }
    frame
}

fn read_frame(input: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    input.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header[1..5].try_into().expect("4 bytes")) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    input.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

fn emit_frame(kind: u8, payload: &[&[u8]]) {
    let mut out = std::io::stdout().lock();
    if out.write_all(&frame(kind, payload)).and_then(|()| out.flush()).is_err() {
        std::process::exit(0); // Parent is gone.
    }
}

fn emit(event: &WorkerEvent) {
    emit_frame(
        KIND_JSON,
        &[&serde_json::to_vec(event).expect("worker events serialize")],
    );
}

fn emit_audio(sample_rate: u32, pcm: &[i16]) {
    let bytes = Zeroizing::new(pcm_to_bytes(pcm));
    emit_frame(KIND_AUDIO, &[&sample_rate.to_le_bytes(), &bytes]);
}

enum Incoming {
    Job {
        model: PathBuf,
        config: PathBuf,
        task: SpeechTask,
    },
    Prepare {
        model: PathBuf,
        config: PathBuf,
    },
    Shutdown,
}

/// The loaded voices, most recently used last.
struct LoadedVoices<'e> {
    engine: &'e Engine,
    compute: Compute,
    voices: Vec<(PathBuf, Voice<'e>)>,
}

impl<'e> LoadedVoices<'e> {
    fn get(&mut self, model: &Path, config: &Path) -> anyhow::Result<&Voice<'e>> {
        if let Some(i) = self.voices.iter().position(|(path, _)| path == model) {
            let entry = self.voices.remove(i);
            self.voices.push(entry);
        } else {
            let Compute {
                backend,
                device,
                threads,
            } = self.compute;
            let voice = self.engine.load_voice(model, config, backend, device, threads)?;
            if self.voices.len() >= MAX_LOADED_VOICES {
                self.voices.remove(0);
            }
            self.voices.push((model.to_path_buf(), voice));
        }
        Ok(&self.voices.last().expect("just added").1)
    }
}

/// Speaks all utterances of a text with pauses between the sentences.
fn speak_all(
    voice: &Voice<'_>,
    text: &str,
    options: &SpeechOptions,
    stream: bool,
    abort: &AtomicI32,
    on_audio: &mut dyn FnMut(u32, &[i16]),
) -> anyhow::Result<()> {
    let mut first = true;
    for utterance in text.split(UTTERANCE_BREAK).filter(|t| !t.trim().is_empty()) {
        voice.speak(utterance, options, stream, abort, &mut |piece: Piece<'_>| {
            let pause = u64::from(piece.sample_rate) * u64::from(options.sentence_silence_ms) / 1000;
            if piece.sentence_start && !std::mem::replace(&mut first, false) && pause > 0 {
                on_audio(piece.sample_rate, &vec![0; pause as usize]);
            }
            on_audio(piece.sample_rate, piece.pcm);
        })?;
    }
    Ok(())
}

/// Spoken while a voice is prepared: a short and a longer sentence, because graphics
/// cards and memory pools prepare for the sizes they see.
const PREPARE_TEXTS: [&str; 2] = [
    "Hello.",
    "The harbour was quiet when the first boats came in, because the wind had turned during the night and the sea was still rough.",
];

fn prepare(voice: &Voice<'_>, abort: &AtomicI32) -> anyhow::Result<()> {
    for text in PREPARE_TEXTS {
        for stream in [false, true] {
            voice.speak(text, &SpeechOptions::default(), stream, abort, &mut |_| {})?;
        }
    }
    Ok(())
}

/// Keeps Windows from slowing the worker down to save energy, which it may do with
/// anything that has no window.
#[cfg(windows)]
fn claim_full_speed() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pseudo handle of this process is always valid, and `state` has the type
    // and size this information class expects. Failures only cost speed.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn claim_full_speed() {}

/// Entry point of `phonarelay-client worker`.
pub fn run_worker(install_dir: &Path, compute: Compute) -> anyhow::Result<()> {
    let started = Instant::now();
    claim_full_speed();
    let engine = match Engine::load(install_dir) {
        Ok(e) => e,
        Err(e) => {
            emit(&WorkerEvent::Error {
                message: format!("{e:#}"),
            });
            return Err(e);
        }
    };
    let mut voices = LoadedVoices {
        engine: &engine,
        compute,
        voices: Vec::new(),
    };
    emit(&WorkerEvent::Ready {
        piper_version: engine.piper_version(),
        load_ms: started.elapsed().as_millis() as u64,
    });

    // A reader thread receives jobs and cancel requests while the main thread speaks.
    let abort = Arc::new(AtomicI32::new(0));
    let (jobs_tx, jobs_rx) = std::sync::mpsc::channel::<Incoming>();
    let reader_abort = abort.clone();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let Ok((kind, payload)) = read_frame(&mut stdin) else {
                reader_abort.store(1, Ordering::SeqCst);
                let _ = jobs_tx.send(Incoming::Shutdown);
                return;
            };
            if kind != KIND_JSON {
                continue;
            }
            match serde_json::from_slice::<WorkerRequest>(&payload) {
                Ok(WorkerRequest::Speak { model, config, task }) => {
                    reader_abort.store(0, Ordering::SeqCst);
                    let _ = jobs_tx.send(Incoming::Job { model, config, task });
                }
                Ok(WorkerRequest::Prepare { model, config }) => {
                    reader_abort.store(0, Ordering::SeqCst);
                    let _ = jobs_tx.send(Incoming::Prepare { model, config });
                }
                Ok(WorkerRequest::Cancel) => reader_abort.store(1, Ordering::SeqCst),
                Ok(WorkerRequest::Shutdown) | Err(_) => {
                    reader_abort.store(1, Ordering::SeqCst);
                    let _ = jobs_tx.send(Incoming::Shutdown);
                    return;
                }
            }
        }
    });

    while let Ok(incoming) = jobs_rx.recv() {
        let outcome = match incoming {
            Incoming::Job { model, config, task } => voices.get(&model, &config).and_then(|voice| {
                let started = Instant::now();
                speak_all(voice, &task.text, &task.options, task.stream, &abort, &mut emit_audio)?;
                Ok(started.elapsed().as_millis() as u64)
            }),
            Incoming::Prepare { model, config } => {
                let started = Instant::now();
                voices
                    .get(&model, &config)
                    .and_then(|voice| prepare(voice, &abort))
                    .map(|()| started.elapsed().as_millis() as u64)
            }
            Incoming::Shutdown => break,
        };
        match outcome {
            Ok(processing_ms) => emit(&WorkerEvent::Done { processing_ms }),
            Err(e) => emit(&WorkerEvent::Error {
                message: format!("{e:#}"),
            }),
        }
    }
    Ok(())
}

/// Entry point of `phonarelay-client detect-devices`: prints the devices as JSON.
pub fn run_detect(install_dir: &Path) -> anyhow::Result<()> {
    let engine = Engine::load(install_dir)?;
    println!("{}", serde_json::to_string(&engine.devices()?)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Parent side (async)
// ---------------------------------------------------------------------------

/// Starts a hidden child process of this executable.
fn command(args: &[&str]) -> anyhow::Result<tokio::process::Command> {
    let exe = std::env::current_exe()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// Lists the GPUs in a child process (a crashing driver cannot hurt us).
pub async fn detect_devices() -> anyhow::Result<Vec<EngineDevice>> {
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        command(&["detect-devices"])?
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("device detection timed out")??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "device detection failed: {}",
            stderr.lines().last().unwrap_or("unknown error")
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('['))
        .context("no device list received")?;
    Ok(serde_json::from_str(json)?)
}

/// Errors of a worker run.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("cancelled")]
    Cancelled,
    #[error("the worker process stopped unexpectedly")]
    Crashed,
    #[error("{0}")]
    Failed(String),
}

/// A running worker.
pub struct WorkerHandle {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    pub compute: Compute,
    /// Models of the voices that were loaded ahead of their first job.
    pub prepared: HashSet<PathBuf>,
}

/// One message from the worker.
enum WorkerMessage {
    Event(WorkerEvent),
    Audio(u32, Zeroizing<Vec<i16>>),
}

async fn send_request(stdin: &Mutex<ChildStdin>, request: &WorkerRequest) -> std::io::Result<()> {
    let json = Zeroizing::new(serde_json::to_vec(request).expect("requests serialize"));
    let mut stdin = stdin.lock().await;
    stdin.write_all(&frame(KIND_JSON, &[&json])).await?;
    stdin.flush().await
}

async fn read_message(stdout: &mut BufReader<ChildStdout>) -> Result<WorkerMessage, WorkerError> {
    loop {
        let mut header = [0u8; 5];
        stdout.read_exact(&mut header).await.map_err(|_| WorkerError::Crashed)?;
        let len = u32::from_le_bytes(header[1..5].try_into().expect("4 bytes")) as usize;
        if len > MAX_FRAME {
            return Err(WorkerError::Crashed);
        }
        let mut payload = Zeroizing::new(vec![0u8; len]);
        stdout
            .read_exact(&mut payload)
            .await
            .map_err(|_| WorkerError::Crashed)?;
        match header[0] {
            KIND_JSON => {
                return serde_json::from_slice(&payload)
                    .map(WorkerMessage::Event)
                    .map_err(|e| WorkerError::Failed(format!("invalid worker message: {e}")));
            }
            KIND_AUDIO if len >= 4 => {
                let rate = u32::from_le_bytes(payload[..4].try_into().expect("4 bytes"));
                return Ok(WorkerMessage::Audio(rate, Zeroizing::new(bytes_to_pcm(&payload[4..]))));
            }
            _ => {}
        }
    }
}

impl WorkerHandle {
    /// Starts a worker and waits until the engine is loaded.
    pub async fn start(compute: Compute) -> anyhow::Result<Self> {
        let mut child = command(&[
            "worker",
            "--backend",
            compute.backend.as_str(),
            "--device",
            &compute.device.to_string(),
            "--threads",
            &compute.threads.to_string(),
        ])?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting the worker process")?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().context("worker stdin")?));
        let mut stdout = BufReader::new(child.stdout.take().context("worker stdout")?);

        // Native log lines (warnings from onnxruntime) go to our log.
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(warning) = line.strip_prefix(WARNING) {
                        warn!(target: "worker", "{warning}");
                    } else if !line.trim().is_empty() {
                        debug!(target: "worker", "{line}");
                    }
                }
            });
        }

        match tokio::time::timeout(Duration::from_secs(60), read_message(&mut stdout)).await {
            Ok(Ok(WorkerMessage::Event(WorkerEvent::Ready { piper_version, load_ms }))) => {
                info!(backend = %compute.backend, load_ms, piper = %piper_version, "worker ready");
            }
            Ok(Ok(WorkerMessage::Event(WorkerEvent::Error { message }))) => bail!("{message}"),
            Ok(Ok(_)) => bail!("unexpected worker message"),
            Ok(Err(e)) => bail!("{e}"),
            Err(_) => bail!("loading the engine took too long"),
        }
        Ok(Self {
            child,
            stdin,
            stdout,
            compute,
            prepared: HashSet::new(),
        })
    }

    /// Speaks a text, reporting audio (sample rate and samples) as it is produced.
    /// Returns the processing time in milliseconds.
    pub async fn speak(
        &mut self,
        model: &Path,
        config: &Path,
        task: &SpeechTask,
        cancel: &CancellationToken,
        mut on_audio: impl FnMut(u32, &[i16]) + Send,
    ) -> Result<u64, WorkerError> {
        let request = WorkerRequest::Speak {
            model: model.to_path_buf(),
            config: config.to_path_buf(),
            task: task.clone(),
        };
        self.run(&request, cancel, &mut on_audio).await
    }

    /// Loads a voice ahead of its first job. Returns how long it took in milliseconds.
    pub async fn prepare(
        &mut self,
        model: &Path,
        config: &Path,
        cancel: &CancellationToken,
    ) -> Result<u64, WorkerError> {
        let request = WorkerRequest::Prepare {
            model: model.to_path_buf(),
            config: config.to_path_buf(),
        };
        self.run(&request, cancel, &mut |_, _| {}).await
    }

    async fn run(
        &mut self,
        request: &WorkerRequest,
        cancel: &CancellationToken,
        on_audio: &mut (dyn FnMut(u32, &[i16]) + Send),
    ) -> Result<u64, WorkerError> {
        send_request(&self.stdin, request)
            .await
            .map_err(|_| WorkerError::Crashed)?;

        let mut cancel_sent = false;
        loop {
            let message = {
                let read = read_message(&mut self.stdout);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        message = &mut read => break message?,
                        () = cancel.cancelled(), if !cancel_sent => {
                            cancel_sent = true;
                            send_request(&self.stdin, &WorkerRequest::Cancel).await.map_err(|_| WorkerError::Crashed)?;
                        }
                    }
                }
            };
            match message {
                WorkerMessage::Audio(rate, pcm) if !cancel_sent => on_audio(rate, &pcm),
                WorkerMessage::Event(WorkerEvent::Done { .. } | WorkerEvent::Error { .. }) if cancel_sent => {
                    return Err(WorkerError::Cancelled);
                }
                WorkerMessage::Event(WorkerEvent::Done { processing_ms }) => return Ok(processing_ms),
                WorkerMessage::Event(WorkerEvent::Error { message }) => return Err(WorkerError::Failed(message)),
                WorkerMessage::Event(WorkerEvent::Ready { .. }) | WorkerMessage::Audio(..) => {}
            }
        }
    }

    /// Stops the worker.
    pub async fn shutdown(mut self) {
        let _ = send_request(&self.stdin, &WorkerRequest::Shutdown).await;
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            warn!("worker did not stop; killing it");
            let _ = self.child.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let buf = frame(KIND_JSON, &[b"{\"op\":", b"\"cancel\"}"]);
        let (kind, payload) = read_frame(&mut buf.as_slice()).unwrap();
        assert_eq!(kind, KIND_JSON);
        let request: WorkerRequest = serde_json::from_slice(&payload).unwrap();
        assert!(matches!(request, WorkerRequest::Cancel));
    }
}
