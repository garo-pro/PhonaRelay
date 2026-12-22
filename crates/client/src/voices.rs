//! Downloading and verifying the server's voices.
//!
//! The server owns the voices; this directory is only a copy. Downloads run in
//! the background, are written to a temporary file, verified against the SHA-256
//! the server announced and only then moved into place, so a half-downloaded
//! voice is never used. Voices the server no longer offers are deleted.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use phonarelay_protocol::PEER_VOICES_PATH;
use phonarelay_protocol::voices::VoiceSpec;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::config::ClientConfig;

/// Longest pause after failed downloads.
const MAX_RETRY: Duration = Duration::from_secs(600);

/// Directory with the downloaded voices.
#[derive(Clone)]
pub struct VoiceStore {
    dir: PathBuf,
}

impl VoiceStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn model_path(&self, spec: &VoiceSpec) -> PathBuf {
        self.dir.join(spec.model_file_name())
    }

    pub fn config_path(&self, spec: &VoiceSpec) -> PathBuf {
        self.dir.join(spec.config_file_name())
    }

    /// Whether both files of a voice are complete.
    pub fn has(&self, spec: &VoiceSpec) -> bool {
        let size_is = |path: PathBuf, size: u64| path.metadata().is_ok_and(|m| m.len() == size);
        size_is(self.model_path(spec), spec.model_size) && size_is(self.config_path(spec), spec.config_size)
    }

    /// Model hashes of those `voices` that are complete on disk.
    pub fn available(&self, voices: &[VoiceSpec]) -> Vec<String> {
        voices
            .iter()
            .filter(|v| self.has(v))
            .map(|v| v.model_sha256.clone())
            .collect()
    }

    /// Deletes every voice file that belongs to none of `voices`.
    pub fn prune(&self, voices: &[VoiceSpec]) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let keep: Vec<String> = voices
            .iter()
            .flat_map(|v| [v.model_file_name(), v.config_file_name()])
            .collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_voice = name.ends_with(".onnx") || name.ends_with(".onnx.json");
            if is_voice && !keep.contains(&name) {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => info!(file = %name, "removed a voice the server no longer offers"),
                    Err(e) => warn!(file = %name, "removing an old voice failed: {e}"),
                }
            }
        }
    }

    /// Downloads a voice unless it is already present.
    pub async fn ensure(&self, server: &VoiceServer, spec: &VoiceSpec) -> anyhow::Result<()> {
        if self.has(spec) {
            return Ok(());
        }
        info!(voice = %spec.name, size_mb = spec.total_size() / 1_000_000, "downloading voice");
        for (part, sha256, size, target) in [
            ("config", &spec.config_sha256, spec.config_size, self.config_path(spec)),
            ("model", &spec.model_sha256, spec.model_size, self.model_path(spec)),
        ] {
            let url = server.file_url(&spec.name, part)?;
            download_verified(server, url, sha256, size, &target)
                .await
                .with_context(|| format!("downloading voice {}", spec.name))?;
        }
        info!(voice = %spec.name, "voice downloaded and verified");
        Ok(())
    }
}

/// The server as a source of voices.
#[derive(Clone)]
pub struct VoiceServer {
    client: reqwest::Client,
    base_url: String,
    token: String,
}

impl VoiceServer {
    pub fn new(config: &ClientConfig) -> anyhow::Result<Self> {
        Ok(Self {
            client: crate::net::server_download_client(config)?,
            base_url: config.base_url()?,
            token: config
                .credentials
                .as_ref()
                .context("this device is not connected to a server yet")?
                .token
                .clone(),
        })
    }

    fn file_url(&self, voice: &str, part: &str) -> anyhow::Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&format!("{}{PEER_VOICES_PATH}", self.base_url))?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("unsupported server URL"))?
            .push(voice)
            .push(part);
        Ok(url)
    }

    async fn get(&self, url: reqwest::Url) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .await?
            .error_for_status()?)
    }

    /// The voice every device is measured with, if the server has any voice.
    pub async fn benchmark_voice(&self) -> anyhow::Result<Option<VoiceSpec>> {
        let url = reqwest::Url::parse(&format!("{}{PEER_VOICES_PATH}", self.base_url))?;
        let list: phonarelay_protocol::messages::VoiceList = self.get(url).await?.json().await?;
        Ok(list.benchmark)
    }
}

/// Downloads `url` to `target`, verifying size and SHA-256 before moving it into place.
async fn download_verified(
    server: &VoiceServer,
    url: reqwest::Url,
    sha256: &str,
    size: u64,
    target: &Path,
) -> anyhow::Result<()> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut partial = target.as_os_str().to_os_string();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let response = server.get(url).await?;
    let mut file = tokio::fs::File::create(&partial).await?;
    let mut hasher = Sha256::new();
    let mut stream = response.bytes_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("download interrupted")?;
        total += chunk.len() as u64;
        if total > size {
            break;
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if total != size || !digest.eq_ignore_ascii_case(sha256) {
        let _ = tokio::fs::remove_file(&partial).await;
        bail!("the download is corrupt (size or checksum mismatch)");
    }
    tokio::fs::rename(&partial, target).await?;
    Ok(())
}

/// Progress of [`sync`].
#[derive(Debug)]
pub enum SyncEvent {
    Ready,
    Failed(VoiceSpec, String),
}

/// Keeps the wanted voices downloaded, one after another in the given order.
/// Failed downloads are repeated with growing pauses. Ends when `wanted` closes.
pub async fn sync(
    store: VoiceStore,
    server: VoiceServer,
    mut wanted: watch::Receiver<Vec<VoiceSpec>>,
    events: mpsc::UnboundedSender<SyncEvent>,
) {
    let mut retry = Duration::from_secs(5);
    loop {
        let voices = wanted.borrow_and_update().clone();
        let mut failed = false;
        for spec in voices.iter().filter(|v| !store.has(v)) {
            let outcome = tokio::select! {
                outcome = store.ensure(&server, spec) => outcome,
                changed = wanted.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    // The order or the set changed: start over with the new list.
                    wanted.mark_changed();
                    break;
                }
            };
            let event = match outcome {
                Ok(()) => {
                    retry = Duration::from_secs(5);
                    SyncEvent::Ready
                }
                Err(e) => {
                    failed = true;
                    SyncEvent::Failed(spec.clone(), format!("{e:#}"))
                }
            };
            if events.send(event).is_err() {
                return;
            }
        }
        let changed = if failed {
            let pause = retry;
            retry = (retry * 2).min(MAX_RETRY);
            tokio::time::timeout(pause, wanted.changed()).await.unwrap_or(Ok(()))
        } else {
            wanted.changed().await
        };
        if changed.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> VoiceSpec {
        VoiceSpec {
            name: name.into(),
            model_sha256: "a".repeat(64),
            model_size: 3,
            config_sha256: "b".repeat(64),
            config_size: 2,
            sample_rate: 22_050,
        }
    }

    #[test]
    fn only_complete_voices_count_and_old_ones_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let store = VoiceStore::new(dir.path().to_path_buf());
        let (one, two) = (spec("one"), spec("two"));
        for v in [&one, &two] {
            std::fs::write(store.model_path(v), b"abc").unwrap();
            std::fs::write(store.config_path(v), b"{}").unwrap();
        }
        std::fs::write(store.model_path(&two), b"ab").unwrap();
        assert!(store.has(&one));
        assert!(!store.has(&two));
        assert_eq!(store.available(&[one.clone(), two.clone()]).len(), 1);

        std::fs::write(dir.path().join("notes.txt"), b"mine").unwrap();
        store.prune(std::slice::from_ref(&one));
        assert!(store.has(&one));
        assert!(!store.model_path(&two).exists());
        assert!(!store.config_path(&two).exists());
        assert!(dir.path().join("notes.txt").exists());
    }

    #[test]
    fn voice_names_are_escaped_in_urls() {
        let mut config = ClientConfig::new(
            "https://example.com:8444".into(),
            "pc".into(),
            phonarelay_protocol::messages::Backend::Cpu,
        );
        config.credentials = Some(crate::config::Credentials {
            peer_id: uuid::Uuid::nil(),
            token: "prp_x".into(),
        });
        let server = VoiceServer::new(&config).unwrap();
        assert_eq!(
            server.file_url("pt_PT-tugão/x", "model").unwrap().as_str(),
            "https://example.com:8444/api/v1/peers/voices/pt_PT-tug%C3%A3o%2Fx/model"
        );
    }
}
