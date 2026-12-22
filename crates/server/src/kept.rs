//! Jobs that outlive their connection.
//!
//! A `POST /api/v1/speech` with a `PhonaRelay-Job-Id: <uuid>` header, the id chosen
//! by the caller, asks the server to keep the job: it runs to the end even when the caller
//! disconnects, and its events and result stay available for an hour after it ends. A
//! phone can hand the request to its system's background transfer service, leave the app or
//! lock the screen, and collect the result later:
//!
//! - `GET /api/v1/speech/{id}` answers with the job's state, and details of
//!   the audio once it is done. With `?wait=true` it answers when the job has ended, sending a space
//!   every 15 seconds until then so the connection stays alive; it also waits for a job
//!   whose request is still on its way.
//! - `GET /api/v1/speech/{id}/audio` is the audio, also with `?wait=true`.
//! - `GET /api/v1/speech/{id}/events` reports the progress as Server-Sent Events, from
//!   the beginning, then live.
//! - `DELETE /api/v1/speech/{id}` stops it, since disconnecting no longer does.
//!
//! Sending the same id again (a retried request) never starts a second job: the request is
//! answered from the job that is already there.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::app::ApiError;
use crate::scheduler::Job;

pub const JOB_ID_HEADER: &str = "phonarelay-job-id";
/// How long a finished job's events and result are kept.
pub const KEEP_FOR: Duration = Duration::from_secs(3600);
/// How long a waiting request waits for a job whose request hasn't arrived yet.
pub const ARRIVAL_WAIT: Duration = Duration::from_secs(3600);
pub const STOPPED: &str = "the job was stopped";

/// The caller's job id from the header, if there is one.
pub fn job_id(headers: &HeaderMap) -> Result<Option<Uuid>, ApiError> {
    let Some(value) = headers.get(JOB_ID_HEADER) else {
        return Ok(None);
    };
    value
        .to_str()
        .ok()
        .and_then(|v| Uuid::parse_str(v.trim()).ok())
        .map(Some)
        .ok_or_else(|| ApiError::bad_request("the PhonaRelay-Job-Id header must be a UUID"))
}

/// Most audio kept of finished jobs; beyond it the oldest are forgotten early.
const KEEP_BYTES: usize = 1 << 30;

/// The audio of a finished job, ready to be sent.
#[derive(Debug, Clone)]
pub struct KeptAudio {
    /// Duration, voice and so on, for `GET /api/v1/speech/{id}`.
    pub details: Value,
    pub content_type: String,
    pub audio: Bytes,
}

/// Every kept job, by the caller's id.
#[derive(Default)]
pub struct KeptJobs {
    jobs: Mutex<HashMap<Uuid, Arc<KeptJob>>>,
    arrived: Notify,
}

/// The id is taken by another API token.
#[derive(Debug)]
pub struct Taken;

impl From<Taken> for ApiError {
    fn from(_: Taken) -> Self {
        ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "this job id is already used by another API token",
        )
    }
}

impl KeptJobs {
    /// The token's job with this id. Another token's job is not found.
    pub fn find(&self, token_id: Uuid, id: Uuid) -> Option<Arc<KeptJob>> {
        let mut jobs = self.jobs.lock().unwrap();
        Self::purge(&mut jobs);
        jobs.get(&id).filter(|j| j.token_id == token_id).cloned()
    }

    /// Like `find`, but an id taken by another token is an error instead of nothing.
    pub fn find_own(&self, token_id: Uuid, id: Uuid) -> Result<Option<Arc<KeptJob>>, Taken> {
        let mut jobs = self.jobs.lock().unwrap();
        Self::purge(&mut jobs);
        match jobs.get(&id) {
            Some(job) if job.token_id == token_id => Ok(Some(job.clone())),
            Some(_) => Err(Taken),
            None => Ok(None),
        }
    }

    /// Registers a new job under `id`, or returns the one already there (`false`).
    pub fn register(&self, token_id: Uuid, id: Uuid) -> Result<(Arc<KeptJob>, bool), Taken> {
        let mut jobs = self.jobs.lock().unwrap();
        Self::purge(&mut jobs);
        if let Some(job) = jobs.get(&id) {
            return if job.token_id == token_id {
                Ok((job.clone(), false))
            } else {
                Err(Taken)
            };
        }
        let job = Arc::new(KeptJob::new(id, token_id));
        jobs.insert(id, job.clone());
        drop(jobs);
        self.arrived.notify_waiters();
        Ok((job, true))
    }

    /// Waits until the token's job with this id exists, at most until `deadline`.
    pub async fn wait_for(&self, token_id: Uuid, id: Uuid, deadline: Instant) -> Option<Arc<KeptJob>> {
        loop {
            // Listen before looking, so an arrival in between is not missed.
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if let Some(job) = self.find(token_id, id) {
                return Some(job);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let _ = tokio::time::timeout(deadline - now, arrived).await;
        }
    }

    fn purge(jobs: &mut HashMap<Uuid, Arc<KeptJob>>) {
        jobs.retain(|_, job| !job.expired());
        let mut finished: Vec<(Instant, usize, Uuid)> = jobs.values().filter_map(|j| j.size()).collect();
        finished.sort_by_key(|(ended, ..)| std::cmp::Reverse(*ended));
        let mut total = 0;
        for (_, size, id) in finished {
            total += size;
            if total > KEEP_BYTES {
                jobs.remove(&id);
            }
        }
    }
}

/// One kept job: everything it reported so far, and how it ended.
pub struct KeptJob {
    pub id: Uuid,
    token_id: Uuid,
    state: Mutex<KeptState>,
    /// Counts the events, so followers wake up when one is added.
    changed: watch::Sender<usize>,
    /// The scheduler's job, once it is queued.
    job: Mutex<Option<Arc<Job>>>,
}

#[derive(Default)]
struct KeptState {
    events: Vec<(&'static str, Value)>,
    outcome: Option<Result<KeptAudio, String>>,
    ended: Option<Instant>,
}

/// Where a job is, as `GET /api/v1/speech/{id}` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The request arrived; no computer has started yet.
    Queued,
    Running,
    Done,
    Failed,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

impl KeptJob {
    fn new(id: Uuid, token_id: Uuid) -> Self {
        Self {
            id,
            token_id,
            state: Mutex::new(KeptState::default()),
            changed: watch::channel(0).0,
            job: Mutex::new(None),
        }
    }

    /// Remembers the scheduler's job, so `stop` can reach it. Not after the end: the job
    /// holds text and audio, which must not stay in memory for the hour that follows.
    pub fn set_job(&self, job: Arc<Job>) {
        let state = self.state.lock().unwrap();
        if state.ended.is_none() {
            *self.job.lock().unwrap() = Some(job);
        }
    }

    /// Stops the job if it is still running. Returns false when it had already ended.
    pub fn stop(&self) -> bool {
        if self.state.lock().unwrap().ended.is_some() {
            return false;
        }
        let job = self.job.lock().unwrap().clone();
        match job {
            // Failing it (not only cancelling) resolves its outcome, which ends this.
            Some(job) => job.fail(STOPPED.to_string()),
            // Not queued yet: end it here; the job is then never queued.
            None => self.end(Err(STOPPED.to_string())),
        }
        true
    }

    #[cfg(test)]
    pub fn has_ended(&self) -> bool {
        self.state.lock().unwrap().ended.is_some()
    }

    /// Adds a progress event.
    pub fn push(&self, name: &'static str, data: Value) {
        let count = {
            let mut state = self.state.lock().unwrap();
            if state.ended.is_some() {
                return;
            }
            state.events.push((name, data));
            state.events.len()
        };
        self.changed.send_replace(count);
    }

    /// Ends the job, with a final `done` or `error` event. Only the first call counts.
    pub fn end(&self, outcome: Result<KeptAudio, String>) {
        let count = {
            let mut state = self.state.lock().unwrap();
            if state.ended.is_some() {
                return;
            }
            let event = match &outcome {
                Ok(a) => ("done", a.details.clone()),
                Err(e) => ("error", json!({ "error": e })),
            };
            state.events.push(event);
            state.outcome = Some(outcome);
            state.ended = Some(Instant::now());
            // Taken under the state lock, so `set_job` can't put it back afterwards.
            self.job.lock().unwrap().take();
            state.events.len()
        };
        self.changed.send_replace(count);
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock().unwrap();
        match &state.outcome {
            Some(Ok(_)) => Status::Done,
            Some(Err(_)) => Status::Failed,
            None if state.events.iter().any(|(name, _)| *name == "assigned") => Status::Running,
            None => Status::Queued,
        }
    }

    /// The answer of `GET /api/v1/speech/{id}`.
    pub fn summary(&self) -> Value {
        let status = self.status();
        let state = self.state.lock().unwrap();
        let mut value = json!({ "id": self.id, "status": status.name() });
        match &state.outcome {
            Some(Ok(a)) => value["speech"] = a.details.clone(),
            Some(Err(e)) => value["error"] = json!(e),
            None => {}
        }
        value
    }

    /// The audio, once the job has ended.
    pub fn audio(&self) -> Option<Result<KeptAudio, String>> {
        self.state.lock().unwrap().outcome.clone()
    }

    /// When the job ended and how much audio it holds.
    fn size(&self) -> Option<(Instant, usize, Uuid)> {
        let state = self.state.lock().unwrap();
        let size = match &state.outcome {
            Some(Ok(a)) => a.audio.len(),
            _ => 0,
        };
        state.ended.map(|ended| (ended, size, self.id))
    }

    /// The events from `index` on, and whether the job has ended.
    pub fn events_from(&self, index: usize) -> (Vec<(&'static str, Value)>, bool) {
        let state = self.state.lock().unwrap();
        let events = state.events.get(index..).unwrap_or_default().to_vec();
        (events, state.ended.is_some())
    }

    /// Wakes up whenever an event is added.
    pub fn subscribe(&self) -> watch::Receiver<usize> {
        self.changed.subscribe()
    }

    /// Returns once the job has ended.
    pub async fn ended(&self) {
        let mut changes = self.subscribe();
        while self.state.lock().unwrap().ended.is_none() {
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    fn expired(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .ended
            .is_some_and(|ended| ended.elapsed() >= KEEP_FOR)
    }

    #[cfg(test)]
    fn end_at(&self, at: Instant) {
        self.state.lock().unwrap().ended = Some(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio() -> KeptAudio {
        KeptAudio {
            details: json!({ "voice": "tiny" }),
            content_type: "audio/wav".into(),
            audio: Bytes::from_static(b"RIFF"),
        }
    }

    #[test]
    fn ids_belong_to_one_token() {
        let jobs = KeptJobs::default();
        let (mine, other) = (Uuid::new_v4(), Uuid::new_v4());
        let id = Uuid::new_v4();
        let (job, new) = jobs.register(mine, id).unwrap();
        assert!(new);
        // A retried request gets the same job.
        let (again, new) = jobs.register(mine, id).unwrap();
        assert!(!new && Arc::ptr_eq(&job, &again));
        assert!(jobs.register(other, id).is_err());
        assert!(jobs.find(other, id).is_none());
        assert!(jobs.find_own(other, id).is_err());
        assert!(jobs.find(mine, id).is_some());
    }

    #[test]
    fn status_follows_the_events_and_the_end_is_final() {
        let job = KeptJob::new(Uuid::new_v4(), Uuid::new_v4());
        job.push("queued", json!({}));
        assert_eq!(job.status(), Status::Queued);
        job.push("assigned", json!({ "part": 0, "peer": "desk" }));
        assert_eq!(job.status(), Status::Running);
        job.end(Ok(audio()));
        job.end(Err("too late".into()));
        job.push("part_done", json!({}));
        assert_eq!(job.status(), Status::Done);
        let summary = job.summary();
        assert_eq!(summary["status"], "done");
        assert_eq!(summary["speech"]["voice"], "tiny");
        let (events, ended) = job.events_from(0);
        let names: Vec<_> = events.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["queued", "assigned", "done"]);
        assert!(ended);
        assert!(job.events_from(10).0.is_empty());
    }

    #[test]
    fn failures_are_reported_with_their_reason() {
        let job = KeptJob::new(Uuid::new_v4(), Uuid::new_v4());
        job.end(Err("no peer could finish the job".into()));
        let summary = job.summary();
        assert_eq!(summary["status"], "failed");
        assert_eq!(summary["error"], "no peer could finish the job");
        assert_eq!(job.events_from(0).0[0].0, "error");
    }

    #[test]
    fn finished_jobs_are_forgotten_after_an_hour() {
        let jobs = KeptJobs::default();
        let token = Uuid::new_v4();
        let (old, recent, running) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        jobs.register(token, old).unwrap().0.end_at(Instant::now() - KEEP_FOR);
        jobs.register(token, recent).unwrap().0.end(Ok(audio()));
        jobs.register(token, running).unwrap();
        assert!(jobs.find(token, old).is_none());
        assert!(jobs.find(token, recent).is_some());
        assert!(jobs.find(token, running).is_some());
    }

    #[test]
    fn the_oldest_audio_goes_first_when_there_is_too_much() {
        let jobs = KeptJobs::default();
        let token = Uuid::new_v4();
        let big = KeptAudio {
            audio: Bytes::from(vec![0; KEEP_BYTES / 2 + 1]),
            ..audio()
        };
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        let job = jobs.register(token, old).unwrap().0;
        job.end(Ok(big.clone()));
        job.end_at(Instant::now() - Duration::from_secs(60));
        jobs.register(token, new).unwrap().0.end(Ok(big));
        assert!(jobs.find(token, new).is_some());
        assert!(jobs.find(token, old).is_none());
    }

    #[tokio::test]
    async fn a_waiting_request_sees_the_request_arrive() {
        let jobs = Arc::new(KeptJobs::default());
        let (token, id) = (Uuid::new_v4(), Uuid::new_v4());
        let waiter = {
            let jobs = jobs.clone();
            tokio::spawn(async move { jobs.wait_for(token, id, Instant::now() + Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        jobs.register(token, id).unwrap();
        assert!(waiter.await.unwrap().is_some());

        let missing = jobs
            .wait_for(token, Uuid::new_v4(), Instant::now() + Duration::from_millis(50))
            .await;
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn followers_wake_up_at_the_end() {
        let job = Arc::new(KeptJob::new(Uuid::new_v4(), Uuid::new_v4()));
        let follower = {
            let job = job.clone();
            tokio::spawn(async move { job.ended().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        job.push("queued", json!({}));
        assert!(!follower.is_finished());
        job.end(Ok(audio()));
        tokio::time::timeout(Duration::from_secs(5), follower)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn the_header_must_be_a_uuid() {
        let mut headers = HeaderMap::new();
        assert!(job_id(&headers).unwrap().is_none());
        let id = Uuid::new_v4();
        headers.insert(JOB_ID_HEADER, id.to_string().parse().unwrap());
        assert_eq!(job_id(&headers).unwrap(), Some(id));
        headers.insert(JOB_ID_HEADER, "not-a-uuid".parse().unwrap());
        assert!(job_id(&headers).is_err());
    }
}
