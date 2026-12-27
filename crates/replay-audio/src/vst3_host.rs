//! Out-of-process crash-isolated VST3 plugin host & worker protocol (`P3-06`).
//!
//! - **Zero cost when disabled**: spawns `0` worker processes, allocates `0` buffers, and loads
//!   `0` third-party `.vst3` DLLs until at least one slot is enabled in [`Vst3RackConfig`].
//! - **Non-blocking RT audio thread**: worker spawn and `OP_LOAD_SLOT` run exclusively on a
//!   background control thread (`vst3-ctl`) while `wasapi-mixer` passes dry audio through during
//!   `Vst3SlotState::Loading` and swaps the ready handle in lock-free via `try_recv()`.
//! - **Zero per-block allocations & strict 6 ms channel budget**: reuses pre-allocated binary IPC
//!   buffers (`read_msg_into` + recycled pipe buffers) and batches all active slots + pending
//!   parameter updates per channel into one `OP_PROCESS_CHANNEL` round-trip (`<= 6 ms` deadline).
//! - **Orphan prevention**: attaches every `--vst3-worker` and `--vst3-scan-worker` child process
//!   to a Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so daemon crashes or Task
//!   Manager termination immediately clean up child workers and release third-party `.vst3` locks.

use std::collections::BTreeMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_core::{
    MAX_VST3_SLOTS, MixerChannelId, Vst3ParamDescriptor, Vst3PluginInfo, Vst3RackConfig,
    Vst3SlotConfig, Vst3SlotRuntimeStatus, Vst3SlotState,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

use crate::vst3_abi::{LoadedVst3Plugin, discover_vst3_bundles, probe_vst3_binary};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const OP_PING: u8 = 1;
const OP_LOAD_SLOT: u8 = 2;
const OP_UNLOAD_SLOT: u8 = 3;
const OP_SHUTDOWN: u8 = 6;
const OP_PROCESS_CHANNEL: u8 = 7;

const RESP_OK: u8 = 0x80;
const RESP_ERR: u8 = 0x81;
const RESP_CHANNEL_AUDIO: u8 = 0x83;
const RESP_SLOT_ERR: u8 = 0x84;

const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Hard ceiling on JSON stdout bytes read from `--vst3-scan-worker` (2 MiB), preventing a
/// misbehaving plugin or worker from exhausting host RAM before `SCAN_DEADLINE`.
const MAX_SCAN_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum audio frames accepted in any single worker IPC audio block (4096 frames ≈ 85 ms @ 48 kHz),
/// preventing untrusted payload amplification or unbounded scratch growth.
const MAX_IPC_BLOCK_FRAMES: usize = 4096;
/// Maximum batched parameter changes allowed in a single `OP_PROCESS_CHANNEL` message.
const MAX_IPC_CHANNEL_PARAMS: usize = 256;
const SCRATCH_INIT_BYTES: usize = 8 * 1024;
const LOAD_DEADLINE: Duration = Duration::from_millis(3_000);
/// Combined real-time deadline for processing all active VST3 slots on a channel in one batch.
const CHANNEL_PROCESS_DEADLINE: Duration = Duration::from_millis(6);
const SCAN_DEADLINE: Duration = Duration::from_secs(8);

// ── Windows Job Object Orphan Prevention ────────────────────────────────────────────────────

struct KillOnCloseJob(HANDLE);

// SAFETY: Win32 kernel Job Object handles are process-wide and safe to transfer between threads.
unsafe impl Send for KillOnCloseJob {}

impl KillOnCloseJob {
    /// Create an anonymous Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and bind
    /// `proc_handle` to it. Fails closed with an explicit Win32 error if creation, limit
    /// configuration, or assignment fails.
    fn create_and_assign_handle(proc_handle: HANDLE) -> Result<Self, String> {
        // SAFETY: Creates an anonymous kernel job object and sets kill-on-close extended limit.
        let job = unsafe { CreateJobObjectW(None, None) }
            .map_err(|e| format!("CreateJobObjectW failed: {e}"))?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!(
                "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {e}"
            ));
        }
        if let Err(e) = unsafe { AssignProcessToJobObject(job, proc_handle) } {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!("AssignProcessToJobObject failed: {e}"));
        }
        Ok(Self(job))
    }

    /// Create an anonymous Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and bind `child`
    /// to it so OS termination of the parent immediately terminates the worker child process.
    fn create_and_assign(child: &Child) -> Result<Self, String> {
        Self::create_and_assign_handle(HANDLE(child.as_raw_handle()))
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        // SAFETY: Closes owned Job Object handle, automatically killing any assigned child processes.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// ── Wire Protocol Structures & Zero-Alloc Binary Framing ────────────────────────────────────

#[derive(Deserialize, Serialize)]
struct LoadSlotReq {
    slot: usize,
    binary_path: PathBuf,
    class_id_hex: String,
    params: Vec<(u32, f64)>,
    max_block_frames: usize,
}

#[derive(Deserialize, Serialize)]
struct LoadSlotResp {
    latency_samples: u32,
    params: Vec<Vst3ParamDescriptor>,
}

/// Optional built-in deterministic test modes for verifying real child-process IPC, gain
/// processing, crash isolation, and hang-watchdog timeout without external `.vst3` files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vst3WorkerSelfTestMode {
    /// Normal production mode: load real Steinberg `.vst3` DLLs.
    Production,
    /// Deterministic test plugin: scales stereo PCM by `param_0` (default `0.5`) in the child process.
    GainTest,
    /// Deterministic crash test: aborts the child process on the first audio block.
    CrashOnProcess,
    /// Deterministic hang test: sleeps indefinitely on the first audio block to prove timeout isolation.
    HangOnProcess,
}

impl Vst3WorkerSelfTestMode {
    #[must_use]
    pub fn parse_arg(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gain" => Self::GainTest,
            "crash" => Self::CrashOnProcess,
            "hang" => Self::HangOnProcess,
            _ => Self::Production,
        }
    }

    #[must_use]
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Production => "prod",
            Self::GainTest => "gain",
            Self::CrashOnProcess => "crash",
            Self::HangOnProcess => "hang",
        }
    }
}

fn write_msg(w: &mut impl Write, op: u8, payload: &[u8]) -> io::Result<()> {
    let total = 1_u32 + payload.len() as u32;
    w.write_all(&total.to_le_bytes())?;
    w.write_all(&[op])?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

/// Read one binary IPC frame directly into caller-owned `payload` without reallocating when
/// capacity is already sufficient (`0` heap allocations per 10 ms steady-state audio block).
fn read_msg_into(r: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<u8> {
    let mut len_buf = [0_u8; 4];
    r.read_exact(&mut len_buf)?;
    let total = u32::from_le_bytes(len_buf) as usize;
    if total == 0 || total > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid vst3 worker frame length {total}"),
        ));
    }
    let mut op_buf = [0_u8; 1];
    r.read_exact(&mut op_buf)?;
    let body_len = total - 1;
    payload.resize(body_len, 0);
    if body_len > 0 {
        r.read_exact(payload)?;
    }
    Ok(op_buf[0])
}

// ── Worker Process Entry Points (`wisp --vst3-worker` & `wisp --vst3-scan-worker`) ──────────

/// Run the isolated child-process VST3 scanner reading bundle paths from `extra_dirs` + standard
/// Windows VST3 directories and writing a JSON `Vec<Vst3PluginInfo>` to stdout.
pub fn run_vst3_scan_worker_stdio(extra_dirs: &[PathBuf]) -> i32 {
    let bundles = discover_vst3_bundles(extra_dirs);
    let mut plugins = Vec::new();
    for (bundle, binary) in bundles {
        if let Ok(found) = probe_vst3_binary(&bundle, &binary) {
            plugins.extend(found);
        }
    }
    if let Ok(json) = serde_json::to_string(&plugins) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(json.as_bytes());
        let _ = out.flush();
    }
    0
}

struct ParsedProcessChannel<'a> {
    slot_count: usize,
    batch_slots: [(usize, u8); MAX_VST3_SLOTS],
    param_bytes: &'a [u8],
    param_count: usize,
    n_frames: usize,
    pcm_bytes: &'a [u8],
}

fn parse_process_channel_frame<'a>(
    payload: &'a [u8],
    max_frames: usize,
) -> Result<ParsedProcessChannel<'a>, &'static str> {
    let mut pos = 0_usize;
    if payload.is_empty() {
        return Err("empty channel batch");
    }
    let raw_slot_count = payload[pos] as usize;
    if raw_slot_count == 0 || raw_slot_count > MAX_VST3_SLOTS {
        return Err("channel slot count out of bounds");
    }
    let slot_count = raw_slot_count;
    pos += 1;
    let slots_end = pos
        .checked_add(slot_count * 5)
        .and_then(|v| v.checked_add(2))
        .ok_or("channel header overflow")?;
    if slots_end > payload.len() {
        return Err("truncated channel slots");
    }
    let mut batch_slots = [(0_usize, 100_u8); MAX_VST3_SLOTS];
    for entry in batch_slots.iter_mut().take(slot_count) {
        let s_idx = u32::from_le_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        let wet = payload[pos + 4].min(100);
        *entry = (s_idx, wet);
        pos += 5;
    }
    let param_count = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
    if param_count > MAX_IPC_CHANNEL_PARAMS {
        return Err("channel param count out of bounds");
    }
    pos += 2;
    let params_byte_len = param_count
        .checked_mul(16)
        .ok_or("channel param byte length overflow")?;
    let params_end = pos
        .checked_add(params_byte_len)
        .ok_or("channel param offset overflow")?;
    let frame_hdr_end = params_end
        .checked_add(4)
        .ok_or("channel frame header overflow")?;
    if frame_hdr_end > payload.len() {
        return Err("truncated channel params");
    }
    let param_bytes = &payload[pos..params_end];
    pos = params_end;
    let n_frames = u32::from_le_bytes([
        payload[pos],
        payload[pos + 1],
        payload[pos + 2],
        payload[pos + 3],
    ]) as usize;
    pos += 4;
    if n_frames == 0 || n_frames > max_frames {
        return Err("channel frame count out of bounds");
    }
    let expected_pcm_bytes = n_frames
        .checked_mul(8)
        .ok_or("channel pcm byte length overflow")?;
    let pcm_bytes = &payload[pos..];
    if pcm_bytes.len() != expected_pcm_bytes {
        return Err("channel pcm byte mismatch");
    }
    Ok(ParsedProcessChannel {
        slot_count,
        batch_slots,
        param_bytes,
        param_count,
        n_frames,
        pcm_bytes,
    })
}

enum WorkerSlotInstance {
    Real(Box<LoadedVst3Plugin>),
    SelfTestGain { gain: f32, max_block_frames: usize },
    SelfTestCrash { max_block_frames: usize },
    SelfTestHang { max_block_frames: usize },
}

impl WorkerSlotInstance {
    fn max_block_frames(&self) -> usize {
        match self {
            Self::Real(plugin) => plugin.max_block_frames(),
            Self::SelfTestGain {
                max_block_frames, ..
            }
            | Self::SelfTestCrash { max_block_frames }
            | Self::SelfTestHang { max_block_frames } => *max_block_frames,
        }
    }

    fn set_param(&mut self, param_id: u32, value: f64) {
        match self {
            Self::Real(plugin) => plugin.set_param(param_id, value),
            Self::SelfTestGain { gain, .. } if param_id == 0 => {
                *gain = (value as f32).clamp(0.0, 1.0);
            }
            _ => {}
        }
    }

    fn process(&mut self, frames: &mut [[f32; 2]], wet_pct: u8) -> Result<(), String> {
        if frames.len() > self.max_block_frames() {
            return Err(format!(
                "frame count {} exceeds slot max_block_frames {}",
                frames.len(),
                self.max_block_frames()
            ));
        }
        match self {
            Self::Real(plugin) => plugin.process_stereo_f32(frames, wet_pct),
            Self::SelfTestGain { gain, .. } => {
                let wet = f32::from(wet_pct) / 100.0;
                let dry = 1.0 - wet;
                let g = *gain;
                for s in frames.iter_mut() {
                    s[0] = (s[0] * dry + (s[0] * g) * wet).clamp(-1.0, 1.0);
                    s[1] = (s[1] * dry + (s[1] * g) * wet).clamp(-1.0, 1.0);
                }
                Ok(())
            }
            Self::SelfTestCrash { .. } => {
                std::process::exit(139);
            }
            Self::SelfTestHang { .. } => {
                thread::sleep(Duration::from_secs(30));
                Ok(())
            }
        }
    }
}

/// Run the isolated `wisp --vst3-worker` child process loop over binary `stdin`/`stdout` with
/// zero per-block heap allocations on the steady-state audio path.
pub fn run_vst3_worker_stdio(mode: Vst3WorkerSelfTestMode) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    let mut slots: BTreeMap<usize, WorkerSlotInstance> = BTreeMap::new();
    let mut req_scratch: Vec<u8> = Vec::with_capacity(SCRATCH_INIT_BYTES);
    let mut audio_scratch: Vec<[f32; 2]> = Vec::with_capacity(512);
    let mut resp_scratch: Vec<u8> = Vec::with_capacity(SCRATCH_INIT_BYTES);
    let mut slot_timings: [(u32, u32); MAX_VST3_SLOTS] = [(0, 0); MAX_VST3_SLOTS];

    while let Ok(op) = read_msg_into(&mut reader, &mut req_scratch) {
        let payload = req_scratch.as_slice();
        match op {
            OP_PING => {
                if write_msg(&mut writer, RESP_OK, b"pong").is_err() {
                    break;
                }
            }
            OP_LOAD_SLOT => {
                let req: LoadSlotReq = match serde_json::from_slice(payload) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = write_msg(
                            &mut writer,
                            RESP_ERR,
                            format!("bad load req: {e}").as_bytes(),
                        );
                        continue;
                    }
                };
                if req.max_block_frames > MAX_IPC_BLOCK_FRAMES {
                    let _ = write_msg(
                        &mut writer,
                        RESP_ERR,
                        format!(
                            "max_block_frames {} exceeds limit {MAX_IPC_BLOCK_FRAMES}",
                            req.max_block_frames
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                let block_limit = req.max_block_frames.max(480);
                let load_res: Result<LoadSlotResp, String> = match mode {
                    Vst3WorkerSelfTestMode::Production => {
                        LoadedVst3Plugin::load(&req.binary_path, &req.class_id_hex, block_limit)
                            .map(|mut plugin| {
                                for &(id, val) in &req.params {
                                    plugin.set_param(id, val);
                                }
                                let resp = LoadSlotResp {
                                    latency_samples: plugin.latency_samples(),
                                    params: plugin.params().to_vec(),
                                };
                                slots.insert(req.slot, WorkerSlotInstance::Real(Box::new(plugin)));
                                resp
                            })
                    }
                    Vst3WorkerSelfTestMode::GainTest => {
                        let init_gain = req
                            .params
                            .iter()
                            .find(|(id, _)| *id == 0)
                            .map_or(0.5_f32, |(_, v)| (*v as f32).clamp(0.0, 1.0));
                        slots.insert(
                            req.slot,
                            WorkerSlotInstance::SelfTestGain {
                                gain: init_gain,
                                max_block_frames: block_limit,
                            },
                        );
                        Ok(LoadSlotResp {
                            latency_samples: 0,
                            params: vec![Vst3ParamDescriptor {
                                id: 0,
                                title: "Output Gain".into(),
                                units: "%".into(),
                                default_normalized: 0.5,
                                current_normalized: f64::from(init_gain),
                                step_count: 0,
                            }],
                        })
                    }
                    Vst3WorkerSelfTestMode::CrashOnProcess
                    | Vst3WorkerSelfTestMode::HangOnProcess => {
                        let inst = if matches!(mode, Vst3WorkerSelfTestMode::CrashOnProcess) {
                            WorkerSlotInstance::SelfTestCrash {
                                max_block_frames: block_limit,
                            }
                        } else {
                            WorkerSlotInstance::SelfTestHang {
                                max_block_frames: block_limit,
                            }
                        };
                        slots.insert(req.slot, inst);
                        Ok(LoadSlotResp {
                            latency_samples: 0,
                            params: Vec::new(),
                        })
                    }
                };
                match load_res.and_then(|resp| {
                    serde_json::to_vec(&resp)
                        .map_err(|err| format!("failed to serialize LoadSlotResp: {err}"))
                }) {
                    Ok(body) => {
                        if write_msg(&mut writer, RESP_OK, &body).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = write_msg(&mut writer, RESP_ERR, err.as_bytes());
                    }
                }
            }
            OP_UNLOAD_SLOT => {
                if payload.len() >= 4 {
                    let slot = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                        as usize;
                    slots.remove(&slot);
                }
                let _ = write_msg(&mut writer, RESP_OK, &[]);
            }
            OP_PROCESS_CHANNEL => {
                let parsed = match parse_process_channel_frame(payload, MAX_IPC_BLOCK_FRAMES) {
                    Ok(p) => p,
                    Err(reason) => {
                        let _ = write_msg(&mut writer, RESP_ERR, reason.as_bytes());
                        continue;
                    }
                };
                let slot_count = parsed.slot_count;
                let batch_slots = parsed.batch_slots;
                // Validate frame count against every loaded slot's negotiated block size BEFORE
                // decoding PCM or resizing `audio_scratch`.
                if let Some((bad_slot, max_f)) =
                    batch_slots.iter().take(slot_count).find_map(|&(s_idx, _)| {
                        let max_f = slots.get(&s_idx)?.max_block_frames();
                        (parsed.n_frames > max_f).then_some((s_idx, max_f))
                    })
                {
                    let msg = format!(
                        "channel frame count {} exceeds slot {bad_slot} max_block_frames {max_f}",
                        parsed.n_frames
                    );
                    resp_scratch.clear();
                    resp_scratch.extend_from_slice(&(bad_slot as u32).to_le_bytes());
                    resp_scratch.extend_from_slice(msg.as_bytes());
                    let _ = write_msg(&mut writer, RESP_SLOT_ERR, &resp_scratch);
                    continue;
                }
                for chunk in parsed
                    .param_bytes
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .take(parsed.param_count)
                {
                    let s_idx =
                        u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
                    let pid = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                    let val = f64::from_le_bytes([
                        chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                        chunk[15],
                    ]);
                    if let Some(inst) = slots.get_mut(&s_idx) {
                        inst.set_param(pid, val);
                    }
                }
                audio_scratch.clear();
                for chunk in parsed.pcm_bytes.as_chunks::<8>().0 {
                    audio_scratch.push([
                        f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                        f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                    ]);
                }

                let mut failed_slot: Option<(usize, String)> = None;
                for (i, &(s_idx, wet_pct)) in batch_slots.iter().take(slot_count).enumerate() {
                    let t0 = Instant::now();
                    let res = match slots.get_mut(&s_idx) {
                        Some(inst) => inst.process(&mut audio_scratch, wet_pct),
                        None => Err(format!("slot {s_idx} not loaded")),
                    };
                    match res {
                        Ok(()) => {
                            let proc_us = t0.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                            slot_timings[i] = (s_idx as u32, proc_us);
                        }
                        Err(err) => {
                            failed_slot = Some((s_idx, err));
                            break;
                        }
                    }
                }

                if let Some((s_idx, err)) = failed_slot {
                    resp_scratch.clear();
                    resp_scratch.extend_from_slice(&(s_idx as u32).to_le_bytes());
                    resp_scratch.extend_from_slice(err.as_bytes());
                    let _ = write_msg(&mut writer, RESP_SLOT_ERR, &resp_scratch);
                } else {
                    resp_scratch.clear();
                    resp_scratch.push(slot_count as u8);
                    for &(s_idx, proc_us) in slot_timings.iter().take(slot_count) {
                        resp_scratch.extend_from_slice(&s_idx.to_le_bytes());
                        resp_scratch.extend_from_slice(&proc_us.to_le_bytes());
                    }
                    for &[l, r] in &audio_scratch {
                        resp_scratch.extend_from_slice(&l.to_le_bytes());
                        resp_scratch.extend_from_slice(&r.to_le_bytes());
                    }
                    if write_msg(&mut writer, RESP_CHANNEL_AUDIO, &resp_scratch).is_err() {
                        break;
                    }
                }
            }
            OP_SHUTDOWN => {
                let _ = write_msg(&mut writer, RESP_OK, &[]);
                break;
            }
            _ => {
                let _ = write_msg(&mut writer, RESP_ERR, b"unknown op");
            }
        }
    }
    slots.clear();
    0
}

// ── Out-of-Process Scanner Helper (Callable Safely From UI / CLI) ───────────────────────────

/// Read at most `max_bytes` from `r`. If the stream produces more than `max_bytes`, stops
/// reading immediately on byte `max_bytes + 1` and returns an explicit overflow error.
fn read_bounded_bytes(mut r: impl Read, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    r.by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading VST3 scan output: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "VST3 scan output exceeded maximum allowed size ({max_bytes} bytes)"
        ));
    }
    Ok(buf)
}

fn run_bounded_scan_command(
    cmd: &mut Command,
    max_bytes: usize,
    deadline: Duration,
) -> Result<Vec<u8>, String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn VST3 scan worker: {e}"))?;
    let _job = match KillOnCloseJob::create_and_assign(&child) {
        Ok(job) => job,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "VST3 scan worker Job Object isolation failed (fail-closed): {err}"
            ));
        }
    };
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("VST3 scan worker stdout unavailable".to_string());
        }
    };

    let (tx, rx) = mpsc::channel();
    let reader_join = thread::Builder::new()
        .name("vst3-scan-read".into())
        .spawn(move || {
            let res = read_bounded_bytes(stdout, max_bytes);
            let _ = tx.send(res);
        })
        .map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            format!("failed to spawn VST3 scan reader thread: {e}")
        })?;

    match rx.recv_timeout(deadline) {
        Ok(Ok(bytes)) => {
            let status = child.wait();
            drop(_job);
            let _ = reader_join.join();
            if let Ok(st) = status
                && !st.success()
                && bytes.is_empty()
            {
                return Err(format!("VST3 plugin scan worker exited with status {st}"));
            }
            Ok(bytes)
        }
        Ok(Err(err)) => {
            let _ = child.kill();
            drop(_job);
            let _ = child.wait();
            let _ = reader_join.join();
            Err(err)
        }
        Err(_) => {
            let _ = child.kill();
            drop(_job);
            let _ = child.wait();
            let _ = reader_join.join();
            Err("VST3 plugin scan timed out (isolated worker terminated)".into())
        }
    }
}

/// Scan installed Windows `.vst3` plugins inside a short-lived Job-Object-bound sandboxed child
/// process (`<exe> --vst3-scan-worker`) with a hard `MAX_SCAN_OUTPUT_BYTES` stdout cap.
pub fn scan_vst3_plugins_sandboxed(
    worker_exe: &Path,
    extra_dirs: &[PathBuf],
) -> Result<Vec<Vst3PluginInfo>, String> {
    let mut cmd = Command::new(worker_exe);
    cmd.arg("--vst3-scan-worker");
    for d in extra_dirs {
        if !d.as_os_str().is_empty() {
            cmd.arg("--vst3-dir").arg(d);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let raw = run_bounded_scan_command(&mut cmd, MAX_SCAN_OUTPUT_BYTES, SCAN_DEADLINE)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_slice::<Vec<Vst3PluginInfo>>(&raw)
        .map_err(|e| format!("invalid VST3 scan response: {e}"))
}

// ── Daemon-Side Crash-Isolated Sandbox Supervisor ────────────────────────────────────────────

struct WorkerProcess {
    _job: KillOnCloseJob,
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    rx: Receiver<io::Result<(u8, Vec<u8>)>>,
    recycle_tx: Sender<Vec<u8>>,
    reader_join: Option<JoinHandle<()>>,
}

impl WorkerProcess {
    fn spawn(exe: &Path, mode: Vst3WorkerSelfTestMode) -> Result<Self, String> {
        let mut cmd = Command::new(exe);
        cmd.arg("--vst3-worker");
        if mode != Vst3WorkerSelfTestMode::Production {
            cmd.arg("--vst3-selftest").arg(mode.as_arg());
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn VST3 sandbox worker: {e}"))?;
        let job = match KillOnCloseJob::create_and_assign(&child) {
            Ok(j) => j,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "VST3 sandbox worker Job Object isolation failed (fail-closed): {err}"
                ));
            }
        };
        let stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("VST3 worker stdin unavailable".to_string());
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("VST3 worker stdout unavailable".to_string());
            }
        };

        let (tx, rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::channel::<Vec<u8>>();
        // Pre-seed two reusable response buffers so steady-state 10 ms IPC performs 0 allocations.
        let _ = recycle_tx.send(Vec::with_capacity(SCRATCH_INIT_BYTES));
        let _ = recycle_tx.send(Vec::with_capacity(SCRATCH_INIT_BYTES));

        let reader_join = thread::Builder::new()
            .name("vst3-ipc-rx".into())
            .spawn(move || {
                let mut r = BufReader::new(stdout);
                loop {
                    let mut buf = recycle_rx
                        .try_recv()
                        .unwrap_or_else(|_| Vec::with_capacity(SCRATCH_INIT_BYTES));
                    match read_msg_into(&mut r, &mut buf) {
                        Ok(op) => {
                            if tx.send(Ok((op, buf))).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn VST3 IPC reader: {e}"))?;

        let mut proc = Self {
            _job: job,
            child,
            stdin: Some(BufWriter::new(stdin)),
            rx,
            recycle_tx,
            reader_join: Some(reader_join),
        };
        let mut ping_buf = Vec::new();
        proc.call_into(OP_PING, &[], Duration::from_millis(1_500), &mut ping_buf)?;
        Ok(proc)
    }

    /// Execute one binary IPC round-trip and move the response into `resp_out`, recycling the
    /// prior `resp_out` allocation back to the reader thread (0 allocations in steady state).
    fn call_into(
        &mut self,
        op: u8,
        payload: &[u8],
        timeout: Duration,
        resp_out: &mut Vec<u8>,
    ) -> Result<u8, String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "VST3 worker stdin closed".to_string())?;
        write_msg(stdin, op, payload)
            .map_err(|e| format!("VST3 worker pipe write failed (plugin crashed): {e}"))?;
        match self.rx.recv_timeout(timeout) {
            Ok(Ok((resp_op, mut incoming))) => {
                std::mem::swap(resp_out, &mut incoming);
                incoming.clear();
                let _ = self.recycle_tx.send(incoming);
                Ok(resp_op)
            }
            Ok(Err(e)) => Err(format!("VST3 worker crashed mid-frame: {e}")),
            Err(RecvTimeoutError::Timeout) => Err(format!(
                "VST3 worker timed out (>{} ms deadline exceeded)",
                timeout.as_millis()
            )),
            Err(RecvTimeoutError::Disconnected) => {
                Err("VST3 worker terminated unexpectedly".into())
            }
        }
    }

    fn teardown(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = write_msg(&mut stdin, OP_SHUTDOWN, &[]);
            drop(stdin);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(j) = self.reader_join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.teardown();
    }
}

#[derive(Clone, Debug)]
struct SlotTrackState {
    loaded_key: Option<(PathBuf, String)>,
    last_params: Vec<(u32, u16)>,
    status: Vst3SlotRuntimeStatus,
    isolated_crashed: bool,
    crash_count: u32,
}

struct ReconcileSlotResult {
    slot_index: usize,
    loaded_key: Option<(PathBuf, String)>,
    last_params: Vec<(u32, u16)>,
    params: Vec<Vst3ParamDescriptor>,
    state: Vst3SlotState,
    crashed: bool,
}

struct ReconcileOutcome {
    generation: u64,
    worker: Option<WorkerProcess>,
    results: Vec<ReconcileSlotResult>,
}

/// Daemon-side supervisor managing the lazy out-of-process VST3 sandbox worker (`P3-06`).
///
/// Strictly non-blocking on the 10 ms `wasapi-mixer` audio loop: spawning workers and loading
/// `.vst3` modules execute on a background control thread while dry audio passes through during
/// `Vst3SlotState::Loading`.
pub struct Vst3SandboxManager {
    worker_exe: PathBuf,
    self_test_mode: Vst3WorkerSelfTestMode,
    worker: Option<WorkerProcess>,
    reconcile_rx: Option<Receiver<ReconcileOutcome>>,
    reconcile_gen: u64,
    slots: Vec<SlotTrackState>,
    pending_params: Vec<(usize, u32, f64)>,
    payload_scratch: Vec<u8>,
    resp_scratch: Vec<u8>,
    last_published: Vec<Vst3SlotRuntimeStatus>,
}

impl Vst3SandboxManager {
    /// Construct a lazy sandbox manager targeting `worker_exe` (normally `std::env::current_exe()`).
    #[must_use]
    pub fn new(worker_exe: PathBuf) -> Self {
        Self::new_with_mode(worker_exe, Vst3WorkerSelfTestMode::Production)
    }

    /// Construct a sandbox manager with an explicit self-test worker mode (used in integration tests).
    #[must_use]
    pub fn new_with_mode(worker_exe: PathBuf, self_test_mode: Vst3WorkerSelfTestMode) -> Self {
        Self {
            worker_exe,
            self_test_mode,
            worker: None,
            reconcile_rx: None,
            reconcile_gen: 0,
            slots: Vec::new(),
            pending_params: Vec::new(),
            payload_scratch: Vec::with_capacity(SCRATCH_INIT_BYTES),
            resp_scratch: Vec::with_capacity(SCRATCH_INIT_BYTES),
            last_published: Vec::new(),
        }
    }

    /// True if a sandboxed child worker process is currently live and ready for RT processing.
    #[must_use]
    pub fn has_live_worker(&self) -> bool {
        self.worker.is_some()
    }

    /// True if a background `vst3-ctl` spawn/load reconcile is currently in flight.
    #[must_use]
    pub fn is_reconciling(&self) -> bool {
        self.reconcile_rx.is_some()
    }

    /// Block until any in-flight background worker spawn/load finishes (used by deterministic tests).
    pub fn wait_for_reconcile(&mut self, cfg: &Vst3RackConfig, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.reconcile_rx.is_some() && Instant::now() < deadline {
            let _ = self.sync_config(cfg);
            if self.reconcile_rx.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = self.sync_config(cfg);
        self.reconcile_rx.is_none()
    }

    /// Clear crash isolation flags and tear down the existing worker so slots reload fresh.
    pub fn reset_and_reload(&mut self) {
        self.reconcile_gen = self.reconcile_gen.wrapping_add(1);
        self.reconcile_rx = None;
        self.shutdown_worker_async();
        self.pending_params.clear();
        for s in &mut self.slots {
            s.isolated_crashed = false;
            s.loaded_key = None;
            s.last_params.clear();
        }
    }

    /// Tear down the sandboxed worker synchronously (called on mixer exit / Drop).
    pub fn shutdown_worker(&mut self) {
        self.reconcile_gen = self.reconcile_gen.wrapping_add(1);
        self.reconcile_rx = None;
        self.pending_params.clear();
        if let Some(mut worker) = self.worker.take() {
            debug!("shutting down sandboxed VST3 worker process");
            worker.teardown();
        }
        for s in &mut self.slots {
            s.loaded_key = None;
        }
    }

    /// Detach and terminate the worker on a tiny cleanup thread so the 10 ms RT audio loop never
    /// blocks waiting on `child.wait()` after a crash or timeout.
    fn shutdown_worker_async(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = thread::Builder::new()
                .name("vst3-reap".into())
                .spawn(move || drop(worker));
        }
        for s in &mut self.slots {
            s.loaded_key = None;
        }
    }

    /// Current per-slot runtime telemetry snapshot for UI and localhost control API.
    #[must_use]
    pub fn runtime_statuses(&self) -> Vec<Vst3SlotRuntimeStatus> {
        self.slots.iter().map(|s| s.status.clone()).collect()
    }

    /// Strictly non-blocking reconciliation called from the 10 ms `wasapi-mixer` thread.
    /// Polls any completed background spawn/load via `try_recv()`, dispatches new loads onto
    /// `vst3-ctl` without blocking, and stages live parameter edits inline for the next batch.
    pub fn sync_config(&mut self, cfg: &Vst3RackConfig) -> bool {
        // 1. Poll any completed background spawn/load job non-blockingly.
        if let Some(ref rx) = self.reconcile_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.reconcile_rx = None;
                    if outcome.generation == self.reconcile_gen {
                        self.worker = outcome.worker;
                        for r in outcome.results {
                            if let Some(st) = self.slots.get_mut(r.slot_index) {
                                st.loaded_key = r.loaded_key;
                                st.last_params = r.last_params;
                                st.status.params = r.params;
                                if r.crashed {
                                    st.crash_count = st.crash_count.saturating_add(1);
                                    st.isolated_crashed = true;
                                }
                                st.status.state = r.state;
                            }
                        }
                    } else if let Some(stale) = outcome.worker {
                        let _ = thread::Builder::new()
                            .name("vst3-reap".into())
                            .spawn(move || drop(stale));
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.reconcile_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let slot_count = cfg.slots.len().min(MAX_VST3_SLOTS);
        if self.slots.len() > slot_count {
            self.slots.truncate(slot_count);
        }
        while self.slots.len() < slot_count {
            let idx = self.slots.len();
            self.slots.push(SlotTrackState {
                loaded_key: None,
                last_params: Vec::new(),
                status: Vst3SlotRuntimeStatus {
                    slot_index: idx,
                    ..Default::default()
                },
                isolated_crashed: false,
                crash_count: 0,
            });
        }

        if !cfg.enabled || !cfg.has_runnable_slots() {
            if self.worker.is_some() || self.reconcile_rx.is_some() {
                self.reconcile_gen = self.reconcile_gen.wrapping_add(1);
                self.reconcile_rx = None;
                self.shutdown_worker_async();
                self.pending_params.clear();
            }
            for (idx, sc) in cfg.slots.iter().take(slot_count).enumerate() {
                let st = &mut self.slots[idx];
                st.status.slot_index = idx;
                st.status.display_name = slot_display_name(sc);
                st.status.channel = sc.channel;
                st.status.state = Vst3SlotState::Disabled;
            }
            return self.check_status_changed();
        }

        // Refresh labels, clear crash latches when a slot's plugin changed, and see if we need an
        // async load/unload reconcile.
        let mut need_reconcile = false;
        let mut any_runnable_healthy = false;

        for (idx, sc) in cfg.slots.iter().take(slot_count).enumerate() {
            let st = &mut self.slots[idx];
            st.status.slot_index = idx;
            st.status.display_name = slot_display_name(sc);
            st.status.channel = sc.channel;

            if !sc.is_runnable() {
                if st.loaded_key.is_some() {
                    need_reconcile = true;
                }
                self.pending_params.retain(|&(s_idx, _, _)| s_idx != idx);
                st.last_params.clear();
                st.isolated_crashed = false;
                st.status.state = Vst3SlotState::Disabled;
                continue;
            }

            let desired_key = (sc.binary_path.clone(), sc.class_id_hex.clone());
            if st.loaded_key.as_ref() != Some(&desired_key) {
                self.pending_params.retain(|&(s_idx, _, _)| s_idx != idx);
                st.last_params.clear();
                if st.isolated_crashed {
                    st.isolated_crashed = false;
                }
            }
            if st.isolated_crashed {
                continue;
            }
            any_runnable_healthy = true;
            if st.loaded_key.as_ref() != Some(&desired_key) {
                need_reconcile = true;
            }
        }

        if !any_runnable_healthy {
            if self.worker.is_some() {
                self.shutdown_worker_async();
            }
            return self.check_status_changed();
        }

        if (need_reconcile || self.worker.is_none()) && self.reconcile_rx.is_none() {
            self.reconcile_gen = self.reconcile_gen.wrapping_add(1);
            let rec_gen = self.reconcile_gen;
            let existing_worker = self.worker.take();
            let exe = self.worker_exe.clone();
            let mode = self.self_test_mode;

            let mut jobs = Vec::with_capacity(slot_count);
            for (idx, sc) in cfg.slots.iter().take(slot_count).enumerate() {
                let st = &mut self.slots[idx];
                if sc.is_runnable()
                    && !st.isolated_crashed
                    && (st.loaded_key.is_none()
                        || st.loaded_key.as_ref()
                            != Some(&(sc.binary_path.clone(), sc.class_id_hex.clone())))
                {
                    st.status.state = Vst3SlotState::Loading;
                }
                jobs.push(ReconcileSlotJob {
                    slot_index: idx,
                    config: sc.clone(),
                    prev_key: st.loaded_key.clone(),
                    prev_crashes: st.crash_count,
                });
            }

            let (tx, rx) = mpsc::channel();
            self.reconcile_rx = Some(rx);
            let _ = thread::Builder::new()
                .name("vst3-ctl".into())
                .spawn(move || {
                    let outcome =
                        run_background_reconcile(rec_gen, existing_worker, &exe, mode, jobs);
                    let _ = tx.send(outcome);
                });
            return self.check_status_changed();
        }

        // Fast steady-state path: worker is live and all slots match; queue any live parameter
        // updates inline for the next batched `OP_PROCESS_CHANNEL` and reflect bypass toggles.
        if self.worker.is_some() {
            for (idx, sc) in cfg.slots.iter().take(slot_count).enumerate() {
                let st = &mut self.slots[idx];
                if !sc.is_runnable() || st.isolated_crashed || st.loaded_key.is_none() {
                    continue;
                }
                let cur_params: Vec<(u32, u16)> =
                    sc.params.iter().map(|p| (p.id, p.value_bp)).collect();
                if !sc.bypassed && cur_params != st.last_params {
                    for p in &sc.params {
                        let norm = p.normalized();
                        self.pending_params
                            .retain(|&(s_idx, pid, _)| !(s_idx == idx && pid == p.id));
                        self.pending_params.push((idx, p.id, norm));
                        if let Some(desc) = st.status.params.iter_mut().find(|d| d.id == p.id) {
                            desc.current_normalized = norm;
                        }
                    }
                    st.last_params = cur_params;
                }
                match st.status.state {
                    Vst3SlotState::Active { .. } if sc.bypassed => {
                        st.status.state = Vst3SlotState::Bypassed;
                    }
                    Vst3SlotState::Bypassed if !sc.bypassed => {
                        st.status.state = Vst3SlotState::Active {
                            latency_samples: 0,
                            avg_proc_us: 0,
                        };
                    }
                    _ => {}
                }
            }
        }

        self.check_status_changed()
    }

    /// Process one 10 ms stereo 48 kHz channel block through ALL active non-bypassed VST3 slots
    /// assigned to `channel` in ONE batched zero-allocation IPC round-trip (`<= 6 ms` deadline).
    /// On worker crash or timeout, immediately reaps the child asynchronously, isolates affected
    /// slot(s), and preserves the untouched dry `frames` buffer.
    pub fn process_channel_block(
        &mut self,
        cfg: &Vst3RackConfig,
        channel: MixerChannelId,
        frames: &mut [[f32; 2]],
    ) -> bool {
        if !cfg.enabled || self.worker.is_none() || frames.is_empty() {
            return false;
        }
        let slot_count = cfg.slots.len().min(self.slots.len()).min(MAX_VST3_SLOTS);
        let mut active_slots = [(0_usize, 100_u8); MAX_VST3_SLOTS];
        let mut n_active = 0_usize;
        for (idx, sc) in cfg.slots.iter().take(slot_count).enumerate() {
            if sc.channel == channel
                && sc.is_runnable()
                && !sc.bypassed
                && !self.slots[idx].isolated_crashed
                && self.slots[idx].loaded_key.is_some()
            {
                active_slots[n_active] = (idx, sc.wet_pct.min(100));
                n_active += 1;
            }
        }
        if n_active == 0 {
            return false;
        }

        // Pack batched slots + matching pending parameter updates + PCM into reusable scratch buffer.
        self.payload_scratch.clear();
        self.payload_scratch.push(n_active as u8);
        for &(s_idx, wet_pct) in active_slots.iter().take(n_active) {
            self.payload_scratch
                .extend_from_slice(&(s_idx as u32).to_le_bytes());
            self.payload_scratch.push(wet_pct);
        }

        let param_count_pos = self.payload_scratch.len();
        self.payload_scratch.extend_from_slice(&0_u16.to_le_bytes());
        let mut flushed_params = 0_u16;
        let max_params_per_frame = MAX_IPC_CHANNEL_PARAMS as u16;
        self.pending_params.retain(|&(s_idx, pid, val)| {
            let belongs = active_slots
                .iter()
                .take(n_active)
                .any(|&(active_idx, _)| active_idx == s_idx);
            if belongs && flushed_params < max_params_per_frame {
                self.payload_scratch
                    .extend_from_slice(&(s_idx as u32).to_le_bytes());
                self.payload_scratch.extend_from_slice(&pid.to_le_bytes());
                self.payload_scratch.extend_from_slice(&val.to_le_bytes());
                flushed_params += 1;
                false
            } else {
                true
            }
        });
        let pc_bytes = flushed_params.to_le_bytes();
        self.payload_scratch[param_count_pos] = pc_bytes[0];
        self.payload_scratch[param_count_pos + 1] = pc_bytes[1];

        self.payload_scratch
            .extend_from_slice(&(frames.len() as u32).to_le_bytes());
        for &[l, r] in frames.iter() {
            self.payload_scratch.extend_from_slice(&l.to_le_bytes());
            self.payload_scratch.extend_from_slice(&r.to_le_bytes());
        }

        let Some(ref mut w) = self.worker else {
            return false;
        };
        let call_res = w.call_into(
            OP_PROCESS_CHANNEL,
            &self.payload_scratch,
            CHANNEL_PROCESS_DEADLINE,
            &mut self.resp_scratch,
        );

        let expected_len = 1 + n_active * 8 + frames.len() * 8;
        match call_res {
            Ok(RESP_CHANNEL_AUDIO)
                if self.resp_scratch.len() == expected_len
                    && self.resp_scratch[0] as usize == n_active =>
            {
                let mut status_dirty = false;
                let mut pos = 1_usize;
                for _ in 0..n_active {
                    let s_idx = u32::from_le_bytes([
                        self.resp_scratch[pos],
                        self.resp_scratch[pos + 1],
                        self.resp_scratch[pos + 2],
                        self.resp_scratch[pos + 3],
                    ]) as usize;
                    let proc_us = u32::from_le_bytes([
                        self.resp_scratch[pos + 4],
                        self.resp_scratch[pos + 5],
                        self.resp_scratch[pos + 6],
                        self.resp_scratch[pos + 7],
                    ]);
                    pos += 8;
                    if let Some(st) = self.slots.get_mut(s_idx)
                        && let Vst3SlotState::Active {
                            ref mut avg_proc_us,
                            ..
                        } = st.status.state
                    {
                        let next_us = if *avg_proc_us == 0 {
                            proc_us
                        } else {
                            (*avg_proc_us * 7 + proc_us) / 8
                        };
                        if next_us.abs_diff(*avg_proc_us) >= 100 {
                            status_dirty = true;
                        }
                        *avg_proc_us = next_us;
                    }
                }
                for (dst, chunk) in frames
                    .iter_mut()
                    .zip(self.resp_scratch[pos..].as_chunks::<8>().0.iter())
                {
                    let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                    dst[0] = if l.is_finite() {
                        l.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    dst[1] = if r.is_finite() {
                        r.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
                status_dirty
            }
            Ok(RESP_SLOT_ERR) if self.resp_scratch.len() >= 4 => {
                let bad_idx = u32::from_le_bytes([
                    self.resp_scratch[0],
                    self.resp_scratch[1],
                    self.resp_scratch[2],
                    self.resp_scratch[3],
                ]) as usize;
                let reason = String::from_utf8_lossy(&self.resp_scratch[4..]).into_owned();
                warn!(slot = bad_idx, error = %reason, "VST3 slot returned processing error; isolating slot and keeping dry audio");
                self.isolate_slot(bad_idx, reason);
                true
            }
            Ok(_) => {
                let reason = String::from_utf8_lossy(&self.resp_scratch).into_owned();
                warn!(error = %reason, "unexpected VST3 worker batch response; isolating channel slots");
                self.isolate_active_slots(&active_slots[..n_active], &reason);
                true
            }
            Err(err) => {
                warn!(error = %err, "sandboxed VST3 worker failed/timed out; isolating slots and keeping dry audio");
                self.isolate_active_slots(&active_slots[..n_active], &err);
                // Reap wedged/crashed worker asynchronously without stalling the 10 ms audio loop.
                self.shutdown_worker_async();
                true
            }
        }
    }

    fn isolate_slot(&mut self, slot_idx: usize, reason: String) {
        if let Some(st) = self.slots.get_mut(slot_idx) {
            st.crash_count = st.crash_count.saturating_add(1);
            st.isolated_crashed = true;
            st.status.state = Vst3SlotState::Crashed {
                reason,
                crash_count: st.crash_count,
            };
        }
    }

    fn isolate_active_slots(&mut self, active_slots: &[(usize, u8)], reason: &str) {
        for &(s_idx, _) in active_slots {
            self.isolate_slot(s_idx, reason.to_string());
        }
    }

    fn check_status_changed(&mut self) -> bool {
        let cur = self.runtime_statuses();
        if cur != self.last_published {
            self.last_published = cur;
            true
        } else {
            false
        }
    }
}

struct ReconcileSlotJob {
    slot_index: usize,
    config: Vst3SlotConfig,
    prev_key: Option<(PathBuf, String)>,
    prev_crashes: u32,
}

fn run_background_reconcile(
    generation: u64,
    mut worker: Option<WorkerProcess>,
    exe: &Path,
    mode: Vst3WorkerSelfTestMode,
    jobs: Vec<ReconcileSlotJob>,
) -> ReconcileOutcome {
    let mut results = Vec::with_capacity(jobs.len());
    let mut resp_buf = Vec::with_capacity(SCRATCH_INIT_BYTES);

    if worker.is_none() {
        match WorkerProcess::spawn(exe, mode) {
            Ok(w) => {
                info!(exe = %exe.display(), "started sandboxed VST3 worker process (Job Object bound)");
                worker = Some(w);
            }
            Err(err) => {
                warn!(error = %err, "failed to spawn sandboxed VST3 worker");
                for job in jobs {
                    results.push(ReconcileSlotResult {
                        slot_index: job.slot_index,
                        loaded_key: None,
                        last_params: Vec::new(),
                        params: Vec::new(),
                        state: if job.config.is_runnable() {
                            Vst3SlotState::LoadError {
                                reason: err.clone(),
                            }
                        } else {
                            Vst3SlotState::Disabled
                        },
                        crashed: false,
                    });
                }
                return ReconcileOutcome {
                    generation,
                    worker: None,
                    results,
                };
            }
        }
    }

    for ReconcileSlotJob {
        slot_index: idx,
        config: sc,
        prev_key,
        prev_crashes,
    } in jobs
    {
        if !sc.is_runnable() {
            if prev_key.is_some()
                && let Some(ref mut w) = worker
            {
                let _ = w.call_into(
                    OP_UNLOAD_SLOT,
                    &(idx as u32).to_le_bytes(),
                    LOAD_DEADLINE,
                    &mut resp_buf,
                );
            }
            results.push(ReconcileSlotResult {
                slot_index: idx,
                loaded_key: None,
                last_params: Vec::new(),
                params: Vec::new(),
                state: Vst3SlotState::Disabled,
                crashed: false,
            });
            continue;
        }

        let desired_key = (sc.binary_path.clone(), sc.class_id_hex.clone());
        let req = LoadSlotReq {
            slot: idx,
            binary_path: sc.binary_path.clone(),
            class_id_hex: sc.class_id_hex.clone(),
            params: sc.params.iter().map(|p| (p.id, p.normalized())).collect(),
            max_block_frames: 480,
        };
        let body = match serde_json::to_vec(&req) {
            Ok(b) => b,
            Err(err) => {
                results.push(ReconcileSlotResult {
                    slot_index: idx,
                    loaded_key: None,
                    last_params: Vec::new(),
                    params: Vec::new(),
                    state: Vst3SlotState::LoadError {
                        reason: format!("failed to encode LoadSlotReq: {err}"),
                    },
                    crashed: false,
                });
                continue;
            }
        };
        let res = worker
            .as_mut()
            .ok_or_else(|| "VST3 worker unavailable".to_string())
            .and_then(|w| w.call_into(OP_LOAD_SLOT, &body, LOAD_DEADLINE, &mut resp_buf));

        match res {
            Ok(RESP_OK) => match serde_json::from_slice::<LoadSlotResp>(&resp_buf) {
                Ok(parsed) => {
                    results.push(ReconcileSlotResult {
                        slot_index: idx,
                        loaded_key: Some(desired_key),
                        last_params: sc.params.iter().map(|p| (p.id, p.value_bp)).collect(),
                        params: parsed.params,
                        state: if sc.bypassed {
                            Vst3SlotState::Bypassed
                        } else {
                            Vst3SlotState::Active {
                                latency_samples: parsed.latency_samples,
                                avg_proc_us: 0,
                            }
                        },
                        crashed: false,
                    });
                }
                Err(err) => {
                    results.push(ReconcileSlotResult {
                        slot_index: idx,
                        loaded_key: None,
                        last_params: Vec::new(),
                        params: Vec::new(),
                        state: Vst3SlotState::LoadError {
                            reason: format!("invalid LoadSlotResp JSON: {err}"),
                        },
                        crashed: false,
                    });
                }
            },
            Ok(_) => {
                let reason = String::from_utf8_lossy(&resp_buf).into_owned();
                results.push(ReconcileSlotResult {
                    slot_index: idx,
                    loaded_key: None,
                    last_params: Vec::new(),
                    params: Vec::new(),
                    state: Vst3SlotState::LoadError { reason },
                    crashed: false,
                });
            }
            Err(err) => {
                worker = None;
                results.push(ReconcileSlotResult {
                    slot_index: idx,
                    loaded_key: None,
                    last_params: Vec::new(),
                    params: Vec::new(),
                    state: Vst3SlotState::Crashed {
                        reason: err,
                        crash_count: prev_crashes.saturating_add(1),
                    },
                    crashed: true,
                });
                break;
            }
        }
    }

    ReconcileOutcome {
        generation,
        worker,
        results,
    }
}

fn slot_display_name(sc: &Vst3SlotConfig) -> String {
    if !sc.display_name.trim().is_empty() {
        return sc.display_name.clone();
    }
    sc.binary_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("VST3 Plugin")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_rack_spawns_zero_worker_processes() {
        let mut mgr = Vst3SandboxManager::new(PathBuf::from("nonexistent.exe"));
        let cfg = Vst3RackConfig::default();
        assert!(!cfg.has_runnable_slots());
        let _ = mgr.sync_config(&cfg);
        assert!(!mgr.has_live_worker());
        assert!(!mgr.is_reconciling());

        let mut buf = vec![[0.25_f32, -0.25_f32]; 480];
        let orig = buf.clone();
        mgr.process_channel_block(&cfg, MixerChannelId::Microphone, &mut buf);
        assert_eq!(buf, orig);
        assert!(!mgr.has_live_worker());
    }

    #[test]
    fn binary_ipc_framing_reuses_buffer_with_zero_reallocation() {
        let mut wire = Vec::new();
        write_msg(&mut wire, OP_PING, b"hello").unwrap();
        let mut scratch = Vec::with_capacity(128);
        let ptr_before = scratch.as_ptr();
        let op = read_msg_into(&mut wire.as_slice(), &mut scratch).unwrap();
        assert_eq!(op, OP_PING);
        assert_eq!(scratch.as_slice(), b"hello");
        assert_eq!(scratch.as_ptr(), ptr_before);
    }

    #[test]
    fn kill_on_close_job_fails_closed_on_invalid_handle_and_assigns_real_child() {
        let err = KillOnCloseJob::create_and_assign_handle(HANDLE(std::ptr::null_mut()))
            .err()
            .expect("null handle must fail closed");
        assert!(err.contains("AssignProcessToJobObject failed"));

        let mut child = Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn short-lived cmd.exe");
        let job = KillOnCloseJob::create_and_assign(&child)
            .expect("valid child process must bind to KillOnCloseJob");
        let _ = child.wait();
        drop(job);
    }

    #[test]
    fn ipc_process_channel_rejects_oversized_frames_invalid_slot_count_and_param_overflow() {
        // Slot count > MAX_VST3_SLOTS rejected explicitly (never silently clamped).
        let bad_slots = [(MAX_VST3_SLOTS as u8) + 1];
        assert_eq!(
            parse_process_channel_frame(&bad_slots, MAX_IPC_BLOCK_FRAMES).err(),
            Some("channel slot count out of bounds")
        );
        assert_eq!(
            parse_process_channel_frame(&[0_u8], MAX_IPC_BLOCK_FRAMES).err(),
            Some("channel slot count out of bounds")
        );

        // Oversized param count rejected.
        let mut bad_params = Vec::new();
        bad_params.push(1_u8);
        bad_params.extend_from_slice(&0_u32.to_le_bytes());
        bad_params.push(100_u8);
        bad_params.extend_from_slice(&((MAX_IPC_CHANNEL_PARAMS + 1) as u16).to_le_bytes());
        assert_eq!(
            parse_process_channel_frame(&bad_params, MAX_IPC_BLOCK_FRAMES).err(),
            Some("channel param count out of bounds")
        );

        // Oversized n_frames rejected before allocation.
        let mut oversized_frames = Vec::new();
        oversized_frames.push(1_u8);
        oversized_frames.extend_from_slice(&0_u32.to_le_bytes());
        oversized_frames.push(100_u8);
        oversized_frames.extend_from_slice(&0_u16.to_le_bytes());
        oversized_frames.extend_from_slice(&((MAX_IPC_BLOCK_FRAMES + 1) as u32).to_le_bytes());
        assert_eq!(
            parse_process_channel_frame(&oversized_frames, MAX_IPC_BLOCK_FRAMES).err(),
            Some("channel frame count out of bounds")
        );

        // Valid 1-slot, 0-param, 2-frame channel batch parses cleanly.
        let mut valid = Vec::new();
        valid.push(1_u8);
        valid.extend_from_slice(&2_u32.to_le_bytes());
        valid.push(80_u8);
        valid.extend_from_slice(&0_u16.to_le_bytes());
        valid.extend_from_slice(&2_u32.to_le_bytes());
        valid.extend_from_slice(&[0_u8; 16]);
        let parsed = parse_process_channel_frame(&valid, MAX_IPC_BLOCK_FRAMES).unwrap();
        assert_eq!(parsed.slot_count, 1);
        assert_eq!(parsed.batch_slots[0], (2, 80));
        assert_eq!(parsed.n_frames, 2);
    }

    #[test]
    fn read_bounded_bytes_enforces_exact_cap_and_rejects_overflow() {
        let exact = vec![b'a'; 64];
        assert_eq!(read_bounded_bytes(exact.as_slice(), 64).unwrap().len(), 64);

        let too_big = vec![b'b'; 65];
        let err = read_bounded_bytes(too_big.as_slice(), 64).unwrap_err();
        assert!(err.contains("exceeded maximum allowed size"));
    }

    #[test]
    fn scan_bounded_command_kills_worker_and_rejects_oversized_stdout() {
        // Spawn a real child process streaming an unbounded loop to stdout and prove
        // `run_bounded_scan_command` aborts immediately on byte `max_bytes + 1` and kills it.
        let mut cmd = Command::new("cmd.exe");
        cmd.args([
            "/C",
            "for /L %i in (1,1,5000) do @echo 0123456789ABCDEF0123456789ABCDEF",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

        let t0 = Instant::now();
        let err = run_bounded_scan_command(&mut cmd, 256, Duration::from_secs(5))
            .expect_err("oversized scanner stdout must fail closed");
        assert!(err.contains("exceeded maximum allowed size (256 bytes)"));
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "oversized scanner child should be killed immediately rather than waiting for deadline"
        );
    }
}
