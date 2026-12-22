//! First-run setup shared by the setup window and the terminal setup:
//! hardware detection, enrollment with the master password and a short speed test
//! with a voice of the server.

use std::time::Duration;

use anyhow::{Context, bail};
use phonarelay_protocol::messages::{Backend, EnrollRequest, EnrollResponse};

use crate::config::{ClientConfig, Credentials, Paths, normalize_server_url};
use crate::detect::{self, BackendOption};
use crate::engine::EngineDevice;
use crate::voices::{VoiceServer, VoiceStore};
use crate::worker::Compute;

/// Result of the hardware detection.
#[derive(Debug, Clone)]
pub struct Detection {
    pub options: Vec<BackendOption>,
    pub note: Option<String>,
}

/// Finds the backends this machine can use.
pub async fn detect() -> Detection {
    let (devices, note) = match crate::worker::detect_devices().await {
        Ok(d) => (d, None),
        Err(e) => (
            Vec::new(),
            Some(format!("Device detection failed ({e:#}); only the CPU is offered.")),
        ),
    };
    Detection {
        options: detect::backend_options(&devices),
        note,
    }
}

/// Speaks a text with every backend and returns the fastest one.
async fn fastest_backend(
    paths: &Paths,
    config: &ClientConfig,
    progress: &(dyn Fn(String) + Sync),
) -> anyhow::Result<Backend> {
    let devices: Vec<EngineDevice> = crate::worker::detect_devices().await?;
    let candidates = detect::backends(&devices);
    if candidates.len() < 2 {
        return Ok(Backend::Cpu);
    }
    let server = VoiceServer::new(config)?;
    let voice = server
        .benchmark_voice()
        .await?
        .context("the server has no voices yet")?;
    let store = VoiceStore::new(paths.voices_dir.clone());
    if !store.has(&voice) {
        progress(format!(
            "Downloading the voice {} ({} MB)...",
            voice.name,
            voice.total_size().div_ceil(1_000_000)
        ));
        store.ensure(&server, &voice).await?;
    }
    let mut best: Option<(Backend, f64)> = None;
    for backend in candidates {
        progress(format!("Measuring the speed of {}...", backend.display_name()));
        let compute = Compute {
            backend,
            device: detect::best_gpu(&devices).map_or(0, |d| d.index),
            threads: config.threads,
        };
        match tokio::time::timeout(Duration::from_secs(180), crate::benchmark::run(compute, &store, &voice)).await {
            Ok(Ok(result)) => {
                let speed = result.speed();
                progress(format!("{}: {speed:.0} times real time.", backend.display_name()));
                if best.is_none_or(|(_, s)| speed > s) {
                    best = Some((backend, speed));
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(%backend, "speed test failed: {e:#}");
                progress(format!("{} does not work here: {e:#}", backend.display_name()));
            }
            Err(_) => progress(format!("{} is too slow.", backend.display_name())),
        }
    }
    best.map(|(backend, _)| backend).context("no backend worked")
}

/// Exchanges the master password for a token.
pub async fn enroll(config: &ClientConfig, master_password: &str, public_key: &str) -> anyhow::Result<EnrollResponse> {
    let client = crate::net::server_client(config)?;
    let url = format!("{}{}", config.base_url()?, phonarelay_protocol::PEER_ENROLL_PATH);
    let request = EnrollRequest {
        master_password: master_password.to_string(),
        name: config.device_name.clone(),
        public_key: public_key.to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let response = client.post(&url).json(&request).send().await.map_err(|e| {
        if e.is_connect() || e.is_timeout() {
            anyhow::anyhow!(
                "the server could not be reached at {}",
                config.base_url().unwrap_or_default()
            )
        } else {
            anyhow::anyhow!("the connection to the server failed: {e}")
        }
    })?;
    match response.status().as_u16() {
        200 => Ok(response.json().await?),
        401 => bail!("the master password is wrong"),
        429 => bail!("too many attempts; wait a minute and try again"),
        400 => bail!(
            "the server rejected the request: {}",
            response.text().await.unwrap_or_default()
        ),
        code => bail!("the server answered with status {code}"),
    }
}

/// Everything the user entered.
#[derive(Debug, Clone)]
pub struct SetupInput {
    pub server_url: String,
    pub master_password: String,
    pub device_name: String,
    /// `None` measures and picks the fastest.
    pub backend: Option<Backend>,
    pub allow_insecure: bool,
}

/// Enrolls, picks the backend if asked to and saves the configuration.
pub async fn complete(
    paths: &Paths,
    input: SetupInput,
    progress: &(dyn Fn(String) + Sync),
) -> anyhow::Result<ClientConfig> {
    let url = normalize_server_url(&input.server_url, input.allow_insecure)?;
    let name = input.device_name.trim();
    if name.is_empty() {
        bail!("enter a device name");
    }
    // Keep update settings and tuning of an earlier configuration.
    let mut config = ClientConfig::load_optional(&paths.config_file)
        .ok()
        .flatten()
        .unwrap_or_else(|| ClientConfig::new(url.clone(), name.to_string(), Backend::Cpu));
    config.server_url = url;
    config.device_name = name.to_string();
    config.backend = input.backend.unwrap_or(Backend::Cpu);
    config.allow_insecure = input.allow_insecure;
    config.credentials = None;

    progress("Connecting to the server...".into());
    let keys = paths.regenerate_keypair()?;
    let public_key = phonarelay_protocol::crypto::encode_key(&keys.public_bytes());
    let response = enroll(&config, &input.master_password, &public_key).await?;
    config.credentials = Some(Credentials {
        peer_id: response.peer_id,
        token: response.token,
    });

    // Save first: the device is connected even if the speed test is interrupted.
    config.save(&paths.config_file)?;

    if input.backend.is_none() {
        match fastest_backend(paths, &config, progress).await {
            Ok(backend) => {
                config.backend = backend;
                progress(format!("Using {}.", backend.display_name()));
            }
            Err(e) => progress(format!("The speed test was skipped ({e:#}); using the CPU.")),
        }
    }
    config.save(&paths.config_file)?;
    progress("Setup complete.".into());
    Ok(config)
}

/// Terminal setup for machines without a desktop.
pub fn run_terminal(paths: &Paths) -> anyhow::Result<Option<ClientConfig>> {
    use std::io::{BufRead, Write};
    let runtime = tokio::runtime::Runtime::new()?;
    let stdin = std::io::stdin();
    let ask = |prompt: &str, default: &str| -> anyhow::Result<String> {
        if default.is_empty() {
            print!("{prompt}: ")
        } else {
            print!("{prompt} [{default}]: ")
        }
        std::io::stdout().flush()?;
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        let line = line.trim();
        Ok(if line.is_empty() {
            default.to_string()
        } else {
            line.to_string()
        })
    };

    println!("PhonaRelay client setup");
    let server_url = ask("Server address (for example https://speech.example.com:8444)", "")?;
    let (hostname, _, _, _) = detect::host_info();
    let device_name = ask("Device name", &hostname)?;
    let master_password = rpassword::prompt_password("Master password: ")?;

    let detection = runtime.block_on(detect());
    if let Some(note) = &detection.note {
        println!("{note}");
    }
    println!("Available compute backends:");
    for (i, option) in detection.options.iter().enumerate() {
        println!("  {}. {}", i + 1, option.label());
    }
    let choice = ask("Choose a number", "1")?;
    let index: usize = choice.parse().context("enter one of the numbers")?;
    let option = detection
        .options
        .get(index.wrapping_sub(1))
        .context("enter one of the numbers")?;

    let input = SetupInput {
        allow_insecure: server_url.trim().starts_with("http://"),
        server_url,
        master_password,
        device_name,
        backend: option.backend,
    };
    let config = runtime.block_on(complete(paths, input, &|msg| println!("{msg}")))?;
    println!("Configuration saved to {}", paths.config_file.display());
    Ok(Some(config))
}
