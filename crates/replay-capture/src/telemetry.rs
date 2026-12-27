use std::mem::size_of;
use std::time::Instant;

use replay_core::{QpcTimestamp, qpc_ticks_to_hns};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS,
};

use crate::wgc::CaptureError;

/// Point-in-time process resource utilization matching `bench-report.md` frontmatter fields.
#[derive(Clone, Copy, Debug)]
pub struct ResourceSnapshot {
    pub cpu_pct: f64,
    pub ram_mb: f64,
    pub vram_mb: f64,
    pub disk_write_bps: f64,
}

/// Read the system monotonic QPC clock in 100-nanosecond (HNS) units.
pub fn query_qpc_timestamp() -> Result<QpcTimestamp, CaptureError> {
    let mut freq = 0_i64;
    let mut ticks = 0_i64;
    // SAFETY: `QueryPerformanceFrequency` and `QueryPerformanceCounter` write to valid stack `i64`s.
    unsafe {
        QueryPerformanceFrequency(&mut freq).map_err(|source| CaptureError::Win32 {
            context: "QueryPerformanceFrequency",
            source,
        })?;
        QueryPerformanceCounter(&mut ticks).map_err(|source| CaptureError::Win32 {
            context: "QueryPerformanceCounter",
            source,
        })?;
    }
    qpc_ticks_to_hns(ticks, freq).ok_or(CaptureError::InvalidQpcClock)
}

/// Samples process CPU %, Private Working Set / Private Commit RAM MB, and local DXGI VRAM MB.
pub struct ProcessTelemetry {
    logical_cpus: f64,
    start_wall: Instant,
    start_cpu_hns: u64,
    prev_wall: Instant,
    prev_cpu_hns: u64,
    start_write_bytes: u64,
    peak_ram_mb: f64,
    peak_vram_mb: f64,
}

impl ProcessTelemetry {
    /// Anchor baseline process CPU time, logical CPU count, and I/O write byte counter.
    pub fn start() -> Result<Self, CaptureError> {
        let mut sys_info = SYSTEM_INFO::default();
        // SAFETY: `GetSystemInfo` writes into a valid stack `SYSTEM_INFO`.
        unsafe {
            GetSystemInfo(&mut sys_info);
        }
        let logical_cpus = f64::from(sys_info.dwNumberOfProcessors.max(1));
        let start_cpu_hns = read_process_cpu_hns()?;
        let start_write_bytes = read_process_write_bytes().unwrap_or(0);
        let now = Instant::now();
        Ok(Self {
            logical_cpus,
            start_wall: now,
            start_cpu_hns,
            prev_wall: now,
            prev_cpu_hns: start_cpu_hns,
            start_write_bytes,
            peak_ram_mb: 0.0,
            peak_vram_mb: 0.0,
        })
    }

    /// Take a live sample using a rolling CPU delta (true real-time CPU % matching Task Manager)
    /// and update running RAM/VRAM peaks.
    pub fn sample(
        &mut self,
        adapter3: Option<&IDXGIAdapter3>,
    ) -> Result<ResourceSnapshot, CaptureError> {
        let now = Instant::now();
        let cur_cpu_hns = read_process_cpu_hns()?;
        let dt_secs = now.saturating_duration_since(self.prev_wall).as_secs_f64();
        let cpu_pct = if dt_secs >= 0.05 {
            let delta_cpu_secs =
                cur_cpu_hns.saturating_sub(self.prev_cpu_hns) as f64 / 10_000_000.0;
            self.prev_wall = now;
            self.prev_cpu_hns = cur_cpu_hns;
            (delta_cpu_secs / (dt_secs * self.logical_cpus)) * 100.0
        } else {
            let total_elapsed = self.start_wall.elapsed().as_secs_f64().max(0.001);
            let total_cpu_secs =
                cur_cpu_hns.saturating_sub(self.start_cpu_hns) as f64 / 10_000_000.0;
            (total_cpu_secs / (total_elapsed * self.logical_cpus)) * 100.0
        };

        let total_elapsed = self.start_wall.elapsed().as_secs_f64().max(0.001);
        let ram_mb = read_process_ram_mb()?;
        let vram_mb = adapter3.map(read_local_vram_mb).unwrap_or(0.0);
        let write_bytes = read_process_write_bytes().unwrap_or(self.start_write_bytes);
        let disk_write_bps =
            write_bytes.saturating_sub(self.start_write_bytes) as f64 / total_elapsed;

        self.peak_ram_mb = self.peak_ram_mb.max(ram_mb);
        self.peak_vram_mb = self.peak_vram_mb.max(vram_mb);

        Ok(ResourceSnapshot {
            cpu_pct,
            ram_mb,
            vram_mb,
            disk_write_bps,
        })
    }

    /// Return average CPU % across the whole run paired with peak observed RAM/VRAM and disk write B/s.
    pub fn finalize(
        &mut self,
        adapter3: Option<&IDXGIAdapter3>,
    ) -> Result<ResourceSnapshot, CaptureError> {
        let latest = self.sample(adapter3)?;
        let total_elapsed = self.start_wall.elapsed().as_secs_f64().max(0.001);
        let cur_cpu_hns = read_process_cpu_hns()?;
        let total_cpu_secs = cur_cpu_hns.saturating_sub(self.start_cpu_hns) as f64 / 10_000_000.0;
        let avg_cpu_pct = (total_cpu_secs / (total_elapsed * self.logical_cpus)) * 100.0;
        Ok(ResourceSnapshot {
            cpu_pct: avg_cpu_pct,
            ram_mb: self.peak_ram_mb,
            vram_mb: self.peak_vram_mb,
            disk_write_bps: latest.disk_write_bps,
        })
    }
}

fn read_process_write_bytes() -> Result<u64, CaptureError> {
    let mut io = IO_COUNTERS::default();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle; `io` is a stack struct.
    unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) }.map_err(|source| {
        CaptureError::Win32 {
            context: "GetProcessIoCounters",
            source,
        }
    })?;
    Ok(io.WriteTransferCount)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn read_process_cpu_hns() -> Result<u64, CaptureError> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the calling process;
    // all four `FILETIME` pointers reference valid stack variables.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .map_err(|source| CaptureError::Win32 {
        context: "GetProcessTimes",
        source,
    })?;
    Ok(filetime_to_u64(kernel) + filetime_to_u64(user))
}

fn read_process_ram_mb() -> Result<f64, CaptureError> {
    // Prefer `PROCESS_MEMORY_COUNTERS_EX2::PrivateWorkingSetSize` (Windows 10/11 Task Manager's
    // exact "Memory (active private working set)" metric) rather than virtual `PrivateUsage` commit.
    let mut ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };
    // SAFETY: Passing `PROCESS_MEMORY_COUNTERS_EX2` with `cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>()`
    // is the documented Win32 ABI for querying `PrivateWorkingSetSize`.
    let ok_ex2 = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut ex2 as *mut PROCESS_MEMORY_COUNTERS_EX2).cast::<PROCESS_MEMORY_COUNTERS>(),
            ex2.cb,
        )
    }
    .is_ok();
    if ok_ex2 && ex2.PrivateWorkingSetSize > 0 {
        return Ok(ex2.PrivateWorkingSetSize as f64 / (1024.0 * 1024.0));
    }

    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: Fallback to `PROCESS_MEMORY_COUNTERS_EX` on older Windows 10 builds.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    }
    .map_err(|source| CaptureError::Win32 {
        context: "GetProcessMemoryInfo",
        source,
    })?;
    let bytes = counters.WorkingSetSize.min(counters.PrivateUsage);
    Ok(bytes as f64 / (1024.0 * 1024.0))
}

fn read_local_vram_mb(adapter3: &IDXGIAdapter3) -> f64 {
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: `adapter3` is a valid COM interface; `info` is a stack struct.
    if unsafe { adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }
        .is_ok()
    {
        info.CurrentUsage as f64 / (1024.0 * 1024.0)
    } else {
        0.0
    }
}
