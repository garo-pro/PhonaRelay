//! Silent automatic updates.
//!
//! Inspired by ship-shape (github.com/trypsynth/ship-shape, MIT): stable releases
//! are compared by semantic version, development builds by commit hash, and every
//! download is verified with minisign before it is used. Unlike ship-shape this
//! updater has no user interface at all and also runs on Linux:
//!
//! 1. check GitHub releases every N minutes (the user setting) or when asked from the tray,
//! 2. download and verify the archive in the background (no progress bar); the
//!    native libraries (Piper, onnxruntime) only when the signed package manifest
//!    shows that an installed file changed,
//! 3. wait until nothing is being spoken,
//! 4. swap the files and restart.
//!
//! Running executables cannot be overwritten on Windows but can be renamed, so
//! every replaced file is first moved aside as `*.old` and cleaned up after the
//! restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::config::UpdateSettings;
use crate::ipc::UpdateCheck;
use crate::release::{self, BuildInfo, PackageEntry, PackageManifest, Release};

/// An update that is downloaded, verified and extracted, ready to be applied.
#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub description: String,
    pub staging_dir: PathBuf,
    pub files: Vec<PathBuf>,
}

/// What the check found.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub release: Release,
    pub label: String,
    pub description: String,
}

/// Decides whether a release is newer than this build.
pub fn pick_candidate(
    info: &BuildInfo,
    settings: &UpdateSettings,
    releases: &[Release],
    dev_commit: Option<&str>,
) -> Option<Candidate> {
    if settings.include_dev_builds
        && let (Some(dev), Some(commit)) = (releases.iter().find(|r| r.tag_name == release::DEV_TAG), dev_commit)
    {
        if commit != info.commit {
            let short: String = commit.chars().take(8).collect();
            return Some(Candidate {
                release: dev.clone(),
                label: "dev".into(),
                description: format!("development build {short}"),
            });
        }
        return None;
    }
    let newest = releases
        .iter()
        .filter_map(|r| r.stable_version().map(|v| (v, r)))
        .max_by(|a, b| a.0.cmp(&b.0))?;
    // A development build switches back to stable once dev builds are turned off.
    let newer = newest.0 > info.version || (info.is_dev() && !settings.include_dev_builds && newest.0 >= info.version);
    newer.then(|| Candidate {
        release: newest.1.clone(),
        label: newest.0.to_string(),
        description: format!("version {}", newest.0),
    })
}

/// Whether the release has the client for this platform; the macOS one is added later.
fn ready(candidate: &Candidate) -> bool {
    let ready = candidate
        .release
        .asset(&release::client_asset_name(&candidate.label))
        .is_some();
    if !ready {
        info!("{} is not out for this platform yet", candidate.description);
    }
    ready
}

/// Checks for an update. Returns `None` when this build is current.
pub async fn check(
    client: &reqwest::Client,
    info: &BuildInfo,
    settings: &UpdateSettings,
) -> anyhow::Result<Option<Candidate>> {
    let repo = info
        .repo
        .as_deref()
        .context("updates are not configured for this build")?;
    let releases = release::list_releases(client, repo).await?;
    let dev_commit = if settings.include_dev_builds {
        match releases.iter().find(|r| r.tag_name == release::DEV_TAG) {
            Some(dev) => Some(release::fetch_dev_manifest(client, dev).await?.commit),
            None => None,
        }
    } else {
        None
    };
    Ok(pick_candidate(info, settings, &releases, dev_commit.as_deref()).filter(ready))
}

/// Whether every file of `package` is installed with the hash the manifest names.
/// `skip` lists files that are left out of the comparison.
fn package_current(
    package: &PackageEntry,
    skip: &BTreeMap<String, String>,
    matches: &impl Fn(&Path, &str) -> bool,
) -> bool {
    package
        .files
        .iter()
        .filter(|(name, _)| !skip.contains_key(*name))
        .all(|(name, hash)| {
            let path = Path::new(name);
            release::is_safe_relative(path) && matches(path, hash)
        })
}

/// Picks the archive to download. The native libraries (Piper engine,
/// onnxruntime, espeak-ng data) come from CI caches and rarely change, so they are only
/// downloaded when an installed file differs from the manifest. `matches` tells
/// whether an installed file has the given SHA-256.
pub fn plan_download(manifest: Option<&PackageManifest>, label: &str, matches: impl Fn(&Path, &str) -> bool) -> String {
    let Some(manifest) = manifest else {
        // A release without a manifest: download everything, as before.
        return release::client_asset_name(label);
    };
    match (manifest.package("client"), manifest.package("app")) {
        // The engine is everything in the full archive that the app archive lacks.
        (Some(client), Some(app)) => {
            if package_current(client, &app.files, &matches) {
                app.asset.clone()
            } else {
                client.asset.clone()
            }
        }
        (Some(client), None) => client.asset.clone(),
        (None, _) => release::client_asset_name(label),
    }
}

/// Downloads and checks the package manifest. `None` if the release has none
/// or it cannot be used; the updater then downloads the full archive.
async fn fetch_manifest(
    client: &reqwest::Client,
    candidate: &Candidate,
    public_key: &str,
    downloads: &Path,
) -> Option<PackageManifest> {
    let name = release::manifest_asset_name(&candidate.label);
    candidate.release.asset(&name)?;
    let path = downloads.join(&name);
    let result = async {
        release::download_signed(client, &candidate.release, &name, public_key, &path).await?;
        let text = tokio::fs::read(&path).await?;
        anyhow::Ok(serde_json::from_slice::<PackageManifest>(&text)?)
    }
    .await;
    let _ = tokio::fs::remove_file(&path).await;
    result
        .inspect_err(|e| warn!("package manifest unusable, downloading the full archive: {e:#}"))
        .ok()
}

/// Downloads and extracts an update.
/// Native libraries that are already installed unchanged are not downloaded again.
pub async fn stage(
    client: &reqwest::Client,
    info: &BuildInfo,
    candidate: &Candidate,
    install_dir: &Path,
    data_dir: &Path,
) -> anyhow::Result<StagedUpdate> {
    let public_key = info.public_key.as_deref().context("no update key")?;
    let downloads = data_dir.join("downloads");
    let staging_dir = data_dir.join("update-staging");
    let _ = tokio::fs::remove_dir_all(&staging_dir).await;

    let manifest = fetch_manifest(client, candidate, public_key, &downloads).await;
    let label = candidate.label.clone();
    let dir = install_dir.to_path_buf();
    // Hashing the installed libraries reads some 50 MB; keep it off the runtime.
    let name = tokio::task::spawn_blocking(move || {
        plan_download(manifest.as_ref(), &label, |relative, hash| {
            release::file_sha256(&dir.join(relative)).is_some_and(|h| h.eq_ignore_ascii_case(hash))
        })
    })
    .await?;
    info!(archive = %name, "downloading update");

    let archive = downloads.join(&name);
    release::download_signed(client, &candidate.release, &name, public_key, &archive).await?;
    let staging = staging_dir.clone();
    let archive_path = archive.clone();
    let files = tokio::task::spawn_blocking(move || release::extract_zip(&archive_path, &staging)).await??;
    let _ = tokio::fs::remove_file(&archive).await;
    let exe_name = std::env::current_exe()?
        .file_name()
        .map(PathBuf::from)
        .context("executable name")?;
    if !files.contains(&exe_name) {
        bail!("the update archive does not contain {}", exe_name.display());
    }
    Ok(StagedUpdate {
        description: candidate.description.clone(),
        staging_dir,
        files,
    })
}

/// Replaces `target` with `source`, moving a busy target aside first.
pub fn replace_file(source: &Path, target: &Path) -> anyhow::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if target.exists() {
        let old = old_path(target);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old).with_context(|| format!("moving {} aside", target.display()))?;
    }
    if std::fs::rename(source, target).is_err() {
        // Different file systems: copy instead.
        std::fs::copy(source, target).with_context(|| format!("installing {}", target.display()))?;
        let _ = std::fs::remove_file(source);
    }
    Ok(())
}

fn old_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    target.with_file_name(name)
}

/// Swaps the staged files into the installation directory.
pub fn apply(staged: &StagedUpdate, install_dir: &Path) -> anyhow::Result<()> {
    for relative in &staged.files {
        replace_file(&staged.staging_dir.join(relative), &install_dir.join(relative))?;
    }
    let _ = std::fs::remove_dir_all(&staged.staging_dir);
    info!(update = %staged.description, "update applied");
    Ok(())
}

/// Removes `*.old` files left by the previous update, also in subdirectories:
/// espeak-ng would take them for voices.
pub fn cleanup_old_files(install_dir: &Path) {
    for dir in ["espeak-ng-data", "licenses"] {
        remove_old_files(&install_dir.join(dir), true);
    }
    remove_old_files(install_dir, false);
}

fn remove_old_files(dir: &Path, recursive: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if recursive && entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_old_files(&path, true);
        } else if path.extension().is_some_and(|e| e == "old")
            && let Err(e) = std::fs::remove_file(&path)
        {
            debug!("could not remove {}: {e}", path.display());
        }
    }
}

/// Starts the new executable and returns; the caller exits afterwards.
/// Under systemd the service manager restarts us instead.
pub fn restart() -> anyhow::Result<()> {
    if std::env::var_os("INVOCATION_ID").is_some() {
        info!("running under systemd; exiting so the service restarts with the new version");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--after-update");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    cmd.spawn().context("starting the updated client")?;
    Ok(())
}

/// Background loop: checks on the configured interval and on request, and
/// hands a staged update to the agent.
pub async fn run(
    mut settings: watch::Receiver<UpdateSettings>,
    install_dir: PathBuf,
    data_dir: PathBuf,
    staged_tx: mpsc::Sender<StagedUpdate>,
    mut manual: mpsc::Receiver<UpdateCheck>,
) {
    let info = BuildInfo::current();
    let client = if info.updates_configured() {
        crate::net::download_client()
            .inspect_err(|e| warn!("updater disabled: {e:#}"))
            .ok()
    } else {
        info!("automatic updates are not configured for this build");
        None
    };
    let Some(client) = client else {
        while let Some(reply) = manual.recv().await {
            let _ = reply.send("Automatic updates are not available in this build.".into());
        }
        return;
    };
    // First check shortly after start, then on the interval.
    let mut wait = Duration::from_secs(60);
    let mut staged: Option<String> = None;
    loop {
        let reply = tokio::select! {
            () = tokio::time::sleep(wait), if staged.is_none() => None,
            changed = settings.changed() => {
                if changed.is_err() { return; }
                // Settings changed: check soon with the new settings.
                wait = Duration::from_secs(5);
                continue;
            }
            request = manual.recv() => match request {
                Some(reply) => Some(reply),
                None => return,
            },
        };
        if let Some(description) = &staged {
            answer(reply, format!("{description} is already downloaded. {INSTALL_NOTE}"));
            continue;
        }
        let current = settings.borrow().clone();
        wait = Duration::from_secs(u64::from(current.check_interval_minutes) * 60);
        match check(&client, &info, &current).await {
            Ok(Some(candidate)) => {
                info!(update = %candidate.description, "update available");
                crate::tones::play(crate::tones::Tone::UpdateFound);
                let description = capitalized(&candidate.description);
                answer(
                    reply,
                    format!("{description} is available and is being downloaded. {INSTALL_NOTE}"),
                );
                match stage(&client, &info, &candidate, &install_dir, &data_dir).await {
                    Ok(update) => {
                        staged = Some(description);
                        let _ = staged_tx.send(update).await;
                    }
                    Err(e) => warn!("downloading the update failed: {e:#}"),
                }
            }
            Ok(None) => {
                debug!("no update available");
                answer(reply, format!("No update available. This is {}.", info.describe()));
            }
            Err(e) => {
                warn!("update check failed: {e:#}");
                answer(reply, format!("The update check failed: {e:#}"));
            }
        }
    }
}

const INSTALL_NOTE: &str = "It is installed automatically when nothing is being spoken.";

fn answer(reply: Option<oneshot::Sender<String>>, text: String) {
    if let Some(reply) = reply {
        let _ = reply.send(text);
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(version: &str, channel: &str, commit: &str) -> BuildInfo {
        BuildInfo {
            version: semver::Version::parse(version).unwrap(),
            commit: commit.into(),
            channel: channel.into(),
            repo: Some("o/r".into()),
            public_key: Some("k".into()),
        }
    }

    fn rel(tag: &str, prerelease: bool) -> Release {
        Release {
            tag_name: tag.into(),
            prerelease,
            draft: false,
            assets: vec![],
        }
    }

    #[test]
    fn stable_updates() {
        let releases = vec![rel("v0.1.0", false), rel("v0.2.0", false), rel("dev", true)];
        let settings = UpdateSettings::default();
        let c = pick_candidate(&info("0.1.0", "stable", "a"), &settings, &releases, None).unwrap();
        assert_eq!(c.label, "0.2.0");
        assert!(pick_candidate(&info("0.2.0", "stable", "a"), &settings, &releases, None).is_none());
    }

    #[test]
    fn dev_updates_follow_commits() {
        let releases = vec![rel("v0.1.0", false), rel("dev", true)];
        let settings = UpdateSettings {
            check_interval_minutes: 360,
            include_dev_builds: true,
        };
        let c = pick_candidate(&info("0.1.0", "stable", "aaa"), &settings, &releases, Some("bbb")).unwrap();
        assert_eq!(c.label, "dev");
        assert!(pick_candidate(&info("0.1.0", "dev", "bbb"), &settings, &releases, Some("bbb")).is_none());
    }

    #[test]
    fn dev_build_returns_to_stable() {
        let releases = vec![rel("v0.1.0", false)];
        let c = pick_candidate(&info("0.1.0", "dev", "x"), &UpdateSettings::default(), &releases, None).unwrap();
        assert_eq!(c.label, "0.1.0");
    }

    #[test]
    fn a_release_without_this_platform_waits() {
        let mut releases = vec![rel("v0.2.0", false)];
        let pick = |releases: &[Release]| {
            pick_candidate(
                &info("0.1.0", "stable", "a"),
                &UpdateSettings::default(),
                releases,
                None,
            )
            .unwrap()
        };
        assert!(!ready(&pick(&releases)));
        releases[0].assets.push(release::Asset {
            name: release::client_asset_name("0.2.0"),
            browser_download_url: String::new(),
        });
        assert!(ready(&pick(&releases)));
    }

    fn manifest() -> PackageManifest {
        let entry = |asset: &str, files: &[(&str, &str)]| PackageEntry {
            asset: asset.into(),
            files: files.iter().map(|(n, h)| (n.to_string(), h.to_string())).collect(),
        };
        PackageManifest {
            packages: [
                (
                    "client".to_string(),
                    entry(
                        "full.zip",
                        &[("app", "a2"), ("LICENSE", "l"), ("espeak-ng-data/en_dict", "w1")],
                    ),
                ),
                ("app".to_string(), entry("app.zip", &[("app", "a2"), ("LICENSE", "l")])),
            ]
            .into_iter()
            .collect(),
        }
    }

    fn installed(files: &[(&str, &str)]) -> impl Fn(&Path, &str) -> bool {
        let files: Vec<(PathBuf, String)> = files.iter().map(|(n, h)| (PathBuf::from(n), h.to_string())).collect();
        move |path, hash| files.iter().any(|(p, h)| p == path && h == hash)
    }

    #[test]
    fn unchanged_libraries_are_not_downloaded() {
        let m = manifest();
        let local = installed(&[("app", "a1"), ("espeak-ng-data/en_dict", "w1")]);
        assert_eq!(plan_download(Some(&m), "dev", &local), "app.zip");
    }

    #[test]
    fn changed_libraries_are_downloaded() {
        let m = manifest();
        let local = installed(&[("espeak-ng-data/en_dict", "w0")]);
        assert_eq!(plan_download(Some(&m), "dev", &local), "full.zip");
    }

    #[test]
    fn unsafe_manifest_paths_force_a_download() {
        let mut m = manifest();
        m.packages
            .get_mut("client")
            .unwrap()
            .files
            .insert("../evil".into(), "x".into());
        let local = |_: &Path, _: &str| true;
        assert_eq!(plan_download(Some(&m), "dev", local), "full.zip");
    }

    #[test]
    fn releases_without_manifest_download_everything() {
        let archive = plan_download(None, "1.0.0", |_: &Path, _: &str| true);
        assert_eq!(archive, release::client_asset_name("1.0.0"));
    }

    #[test]
    fn hashes_installed_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib");
        std::fs::write(&file, "abc").unwrap();
        assert_eq!(
            release::file_sha256(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(release::file_sha256(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn replace_moves_old_file_aside() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("app");
        let source = dir.path().join("new");
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&source, "new").unwrap();
        replace_file(&source, &target).unwrap();
        let nested = dir.path().join("espeak-ng-data").join("lang");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("en.old"), "old").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert!(dir.path().join("app.old").exists());
        cleanup_old_files(dir.path());
        assert!(!dir.path().join("app.old").exists());
        assert!(!nested.join("en.old").exists());
    }
}
