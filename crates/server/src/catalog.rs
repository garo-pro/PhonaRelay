//! Downloading voices from the public Piper voice collection
//! (<https://huggingface.co/rhasspy/piper-voices>) into the library.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use md5::{Digest, Md5};
use phonarelay_protocol::voices::is_valid_name;
use serde::Deserialize;

use crate::library::{check_config, hex};

const BASE_URL: &str = "https://huggingface.co/rhasspy/piper-voices/resolve/main";

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogVoice {
    pub language: CatalogLanguage,
    pub quality: String,
    pub num_speakers: u32,
    pub files: BTreeMap<String, CatalogFile>,
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogLanguage {
    pub code: String,
    pub name_english: String,
    pub country_english: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CatalogFile {
    pub size_bytes: u64,
    pub md5_digest: String,
}

impl CatalogVoice {
    pub fn size_mb(&self) -> u64 {
        self.files
            .values()
            .map(|f| f.size_bytes)
            .sum::<u64>()
            .div_ceil(1_000_000)
    }
}

/// The collection's list of voices.
pub struct Catalog {
    client: reqwest::Client,
    pub voices: BTreeMap<String, CatalogVoice>,
}

fn client() -> anyhow::Result<reqwest::Client> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("phonarelay-server/", env!("CARGO_PKG_VERSION")))
        .use_preconfigured_tls(tls)
        .https_only(true)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

impl Catalog {
    pub async fn fetch() -> anyhow::Result<Self> {
        let client = client()?;
        let voices = client
            .get(format!("{BASE_URL}/voices.json"))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .context("the list of Piper voices could not be downloaded")?
            .json()
            .await
            .context("the list of Piper voices is not readable")?;
        Ok(Self { client, voices })
    }

    /// Finds a voice by name, an older name or ignoring case.
    pub fn find(&self, name: &str) -> Option<(&String, &CatalogVoice)> {
        self.voices.get_key_value(name).or_else(|| {
            self.voices
                .iter()
                .find(|(key, v)| key.eq_ignore_ascii_case(name) || v.aliases.iter().any(|a| a == name))
        })
    }

    /// Downloads a voice into `dir`. Returns its name.
    pub async fn install(&self, name: &str, dir: &Path) -> anyhow::Result<String> {
        let (key, voice) = self
            .find(name)
            .with_context(|| format!("there is no Piper voice named '{name}'"))?;
        if !is_valid_name(key) {
            bail!("the collection contains an unusable voice name: {key}");
        }
        let file = |suffix: &str| {
            voice
                .files
                .iter()
                .find(|(path, _)| path.ends_with(suffix))
                .with_context(|| format!("voice {key} has no {suffix} file in the collection"))
        };
        // The configuration first: it tells whether the voice can be used at all.
        let (path, info) = file(".onnx.json")?;
        let config = self.download(path, info, dir).await?;
        check_config(&std::fs::read(config.path())?).with_context(|| format!("voice {key} cannot be used"))?;
        if let Ok((path, info)) = file("MODEL_CARD") {
            let card = self.download(path, info, dir).await?;
            persist(card, &dir.join(format!("{key}.MODEL_CARD")))?;
        }
        let (path, info) = file(".onnx")?;
        let model = self.download(path, info, dir).await?;
        persist(config, &dir.join(format!("{key}.onnx.json")))?;
        persist(model, &dir.join(format!("{key}.onnx")))?;
        Ok(key.clone())
    }

    /// Downloads one file next to its target and checks size and MD5, the only
    /// hash the collection publishes in its list.
    async fn download(&self, path: &str, info: &CatalogFile, dir: &Path) -> anyhow::Result<tempfile::NamedTempFile> {
        let mut file = tempfile::Builder::new()
            .prefix(".download-")
            .suffix(".partial")
            .tempfile_in(dir)
            .with_context(|| format!("writing to {}", dir.display()))?;
        let mut response = self
            .client
            .get(format!("{BASE_URL}/{path}"))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("downloading {path}"))?;
        let mut hasher = Md5::new();
        let mut total = 0;
        while let Some(chunk) = response.chunk().await.context("download interrupted")? {
            total += chunk.len() as u64;
            if total > info.size_bytes {
                break;
            }
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        if total != info.size_bytes || !hex(&hasher.finalize()).eq_ignore_ascii_case(&info.md5_digest) {
            bail!("the download of {path} is corrupt (size or checksum mismatch)");
        }
        file.as_file().sync_all()?;
        Ok(file)
    }
}

/// Moves a finished download into place, readable for the server's user.
fn persist(file: tempfile::NamedTempFile, target: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    file.persist(target)
        .with_context(|| format!("writing {}", target.display()))?;
    Ok(())
}
