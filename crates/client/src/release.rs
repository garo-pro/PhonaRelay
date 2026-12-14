//! Release metadata on GitHub, signature verification and archive extraction.
//!
//! Release layout (produced by `.github/workflows/release.yml`):
//!
//! * stable releases are tagged `vX.Y.Z`
//! * development builds live in one rolling pre-release tagged `dev`, with a
//!   `dev-build.json` asset naming the commit
//! * every archive has a minisign signature next to it: `<asset>.minisig2`
//!   (SLH-DSA, minisign 2) and, while old clients still need it, `<asset>.minisig`
//!   (Ed25519). The update key compiled into a build decides which one it checks.
//! * since the package manifests, every platform also has a signed
//!   `verbarelay-manifest-<label>-<target>.json` with the SHA-256 of each file in
//!   its archives, and a `verbarelay-app-…` archive without the native libraries,
//!   so the updater can skip libraries that did not change.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::info;

/// Facts compiled into this build.
#[derive(Debug, Clone)]
pub struct BuildInfo {
    pub version: semver::Version,
    pub commit: String,
    /// "stable" or "dev"
    pub channel: String,
    /// GitHub "owner/repo", if updates are configured.
    pub repo: Option<String>,
    /// minisign public key, if updates are configured.
    pub public_key: Option<String>,
}

impl BuildInfo {
    pub fn current() -> Self {
        let non_empty = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
        Self {
            version: semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("valid package version"),
            commit: env!("VERBARELAY_BUILD_COMMIT").to_string(),
            channel: env!("VERBARELAY_BUILD_CHANNEL").to_string(),
            repo: non_empty(env!("VERBARELAY_BUILD_REPO")),
            public_key: non_empty(env!("VERBARELAY_BUILD_PUBKEY")),
        }
    }

    pub fn is_dev(&self) -> bool {
        self.channel == "dev"
    }

    /// The release label of this build: "1.2.3" or "dev".
    pub fn label(&self) -> String {
        if self.is_dev() {
            "dev".into()
        } else {
            self.version.to_string()
        }
    }

    pub fn updates_configured(&self) -> bool {
        self.repo.is_some() && self.public_key.is_some()
    }

    pub fn describe(&self) -> String {
        let short: String = self.commit.chars().take(8).collect();
        if self.is_dev() {
            format!("{} (development build {short})", self.version)
        } else {
            self.version.to_string()
        }
    }
}

/// Platform part of asset names.
pub fn target_label() -> &'static str {
    if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "macos-arm64"
    } else if cfg!(target_arch = "aarch64") {
        "linux-aarch64"
    } else {
        "linux-x86_64"
    }
}

pub fn client_asset_name(label: &str) -> String {
    format!("verbarelay-client-{label}-{}.zip", target_label())
}

pub fn cuda_asset_name(label: &str) -> String {
    format!("verbarelay-cuda-{label}-{}.zip", target_label())
}

/// The signed list of archives and file hashes for this platform.
pub fn manifest_asset_name(label: &str) -> String {
    format!("verbarelay-manifest-{label}-{}.json", target_label())
}

/// Contents of `verbarelay-manifest-<label>-<target>.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct PackageManifest {
    pub packages: BTreeMap<String, PackageEntry>,
}

/// One archive of a release and the SHA-256 (hex) of every file in it.
#[derive(Debug, Clone, Deserialize)]
pub struct PackageEntry {
    pub asset: String,
    pub files: BTreeMap<String, String>,
}

impl PackageManifest {
    pub fn package(&self, name: &str) -> Option<&PackageEntry> {
        self.packages.get(name)
    }
}

/// Whether a relative path from an archive or manifest stays inside the
/// installation directory.
pub fn is_safe_relative(path: &Path) -> bool {
    path.components().next().is_some() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// SHA-256 of a file as lowercase hex, or `None` if it cannot be read.
pub fn file_sha256(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = sha2::Sha256::default();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub const DEV_TAG: &str = "dev";
pub const DEV_MANIFEST: &str = "dev-build.json";

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

/// Contents of `dev-build.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct DevManifest {
    pub commit: String,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }

    /// The version of a stable release tag ("v1.2.3").
    pub fn stable_version(&self) -> Option<semver::Version> {
        if self.prerelease || self.draft {
            return None;
        }
        semver::Version::parse(self.tag_name.trim_start_matches('v'))
            .ok()
            .filter(|v| v.pre.is_empty())
    }
}

/// Lists the newest releases of the repository.
pub async fn list_releases(client: &reqwest::Client, repo: &str) -> anyhow::Result<Vec<Release>> {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let releases = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("querying {url}"))?
        .json()
        .await?;
    Ok(releases)
}

/// Finds the release that matches this build (for downloading the CUDA package).
pub async fn release_for_build(client: &reqwest::Client, info: &BuildInfo) -> anyhow::Result<Release> {
    let repo = info
        .repo
        .as_deref()
        .context("this build has no release repository configured")?;
    let wanted = if info.is_dev() {
        DEV_TAG.to_string()
    } else {
        format!("v{}", info.version)
    };
    list_releases(client, repo)
        .await?
        .into_iter()
        .find(|r| r.tag_name == wanted)
        .with_context(|| format!("release {wanted} not found in {repo}"))
}

pub async fn fetch_dev_manifest(client: &reqwest::Client, release: &Release) -> anyhow::Result<DevManifest> {
    let asset = release
        .asset(DEV_MANIFEST)
        .context("the dev release has no build manifest")?;
    Ok(client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// Downloads an asset to `target` and verifies its minisign signature on the fly.
pub async fn download_signed(
    client: &reqwest::Client,
    release: &Release,
    name: &str,
    public_key: &str,
    target: &Path,
) -> anyhow::Result<()> {
    let asset = release
        .asset(name)
        .with_context(|| format!("release {} has no asset {name}", release.tag_name))?;
    let key = UpdateKey::decode(public_key)?;
    let sig_name = format!("{name}{}", key.signature_suffix());
    let sig_asset = release
        .asset(&sig_name)
        .with_context(|| format!("{name} is not signed ({sig_name} is missing)"))?;
    let signature_text = client
        .get(&sig_asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let signature = key.parse_signature(&signature_text)?;
    let mut verifier = key.verifier(&signature)?;

    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    info!(asset = %name, release = %release.tag_name, "downloading");
    let response = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?;
    let mut file = tokio::fs::File::create(target).await?;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("download interrupted")?;
        verifier.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    drop(file);
    if let Err(e) = verifier.finalize() {
        let _ = tokio::fs::remove_file(target).await;
        bail!("signature check of {name} failed: {e}");
    }
    info!(asset = %name, "signature verified");
    Ok(())
}

/// Context string of minisign 2 SLH-DSA signatures.
const SLHDSA_CONTEXT: &[u8] = b"minisign";

/// A minisign public key: Ed25519 (`.minisig`, minisign 0.x) or SLH-DSA-SHA2-128s
/// (`.minisig2`, minisign 2). The key's algorithm tag decides which one.
pub enum UpdateKey {
    Ed25519(minisign_verify::PublicKey),
    SlhDsa {
        keynum: [u8; 8],
        key: Box<slh_dsa::VerifyingKey<slh_dsa::Sha2_128s>>,
    },
}

impl UpdateKey {
    /// Decodes the base64 key (the second line of a `.pub` file).
    pub fn decode(base64_key: &str) -> anyhow::Result<Self> {
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(base64_key.trim())
            .context("invalid update public key")?;
        if raw.starts_with(b"SL") {
            if raw.len() != 2 + 8 + 32 {
                bail!("invalid update public key: wrong length for an SLH-DSA key");
            }
            let key = slh_dsa::VerifyingKey::try_from(&raw[10..])
                .map_err(|_| anyhow::anyhow!("invalid update public key"))?;
            Ok(Self::SlhDsa {
                keynum: raw[2..10].try_into().expect("8 bytes"),
                key: Box::new(key),
            })
        } else {
            let key =
                minisign_verify::PublicKey::from_base64(base64_key.trim()).context("invalid update public key")?;
            Ok(Self::Ed25519(key))
        }
    }

    /// Suffix of the signature asset that goes with this key.
    pub fn signature_suffix(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => ".minisig",
            Self::SlhDsa { .. } => ".minisig2",
        }
    }

    /// Parses the signature file's text for this kind of key.
    pub fn parse_signature(&self, signature_text: &str) -> anyhow::Result<SignatureFile> {
        Ok(match self {
            Self::Ed25519(_) => SignatureFile::Ed25519(
                minisign_verify::Signature::decode(signature_text).context("invalid signature file")?,
            ),
            Self::SlhDsa { .. } => SignatureFile::SlhDsa(SlhDsaSignature::parse(signature_text)?),
        })
    }

    /// Prepares the check of a download against a signature.
    pub fn verifier<'a>(&'a self, signature: &'a SignatureFile) -> anyhow::Result<StreamCheck<'a>> {
        match (self, signature) {
            (Self::Ed25519(key), SignatureFile::Ed25519(signature)) => {
                let verifier = key
                    .verify_stream(signature)
                    .context("signature does not match the update key")?;
                Ok(StreamCheck::Ed25519(Box::new(verifier)))
            }
            (Self::SlhDsa { keynum, key }, SignatureFile::SlhDsa(signature)) => {
                if signature.keynum != *keynum {
                    bail!("signature does not match the update key");
                }
                Ok(StreamCheck::SlhDsa {
                    key,
                    signature,
                    hash: sha2::Sha256::default(),
                })
            }
            _ => bail!("signature algorithm does not match the update key"),
        }
    }
}

/// A parsed signature file.
pub enum SignatureFile {
    Ed25519(minisign_verify::Signature),
    SlhDsa(SlhDsaSignature),
}

/// A signature check that is fed the data as it arrives.
pub enum StreamCheck<'a> {
    Ed25519(Box<minisign_verify::StreamVerifier<'a>>),
    SlhDsa {
        key: &'a slh_dsa::VerifyingKey<slh_dsa::Sha2_128s>,
        signature: &'a SlhDsaSignature,
        hash: sha2::Sha256,
    },
}

impl StreamCheck<'_> {
    pub fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Ed25519(v) => v.update(chunk),
            Self::SlhDsa { hash, .. } => sha2::Digest::update(hash, chunk),
        }
    }

    pub fn finalize(self) -> anyhow::Result<()> {
        match self {
            Self::Ed25519(mut v) => v.finalize().map_err(|e| anyhow::anyhow!("{e}")),
            Self::SlhDsa { key, signature, hash } => {
                // minisign 2 signs SHA-256(file) followed by the trusted comment.
                let mut message = sha2::Digest::finalize(hash).to_vec();
                message.extend_from_slice(signature.trusted_comment.as_bytes());
                key.try_verify_with_context(&message, SLHDSA_CONTEXT, &signature.signature)
                    .map_err(|_| anyhow::anyhow!("the signature is not valid"))
            }
        }
    }
}

/// The parts of a `.minisig2` file.
pub struct SlhDsaSignature {
    keynum: [u8; 8],
    signature: Box<slh_dsa::Signature<slh_dsa::Sha2_128s>>,
    trusted_comment: String,
}

impl SlhDsaSignature {
    /// Parses the three lines: untrusted comment, signature, trusted comment.
    fn parse(text: &str) -> anyhow::Result<Self> {
        use base64::Engine;
        let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
        let untrusted = lines.next().unwrap_or_default();
        if !untrusted.starts_with("untrusted comment:") {
            bail!("invalid signature file: missing untrusted comment");
        }
        let raw = base64::engine::general_purpose::STANDARD
            .decode(lines.next().unwrap_or_default().trim())
            .context("invalid signature file")?;
        if !raw.starts_with(b"SL") {
            bail!("invalid signature file: not an SLH-DSA signature");
        }
        let signature = slh_dsa::Signature::try_from(&raw[10.min(raw.len())..])
            .map_err(|_| anyhow::anyhow!("invalid signature file: wrong signature length"))?;
        let trusted_comment = lines
            .next()
            .and_then(|l| l.strip_prefix("trusted comment: "))
            .context("invalid signature file: missing trusted comment")?;
        if trusted_comment.chars().any(|c| c.is_control() && c != '\t') {
            bail!("invalid signature file: unprintable trusted comment");
        }
        Ok(Self {
            keynum: raw[2..10].try_into().expect("checked length"),
            signature: Box::new(signature),
            trusted_comment: trusted_comment.to_string(),
        })
    }
}

/// Extracts a zip archive into `dest`, rejecting paths that leave it.
/// Returns the relative paths of the extracted files.
pub fn extract_zip(archive: &Path, dest: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file).context("opening update archive")?;
    let mut files = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        // `name()` is fallible, so report the raw bytes instead.
        let name = String::from_utf8_lossy(entry.name_raw()).into_owned();
        let Some(relative) = entry.enclosed_name() else {
            bail!("archive entry with an unsafe path: {name}");
        };
        if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
            bail!("archive entry with an unsafe path: {name}");
        }
        let out = dest.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;
        std::fs::write(&out, &data)?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        files.push(relative);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn stable_versions() {
        let r = Release {
            tag_name: "v1.2.3".into(),
            prerelease: false,
            draft: false,
            assets: vec![],
        };
        assert_eq!(r.stable_version(), Some(semver::Version::new(1, 2, 3)));
        let dev = Release {
            tag_name: "dev".into(),
            prerelease: true,
            draft: false,
            assets: vec![],
        };
        assert_eq!(dev.stable_version(), None);
    }

    #[test]
    fn extracts_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&good).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("bin/app", opts).unwrap();
            zip.write_all(b"hello").unwrap();
            zip.finish().unwrap();
        }
        let out = dir.path().join("out");
        let files = extract_zip(&good, &out).unwrap();
        assert_eq!(files, vec![PathBuf::from("bin/app")]);
        assert_eq!(std::fs::read(out.join("bin/app")).unwrap(), b"hello");

        let evil = dir.path().join("evil.zip");
        {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&evil).unwrap());
            zip.start_file("../escape", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"x").unwrap();
            zip.finish().unwrap();
        }
        assert!(extract_zip(&evil, &out).is_err());
        assert!(!dir.path().join("escape").exists());
    }

    /// minisign 2's published SLH-DSA key, from its 2.0.0 release notes.
    const MINISIGN_RELEASE_KEY: &str = "U0ydTozIP3s57PgrY/1q9ZDA1h28+6Yg2Omth5KCXI18cSA/YcLZe3ks";

    fn check(key: &UpdateKey, signature_text: &str, data: &[u8]) -> anyhow::Result<()> {
        let signature = key.parse_signature(signature_text)?;
        let mut verifier = key.verifier(&signature)?;
        for chunk in data.chunks(7) {
            verifier.update(chunk);
        }
        verifier.finalize()
    }

    /// Writes a `.minisig2` file the way minisign 2 does.
    fn sign_slhdsa(
        key: &slh_dsa::SigningKey<slh_dsa::Sha2_128s>,
        keynum: [u8; 8],
        data: &[u8],
        comment: &str,
    ) -> String {
        use base64::Engine;
        use sha2::Digest;
        let mut message = sha2::Sha256::digest(data).to_vec();
        message.extend_from_slice(comment.as_bytes());
        let signature = key.try_sign_with_context(&message, SLHDSA_CONTEXT, None).unwrap();
        let mut raw = b"SL".to_vec();
        raw.extend_from_slice(&keynum);
        raw.extend_from_slice(&signature.to_vec());
        let b64 = base64::engine::general_purpose::STANDARD;
        format!(
            "untrusted comment: signature from minisign2 secret key\n{}\ntrusted comment: {comment}\n",
            b64.encode(raw)
        )
    }

    fn public_key_base64(key: &slh_dsa::SigningKey<slh_dsa::Sha2_128s>, keynum: [u8; 8]) -> String {
        use base64::Engine;
        let mut raw = b"SL".to_vec();
        raw.extend_from_slice(&keynum);
        raw.extend_from_slice(&AsRef::<slh_dsa::VerifyingKey<_>>::as_ref(key).to_vec());
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    #[test]
    fn key_algorithm_picks_the_signature_file() {
        assert_eq!(
            UpdateKey::decode(MINISIGN_RELEASE_KEY).unwrap().signature_suffix(),
            ".minisig2"
        );
        let ed = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        assert_eq!(UpdateKey::decode(ed).unwrap().signature_suffix(), ".minisig");
        assert!(UpdateKey::decode("not a key").is_err());
    }

    #[test]
    fn verifies_slhdsa_signatures() {
        let signing = slh_dsa::SigningKey::<slh_dsa::Sha2_128s>::slh_keygen_internal(&[1; 16], &[2; 16], &[3; 16]);
        let keynum = [9, 8, 7, 6, 5, 4, 3, 2];
        let key = UpdateKey::decode(&public_key_base64(&signing, keynum)).unwrap();
        let data = b"VerbaRelay update archive";
        let comment = "timestamp:1796500933\tfile:verbarelay.zip\thashed";
        let signature = sign_slhdsa(&signing, keynum, data, comment);

        check(&key, &signature, data).unwrap();
        check(&key, &signature.replace('\n', "\r\n"), data).unwrap();
        assert!(check(&key, &signature, b"VerbaRelay update archivf").is_err());
        let changed_comment = signature.replace("verbarelay.zip", "verbarelay.zap");
        assert!(check(&key, &changed_comment, data).is_err());
        let other_keynum = sign_slhdsa(&signing, [0; 8], data, comment);
        assert!(check(&key, &other_keynum, data).is_err());
        let other_key = UpdateKey::decode(MINISIGN_RELEASE_KEY).unwrap();
        assert!(check(&other_key, &signature, data).is_err());
    }
}
