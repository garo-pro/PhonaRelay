//! Hardware detection and the backend choices shown during setup.
//!
//! Piper is quick on ordinary CPUs, and a GPU only wins with large voices or a
//! weak CPU. No rule predicts that well, so the default is to measure: after
//! connecting, setup speaks a text with every backend and keeps the fastest.

use phonarelay_protocol::messages::{Backend, DeviceInfo, GpuInfo};

use crate::engine::EngineDevice;

/// Static facts about this machine (without GPUs).
pub fn host_info() -> (String, String, u32, u64) {
    let mut sys = sysinfo::System::new();
    sys.refresh_cpu_all();
    sys.refresh_memory();
    let cpu = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown CPU".into());
    let hostname = sysinfo::System::host_name().unwrap_or_else(|| "unknown".into());
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    (hostname, cpu, threads, sys.total_memory())
}

/// The description sent to the server.
pub fn device_info(devices: &[EngineDevice], backend: Backend) -> DeviceInfo {
    let (hostname, cpu_name, cpu_threads, memory_total) = host_info();
    let gpus: Vec<GpuInfo> = devices
        .iter()
        .map(|d| GpuInfo {
            name: d.name.clone(),
            integrated: d.integrated,
            memory_total: d.memory_total,
        })
        .collect();
    let accelerator = match backend {
        Backend::Cpu => cpu_name.clone(),
        Backend::DirectMl => best_gpu(devices).map_or_else(|| "GPU".into(), |d| d.name.clone()),
    };
    DeviceInfo {
        hostname,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        cpu_name,
        cpu_threads,
        memory_total,
        gpus,
        backend,
        accelerator,
    }
}

/// The GPU to use: a dedicated one before an integrated one, then by memory.
pub fn best_gpu(devices: &[EngineDevice]) -> Option<&EngineDevice> {
    devices.iter().max_by_key(|d| (!d.integrated, d.memory_total))
}

/// One choice in the setup. `backend` is `None` for "measure and decide".
#[derive(Debug, Clone, PartialEq)]
pub struct BackendOption {
    pub backend: Option<Backend>,
    /// Device that would do the work.
    pub device: String,
}

impl BackendOption {
    /// Text for the choice list, e.g. "DirectML (GPU): NVIDIA GeForce RTX 4070".
    pub fn label(&self) -> String {
        match self.backend {
            Some(backend) => format!("{}: {}", backend.display_name(), self.device),
            None => "Automatic: measure and use the fastest (recommended)".into(),
        }
    }
}

/// The backends that exist on this machine, the CPU first.
pub fn backends(devices: &[EngineDevice]) -> Vec<Backend> {
    let mut backends = vec![Backend::Cpu];
    if !devices.is_empty() {
        backends.push(Backend::DirectMl);
    }
    backends
}

/// Builds the choices for the setup. The first one is the recommendation.
pub fn backend_options(devices: &[EngineDevice]) -> Vec<BackendOption> {
    let (_, cpu_name, _, _) = host_info();
    let mut options = Vec::new();
    let backends = backends(devices);
    if backends.len() > 1 {
        options.push(BackendOption {
            backend: None,
            device: String::new(),
        });
    }
    options.extend(backends.into_iter().map(|backend| BackendOption {
        backend: Some(backend),
        device: match backend {
            Backend::Cpu => cpu_name.clone(),
            Backend::DirectMl => best_gpu(devices).map_or_else(String::new, |gpu| {
                format!("{}{}", gpu.name, if gpu.integrated { " (integrated)" } else { "" })
            }),
        },
    }));
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(index: u32, name: &str, integrated: bool, memory_gb: u64) -> EngineDevice {
        EngineDevice {
            index,
            name: name.into(),
            integrated,
            memory_total: memory_gb << 30,
        }
    }

    #[test]
    fn dedicated_gpu_is_preferred() {
        let devices = [
            gpu(0, "AMD Radeon(TM) Graphics", true, 16),
            gpu(1, "NVIDIA GeForce RTX 4070", false, 12),
            gpu(2, "Old card", false, 2),
        ];
        assert_eq!(best_gpu(&devices).unwrap().index, 1);
        assert_eq!(
            device_info(&devices, Backend::DirectMl).accelerator,
            "NVIDIA GeForce RTX 4070"
        );
        assert!(best_gpu(&[]).is_none());
    }

    #[test]
    fn options_start_with_the_recommendation() {
        let options = backend_options(&[gpu(0, "AMD Radeon(TM) Graphics", true, 16)]);
        assert_eq!(options[0].backend, None);
        assert_eq!(options[1].backend, Some(Backend::Cpu));
        assert_eq!(
            options[2].label(),
            "DirectML (GPU): AMD Radeon(TM) Graphics (integrated)"
        );
        // Without a GPU there is nothing to measure.
        let options = backend_options(&[]);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].backend, Some(Backend::Cpu));
    }
}
