//! Runtime binding of the native engine library (`pr_engine`).
//!
//! The library is loaded with `libloading` instead of being linked, so the client
//! starts and reports a clear error when native files are missing, and so a
//! broken GPU driver can only take down the worker process, never the client.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI32;

use anyhow::{Context, bail};
use libloading::{Library, Symbol};
use phonarelay_protocol::messages::Backend;
use phonarelay_protocol::speech::SpeechOptions;
use serde::{Deserialize, Serialize};

/// Must match PR_ENGINE_ABI_VERSION in engine/include/pr_engine.h.
use crate::split::SplitModel;
const ABI_VERSION: c_int = 2;

#[cfg(windows)]
const LIBRARY_NAME: &str = "pr_engine.dll";
#[cfg(target_os = "macos")]
const LIBRARY_NAME: &str = "libpr_engine.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const LIBRARY_NAME: &str = "libpr_engine.so";

/// Pronunciation data of espeak-ng, installed next to the library.
const ESPEAK_DATA: &str = "espeak-ng-data";

/// Lines on stderr that begin with this go to the client's log as warnings.
pub const WARNING: &str = "warning: ";

type AudioCallback = unsafe extern "C" fn(*mut c_void, *const i16, i64, i32, i32);

/// A GPU that DirectML can use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineDevice {
    pub index: u32,
    pub name: String,
    pub integrated: bool,
    pub memory_total: u64,
}

/// Mirrors `pr_speak_options`.
#[repr(C)]
struct RawOptions {
    speaker: i32,
    length_scale: f32,
    noise_scale: f32,
    noise_w_scale: f32,
    stream: i32,
}

/// The loaded engine library.
pub struct Engine {
    lib: Library,
    dir: PathBuf,
}

/// A loaded voice.
pub struct Voice<'a> {
    engine: &'a Engine,
    ptr: *mut c_void,
}

fn error_buffer() -> Vec<u8> {
    vec![0u8; 1024]
}

fn buffer_to_string(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn path_to_c(path: &Path) -> anyhow::Result<CString> {
    Ok(CString::new(path.to_string_lossy().as_bytes())?)
}

impl Engine {
    /// Loads the engine from `dir`.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(LIBRARY_NAME);
        for needed in [path.clone(), dir.join(ESPEAK_DATA)] {
            if !needed.exists() {
                bail!(
                    "the native engine is incomplete ({} is missing); reinstall the client",
                    needed.display()
                );
            }
        }
        #[cfg(windows)]
        set_dll_directory(dir);
        // SAFETY: loading our own library; its initializers have no preconditions.
        let lib = unsafe { Library::new(&path) }.with_context(|| format!("loading {}", path.display()))?;
        let engine = Self {
            lib,
            dir: dir.to_path_buf(),
        };
        let abi = unsafe { engine.symbol::<unsafe extern "C" fn() -> c_int>(b"pr_engine_abi_version\0")?() };
        if abi != ABI_VERSION {
            bail!("native engine ABI {abi} does not match the client (expected {ABI_VERSION}); reinstall the client");
        }
        Ok(engine)
    }

    unsafe fn symbol<T>(&self, name: &[u8]) -> anyhow::Result<Symbol<'_, T>> {
        // SAFETY: the caller states the correct signature for the symbol.
        unsafe { self.lib.get::<T>(name) }.with_context(|| {
            format!(
                "native engine lacks {}",
                String::from_utf8_lossy(&name[..name.len() - 1])
            )
        })
    }

    pub fn piper_version(&self) -> String {
        unsafe {
            match self.symbol::<unsafe extern "C" fn() -> *const c_char>(b"pr_engine_piper_version\0") {
                Ok(f) => CStr::from_ptr(f()).to_string_lossy().into_owned(),
                Err(_) => "unknown".into(),
            }
        }
    }

    /// The GPUs the engine can use.
    pub fn devices(&self) -> anyhow::Result<Vec<EngineDevice>> {
        let list =
            unsafe { self.symbol::<unsafe extern "C" fn(*mut c_char, c_int) -> c_int>(b"pr_engine_list_devices\0")? };
        let needed = unsafe { list(std::ptr::null_mut(), 0) };
        let mut buf = vec![0u8; usize::try_from(needed).unwrap_or(0) + 1];
        unsafe { list(buf.as_mut_ptr().cast(), buf.len() as c_int) };
        Ok(serde_json::from_str(&buffer_to_string(&buf))?)
    }

    /// Loads a voice. `device` only matters for GPU backends, `threads` (0 = automatic) for the CPU.
    pub fn load_voice(
        &self,
        model: &Path,
        config: &Path,
        backend: Backend,
        device: u32,
        threads: u32,
    ) -> anyhow::Result<Voice<'_>> {
        let halves = std::fs::read(model)
            .map_err(anyhow::Error::from)
            .and_then(|file| crate::split::split(&file))
            .inspect_err(|e| eprintln!("{WARNING}the voice's model stays in one piece, which is slower: {e:#}"))
            .ok();
        self.load_model(model, config, halves.as_ref(), backend, device, threads)
    }

    /// Loads a voice in two halves, or in one piece without them.
    fn load_model(
        &self,
        model: &Path,
        config: &Path,
        halves: Option<&SplitModel>,
        backend: Backend,
        device: u32,
        threads: u32,
    ) -> anyhow::Result<Voice<'_>> {
        type Load = unsafe extern "C" fn(
            *const c_char,
            *const c_char,
            *const c_char,
            *const u8,
            i64,
            *const u8,
            i64,
            *const c_char,
            c_int,
            c_int,
            *mut c_char,
            c_int,
        ) -> *mut c_void;
        let load = unsafe { self.symbol::<Load>(b"pr_engine_load_voice\0")? };
        let model_c = path_to_c(model)?;
        let config_c = path_to_c(config)?;
        let espeak_c = path_to_c(&self.dir.join(ESPEAK_DATA))?;
        let backend_c = CString::new(backend.as_str())?;
        let threads = if threads == 0 { default_threads() } else { threads };
        let part = |bytes: Option<&Vec<u8>>| bytes.map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len() as i64));
        let (encoder, encoder_len) = part(halves.map(|h| &h.encoder));
        let (decoder, decoder_len) = part(halves.map(|h| &h.decoder));
        let mut err = error_buffer();
        let ptr = unsafe {
            load(
                model_c.as_ptr(),
                config_c.as_ptr(),
                espeak_c.as_ptr(),
                encoder,
                encoder_len,
                decoder,
                decoder_len,
                backend_c.as_ptr(),
                device as c_int,
                threads as c_int,
                err.as_mut_ptr().cast(),
                err.len() as c_int,
            )
        };
        if ptr.is_null() {
            bail!("loading the voice failed: {}", buffer_to_string(&err));
        }
        Ok(Voice { engine: self, ptr })
    }
}

/// A piece of audio from the engine.
pub struct Piece<'a> {
    pub sample_rate: u32,
    pub pcm: &'a [i16],
    /// Whether a sentence begins with this piece.
    pub sentence_start: bool,
}

/// Collects audio from the C callback.
struct CallbackState<'f> {
    on_audio: &'f mut dyn FnMut(Piece<'_>),
}

unsafe extern "C" fn audio_trampoline(
    user: *mut c_void,
    samples: *const i16,
    count: i64,
    sample_rate: i32,
    sentence_start: i32,
) {
    // SAFETY: `user` is the CallbackState passed to pr_engine_speak, valid for the call.
    let state = unsafe { &mut *user.cast::<CallbackState<'_>>() };
    let (Ok(count), Ok(rate)) = (usize::try_from(count), u32::try_from(sample_rate)) else {
        return;
    };
    if samples.is_null() {
        return;
    }
    // SAFETY: the engine passes `count` valid samples for the duration of the callback.
    let pcm = unsafe { std::slice::from_raw_parts(samples, count) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (state.on_audio)(Piece {
            sample_rate: rate,
            pcm,
            sentence_start: sentence_start != 0,
        });
    }));
}

impl Voice<'_> {
    /// Speaks `text` and reports the audio piece by piece. With `stream` the first
    /// piece comes as early as possible.
    pub fn speak(
        &self,
        text: &str,
        options: &SpeechOptions,
        stream: bool,
        abort: &AtomicI32,
        on_audio: &mut dyn FnMut(Piece<'_>),
    ) -> anyhow::Result<()> {
        type Speak = unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *const RawOptions,
            Option<AudioCallback>,
            *mut c_void,
            *const AtomicI32,
            *mut c_char,
            c_int,
        ) -> c_int;
        let speak = unsafe { self.engine.symbol::<Speak>(b"pr_engine_speak\0")? };
        let text_c = CString::new(text.replace('\0', " "))?;
        let raw = RawOptions {
            speaker: options.speaker.and_then(|s| i32::try_from(s).ok()).unwrap_or(0),
            length_scale: options.length_scale.unwrap_or(1.0),
            noise_scale: options.noise_scale.unwrap_or(-1.0),
            noise_w_scale: options.noise_w_scale.unwrap_or(-1.0),
            stream: i32::from(stream),
        };
        let mut state = CallbackState { on_audio };
        let mut err = error_buffer();
        let rc = unsafe {
            speak(
                self.ptr,
                text_c.as_ptr(),
                &raw,
                Some(audio_trampoline),
                (&mut state as *mut CallbackState<'_>).cast(),
                abort as *const AtomicI32,
                err.as_mut_ptr().cast(),
                err.len() as c_int,
            )
        };
        if rc != 0 {
            bail!("{}", buffer_to_string(&err));
        }
        Ok(())
    }
}

impl Drop for Voice<'_> {
    fn drop(&mut self) {
        if let Ok(free) = unsafe {
            self.engine
                .symbol::<unsafe extern "C" fn(*mut c_void)>(b"pr_engine_free_voice\0")
        } {
            unsafe { free(self.ptr) };
        }
    }
}

/// Piper scales up to about eight threads; more rarely helps.
pub fn default_threads() -> u32 {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get() as u32)
        .clamp(1, 8)
}

/// Lets Windows find dependent DLLs (onnxruntime) next to the executable.
#[cfg(windows)]
fn set_dll_directory(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetDllDirectoryW(path: *const u16) -> i32;
    }
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe { SetDllDirectoryW(wide.as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compares voices in one piece with the same voices in two halves. Needs the engine
    /// in `$PR_ENGINE_DIR` and Piper voices in `$PR_VOICES_DIR`.
    #[test]
    #[ignore]
    fn split_voices_sound_the_same() {
        let dir = |name: &str| std::path::PathBuf::from(std::env::var(name).unwrap());
        let engine = Engine::load(&dir("PR_ENGINE_DIR")).unwrap();
        let backends: &[Backend] = if cfg!(windows) {
            &[Backend::Cpu, Backend::DirectMl]
        } else {
            &[Backend::Cpu]
        };
        let text = "Hello. This sentence is a good deal longer than the first one, so that it is made in several \
                    windows, one next to the other, and none of them may be heard. One. Two. Three. And the end.";
        for entry in std::fs::read_dir(dir("PR_VOICES_DIR")).unwrap() {
            let model = entry.unwrap().path();
            if model.extension().is_none_or(|e| e != "onnx") {
                continue;
            }
            let config = model.with_extension("onnx.json");
            let halves = crate::split::split(&std::fs::read(&model).unwrap()).unwrap();
            // Without noise, the same text always sounds the same.
            let options = SpeechOptions {
                speaker: Some(0),
                noise_scale: Some(0.0),
                noise_w_scale: Some(0.0),
                ..Default::default()
            };
            let speak = |voice: &Voice<'_>, stream: bool| {
                let (mut pcm, mut starts, mut pieces) = (Vec::new(), Vec::new(), 0);
                voice
                    .speak(text, &options, stream, &AtomicI32::new(0), &mut |piece| {
                        if piece.sentence_start {
                            starts.push(pcm.len());
                        }
                        pcm.extend_from_slice(piece.pcm);
                        pieces += 1;
                    })
                    .unwrap();
                (pcm, starts, pieces)
            };
            let whole = engine
                .load_model(&model, &config, None, Backend::Cpu, 0, 0)
                .map(|voice| speak(&voice, false))
                .unwrap();
            for &backend in backends {
                for threads in [1, 0] {
                    let voice = engine
                        .load_model(&model, &config, Some(&halves), backend, 0, threads)
                        .unwrap();
                    for stream in [false, true] {
                        let split = speak(&voice, stream);
                        assert_eq!(
                            (split.0.len(), &split.1),
                            (whole.0.len(), &whole.1),
                            "{}",
                            model.display()
                        );
                        let difference = split.0.iter().zip(&whole.0).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                        println!(
                            "{} {backend} threads {threads} stream {stream}: {} pieces, {} sentences, difference {difference} of 32767",
                            model.file_stem().unwrap().display(),
                            split.2,
                            split.1.len(),
                        );
                        assert!(difference <= 40, "{difference}");
                    }
                    let stopped = voice.speak(text, &options, true, &AtomicI32::new(1), &mut |_| ());
                    assert!(stopped.is_err());
                }
            }
        }
    }
}
