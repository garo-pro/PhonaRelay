//! The voices this server offers.
//!
//! Voices are plain files in one directory: `<name>.onnx` with `<name>.onnx.json`
//! next to it, the way Piper publishes them. The directory is the only source of
//! truth. It is read again every few seconds, so voices that are added with
//! `phonarelay-server voices add` or copied there by hand show up while the server
//! runs, and every connected peer then downloads them from here.

use std::collections::{BTreeMap, HashMap};
use std::fs::Metadata;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use anyhow::{Context, bail};
use phonarelay_protocol::voices::{VoiceSpec, is_valid_name};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::config::VoicesSection;

/// Phonemizers the peers' engine has. Voices that need another one (Chinese pinyin,
/// Japanese, Hebrew, Thai, Lithuanian) are refused instead of failing on every job.
const SUPPORTED_PHONEMES: [&str; 2] = ["espeak", "text"];

/// A voice in the library.
#[derive(Debug, Clone)]
pub struct Voice {
    pub spec: VoiceSpec,
    /// Language code such as "en_US".
    pub language: String,
    pub language_name: String,
    pub quality: String,
    pub num_speakers: u32,
    /// Speaker names and their numbers, for multi-speaker voices.
    pub speakers: BTreeMap<String, u32>,
    pub model_path: PathBuf,
    pub config_path: PathBuf,
}

impl Voice {
    /// Resolves a speaker given as a name or a number.
    pub fn speaker(&self, speaker: &str) -> Result<u32, String> {
        let speaker = speaker.trim();
        if let Some(id) = self.speakers.get(speaker) {
            return Ok(*id);
        }
        match speaker.parse::<u32>() {
            Ok(id) if id < self.num_speakers => Ok(id),
            _ if self.num_speakers <= 1 => Err(format!("voice '{}' has only one speaker", self.spec.name)),
            _ => Err(format!(
                "voice '{}' has no speaker '{speaker}'; use a name from the voice list or a number from 0 to {}",
                self.spec.name,
                self.num_speakers - 1
            )),
        }
    }
}

/// The parts of a voice's JSON configuration the server needs.
#[derive(Debug, Deserialize)]
struct VoiceConfig {
    audio: AudioConfig,
    #[serde(default = "one")]
    num_speakers: u32,
    #[serde(default)]
    speaker_id_map: BTreeMap<String, u32>,
    phoneme_type: Option<String>,
    #[serde(default)]
    language: LanguageConfig,
    #[serde(default)]
    espeak: EspeakConfig,
}

#[derive(Debug, Deserialize)]
struct AudioConfig {
    sample_rate: u32,
    #[serde(default)]
    quality: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LanguageConfig {
    code: Option<String>,
    name_english: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EspeakConfig {
    voice: Option<String>,
}

fn one() -> u32 {
    1
}

/// Size and time of both files; the voice is only read again when they change.
type Fingerprint = [(u64, Option<SystemTime>); 2];

fn fingerprint(model: &Metadata, config: &Metadata) -> Fingerprint {
    [
        (model.len(), model.modified().ok()),
        (config.len(), config.modified().ok()),
    ]
}

/// Lower-case hex of a digest.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buffer[..n]);
    }
}

/// Checks a voice configuration. Fails with a reason for voices that cannot work.
fn parse_config(json: &[u8]) -> anyhow::Result<VoiceConfig> {
    let config: VoiceConfig = serde_json::from_slice(json).context("the .onnx.json file is not a Piper voice")?;
    let phonemes = config.phoneme_type.as_deref().unwrap_or("espeak");
    if !SUPPORTED_PHONEMES.contains(&phonemes) {
        bail!("voices with the phoneme type '{phonemes}' are not supported");
    }
    if !(8_000..=48_000).contains(&config.audio.sample_rate) {
        bail!("unsupported sample rate {}", config.audio.sample_rate);
    }
    Ok(config)
}

/// Checks a voice configuration before the (large) model is downloaded.
pub fn check_config(json: &[u8]) -> anyhow::Result<()> {
    parse_config(json).map(|_| ())
}

fn load_voice(name: &str, model_path: &Path, config_path: &Path) -> anyhow::Result<Voice> {
    let json = std::fs::read(config_path)?;
    let config = parse_config(&json)?;
    let model_size = std::fs::metadata(model_path)?.len();
    let model_sha256 = sha256_file(model_path)?;
    if std::fs::metadata(model_path)?.len() != model_size {
        bail!("the file is still being written");
    }
    // Names follow "<language>-<voice>-<quality>".
    let mut pieces = name.split('-');
    let language = config
        .language
        .code
        .or_else(|| pieces.next().filter(|l| l.contains('_')).map(str::to_string))
        .or_else(|| config.espeak.voice.clone())
        .unwrap_or_default();
    Ok(Voice {
        spec: VoiceSpec {
            name: name.to_string(),
            model_sha256,
            model_size,
            config_sha256: hex(&Sha256::digest(&json)),
            config_size: json.len() as u64,
            sample_rate: config.audio.sample_rate,
        },
        language_name: config.language.name_english.unwrap_or_else(|| language.clone()),
        language,
        quality: config.audio.quality.unwrap_or_default(),
        num_speakers: config.num_speakers.max(1),
        speakers: config.speaker_id_map,
        model_path: model_path.to_path_buf(),
        config_path: config_path.to_path_buf(),
    })
}

/// What a file pair looked like when it was last read, and what came of it.
type Seen = HashMap<String, (Fingerprint, Option<Arc<Voice>>)>;

/// The voice directory and what is in it.
pub struct Library {
    settings: VoicesSection,
    dir: PathBuf,
    voices: RwLock<Vec<Arc<Voice>>>,
    seen: Mutex<Seen>,
}

impl Library {
    /// Opens the library and reads the directory once.
    pub fn open(dir: PathBuf, settings: VoicesSection) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let library = Self {
            settings,
            dir,
            voices: RwLock::new(Vec::new()),
            seen: Mutex::new(HashMap::new()),
        };
        library.refresh()?;
        Ok(library)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Reads the directory. Returns true if the set of voices changed.
    /// Hashing new voices takes a moment, so call it off the async runtime.
    pub fn refresh(&self) -> anyhow::Result<bool> {
        let mut seen = self.seen.lock().unwrap();
        let mut next = Seen::new();
        for entry in std::fs::read_dir(&self.dir)
            .with_context(|| format!("reading {}", self.dir.display()))?
            .flatten()
        {
            let model_path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = file_name.strip_suffix(".onnx") else {
                continue;
            };
            let config_path = self.dir.join(format!("{name}.onnx.json"));
            let (Ok(model), Ok(config)) = (std::fs::metadata(&model_path), std::fs::metadata(&config_path)) else {
                continue; // The second file may still be on its way.
            };
            let print = fingerprint(&model, &config);
            if let Some(known) = seen.get(name).filter(|(p, _)| *p == print) {
                next.insert(name.to_string(), known.clone());
                continue;
            }
            let voice = if is_valid_name(name) {
                load_voice(name, &model_path, &config_path)
            } else {
                Err(anyhow::anyhow!(
                    "the name may only contain letters, digits, '-', '_', '+' and '.'"
                ))
            };
            let voice = voice
                .inspect_err(|e| warn!(voice = %name, "ignoring a voice: {e:#}"))
                .ok()
                .map(Arc::new);
            next.insert(name.to_string(), (print, voice));
        }
        *seen = next;
        let mut voices: Vec<Arc<Voice>> = seen.values().filter_map(|(_, v)| v.clone()).collect();
        voices.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        let changed = {
            let mut current = self.voices.write().unwrap();
            let changed = !current.iter().map(|v| &v.spec).eq(voices.iter().map(|v| &v.spec));
            *current = voices;
            changed
        };
        if changed {
            info!(voices = self.voices.read().unwrap().len(), dir = %self.dir.display(), "voices loaded");
        }
        Ok(changed)
    }

    pub fn voices(&self) -> Vec<Arc<Voice>> {
        self.voices.read().unwrap().clone()
    }

    pub fn specs(&self) -> Vec<VoiceSpec> {
        self.voices.read().unwrap().iter().map(|v| v.spec.clone()).collect()
    }

    /// Finds a voice by name or alias, ignoring case.
    pub fn find(&self, name: &str) -> Option<Arc<Voice>> {
        let name = name.trim();
        let voices = self.voices.read().unwrap();
        let by_name = |name: &str| {
            voices
                .iter()
                .find(|v| v.spec.name == name)
                .or_else(|| voices.iter().find(|v| v.spec.name.eq_ignore_ascii_case(name)))
                .cloned()
        };
        by_name(name).or_else(|| {
            self.settings
                .aliases
                .iter()
                .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
                .and_then(|(_, target)| by_name(target))
        })
    }

    /// The voice for requests that name none: the configured one, else the first.
    pub fn default_voice(&self) -> Option<Arc<Voice>> {
        self.find(&self.settings.default)
            .or_else(|| self.voices.read().unwrap().first().cloned())
    }

    /// The voice all peers are measured with.
    pub fn benchmark_voice(&self) -> Option<VoiceSpec> {
        self.settings
            .benchmark
            .as_deref()
            .and_then(|name| self.find(name))
            .or_else(|| self.default_voice())
            .map(|v| v.spec.clone())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes a pretend voice. The server never looks inside the model.
    pub fn write_voice(dir: &Path, name: &str, config: &str) {
        std::fs::write(dir.join(format!("{name}.onnx")), format!("model of {name}")).unwrap();
        std::fs::write(dir.join(format!("{name}.onnx.json")), config).unwrap();
    }

    pub const CONFIG: &str = r#"{"audio":{"sample_rate":22050,"quality":"medium"},"num_speakers":1,
        "phoneme_type":"espeak","espeak":{"voice":"en-us"},"language":{"code":"en_US","name_english":"English"}}"#;

    /// A library in a temporary directory with the voices "tiny" and "other".
    pub fn test_library() -> (tempfile::TempDir, Arc<Library>) {
        let dir = tempfile::tempdir().unwrap();
        write_voice(dir.path(), "tiny", CONFIG);
        write_voice(dir.path(), "other", CONFIG);
        let settings = VoicesSection {
            default: "tiny".into(),
            aliases: [("alloy".to_string(), "other".to_string())].into(),
            ..VoicesSection::default()
        };
        let library = Library::open(dir.path().to_path_buf(), settings).unwrap();
        (dir, Arc::new(library))
    }

    #[test]
    fn finds_voices_aliases_and_defaults() {
        let (_dir, library) = test_library();
        assert_eq!(library.voices().len(), 2);
        assert_eq!(library.find("TINY").unwrap().spec.name, "tiny");
        assert_eq!(library.find("Alloy").unwrap().spec.name, "other");
        assert!(library.find("nope").is_none());
        assert_eq!(library.default_voice().unwrap().spec.name, "tiny");
        assert_eq!(library.benchmark_voice().unwrap().name, "tiny");
        assert_eq!(library.find("tiny").unwrap().language, "en_US");
    }

    #[test]
    fn notices_added_changed_and_removed_voices() {
        let (dir, library) = test_library();
        assert!(!library.refresh().unwrap());
        write_voice(dir.path(), "third", CONFIG);
        assert!(library.refresh().unwrap());
        let before = library.find("third").unwrap().spec.clone();
        std::fs::write(dir.path().join("third.onnx"), "a longer model than before").unwrap();
        assert!(library.refresh().unwrap());
        assert_ne!(library.find("third").unwrap().spec.model_sha256, before.model_sha256);
        std::fs::remove_file(dir.path().join("third.onnx")).unwrap();
        assert!(library.refresh().unwrap());
        assert!(library.find("third").is_none());
    }

    #[test]
    fn unusable_voices_are_ignored() {
        let (dir, library) = test_library();
        write_voice(dir.path(), "broken", "{}");
        write_voice(
            dir.path(),
            "ja_JP-test-medium",
            r#"{"audio":{"sample_rate":22050},"phoneme_type":"japanese"}"#,
        );
        write_voice(dir.path(), "with space", CONFIG);
        std::fs::write(dir.path().join("half.onnx"), "x").unwrap();
        assert!(!library.refresh().unwrap());
        assert_eq!(library.voices().len(), 2);
    }

    #[test]
    fn speakers_by_name_and_number() {
        let dir = tempfile::tempdir().unwrap();
        write_voice(
            dir.path(),
            "en_GB-many-medium",
            r#"{"audio":{"sample_rate":16000},"num_speakers":3,"speaker_id_map":{"p1":0,"p2":1,"7":2}}"#,
        );
        write_voice(dir.path(), "single", CONFIG);
        let library = Library::open(dir.path().to_path_buf(), VoicesSection::default()).unwrap();
        let many = library.find("en_GB-many-medium").unwrap();
        assert_eq!(many.language, "en_GB");
        assert_eq!(many.speaker("p2"), Ok(1));
        assert_eq!(many.speaker("7"), Ok(2));
        assert_eq!(many.speaker("0"), Ok(0));
        assert!(many.speaker("3").is_err());
        assert!(
            library
                .find("single")
                .unwrap()
                .speaker("1")
                .unwrap_err()
                .contains("only one speaker")
        );
    }
}
