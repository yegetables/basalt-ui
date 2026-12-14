//! Live hardware and telemetry probing for Basalt UI (CPU %, RAM, NVIDIA GPU utilization,
//! VRAM, temperature, and power draw).
//!
//! All probing runs on background threads so hardware queries never stall the GPUI UI thread.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;

use parking_lot::Mutex;

/// Maximum number of historical telemetry points kept for live sparklines.
pub const TELEMETRY_HISTORY_LEN: usize = 60;

/// Snapshot of one detected NVIDIA GPU with live telemetry.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuInfo {
    /// Zero-based CUDA / `nvidia-smi` device index.
    pub index: usize,
    /// Marketing name reported by the driver (e.g. `NVIDIA GeForce RTX 5090`).
    pub name: String,
    /// Total VRAM in MiB.
    pub total_vram_mib: u64,
    /// Used VRAM in MiB.
    pub used_vram_mib: u64,
    /// Free VRAM in MiB.
    pub free_vram_mib: u64,
    /// GPU compute utilization percentage (`0..=100`).
    pub util_gpu_pct: u32,
    /// GPU memory controller utilization percentage (`0..=100`).
    pub util_mem_pct: u32,
    /// GPU core temperature in Celsius.
    pub temp_c: u32,
    /// Current board power draw in Watts.
    pub power_w: f32,
    /// Driver version string (e.g. `580.12`).
    pub driver_version: String,
    /// CUDA compute capability if reported (e.g. `12.0` for Blackwell).
    pub compute_cap: Option<String>,
}

impl GpuInfo {
    /// Returns whether this GPU reports NVIDIA Blackwell compute capability (`12.x`).
    pub fn is_blackwell(&self) -> bool {
        self.compute_cap
            .as_deref()
            .is_some_and(|cap| cap.starts_with("12."))
    }

    /// Returns VRAM usage ratio in `0.0..=1.0`.
    pub fn vram_ratio(&self) -> f32 {
        if self.total_vram_mib == 0 {
            return 0.0;
        }
        (self.used_vram_mib as f32 / self.total_vram_mib as f32).clamp(0.0, 1.0)
    }
}

/// System hardware and live telemetry snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HardwareSnapshot {
    /// Total physical system RAM in MiB.
    pub total_ram_mib: u64,
    /// Available physical system RAM in MiB.
    pub available_ram_mib: u64,
    /// System-wide CPU utilization percentage (`0.0..=100.0`).
    pub cpu_usage_pct: f32,
    /// Logical CPU threads reported by the OS.
    pub cpu_threads: usize,
    /// Detected NVIDIA GPUs in `nvidia-smi` order.
    pub gpus: Vec<GpuInfo>,
}

impl HardwareSnapshot {
    /// Used physical system RAM in MiB.
    pub fn used_ram_mib(&self) -> u64 {
        self.total_ram_mib.saturating_sub(self.available_ram_mib)
    }

    /// System RAM usage ratio in `0.0..=1.0`.
    pub fn ram_ratio(&self) -> f32 {
        if self.total_ram_mib == 0 {
            return 0.0;
        }
        (self.used_ram_mib() as f32 / self.total_ram_mib as f32).clamp(0.0, 1.0)
    }
}

/// Rolling history of normalized `0.0..=1.0` series for live sparklines.
#[derive(Clone, Debug, Default)]
pub struct TelemetryHistory {
    /// Normalized VRAM usage (`0.0..=1.0`) for GPU 0.
    pub vram: VecDeque<f32>,
    /// Normalized GPU compute utilization (`0.0..=1.0`) for GPU 0.
    pub gpu_util: VecDeque<f32>,
    /// Normalized system RAM usage (`0.0..=1.0`).
    pub ram: VecDeque<f32>,
    /// Normalized CPU utilization (`0.0..=1.0`).
    pub cpu: VecDeque<f32>,
    /// Normalized GPU power draw (`0.0..=1.0`, relative to 450 W scale).
    pub gpu_power: VecDeque<f32>,
}

impl TelemetryHistory {
    /// Appends one [`HardwareSnapshot`] sample to every sparkline ring buffer.
    pub fn push(&mut self, snap: &HardwareSnapshot) {
        push_bounded(&mut self.ram, snap.ram_ratio());
        push_bounded(&mut self.cpu, (snap.cpu_usage_pct / 100.0).clamp(0.0, 1.0));

        if let Some(gpu) = snap.gpus.first() {
            push_bounded(&mut self.vram, gpu.vram_ratio());
            push_bounded(
                &mut self.gpu_util,
                (gpu.util_gpu_pct as f32 / 100.0).clamp(0.0, 1.0),
            );
            push_bounded(&mut self.gpu_power, (gpu.power_w / 450.0).clamp(0.0, 1.0));
        } else {
            push_bounded(&mut self.vram, 0.0);
            push_bounded(&mut self.gpu_util, 0.0);
            push_bounded(&mut self.gpu_power, 0.0);
        }
    }
}

fn push_bounded(buf: &mut VecDeque<f32>, value: f32) {
    if buf.len() >= TELEMETRY_HISTORY_LEN {
        buf.pop_front();
    }
    buf.push_back(value);
}

/// Probes local CPU %, RAM, and NVIDIA GPUs. Safe to call from any background thread.
pub fn probe_hardware() -> HardwareSnapshot {
    let (total_ram_mib, available_ram_mib) = query_system_ram_mib();
    let cpu_usage_pct = query_cpu_usage_pct();
    let cpu_threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let gpus = query_nvidia_gpus();

    HardwareSnapshot {
        total_ram_mib,
        available_ram_mib,
        cpu_usage_pct,
        cpu_threads,
        gpus,
    }
}

#[cfg(windows)]
fn query_system_ram_mib() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    const MIB: u64 = 1024 * 1024;

    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };

    // SAFETY: `status` is initialized with `dwLength` equal to `size_of::<MEMORYSTATUSEX>()`.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    if ok == 0 {
        return (0, 0);
    }
    (status.ullTotalPhys / MIB, status.ullAvailPhys / MIB)
}

#[cfg(not(windows))]
fn query_system_ram_mib() -> (u64, u64) {
    (0, 0)
}

#[cfg(windows)]
fn query_cpu_usage_pct() -> f32 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    static PREV: Mutex<Option<(u64, u64, u64)>> = Mutex::new(None);

    let filetime_to_u64 =
        |ft: FILETIME| (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);

    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };

    // SAFETY: All three out-pointers refer to valid stack `FILETIME` values.
    let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
    if ok == 0 {
        return 0.0;
    }

    let cur = (
        filetime_to_u64(idle),
        filetime_to_u64(kernel),
        filetime_to_u64(user),
    );
    let mut prev_guard = PREV.lock();
    let pct = if let Some(prev) = *prev_guard {
        let idle_delta = cur.0.saturating_sub(prev.0);
        let kernel_delta = cur.1.saturating_sub(prev.1);
        let user_delta = cur.2.saturating_sub(prev.2);
        let total = kernel_delta.saturating_add(user_delta);
        if total == 0 {
            0.0
        } else {
            let busy = total.saturating_sub(idle_delta);
            ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
        }
    } else {
        0.0
    };
    *prev_guard = Some(cur);
    drop(prev_guard);
    pct
}

#[cfg(not(windows))]
fn query_cpu_usage_pct() -> f32 {
    let _ = &Mutex::new(());
    0.0
}

fn nvidia_smi_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let candidate = PathBuf::from(sys_root)
                .join("System32")
                .join("nvidia-smi.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
        PathBuf::from("nvidia-smi.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("nvidia-smi")
    }
}

fn query_nvidia_gpus() -> Vec<GpuInfo> {
    let exe = nvidia_smi_path();
    let mut cmd = Command::new(&exe);
    cmd.args([
        "--query-gpu=index,name,memory.total,memory.used,memory.free,utilization.gpu,utilization.memory,temperature.gpu,power.draw,driver_version,compute_cap",
        "--format=csv,noheader,nounits",
    ]);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(output) = cmd.output() else {
        log::debug!("nvidia-smi unavailable at {}", exe.display());
        return Vec::new();
    };
    if !output.status.success() {
        log::debug!("nvidia-smi exited with {}", output.status);
        return Vec::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_nvidia_smi_csv(&stdout)
}

/// Parses CSV lines returned by `nvidia-smi --query-gpu=... --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(raw: &str) -> Vec<GpuInfo> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
            if parts.len() < 10 {
                return None;
            }
            let index = parts[0].parse::<usize>().ok()?;
            let name = parts[1].to_owned();
            let total_vram_mib = parts[2].parse::<f64>().ok().map(|v| v.round() as u64)?;
            let used_vram_mib = parts[3].parse::<f64>().ok().map(|v| v.round() as u64)?;
            let free_vram_mib = parts[4].parse::<f64>().ok().map(|v| v.round() as u64)?;
            let util_gpu_pct = parts[5].parse::<f64>().ok().map_or(0, |v| v.round() as u32);
            let util_mem_pct = parts[6].parse::<f64>().ok().map_or(0, |v| v.round() as u32);
            let temp_c = parts[7].parse::<f64>().ok().map_or(0, |v| v.round() as u32);
            let power_w = parts[8].parse::<f32>().unwrap_or(0.0);
            let driver_version = parts[9].to_owned();
            let compute_cap = parts
                .get(10)
                .copied()
                .filter(|cap| !cap.is_empty() && !cap.eq_ignore_ascii_case("N/A"))
                .map(str::to_owned);

            Some(GpuInfo {
                index,
                name,
                total_vram_mib,
                used_vram_mib,
                free_vram_mib,
                util_gpu_pct,
                util_mem_pct,
                temp_c,
                power_w,
                driver_version,
                compute_cap,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_blackwell_telemetry_csv() {
        let sample = "\
0, NVIDIA GeForce RTX 5080, 16303, 15360, 901, 3, 0, 38, 25.4, 580.12, 12.0
1, NVIDIA GeForce RTX 4090, 24564, 1200, 23364, 0, 0, 35, 18.0, 580.12, 8.9
";
        let gpus = parse_nvidia_smi_csv(sample);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].index, 0);
        assert_eq!(gpus[0].used_vram_mib, 15360);
        assert_eq!(gpus[0].util_gpu_pct, 3);
        assert_eq!(gpus[0].temp_c, 38);
        assert!((gpus[0].power_w - 25.4).abs() < 0.01);
        assert!(gpus[0].is_blackwell());
        assert!(!gpus[1].is_blackwell());
    }

    #[test]
    fn history_is_bounded_to_capacity() {
        let mut hist = TelemetryHistory::default();
        let snap = HardwareSnapshot {
            total_ram_mib: 32_768,
            available_ram_mib: 6_000,
            cpu_usage_pct: 24.0,
            cpu_threads: 16,
            gpus: Vec::new(),
        };
        for _ in 0..80 {
            hist.push(&snap);
        }
        assert_eq!(hist.ram.len(), TELEMETRY_HISTORY_LEN);
        assert_eq!(hist.cpu.len(), TELEMETRY_HISTORY_LEN);
    }
}
