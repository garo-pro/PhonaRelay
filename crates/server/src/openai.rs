//! OpenAI compatible endpoints, so OpenAI SDKs and tools can use the server as base URL.
//!
//! * `POST /v1/audio/speech` (JSON)
//! * `GET /v1/models`
//! * `GET /v1/audio/voices` (not part of OpenAI's API, but several tools ask for it)
//!
//! They use the same API tokens, rate limits, voice policy and scheduler as `/api/v1`.
//! OpenAI's voice names (`alloy`, `nova`, ...) stand for the server's default voice unless
//! `[voices.aliases]` says otherwise. `instructions` is accepted and ignored, and so are
//! the model names. Served only with `[openai] enabled = true`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use phonarelay_protocol::speech::SpeechOptions;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::api::{self, Submission};
use crate::app::{ApiError, SharedState};
use crate::encode::{self, AudioFormat, Encoder};
use crate::scheduler::PeerFilter;

/// Sample rate of OpenAI's raw `pcm` format, which players take for granted.
const PCM_RATE: u32 = 24_000;

/// Voice names of OpenAI's speech API.
const OPENAI_VOICES: [&str; 13] = [
    "alloy", "ash", "ballad", "cedar", "coral", "echo", "fable", "marin", "nova", "onyx", "sage", "shimmer", "verse",
];

/// An error in OpenAI's shape: `{"error": {"message", "type", "param", "code"}}`.
#[derive(Debug)]
pub struct OpenAiError(ApiError);

impl From<ApiError> for OpenAiError {
    fn from(error: ApiError) -> Self {
        Self(error)
    }
}

impl IntoResponse for OpenAiError {
    fn into_response(self) -> Response {
        let ApiError {
            status,
            message,
            retry_after_secs,
        } = self.0;
        let (kind, code) = match status {
            StatusCode::UNAUTHORIZED => ("invalid_request_error", Some("invalid_api_key")),
            StatusCode::TOO_MANY_REQUESTS => ("rate_limit_error", Some("rate_limit_exceeded")),
            s if s.is_server_error() => ("server_error", None),
            _ => ("invalid_request_error", None),
        };
        let body = json!({ "error": { "message": message, "type": kind, "param": null, "code": code } });
        let mut response = (status, Json(body)).into_response();
        if let Some(secs) = retry_after_secs
            && let Ok(value) = secs.to_string().parse()
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

/// `GET /v1/models`
pub async fn models(State(app): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, OpenAiError> {
    api::authenticate(&app, &headers)?;
    let model = |id: &str| json!({ "id": id, "object": "model", "created": 0, "owned_by": "phonarelay" });
    let data: Vec<Value> = ["tts-1", "tts-1-hd", "gpt-4o-mini-tts"]
        .into_iter()
        .map(model)
        .collect();
    Ok(Json(json!({ "object": "list", "data": data })))
}

/// `GET /v1/audio/voices`
pub async fn voices(State(app): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, OpenAiError> {
    api::authenticate(&app, &headers)?;
    let voices: Vec<Value> = app
        .library
        .voices()
        .iter()
        .map(|v| json!({ "id": v.spec.name, "name": v.spec.name }))
        .collect();
    Ok(Json(json!({ "voices": voices })))
}

/// A voice name, or the `{"id": "..."}` form of custom voices.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum VoiceField {
    Name(String),
    Custom { id: String },
}

/// The body of `POST /v1/audio/speech`. Other fields are ignored.
#[derive(Debug, Deserialize)]
pub struct SpeechRequest {
    input: String,
    voice: Option<VoiceField>,
    response_format: Option<String>,
    speed: Option<f32>,
    stream_format: Option<String>,
}

/// The voice to ask the library for; `None` for the default one.
fn requested_voice<'a>(app: &SharedState, voice: Option<&'a VoiceField>) -> Option<&'a str> {
    let (VoiceField::Name(name) | VoiceField::Custom { id: name }) = voice?;
    let is_openai = OPENAI_VOICES.contains(&name.to_ascii_lowercase().as_str());
    (!is_openai || app.library.find(name).is_some()).then_some(name)
}

/// `POST /v1/audio/speech`
pub async fn speech(
    State(app): State<SharedState>,
    headers: HeaderMap,
    body: Result<Json<SpeechRequest>, JsonRejection>,
) -> Result<Response, OpenAiError> {
    let started = Instant::now();
    let created_at = crate::db::now();
    let (token_id, guard) = api::admit(&app, &headers)?;

    let request = api::json_body(body)?;
    let format = match request.response_format.as_deref() {
        None => AudioFormat::Mp3,
        Some(f) => AudioFormat::parse(f).ok_or_else(|| {
            ApiError::bad_request(format!(
                "response_format '{f}' is not supported; use {}",
                AudioFormat::NAMES
            ))
        })?,
    };
    let sse = match request.stream_format.as_deref() {
        None | Some("audio") => false,
        Some("sse") => true,
        Some(_) => return Err(ApiError::bad_request("stream_format must be audio or sse").into()),
    };
    let voice = api::resolve_voice(&app, requested_voice(&app, request.voice.as_ref()))?;
    let options = SpeechOptions {
        length_scale: api::in_range("speed", request.speed, 0.25, 4.0)?.map(|s| 1.0 / s),
        sentence_silence_ms: app.config.speech.sentence_silence_ms,
        ..SpeechOptions::default()
    };
    let submission = Submission {
        text: api::prepare_text(&app, &request.input)?,
        voice,
        options,
        split: true,
        // OpenAI sends all audio while it is produced. FLAC has to be complete before the
        // first byte, and WAV players dislike files of unknown length.
        stream: sse || !matches!(format, AudioFormat::Flac | AudioFormat::Wav),
        peers: PeerFilter::default(),
    };
    let stream = submission.stream;
    let (context, handle) = api::submit(app, token_id, guard, started, created_at, submission);
    let rate = handle.job.voice.sample_rate;
    let content_type = match format {
        AudioFormat::Pcm => format.content_type(PCM_RATE),
        _ => format.content_type(rate),
    };
    if !stream {
        let encode = move |pcm: &[i16]| encode::encode(format, rate, pcm);
        return Ok(api::wait_response(context, handle, encode, content_type).await?);
    }
    let encoder = match format {
        AudioFormat::Pcm => Encoder::pcm_at(rate, PCM_RATE),
        _ => Encoder::new(format, rate).map_err(ApiError::internal)?,
    };
    if !sse {
        return Ok(api::stream_response(context, handle, encoder, content_type).await?);
    }

    // `speech.audio.delta` events with base64 audio, then `speech.audio.done`.
    let chars = handle.job.text_chars;
    let audio = ReceiverStream::new(api::encode_live(Arc::new(context), handle, encoder)).map(move |item| match item {
        Ok(bytes) => {
            let audio = base64::engine::general_purpose::STANDARD.encode(&bytes);
            json!({ "type": "speech.audio.delta", "audio": audio })
        }
        Err(e) => {
            json!({ "type": "error", "error": { "message": e, "type": "server_error" } })
        }
    });
    // The end event only follows if no error came before it.
    let mut ok = true;
    let done = json!({
        "type": "speech.audio.done",
        "usage": { "input_tokens": chars, "output_tokens": 0, "total_tokens": chars },
    });
    let events = audio.chain(tokio_stream::once(done)).filter_map(move |event| {
        let last = event["type"] == "speech.audio.done";
        if event["type"] == "error" {
            ok = false;
        }
        (ok || !last).then(|| Ok::<_, Infallible>(Event::default().data(event.to_string())))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_what_openai_clients_send() {
        let request: SpeechRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini-tts", "input": "Hi", "voice": "nova", "instructions": "cheerful"
        }))
        .unwrap();
        assert!(matches!(request.voice, Some(VoiceField::Name(n)) if n == "nova"));
        let request: SpeechRequest =
            serde_json::from_value(json!({ "model": "tts-1", "input": "Hi", "voice": { "id": "de" } })).unwrap();
        assert!(matches!(request.voice, Some(VoiceField::Custom { id }) if id == "de"));
    }

    #[tokio::test]
    async fn errors_have_openai_shape() {
        let response = OpenAiError(ApiError::unauthorized()).into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "invalid_api_key");
    }
}
