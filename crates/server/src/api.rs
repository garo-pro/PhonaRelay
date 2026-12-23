//! The API for callers that want text spoken.
//!
//! `POST /api/v1/speech` (JSON, `Authorization: Bearer <api token>`)
//!
//! | field     | meaning                                                         |
//! |-----------|-----------------------------------------------------------------|
//! | text      | the text to say (required)                                      |
//! | voice     | voice name, see `GET /api/v1/voices` (only if the server allows it) |
//! | speaker   | speaker name or number, for voices with several                 |
//! | speed     | 0.25 to 4, 1 is the voice's own pace                            |
//! | noise_scale, noise_w_scale | variation of sound and rhythm, 0 to 2          |
//! | sentence_silence_ms | pause between sentences                               |
//! | format    | wav (default), mp3, opus, flac or pcm (16-bit samples)          |
//! | stream    | true to get the audio while it is produced                      |
//! | split     | false to never split the text across peers                      |
//! | peer      | peer id or name, or a list of them, that must be used           |
//! | peer_mode | "require" (default) or "prefer" (fall back to other peers)      |
//! | exclude_peer | peer id or name, or a list of them, that must never be used  |
//!
//! The answer is the audio file, with a `Server-Timing` header that says where the time
//! went. The peer fields only work with
//! `[api] allow_peer_selection = true`.
//!
//! A `PhonaRelay-Job-Id: <uuid>` header keeps the job when the caller disconnects; see
//! [`crate::kept`] for that and for `GET /api/v1/speech/{id}`, `.../audio` and `.../events`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use phonarelay_protocol::speech::{SpeechOptions, duration_ms};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};
use uuid::Uuid;

use crate::app::{ApiError, SharedState};
use crate::auth;
use crate::config::MAX_SENTENCE_SILENCE_MS;
use crate::db::{JobRecord, Write};
use crate::encode::{self, AudioFormat, Encoder};
use crate::kept::{self, KeptAudio, KeptJob};
use crate::library::Voice;
use crate::scheduler::{Job, JobEvent, JobHandle, JobSpec, PeerFilter, Speech};
use crate::text;

/// `GET /api/v1/health`: liveness probe without details.
pub async fn health(State(app): State<SharedState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "peers": app.scheduler.peer_count(),
    }))
}

/// `GET /api/v1/status`: connected peers and their scores (API token required).
pub async fn status(State(app): State<SharedState>, headers: HeaderMap) -> Result<Json<serde_json::Value>, ApiError> {
    authenticate(&app, &headers)?;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "default_voice": app.library.default_voice().map(|v| v.spec.name.clone()),
        "allow_request_override": app.config.voices.allow_request_override,
        "voices": app.library.voices().iter().map(|v| v.spec.name.clone()).collect::<Vec<_>>(),
        "peers": app.scheduler.peer_statuses(),
    })))
}

/// `GET /api/v1/voices`: the voices requests may use.
pub async fn voices(State(app): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    authenticate(&app, &headers)?;
    let default = app.library.default_voice().map(|v| v.spec.name.clone());
    let voices: Vec<Value> = app
        .library
        .voices()
        .iter()
        .map(|v| {
            json!({
                "name": v.spec.name,
                "language": v.language,
                "language_name": v.language_name,
                "quality": v.quality,
                "sample_rate": v.spec.sample_rate,
                "num_speakers": v.num_speakers,
                "speakers": v.speakers,
                "default": Some(&v.spec.name) == default.as_ref(),
            })
        })
        .collect();
    Ok(Json(json!({ "voices": voices })))
}

pub(crate) fn authenticate(app: &SharedState, headers: &HeaderMap) -> Result<Uuid, ApiError> {
    let token = auth::bearer(headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()))
        .ok_or_else(ApiError::unauthorized)?;
    app.db
        .use_api_token(&auth::hash_token(token))
        .map_err(ApiError::internal)?
        .ok_or_else(ApiError::unauthorized)
}

/// Releases a token's active job slot when dropped.
pub(crate) struct ActiveJobGuard {
    app: SharedState,
    token_id: Uuid,
}

impl ActiveJobGuard {
    fn acquire(app: &SharedState, token_id: Uuid) -> Result<Self, ApiError> {
        let mut active = app.active_jobs.lock().unwrap();
        let count = active.entry(token_id).or_insert(0);
        if *count >= app.config.rate_limit.max_active_jobs_per_token {
            return Err(ApiError::too_many(
                "too many jobs of this token are queued or running",
                Duration::from_secs(5),
            ));
        }
        *count += 1;
        Ok(Self {
            app: app.clone(),
            token_id,
        })
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let mut active = self.app.active_jobs.lock().unwrap();
        if let Some(count) = active.get_mut(&self.token_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                active.remove(&self.token_id);
            }
        }
    }
}

/// A string or a list of strings.
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
enum Names {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl Names {
    fn into_vec(self) -> Vec<String> {
        let names = match self {
            Self::None => Vec::new(),
            Self::One(name) => vec![name],
            Self::Many(names) => names,
        };
        names
            .into_iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    }
}

/// A speaker's name or number.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Speaker {
    Number(u32),
    Name(String),
}

/// The body of `POST /api/v1/speech`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRequest {
    text: String,
    voice: Option<String>,
    speaker: Option<Speaker>,
    speed: Option<f32>,
    noise_scale: Option<f32>,
    noise_w_scale: Option<f32>,
    sentence_silence_ms: Option<u32>,
    format: Option<String>,
    #[serde(default)]
    stream: bool,
    split: Option<bool>,
    #[serde(default)]
    peer: Names,
    peer_mode: Option<String>,
    #[serde(default)]
    exclude_peer: Names,
}

/// Applies the peer selection policy. Returns the filter and notices for the caller.
fn resolve_peers(
    allow_peer_selection: bool,
    only: Vec<String>,
    exclude: Vec<String>,
    mode: Option<&str>,
) -> Result<(PeerFilter, Vec<String>), ApiError> {
    let mode = mode.map(str::trim).filter(|m| !m.is_empty());
    if only.is_empty() && exclude.is_empty() && mode.is_none() {
        return Ok((PeerFilter::default(), Vec::new()));
    }
    // Check the policy before validating anything: ignored fields must not cause errors.
    if !allow_peer_selection {
        let notice = "The requested peer selection was not used: this server does not allow requests to choose peers."
            .to_string();
        return Ok((PeerFilter::default(), vec![notice]));
    }
    let mut notices = Vec::new();
    let prefer = match mode {
        None => false,
        Some(_) if only.is_empty() => {
            notices.push("peer_mode was ignored because no peer was given.".to_string());
            false
        }
        Some(m) if m.eq_ignore_ascii_case("require") => false,
        Some(m) if m.eq_ignore_ascii_case("prefer") => true,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "peer_mode must be 'require' or 'prefer', got '{other}'"
            )));
        }
    };
    Ok((PeerFilter { only, prefer, exclude }, notices))
}

pub(crate) fn parse_bool(value: &str) -> Result<bool, ApiError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        other => Err(ApiError::bad_request(format!("expected a boolean, got '{other}'"))),
    }
}

pub(crate) fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => Err(ApiError::new(rejection.status(), rejection.body_text())),
    }
}

/// A voice chosen for a request.
pub(crate) struct ChosenVoice {
    pub voice: Arc<Voice>,
    pub notices: Vec<String>,
    pub override_rejected: bool,
}

/// Applies the voice policy.
pub(crate) fn resolve_voice(app: &SharedState, requested: Option<&str>) -> Result<ChosenVoice, ApiError> {
    let default = || {
        app.library.default_voice().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "this server has no voices yet; try again when it has downloaded one",
            )
        })
    };
    let Some(name) = requested.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(ChosenVoice {
            voice: default()?,
            notices: Vec::new(),
            override_rejected: false,
        });
    };
    if !app.config.voices.allow_request_override {
        return Ok(ChosenVoice {
            voice: default()?,
            notices: vec![format!(
                "The requested voice '{name}' was not used: this server does not allow requests to choose the voice."
            )],
            override_rejected: true,
        });
    }
    match app.library.find(name) {
        Some(voice) => Ok(ChosenVoice {
            voice,
            notices: Vec::new(),
            override_rejected: false,
        }),
        None => Err(ApiError::bad_request(format!(
            "this server has no voice named '{name}'; GET /api/v1/voices lists its voices"
        ))),
    }
}

/// Checks a number of a request.
pub(crate) fn in_range(name: &str, value: Option<f32>, min: f32, max: f32) -> Result<Option<f32>, ApiError> {
    match value {
        Some(v) if !(min..=max).contains(&v) => {
            Err(ApiError::bad_request(format!("{name} must be between {min} and {max}")))
        }
        v => Ok(v),
    }
}

/// Checks the text and prepares it for Piper.
pub(crate) fn prepare_text(app: &SharedState, text: &str) -> Result<String, ApiError> {
    let max = app.config.speech.max_text_chars;
    let chars = text.chars().count();
    if chars > max {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the text has {chars} characters; this server accepts at most {max}"),
        ));
    }
    let text = text::prepare(text);
    if text.is_empty() {
        return Err(ApiError::bad_request("the text contains nothing to say"));
    }
    Ok(text)
}

/// Checks the API token, its rate limit and its limit of active jobs.
pub(crate) fn admit(app: &SharedState, headers: &HeaderMap) -> Result<(Uuid, ActiveJobGuard), ApiError> {
    let token_id = authorize(app, headers)?;
    let guard = ActiveJobGuard::acquire(app, token_id)?;
    Ok((token_id, guard))
}

/// Checks the API token and its rate limit.
fn authorize(app: &SharedState, headers: &HeaderMap) -> Result<Uuid, ApiError> {
    let token_id = authenticate(app, headers)?;
    if let Err(wait) = app.api_limiter.check(&token_id) {
        return Err(ApiError::too_many("rate limit exceeded", wait));
    }
    Ok(token_id)
}

/// A validated request, ready to be queued.
pub(crate) struct Submission {
    /// Prepared text.
    pub text: String,
    pub voice: ChosenVoice,
    pub options: SpeechOptions,
    /// Whether the text may be split across peers.
    pub split: bool,
    /// Whether the caller gets the audio while it is produced.
    pub stream: bool,
    pub peers: PeerFilter,
}

/// Splits long texts and queues the job.
pub(crate) fn submit(
    app: SharedState,
    token_id: Uuid,
    guard: ActiveJobGuard,
    started: Instant,
    created_at: i64,
    request: Submission,
) -> (JobContext, JobHandle) {
    let ChosenVoice {
        voice,
        notices,
        override_rejected,
    } = request.voice;

    // Split long texts across idle peers.
    let split = &app.config.splitting;
    let chars = request.text.chars().count();
    let mut parts = 1;
    if split.enabled && request.split && chars >= split.min_chars {
        let idle = app.scheduler.idle_peers_for(&voice.spec, &request.peers);
        parts = idle.min(split.max_parts).min(chars / split.min_part_chars);
    }
    let parts = if parts >= 2 {
        text::split(&request.text, parts, split.min_part_chars)
    } else {
        vec![request.text]
    };

    let handle = Job::create(JobSpec {
        voice: voice.spec.clone(),
        options: request.options,
        parts,
        stream: request.stream,
        peers: request.peers,
    });
    let job = handle.job.clone();
    // The text itself is never logged.
    info!(
        job = %job.id,
        token = %token_id,
        chars,
        parts = job.parts.len(),
        voice = %job.voice.name,
        "job queued"
    );
    app.scheduler.submit(job);

    let context = JobContext {
        app,
        token_id,
        created_at,
        started,
        language: voice.language.clone(),
        notices,
        override_rejected,
        _guard: guard,
    };
    (context, handle)
}

/// `POST /api/v1/speech`
pub async fn speak(
    State(app): State<SharedState>,
    headers: HeaderMap,
    body: Result<Json<SpeechRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    let created_at = crate::db::now();
    let key = kept::job_id(&headers)?;
    // A kept job takes its slot only once it is known to be new: a retried request must
    // not be refused for the slot its own first attempt holds.
    let (token_id, guard) = match key {
        None => admit(&app, &headers).map(|(token_id, guard)| (token_id, Some(guard)))?,
        Some(_) => (authorize(&app, &headers)?, None),
    };

    let request = json_body(body)?;
    let (peers, peer_notices) = resolve_peers(
        app.config.api.allow_peer_selection,
        request.peer.into_vec(),
        request.exclude_peer.into_vec(),
        request.peer_mode.as_deref(),
    )?;
    let format = match request.format.as_deref() {
        None => AudioFormat::Wav,
        Some(f) => AudioFormat::parse(f)
            .ok_or_else(|| ApiError::bad_request(format!("format must be {}", AudioFormat::NAMES)))?,
    };
    let mut voice = resolve_voice(&app, request.voice.as_deref())?;
    voice.notices.extend(peer_notices);
    let speaker = match request.speaker {
        // Belongs to the voice that is not used.
        _ if voice.override_rejected => None,
        None => None,
        Some(Speaker::Number(n)) => Some(voice.voice.speaker(&n.to_string()).map_err(ApiError::bad_request)?),
        Some(Speaker::Name(name)) => Some(voice.voice.speaker(&name).map_err(ApiError::bad_request)?),
    };
    let silence = request
        .sentence_silence_ms
        .unwrap_or(app.config.speech.sentence_silence_ms);
    if silence > MAX_SENTENCE_SILENCE_MS {
        return Err(ApiError::bad_request(format!(
            "sentence_silence_ms must be at most {MAX_SENTENCE_SILENCE_MS}"
        )));
    }
    let options = SpeechOptions {
        speaker,
        length_scale: in_range("speed", request.speed, 0.25, 4.0)?.map(|s| 1.0 / s),
        noise_scale: in_range("noise_scale", request.noise_scale, 0.0, 2.0)?,
        noise_w_scale: in_range("noise_w_scale", request.noise_w_scale, 0.0, 2.0)?,
        sentence_silence_ms: silence,
    };
    let text = prepare_text(&app, &request.text)?;

    if let Some(key) = key
        && let Some(existing) = app.kept.find_own(token_id, key)?
    {
        return Ok(kept_answer(&existing));
    }
    let guard = match guard {
        Some(guard) => guard,
        None => ActiveJobGuard::acquire(&app, token_id)?,
    };
    let kept_job = match key {
        None => None,
        Some(key) => match app.kept.register(token_id, key)? {
            (job, true) => Some(job),
            // Another request with this id got there first.
            (job, false) => return Ok(kept_answer(&job)),
        },
    };

    let submission = Submission {
        text,
        voice,
        options,
        split: request.split != Some(false),
        stream: request.stream && kept_job.is_none(),
        peers,
    };
    let (context, handle) = submit(app, token_id, guard, started, created_at, submission);
    if let Some(job) = kept_job {
        keep(context, handle, job.clone(), format);
        return Ok(kept_answer(&job));
    }
    let rate = handle.job.voice.sample_rate;
    if request.stream {
        let encoder = Encoder::new(format, rate).map_err(ApiError::internal)?;
        stream_response(context, handle, encoder, format.content_type(rate)).await
    } else {
        wait_response(
            context,
            handle,
            move |pcm| encode::encode(format, rate, pcm),
            format.content_type(rate),
        )
        .await
    }
}

pub(crate) struct JobContext {
    app: SharedState,
    token_id: Uuid,
    created_at: i64,
    started: Instant,
    language: String,
    notices: Vec<String>,
    override_rejected: bool,
    /// Holds the token's job slot until the job is over.
    _guard: ActiveJobGuard,
}

impl JobContext {
    pub(crate) fn finish(&self, job: &Arc<Job>, outcome: Result<u64, &str>) {
        let total_ms = self.started.elapsed().as_millis() as u64;
        let audio_ms = outcome.map_or(0, |samples| duration_ms(samples, job.voice.sample_rate));
        match outcome {
            Ok(_) => info!(job = %job.id, audio_ms, total_ms, "job finished"),
            Err(e) => warn!(job = %job.id, error = %e, "job failed"),
        }
        let record = JobRecord {
            id: job.id,
            api_token_id: self.token_id,
            created_at: self.created_at,
            status: if outcome.is_ok() { "done" } else { "failed" },
            voice: job.voice.name.clone(),
            language: self.language.clone(),
            text_chars: job.text_chars,
            audio_ms,
            parts: job.parts.len(),
            queue_ms: job.queue_time().map(|d| d.as_millis() as u64),
            total_ms,
            override_rejected: self.override_rejected,
            error: outcome.err().map(str::to_string),
        };
        self.app.db.later(Write::Job(record));
    }

    /// The `Server-Timing` header: where the time went until now, in milliseconds.
    fn timing(&self, job: &Job, encode: Option<Duration>) -> String {
        let t = job.timings();
        // The end of a job is not known yet when its answer is streamed.
        let transfer = t.peer.zip(t.engine).map(|(peer, engine)| peer.saturating_sub(engine));
        [
            ("queue", t.queue),
            ("first-audio", t.first_audio),
            ("engine", t.engine),
            ("transfer", transfer),
            ("encode", encode),
            ("total", Some(self.started.elapsed())),
        ]
        .into_iter()
        .filter_map(|(name, time)| Some(format!("{name};dur={:.1}", time?.as_secs_f64() * 1000.0)))
        .collect::<Vec<_>>()
        .join(", ")
    }

    /// Headers that describe the job on every audio response.
    fn describe(&self, response: &mut Response, job: &Job, encode: Option<Duration>) {
        let headers = response.headers_mut();
        let mut add = |name: &'static str, value: &str| {
            // Not `from_str`: names such as "pt_PT-tugão-medium" are not ASCII.
            if let Ok(value) = HeaderValue::from_bytes(value.as_bytes()) {
                headers.append(name, value);
            }
        };
        add("x-phonarelay-job", &job.id.to_string());
        add("x-phonarelay-voice", &job.voice.name);
        for notice in &self.notices {
            add("x-phonarelay-notice", notice);
        }
        add("server-timing", &self.timing(job, encode));
    }
}

const CANCELLED: &str = "the job was cancelled";

fn bad_gateway(error: String) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, error)
}

/// Waits for the whole speech and answers with it as one file.
pub(crate) async fn wait_response(
    context: JobContext,
    handle: JobHandle,
    encode: impl FnOnce(&[i16]) -> anyhow::Result<Vec<u8>> + Send + 'static,
    content_type: String,
) -> Result<Response, ApiError> {
    let JobHandle { job, outcome, .. } = handle;
    // If the caller disconnects, this future is dropped and the job is cancelled.
    let cancel_on_drop = job.cancel.clone().drop_guard();
    let outcome = outcome.await.unwrap_or_else(|_| Err(CANCELLED.to_string()));
    cancel_on_drop.disarm();
    context.finish(&job, outcome.as_ref().map(|s| s.samples).map_err(String::as_str));
    let Speech { pcm, samples } = outcome.map_err(bad_gateway)?;
    let encoding = Instant::now();
    let audio = tokio::task::spawn_blocking(move || encode(&pcm))
        .await
        .map_err(ApiError::internal)?
        .map_err(|e| ApiError::internal(format!("{e:#}")))?;
    let duration = duration_ms(samples, job.voice.sample_rate).to_string();
    let mut response = (
        [
            (header::CONTENT_TYPE.as_str(), content_type),
            ("x-phonarelay-duration-ms", duration),
        ],
        audio,
    )
        .into_response();
    context.describe(&mut response, &job, Some(encoding.elapsed()));
    Ok(response)
}

/// A piece of encoded audio, or why there is no more.
type AudioItem = Result<Bytes, String>;

/// Starts encoding a streamed job. The receiver gets the encoded audio piece by piece and
/// closes after the last one; dropping it cancels the job.
pub(crate) fn encode_live(context: Arc<JobContext>, handle: JobHandle, encoder: Encoder) -> mpsc::Receiver<AudioItem> {
    let (tx, rx) = mpsc::channel::<AudioItem>(16);
    let JobHandle {
        job,
        mut events,
        mut outcome,
    } = handle;
    tokio::spawn(async move {
        let _cancel_on_drop = job.cancel.clone().drop_guard();
        // Empty only while a piece is being encoded, and if that ever panicked.
        let mut encoder = Some(encoder);
        let mut result: Option<Result<Speech, String>> = None;
        let ended = loop {
            // Everything that is ready goes out before the end is looked at.
            let event = tokio::select! {
                biased;
                () = tx.closed() => break Err("the client disconnected".to_string()),
                event = events.recv() => match event {
                    Some(event) => event,
                    // Closed below, and everything was sent.
                    None => break Ok(result.and_then(Result::ok).map_or(0, |s| s.samples)),
                },
                end = &mut outcome, if result.is_none() => {
                    result = Some(end.unwrap_or_else(|_| Err(CANCELLED.to_string())));
                    match &result {
                        Some(Err(e)) => break Err(e.clone()),
                        _ => {
                            // The audio was queued before the outcome was sent.
                            events.close();
                            continue;
                        }
                    }
                }
            };
            let JobEvent::Audio(pcm) = event else { continue };
            // Encoding a long sentence takes a moment; keep it off the async threads.
            let Some(mut current) = encoder.take() else {
                break Err("the encoder stopped".to_string());
            };
            let encoded = tokio::task::spawn_blocking(move || {
                let out = current.push(&pcm);
                (current, out)
            })
            .await;
            let out = match encoded {
                Ok((back, out)) => {
                    encoder = Some(back);
                    out.map_err(|e| format!("{e:#}"))
                }
                Err(e) => break Err(e.to_string()),
            };
            match out {
                Ok(bytes) if bytes.is_empty() => {}
                Ok(bytes) => {
                    if tx.send(Ok(bytes.into())).await.is_err() {
                        break Err("the client disconnected".to_string());
                    }
                }
                Err(e) => break Err(e),
            }
        };
        context.finish(&job, ended.as_ref().copied().map_err(String::as_str));
        let last = match ended {
            Ok(_) => tokio::task::spawn_blocking(move || encoder.map_or_else(|| Ok(Vec::new()), Encoder::finish))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| format!("{e:#}"))),
            Err(e) => Err(e),
        };
        if last.as_ref().is_ok_and(Vec::is_empty) {
            return;
        }
        let _ = tx.send(last.map(Bytes::from)).await;
    });
    rx
}

/// Answers with the audio while it is produced.
pub(crate) async fn stream_response(
    context: JobContext,
    handle: JobHandle,
    encoder: Encoder,
    content_type: String,
) -> Result<Response, ApiError> {
    let job = handle.job.clone();
    let context = Arc::new(context);
    let mut audio = encode_live(context.clone(), handle, encoder);
    // Until the first audio is there, a failure can still be a proper error response.
    let first = match audio.recv().await {
        Some(Err(e)) => return Err(bad_gateway(e)),
        first => first,
    };
    let mut response = ().into_response();
    context.describe(&mut response, &job, None);
    // The job's slot is free again when the audio ends, not when this answer does.
    drop(context);
    let rest = ReceiverStream::new(audio);
    let body = tokio_stream::iter(first)
        .chain(rest)
        .map(|item| item.map_err(std::io::Error::other));
    *response.body_mut() = Body::from_stream(body);
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    Ok(response)
}

fn sse_event(name: &str, data: Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// The `queued` event's data.
fn queued_data(job: &Job, notices: &[String]) -> Value {
    json!({
        "job_id": job.id,
        "voice": job.voice.name,
        "text_chars": job.text_chars,
        "parts": job.parts.len(),
        "notices": notices,
    })
}

/// A progress event's name and data.
fn job_event(event: JobEvent) -> Option<(&'static str, Value)> {
    match event {
        JobEvent::Assigned { part, peer } => Some(("assigned", json!({ "part": part, "peer": peer }))),
        JobEvent::PartDone { part, audio_ms } => Some(("part_done", json!({ "part": part, "audio_ms": audio_ms }))),
        JobEvent::Audio(_) => None,
    }
}

/// Runs a kept job to the end, whoever is listening, and records what it reports.
fn keep(context: JobContext, handle: JobHandle, kept: Arc<KeptJob>, format: AudioFormat) {
    tokio::spawn(async move {
        let JobHandle {
            job,
            mut events,
            mut outcome,
        } = handle;
        kept.set_job(job.clone());
        kept.push("queued", queued_data(&job, &context.notices));
        for notice in &context.notices {
            kept.push("notice", json!({ "message": notice }));
        }
        let result = loop {
            tokio::select! {
                Some(event) = events.recv() => {
                    if let Some((name, data)) = job_event(event) {
                        kept.push(name, data);
                    }
                }
                result = &mut outcome => break result.unwrap_or_else(|_| Err(CANCELLED.to_string())),
            }
        };
        while let Ok(event) = events.try_recv() {
            if let Some((name, data)) = job_event(event) {
                kept.push(name, data);
            }
        }
        context.finish(&job, result.as_ref().map(|s| s.samples).map_err(String::as_str));
        let rate = job.voice.sample_rate;
        let outcome = match result {
            Ok(Speech { pcm, samples }) => tokio::task::spawn_blocking(move || encode::encode(format, rate, &pcm))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| format!("{e:#}")))
                .map(|audio| KeptAudio {
                    details: json!({
                        "voice": job.voice.name,
                        "duration_ms": duration_ms(samples, rate),
                        "sample_rate": rate,
                        "content_type": format.content_type(rate),
                        "size": audio.len(),
                        "parts": job.parts.len(),
                        "notices": context.notices,
                    }),
                    content_type: format.content_type(rate),
                    audio: audio.into(),
                }),
            Err(e) => Err(e),
        };
        info!(job = %job.id, kept = %kept.id, "kept job ended");
        kept.end(outcome);
    });
}

/// The answer to a request for a kept job: its state right away.
fn kept_answer(job: &KeptJob) -> Response {
    (StatusCode::ACCEPTED, Json(job.summary())).into_response()
}

/// Sends a kept job's events from the first, then live, until it ends or the caller goes.
async fn follow(job: Arc<KeptJob>, tx: mpsc::Sender<Event>) {
    // Subscribed before reading, so an event added in between still wakes this up.
    let mut changes = job.subscribe();
    let mut next = 0;
    loop {
        let (events, ended) = job.events_from(next);
        next += events.len();
        for (name, data) in events {
            if tx.send(sse_event(name, data)).await.is_err() {
                return;
            }
        }
        if ended {
            return;
        }
        tokio::select! {
            changed = changes.changed() => if changed.is_err() { return },
            () = tx.closed() => return,
        }
    }
}

const NO_SUCH_JOB: &str = "there is no job with this id";

#[derive(Deserialize)]
pub struct JobQuery {
    wait: Option<String>,
}

/// `GET /api/v1/speech/{id}`: a kept job's state and, once done, details of its audio.
/// With `wait=true` the answer comes when the job has ended (or after an hour without
/// the request arriving: `"status": "unknown"`), preceded by a space every 15 seconds.
pub async fn job(
    State(app): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<JobQuery>,
) -> Result<Response, ApiError> {
    let token_id = authorize(&app, &headers)?;
    let wait = query.wait.as_deref().map(parse_bool).transpose()?.unwrap_or(false);
    if !wait {
        let job = app
            .kept
            .find(token_id, id)
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, NO_SUCH_JOB))?;
        return Ok(Json(job.summary()).into_response());
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(4);
    tokio::spawn(async move {
        let ended = async {
            let job = app
                .kept
                .wait_for(token_id, id, Instant::now() + kept::ARRIVAL_WAIT)
                .await?;
            job.ended().await;
            Some(job)
        };
        tokio::pin!(ended);
        // JSON allows white space before the value; it keeps the connection busy.
        let mut keep_alive = tokio::time::interval(std::time::Duration::from_secs(15));
        let answer = loop {
            tokio::select! {
                job = &mut ended => break job.map_or_else(|| json!({ "id": id, "status": "unknown" }), |j| j.summary()),
                _ = keep_alive.tick() => if tx.send(Ok(Bytes::from_static(b" "))).await.is_err() { return },
            }
        };
        let _ = tx.send(Ok(Bytes::from(format!("{answer}\n")))).await;
    });
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(ReceiverStream::new(rx)),
    )
        .into_response())
}

/// `GET /api/v1/speech/{id}/audio`: a kept job's audio. While it is not done, 409, or with
/// `wait=true` the answer comes when it is.
pub async fn job_audio(
    State(app): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<JobQuery>,
) -> Result<Response, ApiError> {
    let token_id = authorize(&app, &headers)?;
    let wait = query.wait.as_deref().map(parse_bool).transpose()?.unwrap_or(false);
    let job = if wait {
        app.kept
            .wait_for(token_id, id, Instant::now() + kept::ARRIVAL_WAIT)
            .await
    } else {
        app.kept.find(token_id, id)
    };
    let job = job.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, NO_SUCH_JOB))?;
    if wait {
        job.ended().await;
    }
    match job.audio() {
        None => Err(ApiError::new(StatusCode::CONFLICT, "the job is not done yet")),
        Some(Err(e)) => Err(bad_gateway(e)),
        Some(Ok(audio)) => Ok(([(header::CONTENT_TYPE, audio.content_type)], audio.audio).into_response()),
    }
}

/// `DELETE /api/v1/speech/{id}`: stops a kept job. 204 when it was stopped, 200
/// with its state when it had already ended.
pub async fn stop_job(
    State(app): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let token_id = authorize(&app, &headers)?;
    let job = app
        .kept
        .find(token_id, id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, NO_SUCH_JOB))?;
    if job.stop() {
        info!(kept = %id, "kept job stopped by its caller");
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Ok(Json(job.summary()).into_response())
    }
}

/// `GET /api/v1/speech/{id}/events`: a kept job's event stream from the start,
/// then live. Waits for the request to arrive, at most an hour.
pub async fn job_events(
    State(app): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let token_id = authorize(&app, &headers)?;
    let (tx, rx) = mpsc::channel::<Event>(64);
    tokio::spawn(async move {
        let job = tokio::select! {
            job = app.kept.wait_for(token_id, id, Instant::now() + kept::ARRIVAL_WAIT) => job,
            () = tx.closed() => return,
        };
        match job {
            Some(job) => follow(job, tx).await,
            None => {
                let _ = tx.send(sse_event("error", json!({ "error": NO_SUCH_JOB }))).await;
            }
        }
    });
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, Infallible>))
        .keep_alive(KeepAlive::default())
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    use crate::app::AppState;
    use crate::config::ServerConfig;
    use crate::db::Db;
    use crate::library::tests::test_library;
    use crate::scheduler::Scheduler;

    /// App state with one API token; returns the headers that use it and its id.
    fn state_with_token(name: &str) -> (SharedState, HeaderMap, Uuid) {
        let config: ServerConfig = toml::from_str(crate::config::EXAMPLE_CONFIG).unwrap();
        let config = Arc::new(config);
        let db = Arc::new(Db::open_in_memory().unwrap());
        let (_dir, library) = test_library();
        let scheduler = Scheduler::new(config.clone(), db.clone(), library.clone());
        let state = AppState::new(config, db, scheduler, library);
        let (headers, id) = add_token(&state, name);
        (state, headers, id)
    }

    fn add_token(state: &SharedState, name: &str) -> (HeaderMap, Uuid) {
        let token = format!("pr_test_{name}");
        let id = Uuid::new_v4();
        state
            .db
            .insert_api_token(id, name, &auth::hash_token(&token), None)
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        (headers, id)
    }

    fn query(wait: Option<&str>) -> Query<JobQuery> {
        Query(JobQuery {
            wait: wait.map(str::to_string),
        })
    }

    fn audio() -> KeptAudio {
        KeptAudio {
            details: json!({ "voice": "tiny", "duration_ms": 1000 }),
            content_type: "audio/wav".into(),
            audio: Bytes::from_static(b"RIFF"),
        }
    }

    fn submitted(app: &SharedState, token_id: Uuid, stream: bool, notices: Vec<String>) -> (JobContext, JobHandle) {
        let guard = ActiveJobGuard::acquire(app, token_id).unwrap();
        let mut voice = resolve_voice(app, None).unwrap();
        voice.notices = notices;
        let submission = Submission {
            text: "Hello.".into(),
            voice,
            options: SpeechOptions::default(),
            split: true,
            stream,
            peers: PeerFilter::default(),
        };
        submit(
            app.clone(),
            token_id,
            guard,
            Instant::now(),
            crate::db::now(),
            submission,
        )
    }

    async fn text(response: Response) -> String {
        String::from_utf8(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_kept_job_is_found_only_with_its_own_token() {
        let (app, headers, token_id) = state_with_token("phone");
        let (other_headers, _) = add_token(&app, "laptop");
        let id = Uuid::new_v4();
        let unknown = job(State(app.clone()), headers.clone(), Path(id), query(None)).await;
        assert_eq!(unknown.unwrap_err().status, StatusCode::NOT_FOUND);

        let (kept, _) = app.kept.register(token_id, id).unwrap();
        kept.push("queued", json!({}));
        let response = job(State(app.clone()), headers.clone(), Path(id), query(None))
            .await
            .unwrap();
        let summary: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(summary["status"], "queued");

        let theirs = job(State(app.clone()), other_headers, Path(id), query(Some("no"))).await;
        assert_eq!(theirs.unwrap_err().status, StatusCode::NOT_FOUND);
        let bad = job(State(app), headers, Path(id), query(Some("maybe"))).await;
        assert_eq!(bad.unwrap_err().status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn waiting_covers_a_request_still_on_its_way() {
        let (app, headers, token_id) = state_with_token("phone");
        let id = Uuid::new_v4();
        // The result is asked for before the request has arrived, as a phone does when it
        // hands both to its background transfer service at once.
        let response = job(State(app.clone()), headers, Path(id), query(Some("true")))
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let body = tokio::spawn(text(response));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (kept, _) = app.kept.register(token_id, id).unwrap();
        kept.push("assigned", json!({ "part": 0, "peer": "desk" }));
        kept.end(Ok(audio()));
        let body = tokio::time::timeout(Duration::from_secs(5), body)
            .await
            .unwrap()
            .unwrap();
        // Spaces first (one right away), then the answer.
        assert!(body.starts_with(' '), "{body:?}");
        let summary: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(summary["status"], "done");
        assert_eq!(summary["speech"]["voice"], "tiny");
    }

    #[tokio::test]
    async fn the_event_stream_starts_from_the_beginning() {
        let (app, headers, token_id) = state_with_token("phone");
        let id = Uuid::new_v4();
        let (kept, _) = app.kept.register(token_id, id).unwrap();
        kept.push("queued", json!({ "parts": 1, "notices": [] }));
        kept.push("assigned", json!({ "part": 0, "peer": "desk" }));
        let response = job_events(State(app), headers, Path(id)).await.unwrap();
        let body = tokio::spawn(text(response));
        tokio::time::sleep(Duration::from_millis(50)).await;
        kept.end(Ok(audio()));
        let body = tokio::time::timeout(Duration::from_secs(5), body)
            .await
            .unwrap()
            .unwrap();
        let names: Vec<&str> = body.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
        assert_eq!(names, ["queued", "assigned", "done"]);
    }

    #[tokio::test]
    async fn a_kept_job_runs_without_a_listener_and_frees_its_slot() {
        let (app, _, token_id) = state_with_token("phone");
        let (kept, _) = app.kept.register(token_id, Uuid::new_v4()).unwrap();
        let (context, handle) = submitted(&app, token_id, false, vec!["a notice".into()]);
        let job = handle.job.clone();
        keep(context, handle, kept.clone(), AudioFormat::Wav);
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Nobody follows it, and still nothing cancels it.
        assert!(!job.cancel.is_cancelled());
        assert_eq!(kept.status(), kept::Status::Queued);
        job.fail("no peer could finish the job".into());
        tokio::time::timeout(Duration::from_secs(5), kept.ended())
            .await
            .unwrap();
        assert_eq!(kept.summary()["error"], "no peer could finish the job");
        let names: Vec<_> = kept.events_from(0).0.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["queued", "notice", "error"]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(app.active_jobs.lock().unwrap().get(&token_id).is_none());
    }

    #[tokio::test]
    async fn delete_stops_a_kept_job() {
        let (app, headers, token_id) = state_with_token("phone");
        let id = Uuid::new_v4();
        let (kept, _) = app.kept.register(token_id, id).unwrap();
        let (context, handle) = submitted(&app, token_id, false, vec![]);
        let job = handle.job.clone();
        keep(context, handle, kept.clone(), AudioFormat::Wav);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let response = stop_job(State(app.clone()), headers.clone(), Path(id)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(job.cancel.is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), kept.ended())
            .await
            .unwrap();
        let again = stop_job(State(app.clone()), headers, Path(id)).await.unwrap();
        assert_eq!(again.status(), StatusCode::OK);
        assert_eq!(kept.status(), kept::Status::Failed);
        assert_eq!(kept.summary()["error"], kept::STOPPED);
        // The dispatcher forgets it too.
        tokio::spawn(app.scheduler.clone().run());
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The text is not kept for the hour after the end.
        assert_eq!(Arc::strong_count(&job), 1);
    }

    #[test]
    fn a_job_stopped_before_it_was_queued_ends_at_once() {
        let (app, _, token_id) = state_with_token("phone");
        let (kept, _) = app.kept.register(token_id, Uuid::new_v4()).unwrap();
        assert!(kept.stop());
        assert!(kept.has_ended());
        assert!(!kept.stop());
    }

    #[tokio::test]
    async fn a_request_answers_from_the_kept_job() {
        let (app, _, token_id) = state_with_token("phone");
        let (kept, _) = app.kept.register(token_id, Uuid::new_v4()).unwrap();
        let response = kept_answer(&kept);
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let summary: Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(summary["id"], kept.id.to_string());
        assert_eq!(summary["status"], "queued");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn peer_fields_are_ignored_without_errors_when_selection_is_off() {
        let (filter, notices) = resolve_peers(false, names(&["a"]), vec![], Some("preferred")).unwrap();
        assert!(filter.is_empty());
        assert_eq!(notices.len(), 1);
        let (filter, notices) = resolve_peers(false, vec![], vec![], Some("prefer")).unwrap();
        assert!(filter.is_empty());
        assert_eq!(notices.len(), 1);
        let (_, notices) = resolve_peers(false, vec![], vec![], None).unwrap();
        assert!(notices.is_empty());
    }

    #[test]
    fn peer_mode_is_validated_and_needs_a_peer() {
        assert!(resolve_peers(true, names(&["a"]), vec![], Some("preferred")).is_err());
        let (filter, notices) = resolve_peers(true, names(&["a"]), vec![], Some(" Prefer ")).unwrap();
        assert!(filter.prefer && notices.is_empty());
        let (filter, notices) = resolve_peers(true, vec![], names(&["b"]), Some("prefer")).unwrap();
        assert!(!filter.prefer);
        assert!(notices[0].contains("peer_mode was ignored"), "{notices:?}");
    }

    #[tokio::test]
    async fn kept_audio_is_served_once_it_is_there() {
        let (app, headers, token_id) = state_with_token("phone");
        let id = Uuid::new_v4();
        let (kept, _) = app.kept.register(token_id, id).unwrap();
        let early = job_audio(State(app.clone()), headers.clone(), Path(id), query(None)).await;
        assert_eq!(early.unwrap_err().status, StatusCode::CONFLICT);
        kept.end(Ok(audio()));
        let response = job_audio(State(app), headers, Path(id), query(Some("true")))
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/wav");
        assert_eq!(text(response).await, "RIFF");
    }

    #[tokio::test]
    async fn a_failure_before_any_audio_is_an_error_response() {
        let (app, _, token_id) = state_with_token("phone");
        let (context, handle) = submitted(&app, token_id, true, vec![]);
        handle.job.fail("no peer".into());
        let encoder = Encoder::new(AudioFormat::Pcm, 22_050).unwrap();
        let error = stream_response(context, handle, encoder, "audio/pcm".into())
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.message.as_str()),
            (StatusCode::BAD_GATEWAY, "no peer")
        );
    }

    #[tokio::test]
    async fn a_caller_that_leaves_cancels_a_streamed_job() {
        let (app, _, token_id) = state_with_token("phone");
        let (context, handle) = submitted(&app, token_id, true, vec![]);
        let job = handle.job.clone();
        drop(encode_live(
            Arc::new(context),
            handle,
            Encoder::new(AudioFormat::Pcm, 22_050).unwrap(),
        ));
        tokio::time::timeout(Duration::from_secs(5), job.cancel.cancelled())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(app.active_jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bad_requests_are_explained() {
        let (app, headers, _) = state_with_token("phone");
        for (body, status, part) in [
            (json!({ "text": " ... " }), 400, "nothing to say"),
            (json!({ "text": "a".repeat(100_001) }), 413, "at most 100000"),
            (json!({ "text": "a", "voice": "nope" }), 400, "no voice named 'nope'"),
            (json!({ "text": "a", "speed": 9 }), 400, "speed must be"),
            (json!({ "text": "a", "speaker": 3 }), 400, "only one speaker"),
            (json!({ "text": "a", "format": "aac" }), 400, "format must be"),
        ] {
            let request = serde_json::from_value(body).unwrap();
            let error = speak(State(app.clone()), headers.clone(), Ok(Json(request)))
                .await
                .unwrap_err();
            assert_eq!(error.status.as_u16(), status, "{}", error.message);
            assert!(error.message.contains(part), "{}", error.message);
        }
        assert!(app.active_jobs.lock().unwrap().is_empty());
        let typo = serde_json::from_value::<SpeechRequest>(json!({ "text": "a", "voise": "x" }));
        assert!(typo.unwrap_err().to_string().contains("voise"));
        let request: SpeechRequest =
            serde_json::from_value(json!({ "text": "a", "speaker": "p2", "peer": "x", "exclude_peer": ["a", " "] }))
                .unwrap();
        assert_eq!(request.peer.into_vec(), ["x"]);
        assert_eq!(request.exclude_peer.into_vec(), ["a"]);
    }

    #[tokio::test]
    async fn a_locked_voice_is_replaced_with_a_notice() {
        let (app, ..) = state_with_token("phone");
        assert_eq!(resolve_voice(&app, Some("alloy")).unwrap().voice.spec.name, "other");
        let mut config = (*app.config).clone();
        config.voices.allow_request_override = false;
        let app = AppState::new(
            Arc::new(config),
            app.db.clone(),
            app.scheduler.clone(),
            app.library.clone(),
        );
        let chosen = resolve_voice(&app, Some("other")).unwrap();
        assert_eq!(chosen.voice.spec.name, "tiny");
        assert!(chosen.override_rejected && chosen.notices.len() == 1);
    }

    #[tokio::test]
    async fn a_streamed_job_ends_after_its_last_audio() {
        let (app, _, token_id) = state_with_token("phone");
        let (context, handle) = submitted(&app, token_id, true, vec![]);
        handle.job.speak_for_test(&[&[1, 2], &[3]]);
        let mut audio = encode_live(
            Arc::new(context),
            handle,
            Encoder::new(AudioFormat::Pcm, 22_050).unwrap(),
        );
        let mut bytes = Vec::new();
        while let Some(piece) = tokio::time::timeout(Duration::from_secs(5), audio.recv())
            .await
            .unwrap()
        {
            bytes.extend(piece.unwrap());
        }
        assert_eq!(bytes, [1, 0, 2, 0, 3, 0]);
        assert!(app.active_jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn answers_say_where_the_time_went() {
        let (app, _, token_id) = state_with_token("phone");
        for stream in [false, true] {
            let (context, handle) = submitted(&app, token_id, stream, vec![]);
            handle.job.speak_for_test(&[&[1, 2]]);
            let response = if stream {
                let encoder = Encoder::new(AudioFormat::Pcm, 22_050).unwrap();
                stream_response(context, handle, encoder, "audio/pcm".into()).await
            } else {
                let encode = |pcm: &[i16]| encode::encode(AudioFormat::Pcm, 22_050, pcm);
                wait_response(context, handle, encode, "audio/pcm".into()).await
            }
            .unwrap();
            let timing = response.headers()["server-timing"].to_str().unwrap().to_string();
            assert!(timing.contains("total;dur="), "{timing}");
            assert_eq!(timing.contains("encode;dur="), !stream, "{timing}");
            assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), [1, 0, 2, 0][..]);
        }
    }
}
