//! Persistent file + console logging with live `info` <-> `debug` reload support and
//! mandatory secret/PII scrubbing across every log line and crash dump.
//!
//! Writes scrubbed log lines to `%APPDATA%\Wisp\logs\wisp.log` (rotating to `wisp.prev.log`
//! on launch once > 5 MiB) while emitting zero disk writes during idle replay buffering.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows_core::PCWSTR;

/// Hard per-file cap for active `wisp.log` (and rotated `wisp.prev.log`) enforced on every write.
pub const MAX_LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;
/// Hard per-file cap for `crash.log` enforced on every panic write.
pub const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;
/// Hard per-record cap for `TeeWriter` so no-newline log writes never grow memory unboundedly.
pub const MAX_TEE_RECORD_BYTES: usize = 16 * 1024;
const MAX_PANIC_ROLE_BYTES: usize = 128;
const MAX_PANIC_LOCATION_BYTES: usize = 512;
const MAX_PANIC_ENV_BYTES: usize = 2 * 1024;
const MAX_PANIC_PAYLOAD_BYTES: usize = 4 * 1024;
const MAX_PANIC_BACKTRACE_BYTES: usize = 32 * 1024;
const CRASH_LOG_TRUNCATION_HEADER: &[u8] =
    b"# [Wisp crash.log truncated to enforce size ceiling]\n";
const LOG_MUTEX_WAIT_MS: u32 = 500;

static RELOAD_HANDLE: OnceLock<reload::Handle<EnvFilter, tracing_subscriber::Registry>> =
    OnceLock::new();
static CRASH_ENV_HEADER: OnceLock<String> = OnceLock::new();

/// Default log directory: `%APPDATA%\Wisp\logs`.
#[must_use]
pub fn default_logs_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Wisp")
        .join("logs")
}

/// Default active log file path: `%APPDATA%\Wisp\logs\wisp.log`.
#[must_use]
pub fn default_log_file_path() -> PathBuf {
    default_logs_dir().join("wisp.log")
}

/// Default crash/panic log path: `%APPDATA%\Wisp\logs\crash.log`.
#[must_use]
pub fn default_crash_log_path() -> PathBuf {
    default_logs_dir().join("crash.log")
}

/// Cap and scrub a caller-supplied crash environment header BEFORE storing it in
/// `CRASH_ENV_HEADER` so unbounded public inputs cannot trigger runaway scrub allocations.
#[must_use]
pub fn sanitize_crash_env_header(header: &str) -> String {
    let capped = cap_utf8_prefix(header, MAX_PANIC_ENV_BYTES);
    scrub_sensitive_text(&capped)
}

/// Record a concise hardware/OS/GPU/version summary once at startup so any fatal panic written to
/// `crash.log` immediately captures the exact environment needed for reproduction.
pub fn set_crash_env_header(header: String) {
    let _ = CRASH_ENV_HEADER.set(sanitize_crash_env_header(&header));
}

/// Read-only, reset-free snapshot of runtime log/crash persistence health counters exposed in
/// `runtime-telemetry.json` and `system_report.txt` so support bundles explicitly disclose
/// incomplete logging after fail-closed lock timeouts or write errors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogHealthCounters {
    pub lock_failures: u64,
    pub dropped_file_writes: u64,
    pub tee_write_errors: u64,
}

/// Monotonic counter of cross-process log mutex acquisition failures (fail-closed skips).
static LOG_LOCK_FAILURES: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter of file records dropped fail-closed across `wisp.log` / `crash.log`.
static LOG_DROPPED_FILE_WRITES: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter of `TeeWriter` file write/flush errors.
static LOG_TEE_WRITE_ERRORS: AtomicU64 = AtomicU64::new(0);

/// Return a read-only snapshot of cumulative fail-closed log/crash health counters.
#[must_use]
pub fn log_health_counters() -> LogHealthCounters {
    LogHealthCounters {
        lock_failures: LOG_LOCK_FAILURES.load(Ordering::Relaxed),
        dropped_file_writes: LOG_DROPPED_FILE_WRITES.load(Ordering::Relaxed),
        tee_write_errors: LOG_TEE_WRITE_ERRORS.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
std::thread_local! {
    static FORCE_LOG_LOCK_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_forced_log_lock_failure<T>(f: impl FnOnce() -> T) -> T {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            FORCE_LOG_LOCK_FAILURE.with(|c| c.set(false));
        }
    }
    FORCE_LOG_LOCK_FAILURE.with(|c| c.set(true));
    let _guard = ResetGuard;
    f()
}

const LOG_FILE_SHARE_MODE: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;

fn fnv1a_lower_path_hash(path: &Path) -> u64 {
    let key_str = path.to_string_lossy().to_ascii_lowercase();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in key_str.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn create_named_log_mutex_handle(path: &Path) -> io::Result<HANDLE> {
    #[cfg(test)]
    if FORCE_LOG_LOCK_FAILURE.with(std::cell::Cell::get) {
        LOG_LOCK_FAILURES.fetch_add(1, Ordering::Relaxed);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "injected cross-process log mutex acquisition failure",
        ));
    }

    let hash = fnv1a_lower_path_hash(path.parent().unwrap_or(path));
    let name = format!("Local\\WispLogLock_{hash:016x}");
    let wide: Vec<u16> = OsStr::new(&name).encode_wide().chain(Some(0)).collect();
    // SAFETY: Standard Win32 `CreateMutexW`; caller owns and closes the returned `HANDLE`.
    unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.map_err(|err| {
        LOG_LOCK_FAILURES.fetch_add(1, Ordering::Relaxed);
        io::Error::other(format!("create cross-process log mutex failed: {err}"))
    })
}

fn wait_named_log_mutex_handle(handle: HANDLE, timeout_ms: u32) -> io::Result<()> {
    #[cfg(test)]
    if FORCE_LOG_LOCK_FAILURE.with(std::cell::Cell::get) {
        LOG_LOCK_FAILURES.fetch_add(1, Ordering::Relaxed);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "injected cross-process log mutex acquisition failure",
        ));
    }

    // SAFETY: `handle` is an open Win32 mutex handle; bounded wait prevents unbounded stalls.
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
        return Ok(());
    }
    LOG_LOCK_FAILURES.fetch_add(1, Ordering::Relaxed);
    if wait == WAIT_TIMEOUT {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out acquiring cross-process log mutex",
        ));
    }
    Err(io::Error::other(format!(
        "cross-process log mutex wait failed: {wait:?}"
    )))
}

/// Cached Win32 named mutex handle reused across `BoundedRotatingLogFile::write_bounded` calls
/// without recreating the kernel object on every log line.
struct CachedCrossProcessMutex {
    handle: HANDLE,
}

// SAFETY: A Win32 mutex `HANDLE` is process-wide; ownership is only held temporarily on the
// calling thread inside `CachedCrossProcessMutexGuard` (which is `!Send`) and closed in `Drop`.
unsafe impl Send for CachedCrossProcessMutex {}

struct CachedCrossProcessMutexGuard<'a> {
    handle: HANDLE,
    // PhantomData<*mut ()> makes the guard `!Send` so `ReleaseMutex` always runs on the locking thread.
    _not_send: PhantomData<(&'a CachedCrossProcessMutex, *mut ())>,
}

impl CachedCrossProcessMutex {
    fn open_for_path(path: &Path) -> io::Result<Self> {
        let handle = create_named_log_mutex_handle(path)?;
        Ok(Self { handle })
    }

    fn lock(&self, timeout_ms: u32) -> io::Result<CachedCrossProcessMutexGuard<'_>> {
        wait_named_log_mutex_handle(self.handle, timeout_ms)?;
        Ok(CachedCrossProcessMutexGuard {
            handle: self.handle,
            _not_send: PhantomData,
        })
    }
}

impl Drop for CachedCrossProcessMutexGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Releases the Win32 mutex acquired on this same thread in `lock()`.
        unsafe {
            let _ = ReleaseMutex(self.handle);
        }
    }
}

impl Drop for CachedCrossProcessMutex {
    fn drop(&mut self) {
        // SAFETY: Closes the cached Win32 mutex handle created in `open_for_path`.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Cross-process 8-byte pagefile-backed generation counter (`Local\WispLogGen_<hash>`) incremented
/// under the held log mutex whenever `active_path` rotates to `prev_path`, allowing sibling
/// processes with persistent append handles to detect rotations without `CreateFileW` per line.
struct SharedLogGeneration {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: Both the pagefile mapping handle and mapped 8-byte `AtomicU64` view are process-wide
// kernel resources; access is atomic and unmapped/closed strictly in `Drop`.
unsafe impl Send for SharedLogGeneration {}

impl SharedLogGeneration {
    fn open_for_path(active_path: &Path) -> Option<Self> {
        let hash = fnv1a_lower_path_hash(active_path);
        let name = format!("Local\\WispLogGen_{hash:016x}");
        let wide: Vec<u16> = OsStr::new(&name).encode_wide().chain(Some(0)).collect();
        // SAFETY: Standard Win32 pagefile-backed named section (`INVALID_HANDLE_VALUE`, 8 bytes);
        // zero disk I/O, cleaned up in `Drop`.
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                8,
                PCWSTR(wide.as_ptr()),
            )
        }
        .ok()?;
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 8) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return None;
        }
        Some(Self { mapping, view })
    }

    fn counter(&self) -> &AtomicU64 {
        // SAFETY: `MapViewOfFile` returns a 64 KiB-aligned pointer to at least 8 writable bytes
        // backed by the system paging file for the entire lifetime of `self`.
        unsafe { &*(self.view.Value as *const AtomicU64) }
    }

    fn load(&self) -> u64 {
        self.counter().load(Ordering::Acquire)
    }

    fn bump(&self) -> u64 {
        self.counter()
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }
}

impl Drop for SharedLogGeneration {
    fn drop(&mut self) {
        // SAFETY: Unmaps the view and closes the mapping handle created in `open_for_path`.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

/// Cross-process Windows named mutex guarding log/crash rotation and append across Wisp's
/// daemon, `--app-window`, and overlay processes.
///
/// Fails closed with `io::Error` if mutex creation or wait fails/times out so callers never fall
/// back to unguarded multi-process writes or rotations.
struct CrossProcessLogLock {
    handle: HANDLE,
    acquired: bool,
}

impl CrossProcessLogLock {
    fn acquire_for_path(path: &Path) -> io::Result<Self> {
        Self::acquire_for_path_with_timeout(path, LOG_MUTEX_WAIT_MS)
    }

    fn acquire_for_path_with_timeout(path: &Path, timeout_ms: u32) -> io::Result<Self> {
        let handle = create_named_log_mutex_handle(path)?;
        if let Err(err) = wait_named_log_mutex_handle(handle, timeout_ms) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(err);
        }
        Ok(Self {
            handle,
            acquired: true,
        })
    }
}

impl Drop for CrossProcessLogLock {
    fn drop(&mut self) {
        // SAFETY: Releases and closes the Win32 mutex handle acquired in `acquire_for_path`.
        unsafe {
            if self.acquired {
                let _ = ReleaseMutex(self.handle);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Bounded `std::fmt::Write` sink that caps formatted output (such as `Backtrace::force_capture()`
/// or panic locations) strictly to `<= max_bytes` on a UTF-8 boundary WITHOUT allocating an
/// unbounded intermediate `String`.
struct BoundedFmtString {
    buf: String,
    max_body: usize,
    max_bytes: usize,
    truncated: bool,
}

impl BoundedFmtString {
    const SUFFIX: &'static str = " ... [truncated]";

    fn new(max_bytes: usize) -> Self {
        let max_body = max_bytes.saturating_sub(Self::SUFFIX.len());
        Self {
            buf: String::with_capacity(max_bytes.min(4096)),
            max_body,
            max_bytes,
            truncated: false,
        }
    }

    fn finish(mut self) -> String {
        if self.truncated && self.max_bytes >= Self::SUFFIX.len() {
            self.buf.push_str(Self::SUFFIX);
        }
        self.buf
    }
}

impl std::fmt::Write for BoundedFmtString {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.truncated {
            return Err(std::fmt::Error);
        }
        if s.is_empty() {
            return Ok(());
        }
        let avail = self.max_body.saturating_sub(self.buf.len());
        if s.len() <= avail {
            self.buf.push_str(s);
            Ok(())
        } else {
            let mut cut = avail.min(s.len());
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            self.buf.push_str(&s[..cut]);
            self.truncated = true;
            // Short-circuit `Display` formatters immediately so huge backtraces never keep
            // walking frames after the cap is reached.
            Err(std::fmt::Error)
        }
    }
}

fn format_display_bounded(val: &dyn std::fmt::Display, max_bytes: usize) -> String {
    let mut sink = BoundedFmtString::new(max_bytes);
    let _ = write!(&mut sink, "{val}");
    sink.finish()
}

/// Cap and scrub panic location, payload, and Display-formatted backtrace BEFORE any report
/// formatting, `crash.log` write, or `tracing::error!` emission so arbitrarily large panic values
/// never trigger unbounded allocations.
fn prepare_bounded_scrubbed_panic_fields(
    location: &str,
    payload: &str,
    backtrace: &dyn std::fmt::Display,
) -> (String, String, String) {
    let loc_cap = cap_utf8_prefix(location, MAX_PANIC_LOCATION_BYTES);
    let pay_cap = cap_utf8_prefix(payload, MAX_PANIC_PAYLOAD_BYTES);
    let bt_cap = format_display_bounded(backtrace, MAX_PANIC_BACKTRACE_BYTES);
    (
        scrub_sensitive_text(&loc_cap),
        scrub_sensitive_text(&pay_cap),
        scrub_sensitive_text(&bt_cap),
    )
}

/// Cap a string to `<= max_bytes` on a valid UTF-8 boundary BEFORE formatting or scrubbing.
fn cap_utf8_prefix<'a>(s: &'a str, max_bytes: usize) -> Cow<'a, str> {
    if s.len() <= max_bytes {
        return Cow::Borrowed(s);
    }
    const SUFFIX: &str = " ... [truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return Cow::Owned(s[..end].to_string());
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&s[..end]);
    out.push_str(SUFFIX);
    Cow::Owned(out)
}

/// Slice the trailing `<= max_bytes` of UTF-8 text on a valid character boundary.
/// Also strips any leading UTF-8 continuation bytes (`10xx_xxxx`) even when `bytes.len() <= max_bytes`
/// (e.g. after seeking to `file_len - read_len` in the middle of a multi-byte character).
fn utf8_tail_slice(bytes: &[u8], max_bytes: usize) -> &[u8] {
    let mut start = bytes.len().saturating_sub(max_bytes);
    // Advance past any UTF-8 continuation bytes (`10xx_xxxx`) to land on a valid char boundary.
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    &bytes[start..]
}

/// Append scrubbed bytes to `path` while enforcing a strict `max_bytes` ceiling on disk under a
/// cross-process Win32 named mutex. When appending would exceed `max_bytes`, retains the newest
/// bounded tail plus the new record without ever reading more than `max_bytes` into RAM.
pub fn append_bounded_file(path: &Path, incoming: &[u8], max_bytes: u64) -> io::Result<()> {
    let cap = max_bytes as usize;
    if cap == 0 {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _xproc_guard = CrossProcessLogLock::acquire_for_path(path)?;

    let existing_len = fs::metadata(path).map_or(0, |m| m.len());
    if existing_len.saturating_add(incoming.len() as u64) <= max_bytes {
        let mut f = OpenOptions::new().create(true).append(true).open(path)?;
        f.write_all(incoming)?;
        f.flush()?;
        return Ok(());
    }

    // Rewrite bounded tail atomically (or in-place fallback) so total size never exceeds `cap`.
    let mut combined = Vec::with_capacity(cap);
    let hdr = if cap > CRASH_LOG_TRUNCATION_HEADER.len() + 64 {
        CRASH_LOG_TRUNCATION_HEADER
    } else {
        b""
    };
    let payload_budget = cap.saturating_sub(hdr.len());
    if incoming.len() >= payload_budget {
        combined.extend_from_slice(hdr);
        combined.extend_from_slice(utf8_tail_slice(incoming, payload_budget));
    } else {
        let keep_existing = payload_budget - incoming.len();
        let mut tail_buf = Vec::new();
        if keep_existing > 0
            && let Ok(mut old) = File::open(path)
        {
            let file_len = old.metadata().map_or(0, |m| m.len());
            let read_len = file_len.min(keep_existing as u64);
            if old.seek(SeekFrom::Start(file_len - read_len)).is_ok() {
                let mut chunk = vec![0_u8; read_len as usize];
                if let Ok(n) = old.read(&mut chunk) {
                    chunk.truncate(n);
                    tail_buf = utf8_tail_slice(&chunk, keep_existing).to_vec();
                }
            }
        }
        combined.extend_from_slice(hdr);
        combined.extend_from_slice(&tail_buf);
        combined.extend_from_slice(incoming);
    }

    let tmp_path = path.with_extension(format!("log.{}.tmp", std::process::id()));
    let mut tmp = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)?;
    tmp.write_all(&combined)?;
    tmp.flush()?;
    drop(tmp);
    if fs::rename(&tmp_path, path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        f.write_all(&combined)?;
        f.flush()?;
    }
    Ok(())
}

/// Format, cap, scrub, persist (bounded), and write a sanitized panic report to `stderr_out`.
/// Caps every input field BEFORE formatting/scrubbing so unbounded panic payloads or backtraces
/// never trigger runaway allocations, and never emits raw paths, tokens, emails, or account IDs.
pub fn write_sanitized_panic_report(
    role: &str,
    location: &str,
    payload: &str,
    backtrace: &str,
    crash_log_path: &Path,
    max_crash_bytes: u64,
    stderr_out: &mut dyn Write,
) -> String {
    let role_cap = cap_utf8_prefix(role, MAX_PANIC_ROLE_BYTES);
    let raw_env = CRASH_ENV_HEADER
        .get()
        .map(String::as_str)
        .unwrap_or("Environment: (not yet initialized)");
    let env_hdr = cap_utf8_prefix(raw_env, MAX_PANIC_ENV_BYTES);
    let loc_cap = cap_utf8_prefix(location, MAX_PANIC_LOCATION_BYTES);
    let pay_cap = cap_utf8_prefix(payload, MAX_PANIC_PAYLOAD_BYTES);
    let bt_cap = cap_utf8_prefix(backtrace, MAX_PANIC_BACKTRACE_BYTES);
    let raw_report = format!(
        "\n=== WISP PANIC ({role_cap}, v{} · {} · {}) ===\n{env_hdr}\nLocation: {loc_cap}\nMessage:  {pay_cap}\nBacktrace:\n{bt_cap}\n",
        replay_core::APP_VERSION,
        env!("WISP_GIT_SHA"),
        env!("WISP_BUILD_PROFILE"),
    );
    let scrubbed = scrub_sensitive_text(&raw_report);
    if let Err(err) = append_bounded_file(crash_log_path, scrubbed.as_bytes(), max_crash_bytes) {
        LOG_DROPPED_FILE_WRITES.fetch_add(1, Ordering::Relaxed);
        let _ = writeln!(
            stderr_out,
            "[wisp] crash.log write skipped (fail-closed): {}",
            scrub_sensitive_text(&cap_utf8_prefix(&err.to_string(), 256))
        );
    }
    let _ = stderr_out.write_all(scrubbed.as_bytes());
    let _ = stderr_out.flush();
    scrubbed
}

/// Install a process-wide panic hook that persists build metadata, OS/GPU/CPU header, panic
/// location/message, and scrubbed backtrace to `%APPDATA%\Wisp\logs\crash.log`, `wisp.log`,
/// and stderr — NEVER invoking the raw unsanitized default panic hook and capping backtrace,
/// location, and payload BEFORE any formatting, scrubbing, or `tracing::error!` allocation.
pub fn install_panic_hook(role: &'static str) {
    let _ = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let location = match info.location() {
            Some(l) => {
                let mut sink = BoundedFmtString::new(MAX_PANIC_LOCATION_BYTES);
                let _ = write!(&mut sink, "{}:{}:{}", l.file(), l.line(), l.column());
                sink.finish()
            }
            None => "unknown".to_string(),
        };
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let (safe_location, safe_payload, safe_bt) =
            prepare_bounded_scrubbed_panic_fields(&location, payload, &bt);
        let mut stderr = io::stderr();
        let _ = write_sanitized_panic_report(
            role,
            &safe_location,
            &safe_payload,
            &safe_bt,
            &default_crash_log_path(),
            MAX_CRASH_LOG_BYTES,
            &mut stderr,
        );
        tracing::error!(
            role,
            location = %safe_location,
            message = %safe_payload,
            "fatal panic captured to crash.log"
        );
    }));
}

// ── Bulletproof Secret & PII Scrubber (Zero Regex Crate Bloat, Single-Pass Zero-Alloc) ──────

const SCRUB_FLAG_HOME: u8 = 1 << 0;
const SCRUB_FLAG_COLON: u8 = 1 << 1;
const SCRUB_FLAG_WISP: u8 = 1 << 2;
const SCRUB_FLAG_BEARER_BASIC: u8 = 1 << 3;
const SCRUB_FLAG_JWS: u8 = 1 << 4;
const SCRUB_FLAG_SECRET_KEY: u8 = 1 << 5;
const SCRUB_FLAG_EMAIL: u8 = 1 << 6;
const SCRUB_FLAG_UUID: u8 = 1 << 7;

struct ScrubTables {
    dispatch: [u8; 256],
    home_patterns: Vec<Box<[u8]>>,
    home_second_lower: Option<u8>,
}

const fn base_scrub_dispatch() -> [u8; 256] {
    let mut t = [0_u8; 256];
    t[b':' as usize] |= SCRUB_FLAG_COLON;
    t[b'w' as usize] |= SCRUB_FLAG_WISP;
    t[b'b' as usize] |= SCRUB_FLAG_BEARER_BASIC;
    t[b'B' as usize] |= SCRUB_FLAG_BEARER_BASIC;
    t[b'e' as usize] |= SCRUB_FLAG_JWS;
    t[b'@' as usize] |= SCRUB_FLAG_EMAIL;
    t[b'-' as usize] |= SCRUB_FLAG_UUID;

    // First bytes of all 23 named secret/credential/account keys (ASCII case-insensitive).
    let key_starts = b"aclprstux";
    let mut k = 0;
    while k < key_starts.len() {
        let lower = key_starts[k];
        let upper = lower - 32;
        t[lower as usize] |= SCRUB_FLAG_SECRET_KEY;
        t[upper as usize] |= SCRUB_FLAG_SECRET_KEY;
        k += 1;
    }
    t
}

fn scrub_tables() -> &'static ScrubTables {
    static TABLES: OnceLock<ScrubTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut dispatch = base_scrub_dispatch();
        let mut home_patterns: Vec<Box<[u8]>> = Vec::new();
        if let Some(home) = dirs::home_dir() {
            let home_bs = home.to_string_lossy().to_string();
            if !home_bs.is_empty() {
                let home_json_bs = home_bs.replace('\\', "\\\\");
                let home_fs = home_bs.replace('\\', "/");
                let mut raw = vec![home_json_bs, home_bs, home_fs];
                // Longest-first so JSON-escaped `C:\\Users\\Name` matches before `C:\Users\Name`.
                raw.sort_by_key(|a| std::cmp::Reverse(a.len()));
                raw.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
                for s in raw {
                    if s.is_empty() {
                        continue;
                    }
                    let pat = s.to_ascii_lowercase().into_bytes().into_boxed_slice();
                    if let Some(&b0) = pat.first() {
                        dispatch[b0 as usize] |= SCRUB_FLAG_HOME;
                        if b0.is_ascii_lowercase() {
                            dispatch[(b0 - 32) as usize] |= SCRUB_FLAG_HOME;
                        }
                    }
                    home_patterns.push(pat);
                }
            }
        }
        let home_second_lower = home_patterns
            .first()
            .and_then(|p| p.get(1).copied())
            .filter(|&b1| home_patterns.iter().all(|p| p.get(1) == Some(&b1)));
        ScrubTables {
            dispatch,
            home_patterns,
            home_second_lower,
        }
    })
}

/// Scrub secrets, auth tokens, compact JWS strings, emails, Riot PUUIDs/Subjects, and Windows
/// user profile paths from text so `wisp.log`, `crash.log`, and Export Diagnostics `.zip` bundles
/// are always safe to share in Discord or public issue trackers.
///
/// Returns `Cow::Borrowed(input)` with zero heap allocations on clean text.
#[must_use]
pub fn scrub_sensitive_text_cow(input: &str) -> Cow<'_, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    let tables = scrub_tables();
    let dispatch = &tables.dispatch;
    let bytes = input.as_bytes();
    let len = bytes.len();

    let mut out: Option<String> = None;
    let mut last_copied = 0_usize;
    let mut i = 0_usize;

    while i < len {
        let flags = dispatch[bytes[i] as usize];
        if flags == 0 {
            i += 1;
            continue;
        }

        // 1. Current user's cached `%USERPROFILE%` home-directory variants (longest-first).
        if (flags & SCRUB_FLAG_HOME) != 0
            && let Some(end) = try_match_home_dir(bytes, i, tables)
        {
            emit_scrub_replacement(input, &mut out, &mut last_copied, i, end, "%USERPROFILE%");
            i = end;
            continue;
        }

        // 2. Generic `<Drive>:\Users\<name>`, `<Drive>:/Users/<name>`, or `<Drive>:\\Users\\<name>`.
        if (flags & SCRUB_FLAG_COLON) != 0
            && let Some((start, end)) =
                try_match_windows_users_path_at_colon(input, bytes, i, last_copied)
        {
            emit_scrub_replacement(
                input,
                &mut out,
                &mut last_copied,
                start,
                end,
                "%USERPROFILE%",
            );
            i = end;
            continue;
        }

        // 3. Wisp access/refresh tokens (`wisp_at_*`, `wisp_rt_*`).
        if (flags & SCRUB_FLAG_WISP) != 0
            && let Some((end, replacement)) = try_match_wisp_token(bytes, i)
        {
            emit_scrub_replacement(input, &mut out, &mut last_copied, i, end, replacement);
            i = end;
            continue;
        }

        // 4. `Bearer <tok>` and `Basic <cred>` authorization values.
        if (flags & SCRUB_FLAG_BEARER_BASIC) != 0
            && let Some(m) = try_match_bearer_or_basic(input, bytes, i)
        {
            match m {
                BearerOrBasicMatch::SkipClean(end) => {
                    i = end;
                    continue;
                }
                BearerOrBasicMatch::Redact {
                    val_start,
                    val_end,
                    replacement,
                } => {
                    emit_scrub_replacement(
                        input,
                        &mut out,
                        &mut last_copied,
                        val_start,
                        val_end,
                        replacement,
                    );
                    i = val_end;
                    continue;
                }
            }
        }

        // 5. 3-part compact JWS/JWT strings (`eyJ<hdr>.eyJ<pay>.<sig>`).
        if (flags & SCRUB_FLAG_JWS) != 0
            && let Some(end) = try_match_compact_jws(bytes, i)
        {
            emit_scrub_replacement(input, &mut out, &mut last_copied, i, end, "[REDACTED_JWS]");
            i = end;
            continue;
        }

        // 6. Named secret/credential/account key-value fields (23 keys in JSON/TOML/headers/query).
        if (flags & SCRUB_FLAG_SECRET_KEY) != 0
            && let Some(m) = try_match_named_secret_field(input, bytes, i)
        {
            match m {
                NamedSecretMatch::SkipClean(end) => {
                    i = end;
                    continue;
                }
                NamedSecretMatch::Redact {
                    val_start,
                    val_end,
                    advance_to,
                } => {
                    emit_scrub_replacement(
                        input,
                        &mut out,
                        &mut last_copied,
                        val_start,
                        val_end,
                        "[REDACTED]",
                    );
                    i = advance_to;
                    continue;
                }
            }
        }

        // 7. Email addresses (`local@domain.tld`).
        if (flags & SCRUB_FLAG_EMAIL) != 0
            && let Some((start, end)) = try_match_email_at(input, bytes, i, last_copied)
        {
            emit_scrub_replacement(
                input,
                &mut out,
                &mut last_copied,
                start,
                end,
                "[REDACTED_EMAIL]",
            );
            i = end;
            continue;
        }

        // 8. 36-char RFC 4122 UUIDs (Riot PUUIDs / Subject & WASAPI device GUIDs), anchored on first `-`.
        if (flags & SCRUB_FLAG_UUID) != 0
            && let Some((start, end)) = try_match_uuid_at_dash(input, bytes, i, last_copied)
        {
            emit_scrub_replacement(
                input,
                &mut out,
                &mut last_copied,
                start,
                end,
                "[REDACTED_PUUID]",
            );
            i = end;
            continue;
        }

        i += 1;
    }

    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[last_copied..]);
            Cow::Owned(buf)
        }
    }
}

/// Scrub secrets, auth tokens, compact JWS strings, emails, Riot PUUIDs/Subjects, and Windows
/// user profile paths from text so `wisp.log`, `crash.log`, and Export Diagnostics `.zip` bundles
/// are always safe to share in Discord or public issue trackers.
#[must_use]
pub fn scrub_sensitive_text(input: &str) -> String {
    scrub_sensitive_text_cow(input).into_owned()
}

#[inline]
fn emit_scrub_replacement(
    input: &str,
    out: &mut Option<String>,
    last_copied: &mut usize,
    match_start: usize,
    match_end: usize,
    replacement: &str,
) {
    let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
    buf.push_str(&input[*last_copied..match_start]);
    buf.push_str(replacement);
    *last_copied = match_end;
}

#[inline]
fn try_match_home_dir(bytes: &[u8], i: usize, tables: &ScrubTables) -> Option<usize> {
    if let Some(b1) = tables.home_second_lower
        && bytes
            .get(i + 1)
            .is_none_or(|&x| x.to_ascii_lowercase() != b1)
    {
        return None;
    }
    for pat in &tables.home_patterns {
        let plen = pat.len();
        if i + plen <= bytes.len() && bytes[i..i + plen].eq_ignore_ascii_case(pat) {
            return Some(i + plen);
        }
    }
    None
}

/// Match `<Drive>:\Users\<name>`, `<Drive>:/Users/<name>`, or JSON-escaped
/// `<Drive>:\\Users\\<name>` anchored at the `:` byte.
#[inline]
fn try_match_windows_users_path_at_colon(
    input: &str,
    bytes: &[u8],
    colon: usize,
    last_copied: usize,
) -> Option<(usize, usize)> {
    if colon <= last_copied || !bytes[colon - 1].is_ascii_alphabetic() {
        return None;
    }
    let sep1_len =
        if colon + 2 < bytes.len() && bytes[colon + 1] == b'\\' && bytes[colon + 2] == b'\\' {
            2
        } else if colon + 1 < bytes.len() && (bytes[colon + 1] == b'\\' || bytes[colon + 1] == b'/')
        {
            1
        } else {
            return None;
        };
    let users_start = colon + 1 + sep1_len;
    if users_start + 6 > bytes.len()
        || !bytes[users_start..users_start + 5].eq_ignore_ascii_case(b"users")
    {
        return None;
    }
    let after_users = users_start + 5;
    let sep2_len = if after_users + 1 < bytes.len()
        && bytes[after_users] == b'\\'
        && bytes[after_users + 1] == b'\\'
    {
        2
    } else if after_users < bytes.len()
        && (bytes[after_users] == b'\\' || bytes[after_users] == b'/')
    {
        1
    } else {
        return None;
    };
    let name_start = after_users + sep2_len;
    let mut name_end = name_start;
    while name_end < bytes.len()
        && !matches!(
            bytes[name_end],
            b'\\'
                | b'/'
                | b' '
                | b'\t'
                | b'\r'
                | b'\n'
                | b'"'
                | b'\''
                | b','
                | b';'
                | b')'
                | b']'
                | b'>'
        )
    {
        name_end += 1;
    }
    let uname = &input[name_start..name_end];
    if uname.is_empty()
        || uname.eq_ignore_ascii_case("public")
        || uname.eq_ignore_ascii_case("default")
        || uname.eq_ignore_ascii_case("all")
    {
        return None;
    }
    Some((colon - 1, name_end))
}

#[inline]
fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~' | b'+')
}

#[inline]
fn try_match_wisp_token(bytes: &[u8], i: usize) -> Option<(usize, &'static str)> {
    if i + 8 > bytes.len() || bytes[i + 1] != b'i' {
        return None;
    }
    let replacement = if bytes[i..].starts_with(b"wisp_at_") {
        "[REDACTED_WISP_ACCESS_TOKEN]"
    } else if bytes[i..].starts_with(b"wisp_rt_") {
        "[REDACTED_WISP_REFRESH_TOKEN]"
    } else {
        return None;
    };
    let mut end = i + 8;
    while end < bytes.len() && is_token_char(bytes[end]) {
        end += 1;
    }
    Some((end, replacement))
}

/// Returns true when the text immediately preceding `"Basic "` is an explicit HTTP auth header
/// prefix (`Authorization:`, `Proxy-Authorization:`, `WWW-Authenticate:`, etc.).
fn has_explicit_auth_header_prefix(prefix: &str) -> bool {
    let trimmed =
        prefix.trim_end_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\''));
    let Some(before_sep) = trimmed
        .strip_suffix(':')
        .or_else(|| trimmed.strip_suffix('='))
    else {
        return false;
    };
    let key = before_sep
        .trim_end_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\''))
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
        .next()
        .unwrap_or("");
    key.eq_ignore_ascii_case("authorization")
        || key.eq_ignore_ascii_case("proxy-authorization")
        || key.eq_ignore_ascii_case("www-authenticate")
}

/// Returns true when a bare token following `"Basic "` looks like an RFC 7617 Base64 `user:pass`
/// credential or opaque base64 secret, while sparing benign English words in hardware/driver names
/// (e.g., `"Microsoft Basic Render Driver"`, `"Microsoft Basic Display Adapter"`).
fn looks_like_basic_auth_credential(tok: &str) -> bool {
    if tok.len() < 4
        || !tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return false;
    }
    // Check RFC 7617 Base64 decode -> printable UTF-8 containing `:` (e.g. `dXNlcjpwYXNz` -> `user:pass`).
    let try_decode = |bytes: Vec<u8>| -> bool {
        if let Ok(s) = std::str::from_utf8(&bytes) {
            s.contains(':') && s.bytes().all(|b| (0x20..=0x7E).contains(&b) || b == b'\t')
        } else {
            false
        }
    };
    if let Ok(dec) = base64::engine::general_purpose::STANDARD.decode(tok)
        && try_decode(dec)
    {
        return true;
    }
    if let Ok(dec) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(tok)
        && try_decode(dec)
    {
        return true;
    }
    if let Ok(dec) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(tok)
        && try_decode(dec)
    {
        return true;
    }
    // Explicit base64 padding (e.g., `YWJjZA==`) or long high-entropy token (`>= 16` chars with digits/symbols).
    if tok.len() >= 8 && tok.ends_with('=') {
        return true;
    }
    tok.len() >= 16
        && tok
            .bytes()
            .any(|b| b.is_ascii_digit() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

/// Returns `true` iff `tok` is an exact, closed `[REDACTED]` or `[REDACTED_<TAG>]`
/// placeholder containing only uppercase ASCII letters, digits, and underscores in `<TAG>`
/// (no whitespace, newlines, delimiters, or trailing suffix chars after `]`).
#[inline]
fn is_redacted_placeholder(tok: &str) -> bool {
    let Some(inner) = tok
        .strip_prefix("[REDACTED")
        .and_then(|s| s.strip_suffix(']'))
    else {
        return false;
    };
    if inner.is_empty() {
        return true;
    }
    let Some(tag) = inner.strip_prefix('_') else {
        return false;
    };
    !tag.is_empty()
        && tag.len() <= 48
        && tag
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && tag.bytes().any(|b| b.is_ascii_uppercase())
}

#[inline]
fn is_bearer_token_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b'}' | b']' | b')')
}

#[inline]
fn is_named_secret_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'&' | b',' | b'}' | b']' | b';' | b')')
}

/// Scan a bounded unquoted value span starting at `start` up to the first delimiter byte.
/// Balanced `[`..`]` pairs opened inside the value are included as part of the value so both
/// valid `[REDACTED...]` placeholders and concatenated suffixes like `[REDACTED]real_secret_tail`
/// are captured in full without consuming an enclosing outer `]`, while ALWAYS stopping at
/// whitespace, newlines, or any other delimiter.
#[inline]
fn scan_unquoted_value_end(bytes: &[u8], start: usize, is_delim: fn(u8) -> bool) -> usize {
    let mut end = start;
    let mut bracket_depth = 0_usize;
    while end < bytes.len() {
        let b = bytes[end];
        if b == b'[' {
            bracket_depth += 1;
            end += 1;
            continue;
        }
        if b == b']' && bracket_depth > 0 {
            bracket_depth -= 1;
            end += 1;
            continue;
        }
        if is_delim(b) {
            break;
        }
        end += 1;
    }
    end
}

enum BearerOrBasicMatch {
    SkipClean(usize),
    Redact {
        val_start: usize,
        val_end: usize,
        replacement: &'static str,
    },
}

#[inline]
fn try_match_bearer_or_basic(input: &str, bytes: &[u8], i: usize) -> Option<BearerOrBasicMatch> {
    if i + 6 > bytes.len() || (i > 0 && bytes[i - 1].is_ascii_alphanumeric()) {
        return None;
    }
    let b1 = bytes[i + 1] | 0x20;
    let scheme_len = if b1 == b'e'
        && i + 7 <= bytes.len()
        && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
        && (bytes[i + 6] == b' ' || bytes[i + 6] == b'\t')
    {
        6
    } else if b1 == b'a'
        && bytes[i..i + 5].eq_ignore_ascii_case(b"basic")
        && (bytes[i + 5] == b' ' || bytes[i + 5] == b'\t')
    {
        5
    } else {
        return None;
    };

    let mut tok_start = i + scheme_len + 1;
    while tok_start < bytes.len() && (bytes[tok_start] == b' ' || bytes[tok_start] == b'\t') {
        tok_start += 1;
    }
    let tok_end = scan_unquoted_value_end(bytes, tok_start, is_bearer_token_delim);
    if tok_end == tok_start {
        return None;
    }
    let tok = &input[tok_start..tok_end];
    // Keep scrubbing idempotent ONLY for exact, closed `[REDACTED...]` placeholders
    // immediately terminated by EOF or a bearer delimiter (never crossing whitespace/newlines
    // or skipping concatenated suffix chars like `[REDACTED]real_secret_tail`).
    if is_redacted_placeholder(tok) {
        return Some(BearerOrBasicMatch::SkipClean(tok_end));
    }
    if scheme_len == 6 {
        // Always redact `Bearer <token>` fail-closed; preserve specific Wisp token placeholder
        // when the Bearer token itself is a pure `wisp_at_*` / `wisp_rt_*` token.
        let replacement = if tok.starts_with("wisp_at_")
            && tok.as_bytes()[8..].iter().all(|&b| is_token_char(b))
        {
            "[REDACTED_WISP_ACCESS_TOKEN]"
        } else if tok.starts_with("wisp_rt_")
            && tok.as_bytes()[8..].iter().all(|&b| is_token_char(b))
        {
            "[REDACTED_WISP_REFRESH_TOKEN]"
        } else {
            "[REDACTED]"
        };
        return Some(BearerOrBasicMatch::Redact {
            val_start: tok_start,
            val_end: tok_end,
            replacement,
        });
    }
    // Redact `Basic <cred>` when under an explicit auth header, matching RFC 7617 Base64
    // credential shape, or carrying a malformed/suffixed `[REDACTED...` prefix; preserve benign
    // names like `Microsoft Basic Render Driver`.
    if has_explicit_auth_header_prefix(&input[..i])
        || looks_like_basic_auth_credential(tok)
        || tok.starts_with("[REDACTED")
    {
        return Some(BearerOrBasicMatch::Redact {
            val_start: tok_start,
            val_end: tok_end,
            replacement: "[REDACTED]",
        });
    }
    None
}

#[inline]
fn is_b64url_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Match 3-part compact JWS/JWT tokens (`eyJ<hdr>.eyJ<pay>.<sig>`).
#[inline]
fn try_match_compact_jws(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 25 > bytes.len() || bytes[i + 1] != b'y' || bytes[i + 2] != b'J' {
        return None;
    }
    if i > 0 && is_b64url_char(bytes[i - 1]) {
        return None;
    }
    let mut p1 = i + 3;
    while p1 < bytes.len() && is_b64url_char(bytes[p1]) {
        p1 += 1;
    }
    if p1 <= i + 6 || p1 >= bytes.len() || bytes[p1] != b'.' {
        return None;
    }
    let s2 = p1 + 1;
    if !bytes[s2..].starts_with(b"eyJ") {
        return None;
    }
    let mut p2 = s2 + 3;
    while p2 < bytes.len() && is_b64url_char(bytes[p2]) {
        p2 += 1;
    }
    if p2 <= s2 + 6 || p2 >= bytes.len() || bytes[p2] != b'.' {
        return None;
    }
    let s3 = p2 + 1;
    let mut p3 = s3;
    while p3 < bytes.len() && is_b64url_char(bytes[p3]) {
        p3 += 1;
    }
    if p3 > s3 + 8 { Some(p3) } else { None }
}

/// Match one of the 23 named secret/credential/account keys using 2-byte ASCII dispatch.
#[inline]
fn match_named_secret_key_len(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 5 > bytes.len() {
        return None;
    }
    if i > 0 {
        let prev = bytes[i - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-' {
            return None;
        }
    }
    let rest = &bytes[i..];
    match (bytes[i] | 0x20, bytes[i + 1] | 0x20) {
        (b'a', b'c') => {
            if rest.len() >= 12 && rest[..12].eq_ignore_ascii_case(b"access_token") {
                Some(12)
            } else if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case(b"account_id") {
                Some(10)
            } else {
                None
            }
        }
        (b'a', b'u') => {
            (rest.len() >= 10 && rest[..10].eq_ignore_ascii_case(b"auth_token")).then_some(10)
        }
        (b'a', b'p') => {
            if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"api_key") {
                Some(7)
            } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"apikey") {
                Some(6)
            } else {
                None
            }
        }
        (b'c', b'o') => {
            if rest.len() >= 13 && rest[..13].eq_ignore_ascii_case(b"code_verifier") {
                Some(13)
            } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"cookie") {
                Some(6)
            } else {
                None
            }
        }
        (b'c', b'l') => {
            (rest.len() >= 13 && rest[..13].eq_ignore_ascii_case(b"client_secret")).then_some(13)
        }
        (b'l', b'i') => {
            (rest.len() >= 13 && rest[..13].eq_ignore_ascii_case(b"license_token")).then_some(13)
        }
        (b'p', b'a') => {
            if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"password") {
                Some(8)
            } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"passwd") {
                Some(6)
            } else {
                None
            }
        }
        (b'p', b'u') => rest[..5].eq_ignore_ascii_case(b"puuid").then_some(5),
        (b'r', b'e') => {
            (rest.len() >= 13 && rest[..13].eq_ignore_ascii_case(b"refresh_token")).then_some(13)
        }
        (b'r', b'i') => {
            (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"riot_id")).then_some(7)
        }
        (b's', b'e') => {
            if rest.len() >= 13 && rest[..13].eq_ignore_ascii_case(b"session_token") {
                Some(13)
            } else if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case(b"set-cookie") {
                Some(10)
            } else if rest.len() >= 6 && rest[..6].eq_ignore_ascii_case(b"secret") {
                Some(6)
            } else {
                None
            }
        }
        (b's', b't') => {
            if rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"steam_id") {
                Some(8)
            } else if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"steamid") {
                Some(7)
            } else {
                None
            }
        }
        (b't', b'o') => rest[..5].eq_ignore_ascii_case(b"token").then_some(5),
        (b'u', b's') => {
            (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"user_id")).then_some(7)
        }
        (b'x', _) => {
            if rest.len() >= 12
                && (rest[..12].eq_ignore_ascii_case(b"x-wisp-token")
                    || rest[..12].eq_ignore_ascii_case(b"x_wisp_token"))
            {
                Some(12)
            } else {
                None
            }
        }
        _ => None,
    }
}

enum NamedSecretMatch {
    SkipClean(usize),
    Redact {
        val_start: usize,
        val_end: usize,
        advance_to: usize,
    },
}

#[inline]
fn try_match_named_secret_field(input: &str, bytes: &[u8], i: usize) -> Option<NamedSecretMatch> {
    let key_len = match_named_secret_key_len(bytes, i)?;
    let mut j = i + key_len;
    // Optional closing quote around JSON key
    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
        j += 1;
    }
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j >= bytes.len() || (bytes[j] != b':' && bytes[j] != b'=') {
        return None;
    }
    j += 1;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
        let quote = bytes[j];
        j += 1;
        let val_start = j;
        while j < bytes.len() && bytes[j] != quote && bytes[j] != b'\n' && bytes[j] != b'\r' {
            j += 1;
        }
        if j > val_start {
            let advance_to = if j < bytes.len() && bytes[j] == quote {
                j + 1
            } else {
                j
            };
            if is_redacted_placeholder(&input[val_start..j]) {
                return Some(NamedSecretMatch::SkipClean(advance_to));
            }
            return Some(NamedSecretMatch::Redact {
                val_start,
                val_end: j,
                advance_to,
            });
        }
        return None;
    }

    let val_start = j;
    let val_end = scan_unquoted_value_end(bytes, val_start, is_named_secret_delim);
    if val_end > val_start {
        if is_redacted_placeholder(&input[val_start..val_end]) {
            return Some(NamedSecretMatch::SkipClean(val_end));
        }
        return Some(NamedSecretMatch::Redact {
            val_start,
            val_end,
            advance_to: val_end,
        });
    }
    None
}

#[inline]
fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

#[inline]
fn is_email_domain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

#[inline]
fn has_valid_email_domain_after(input: &str, bytes: &[u8], at: usize) -> Option<usize> {
    let mut dom_end = at + 1;
    while dom_end < bytes.len() && is_email_domain(bytes[dom_end]) {
        dom_end += 1;
    }
    while dom_end > at + 1 && bytes[dom_end - 1] == b'.' {
        dom_end -= 1;
    }
    let domain = &input[at + 1..dom_end];
    let valid_domain = domain.rsplit_once('.').is_some_and(|(host, tld)| {
        !host.is_empty()
            && tld.len() >= 2
            && tld.len() <= 16
            && tld.bytes().all(|b| b.is_ascii_alphabetic())
    });
    valid_domain.then_some(dom_end)
}

#[inline]
fn try_match_email_at(
    input: &str,
    bytes: &[u8],
    at: usize,
    last_copied: usize,
) -> Option<(usize, usize)> {
    let mut local_start = at;
    while local_start > last_copied && is_email_local(bytes[local_start - 1]) {
        local_start -= 1;
    }
    if local_start == at {
        return None;
    }
    let dom_end = has_valid_email_domain_after(input, bytes, at)?;
    Some((local_start, dom_end))
}

#[inline]
fn is_uuid_at(bytes: &[u8], start: usize) -> bool {
    if start + 36 > bytes.len() {
        return false;
    }
    if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        return false;
    }
    if start + 36 < bytes.len() && bytes[start + 36].is_ascii_alphanumeric() {
        return false;
    }
    for (idx, &b) in bytes[start..start + 36].iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Match 36-char RFC 4122 UUIDs anchored at the first `-` byte (offset +8).
#[inline]
fn try_match_uuid_at_dash(
    input: &str,
    bytes: &[u8],
    dash: usize,
    last_copied: usize,
) -> Option<(usize, usize)> {
    if dash < last_copied + 8 || dash + 28 > bytes.len() {
        return None;
    }
    // Fast-reject non-UUID hyphens (dates, CLI flags, prose) before scanning hex digits.
    if bytes[dash + 5] != b'-' || bytes[dash + 10] != b'-' || bytes[dash + 15] != b'-' {
        return None;
    }
    let start = dash - 8;
    if !is_uuid_at(bytes, start) {
        return None;
    }
    // Preserve email-over-UUID precedence (e.g., `<uuid>@example.com` -> `[REDACTED_EMAIL]`).
    let mut probe = start + 36;
    while probe < bytes.len() && is_email_local(bytes[probe]) {
        probe += 1;
    }
    if probe < bytes.len()
        && bytes[probe] == b'@'
        && has_valid_email_domain_after(input, bytes, probe).is_some()
    {
        return None;
    }
    Some((start, start + 36))
}

// ── Bounded Rotating Log File & Scrubbing Tee Writer for `tracing_subscriber` ───────────────

fn open_shared_append_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode(LOG_FILE_SHARE_MODE)
        .open(path)
}

fn open_shared_truncate_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .share_mode(LOG_FILE_SHARE_MODE)
        .open(path)
}

fn query_handle_file_info(file: &File) -> io::Result<(u64, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file.as_raw_handle()` is a valid open Win32 file handle for the duration of this call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|err| io::Error::other(format!("GetFileInformationByHandle failed: {err}")))?;
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    Ok((size, info.nNumberOfLinks))
}

/// Bounded append writer enforcing a strict per-file size cap across multiple Wisp processes
/// (daemon, `--app-window`, overlay) using a cached Win32 named mutex (`Local\WispLogLock_*`),
/// a persistent shared append handle (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`),
/// and an 8-byte pagefile-backed rotation generation counter (`Local\WispLogGen_*`).
///
/// Queries live file size directly from the open handle via `GetFileInformationByHandle` (zero
/// `CreateFileW` per line), immediately reopens on sibling rotation (`generation` change or
/// `nNumberOfLinks == 0`), and emits zero disk I/O while idle.
pub struct BoundedRotatingLogFile {
    active_path: PathBuf,
    prev_path: PathBuf,
    max_bytes: u64,
    mutex: CachedCrossProcessMutex,
    generation: Option<SharedLogGeneration>,
    observed_gen: u64,
    file: Option<File>,
}

impl BoundedRotatingLogFile {
    pub fn open(active_path: PathBuf, prev_path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = active_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mutex = CachedCrossProcessMutex::open_for_path(&active_path)?;
        let generation = SharedLogGeneration::open_for_path(&active_path);
        let (file, observed_gen) = {
            let _xproc = mutex.lock(LOG_MUTEX_WAIT_MS)?;
            let current_bytes = fs::metadata(&active_path).map_or(0, |m| m.len());
            if current_bytes > max_bytes {
                rotate_or_truncate(&active_path, &prev_path, max_bytes)?;
                if let Some(ref g) = generation {
                    let _ = g.bump();
                }
            }
            let file = open_shared_append_file(&active_path)?;
            let observed_gen = generation.as_ref().map_or(0, SharedLogGeneration::load);
            (file, observed_gen)
        };
        Ok(Self {
            active_path,
            prev_path,
            max_bytes,
            mutex,
            generation,
            observed_gen,
            file: Some(file),
        })
    }

    pub fn write_bounded(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() || self.max_bytes == 0 {
            return Ok(());
        }
        let cap = self.max_bytes as usize;
        let payload = utf8_tail_slice(data, cap);

        let _xproc = self.mutex.lock(LOG_MUTEX_WAIT_MS)?;

        let current_gen = self
            .generation
            .as_ref()
            .map_or(0, SharedLogGeneration::load);
        let mut need_reopen =
            self.file.is_none() || self.generation.is_none() || current_gen != self.observed_gen;
        let mut current_bytes = 0_u64;

        if !need_reopen && let Some(ref f) = self.file {
            match query_handle_file_info(f) {
                Ok((size, links)) if links > 0 => {
                    current_bytes = size;
                }
                _ => {
                    need_reopen = true;
                }
            }
        }

        if need_reopen {
            self.file = None;
            let reopened = open_shared_append_file(&self.active_path)?;
            current_bytes = query_handle_file_info(&reopened)
                .map(|(size, _)| size)
                .unwrap_or_else(|_| fs::metadata(&self.active_path).map_or(0, |m| m.len()));
            self.file = Some(reopened);
            self.observed_gen = current_gen;
        }

        if current_bytes.saturating_add(payload.len() as u64) > self.max_bytes {
            // Close our own handle before rotating so rename never contends with ourselves.
            self.file = None;
            rotate_or_truncate(&self.active_path, &self.prev_path, self.max_bytes)?;
            let next_gen = self
                .generation
                .as_ref()
                .map_or(self.observed_gen.wrapping_add(1), SharedLogGeneration::bump);
            self.observed_gen = next_gen;
            // Reopen with `truncate(true)` (fail-closed) while preserving `FILE_SHARE_DELETE`
            // so a failed rotation/truncation can never silently append past `max_bytes`.
            {
                let mut fresh = open_shared_truncate_file(&self.active_path)?;
                fresh.write_all(payload)?;
                fresh.flush()?;
            }
            // Re-establish the persistent `FILE_APPEND_DATA` handle for subsequent writes so
            // sibling processes sharing `active_path` always append atomically at EOF.
            self.file = Some(open_shared_append_file(&self.active_path)?);
            return Ok(());
        }

        let f = self
            .file
            .as_mut()
            .expect("persistent log handle initialized above");
        f.write_all(payload)?;
        f.flush()?;
        Ok(())
    }
}

fn rotate_or_truncate(active_path: &Path, prev_path: &Path, max_bytes: u64) -> io::Result<()> {
    // If the active file itself somehow exceeded `max_bytes` before rotation (e.g. legacy file),
    // clamp what lands in `prev_path` to its last `max_bytes` UTF-8-safe tail.
    let active_len = fs::metadata(active_path).map_or(0, |m| m.len());
    if active_len > max_bytes {
        if let Ok(mut src) = OpenOptions::new()
            .read(true)
            .share_mode(LOG_FILE_SHARE_MODE)
            .open(active_path)
        {
            let start = active_len - max_bytes;
            if src.seek(SeekFrom::Start(start)).is_ok() {
                let mut buf = vec![0_u8; max_bytes as usize];
                if let Ok(n) = src.read(&mut buf) {
                    buf.truncate(n);
                    let tail = utf8_tail_slice(&buf, max_bytes as usize);
                    if let Ok(mut dst) = open_shared_truncate_file(prev_path) {
                        let _ = dst.write_all(tail);
                        let _ = dst.flush();
                    }
                }
            }
        }
        let _ = open_shared_truncate_file(active_path)?;
        return Ok(());
    }

    // Prefer atomic POSIX-semantics rename directly over `prev_path` (works on Windows 10/11 NTFS
    // even if a sibling process still holds a `FILE_SHARE_DELETE` handle to the prior `prev_path`).
    if fs::rename(active_path, prev_path).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(prev_path);
    if fs::rename(active_path, prev_path).is_err() {
        let _ = open_shared_truncate_file(active_path)?;
    }
    Ok(())
}

#[derive(Clone)]
struct TeeWriterFactory {
    file: Option<Arc<Mutex<BoundedRotatingLogFile>>>,
    write_stderr: bool,
}

struct TeeWriter {
    file: Option<Arc<Mutex<BoundedRotatingLogFile>>>,
    write_stderr: bool,
    buf: Vec<u8>,
    discard_until_newline: bool,
}

impl TeeWriter {
    fn flush_scrubbed(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        {
            let raw = String::from_utf8_lossy(&self.buf);
            let scrubbed = scrub_sensitive_text_cow(&raw);
            if self.write_stderr {
                let _ = io::stderr().write_all(scrubbed.as_bytes());
            }
            if let Some(ref f) = self.file {
                match f.lock() {
                    Ok(mut guard) => {
                        if let Err(err) = guard.write_bounded(scrubbed.as_bytes()) {
                            let errs = LOG_TEE_WRITE_ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
                            LOG_DROPPED_FILE_WRITES.fetch_add(1, Ordering::Relaxed);
                            if errs == 1 || errs.is_multiple_of(64) {
                                let safe_err =
                                    scrub_sensitive_text(&cap_utf8_prefix(&err.to_string(), 256));
                                let _ = writeln!(
                                    io::stderr(),
                                    "[wisp] wisp.log write skipped (fail-closed, errors={errs}): {safe_err}"
                                );
                            }
                        }
                    }
                    Err(_) => {
                        LOG_TEE_WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
                        LOG_DROPPED_FILE_WRITES.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        self.buf.clear();
    }
}

impl<'a> MakeWriter<'a> for TeeWriterFactory {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.as_ref().map(Arc::clone),
            write_stderr: self.write_stderr,
            buf: Vec::with_capacity(256),
            discard_until_newline: false,
        }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        const TRUNC_SUFFIX: &[u8] = b" ... [truncated]\n";
        let max_body = MAX_TEE_RECORD_BYTES.saturating_sub(TRUNC_SUFFIX.len());
        let mut cursor = 0_usize;
        while cursor < buf.len() {
            let slice = &buf[cursor..];
            if self.discard_until_newline {
                if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                    self.discard_until_newline = false;
                    cursor += nl + 1;
                    continue;
                }
                return Ok(buf.len());
            }
            if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                let line_part = &slice[..=nl];
                let avail = max_body.saturating_sub(self.buf.len());
                if line_part.len() <= avail + 1 {
                    self.buf.extend_from_slice(line_part);
                } else {
                    self.buf.extend_from_slice(&line_part[..avail]);
                    self.buf.extend_from_slice(TRUNC_SUFFIX);
                }
                self.flush_scrubbed();
                cursor += nl + 1;
            } else {
                let avail = max_body.saturating_sub(self.buf.len());
                if slice.len() <= avail {
                    self.buf.extend_from_slice(slice);
                } else {
                    self.buf.extend_from_slice(&slice[..avail]);
                    self.buf.extend_from_slice(TRUNC_SUFFIX);
                    self.flush_scrubbed();
                    self.discard_until_newline = true;
                }
                break;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_scrubbed();
        if self.write_stderr {
            let _ = io::stderr().flush();
        }
        Ok(())
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        self.flush_scrubbed();
    }
}

fn open_log_file() -> Option<Arc<Mutex<BoundedRotatingLogFile>>> {
    let dir = default_logs_dir();
    let active = dir.join("wisp.log");
    let prev = dir.join("wisp.prev.log");
    match BoundedRotatingLogFile::open(active, prev, MAX_LOG_ROTATE_BYTES) {
        Ok(rotating) => Some(Arc::new(Mutex::new(rotating))),
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "[wisp] file logging disabled (fail-closed): {}",
                scrub_sensitive_text(&err.to_string())
            );
            None
        }
    }
}

fn filter_for_debug(debug_enabled: bool) -> EnvFilter {
    if let Ok(env_filter) = EnvFilter::try_from_default_env() {
        return env_filter;
    }
    if debug_enabled {
        EnvFilter::new("debug,winit=info,calloop=info")
    } else {
        EnvFilter::new("info")
    }
}

/// Initialize tracing with optional file logging (`write_to_file = false` for quiet soak CLI runs
/// so `GetProcessIoCounters` measures strictly 0 B/s idle disk I/O).
pub fn init_logging(debug_enabled: bool, write_to_file: bool, write_stderr: bool) {
    let filter = filter_for_debug(debug_enabled);
    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let _ = RELOAD_HANDLE.set(reload_handle);

    let writer = TeeWriterFactory {
        file: if write_to_file { open_log_file() } else { None },
        write_stderr,
    };

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(writer);

    let _ = tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .try_init();
}

/// Toggle `debug` vs `info` log verbosity live without restarting the app.
pub fn set_debug_logging(enabled: bool) {
    if let Some(handle) = RELOAD_HANDLE.get() {
        let next = if enabled {
            EnvFilter::new("debug,winit=info,calloop=info")
        } else {
            EnvFilter::new("info")
        };
        let _ = handle.reload(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_sensitive_text_redacts_all_secret_and_pii_patterns() {
        let sample = concat!(
            "Path=C:\\Users\\AliceGamer\\AppData\\Local\\Wisp\\license.token\n",
            "Posix=c:/users/alicegamer/Videos/Wisp/clip.mp4\n",
            "Access=wisp_at_abc123XYZ_secretToken99\n",
            "Refresh=wisp_rt_987654321_secretRefresh\n",
            "Header: Authorization: Bearer super_secret_bearer_123456\n",
            "JWS=eyJhbGciOiJFZERTQSIsImtpZCI6Indpc3AtZWQyNTUxOS12MSJ9.eyJzdWIiOiJ1c3JfMSIsInRpZXIiOiJwcm8ifQ.abcDEF1234567890_signature\n",
            "Email=tester.name+beta@wispreplay.com\n",
            "Subject=a504de2a-5aac-5b1c-968a-be06b31dca02\n",
            "Body={\"code_verifier\":\"my_pkce_verifier_secret_value_12345\",\"auth_token\":\"deadbeef1234\"}\n",
            "Benign: RTX 4080 · 1920x1080@160 FPS · UMD 32.0.15.6636 · H.264/HEVC/AV1 · v0.1.0\n",
        );

        let cleaned = scrub_sensitive_text(sample);

        assert!(
            !cleaned.contains("AliceGamer") && !cleaned.contains("alicegamer"),
            "Windows username must be redacted: {cleaned}"
        );
        assert!(
            cleaned.contains("%USERPROFILE%\\AppData\\Local\\Wisp"),
            "Windows path prefix should normalize to %USERPROFILE%: {cleaned}"
        );
        assert!(
            !cleaned.contains("wisp_at_") && cleaned.contains("[REDACTED_WISP_ACCESS_TOKEN]"),
            "wisp_at_* token must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("wisp_rt_") && cleaned.contains("[REDACTED_WISP_REFRESH_TOKEN]"),
            "wisp_rt_* token must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("super_secret_bearer_123456")
                && cleaned.contains("Authorization: Bearer [REDACTED]"),
            "Authorization Bearer header must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("eyJhbGciOi") && cleaned.contains("[REDACTED_JWS]"),
            "Compact JWS must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("tester.name+beta@wispreplay.com")
                && cleaned.contains("[REDACTED_EMAIL]"),
            "Email address must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("a504de2a-5aac-5b1c-968a-be06b31dca02")
                && cleaned.contains("[REDACTED_PUUID]"),
            "Riot PUUID/Subject must be redacted: {cleaned}"
        );
        assert!(
            !cleaned.contains("my_pkce_verifier_secret_value_12345")
                && !cleaned.contains("deadbeef1234"),
            "Named secret fields must be redacted: {cleaned}"
        );
        // Benign hardware / telemetry lines MUST remain intact for debugging!
        assert!(
            cleaned.contains(
                "RTX 4080 · 1920x1080@160 FPS · UMD 32.0.15.6636 · H.264/HEVC/AV1 · v0.1.0"
            ),
            "Benign hardware/telemetry details must NOT be mangled: {cleaned}"
        );
    }

    #[test]
    fn scrub_sensitive_text_redacts_json_escaped_paths_basic_auth_and_account_fields() {
        let sample = concat!(
            r#"{"path":"C:\\Users\\AliceSecret\\AppData\\Local\\Wisp","x-wisp-token":"deadbeef9988","#,
            r#""account_id":"acct_424242","steam_id":"76561198000000000","password":"hunter2","#,
            r#""hdr":"Basic dXNlcjpwYXNz","query":"?token=qs_secret_99"}"#,
        );
        let cleaned = scrub_sensitive_text(sample);
        for leaked in [
            "AliceSecret",
            "deadbeef9988",
            "acct_424242",
            "76561198000000000",
            "hunter2",
            "dXNlcjpwYXNz",
            "qs_secret_99",
        ] {
            assert!(
                !cleaned.contains(leaked),
                "sensitive token `{leaked}` leaked in scrubbed output: {cleaned}"
            );
        }
        assert!(cleaned.contains("%USERPROFILE%"));
        assert!(cleaned.contains("Basic [REDACTED]"));
    }

    #[test]
    fn scrub_sensitive_text_preserves_windows_basic_gpu_names_and_is_idempotent() {
        let benign = "GPU: Microsoft Basic Render Driver · Microsoft Basic Display Adapter";
        let once = scrub_sensitive_text(benign);
        let twice = scrub_sensitive_text(&once);
        assert_eq!(once, benign);
        assert_eq!(twice, benign);

        let creds = concat!(
            "Authorization: Bearer top_secret_tok\n",
            "Authorization: Basic raw_secret_word\n",
            "hdr=\"Basic dXNlcjpwYXNz\"\n",
            "pad=Basic YWJjZA==\n",
        );
        let s1 = scrub_sensitive_text(creds);
        let s2 = scrub_sensitive_text(&s1);
        let s3 = scrub_sensitive_text(&s2);
        assert_eq!(
            s1, s2,
            "repeated scrubbing must be idempotent (no `]]` growth)"
        );
        assert_eq!(s2, s3);
        assert!(s1.contains("Authorization: Bearer [REDACTED]"));
        assert!(s1.contains("Authorization: Basic [REDACTED]"));
        assert!(s1.contains("hdr=\"Basic [REDACTED]\""));
        assert!(s1.contains("pad=Basic [REDACTED]"));
        assert!(!s1.contains("[REDACTED]]"));
    }

    #[test]
    fn scrub_sensitive_text_redacts_current_user_home_dir_case_insensitively() {
        if let Some(home) = dirs::home_dir() {
            let mixed = format!(
                "clips_dir = \"{}\\\\Videos\\\\Wisp\"",
                home.to_string_lossy().to_uppercase()
            );
            let cleaned = scrub_sensitive_text(&mixed);
            assert!(
                cleaned.contains("%USERPROFILE%"),
                "Current user's %USERPROFILE% must be redacted case-insensitively: {cleaned}"
            );
        }
    }

    #[test]
    fn bounded_rotating_log_and_crash_file_enforce_hard_size_caps() {
        let tmp = std::env::temp_dir().join(format!("wisp_log_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev = tmp.join("wisp.prev.log");
        let cap = 2048_u64;
        let mut rotating = BoundedRotatingLogFile::open(active.clone(), prev.clone(), cap).unwrap();

        // Write >5x the cap across many log lines and prove both active & prev never exceed cap.
        for i in 0..120 {
            let line = format!("INFO line={i:04} payload=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
            rotating.write_bounded(line.as_bytes()).unwrap();
            assert!(
                fs::metadata(&active).unwrap().len() <= cap,
                "active log exceeded cap at line {i}"
            );
            if prev.exists() {
                assert!(
                    fs::metadata(&prev).unwrap().len() <= cap,
                    "prev log exceeded cap at line {i}"
                );
            }
        }
        assert!(prev.exists(), "rotation must populate wisp.prev.log");
        let active_txt = fs::read_to_string(&active).unwrap();
        assert!(active_txt.contains("line=0119"));

        // Repeated crash writes >5x cap must keep crash.log strictly bounded and keep newest panic.
        let crash = tmp.join("crash.log");
        let crash_cap = 1024_u64;
        for i in 0..25 {
            let rec = format!(
                "=== WISP PANIC #{i:02} ===\nMessage: crash details bbbbbbbbbbbbbbbbbbbbbbbb\n"
            );
            append_bounded_file(&crash, rec.as_bytes(), crash_cap).unwrap();
            assert!(
                fs::metadata(&crash).unwrap().len() <= crash_cap,
                "crash.log exceeded cap at panic {i}"
            );
        }
        let crash_txt = fs::read_to_string(&crash).unwrap();
        assert!(crash_txt.contains("WISP PANIC #24"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitized_panic_report_never_leaks_tokens_or_username_to_stderr_or_crash_log() {
        let tmp = std::env::temp_dir().join(format!("wisp_panic_scrub_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let crash = tmp.join("crash.log");

        let mut stderr_buf = Vec::<u8>::new();
        let report = write_sanitized_panic_report(
            "test-role",
            r"C:\Users\AlicePanic\src\engine.rs:42:5",
            "boom wisp_at_panicSecret99 Authorization: Bearer panic_bearer_77 dev@secret.org",
            r"   0: replay_app::foo at C:\Users\AlicePanic\src\main.rs:99",
            &crash,
            MAX_CRASH_LOG_BYTES,
            &mut stderr_buf,
        );

        let stderr_str = String::from_utf8(stderr_buf).unwrap();
        let persisted = fs::read_to_string(&crash).unwrap();
        assert_eq!(report, stderr_str);
        assert_eq!(persisted, stderr_str);

        for secret in [
            "AlicePanic",
            "wisp_at_panicSecret99",
            "panic_bearer_77",
            "dev@secret.org",
        ] {
            assert!(
                !stderr_str.contains(secret),
                "raw panic secret `{secret}` leaked to stderr:\n{stderr_str}"
            );
            assert!(
                !persisted.contains(secret),
                "raw panic secret `{secret}` leaked to crash.log:\n{persisted}"
            );
        }
        assert!(stderr_str.contains("%USERPROFILE%"));
        assert!(stderr_str.contains("[REDACTED_WISP_ACCESS_TOKEN]"));
        assert!(stderr_str.contains("Authorization: Bearer [REDACTED]"));
        assert!(stderr_str.contains("[REDACTED_EMAIL]"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_writers_respect_cross_process_log_lock_and_size_caps() {
        let tmp = std::env::temp_dir().join(format!("wisp_xproc_log_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev = tmp.join("wisp.prev.log");
        let cap = 2048_u64;

        let mut threads = Vec::new();
        for worker_id in 0..6_u32 {
            let a = active.clone();
            let p = prev.clone();
            threads.push(std::thread::spawn(move || {
                let mut log = BoundedRotatingLogFile::open(a, p, cap).unwrap();
                for seq in 0..40_u32 {
                    let line = format!(
                        "INFO worker={worker_id} seq={seq:03} body=zzzzzzzzzzzzzzzzzzzzzzzzzzzz\n"
                    );
                    log.write_bounded(line.as_bytes()).unwrap();
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }

        assert!(fs::metadata(&active).unwrap().len() <= cap);
        assert!(prev.exists());
        assert!(fs::metadata(&prev).unwrap().len() <= cap);
        assert!(std::str::from_utf8(&fs::read(&active).unwrap()).is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn panic_report_caps_oversized_fields_and_tee_writer_caps_no_newline_records() {
        let tmp = std::env::temp_dir().join(format!("wisp_panic_tee_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let crash = tmp.join("crash.log");
        let huge_payload = format!("secret wisp_at_bigPanicTok99 {}", "P".repeat(256 * 1024));
        let huge_bt = "B".repeat(256 * 1024);
        let mut stderr_buf = Vec::<u8>::new();
        let report = write_sanitized_panic_report(
            "cap-test",
            r"C:\Users\AliceBig\src\main.rs:1:1",
            &huge_payload,
            &huge_bt,
            &crash,
            MAX_CRASH_LOG_BYTES,
            &mut stderr_buf,
        );
        assert!(
            report.len() < 48 * 1024,
            "oversized panic fields must be capped before formatting/scrubbing ({} bytes)",
            report.len()
        );
        assert!(report.contains("[truncated]"));
        assert!(!report.contains("AliceBig"));
        assert!(!report.contains("wisp_at_bigPanicTok99"));
        assert!(fs::metadata(&crash).unwrap().len() <= MAX_CRASH_LOG_BYTES);

        // TeeWriter with a 128 KiB single chunk containing ZERO newlines must flush boundedly.
        let active = tmp.join("tee.log");
        let prev = tmp.join("tee.prev.log");
        let log_cap = 32 * 1024_u64;
        let rot = Arc::new(Mutex::new(
            BoundedRotatingLogFile::open(active.clone(), prev, log_cap).unwrap(),
        ));
        let mut tee = TeeWriter {
            file: Some(rot),
            write_stderr: false,
            buf: Vec::new(),
            discard_until_newline: false,
        };
        let huge_line = vec![b'X'; 128 * 1024];
        tee.write_all(&huge_line).unwrap();
        assert!(
            tee.buf.len() <= MAX_TEE_RECORD_BYTES,
            "TeeWriter buffer grew unbounded without newline: {}",
            tee.buf.len()
        );
        // After newline arrives, normal logging resumes cleanly.
        tee.write_all(b"\nINFO recovered_after_trunc\n").unwrap();
        tee.flush().unwrap();
        let tee_txt = fs::read_to_string(&active).unwrap();
        assert!(tee_txt.contains("... [truncated]"));
        assert!(tee_txt.contains("recovered_after_trunc"));
        assert!(fs::metadata(&active).unwrap().len() <= log_cap);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cross_process_log_lock_failure_fails_closed_without_unguarded_writes() {
        let tmp =
            std::env::temp_dir().join(format!("wisp_xproc_failclosed_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev = tmp.join("wisp.prev.log");
        let crash = tmp.join("crash.log");

        // 1. Injected lock failure: open() must fail closed without creating active_path.
        let open_err = with_forced_log_lock_failure(|| {
            BoundedRotatingLogFile::open(active.clone(), prev.clone(), 512)
        })
        .err()
        .expect("open must fail closed when cross-process lock is unavailable");
        assert_eq!(open_err.kind(), io::ErrorKind::TimedOut);
        assert!(
            !active.exists(),
            "open must not create wisp.log when lock acquisition fails"
        );

        // 2. Existing log: write_bounded() must fail closed without appending or rotating.
        let mut log = BoundedRotatingLogFile::open(active.clone(), prev.clone(), 128).unwrap();
        let initial = b"INFO baseline_entry\n";
        log.write_bounded(initial).unwrap();
        let write_err = with_forced_log_lock_failure(|| log.write_bounded(&vec![b'Z'; 256]))
            .expect_err("write_bounded must fail closed when lock acquisition fails");
        assert_eq!(write_err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            fs::read(&active).unwrap(),
            initial,
            "failed-lock write must not modify active log"
        );
        assert!(
            !prev.exists(),
            "failed-lock write must not rotate active log to prev"
        );

        // 3. Existing crash.log: append_bounded_file() must fail closed without modifying file.
        append_bounded_file(&crash, b"CRASH baseline\n", 128).unwrap();
        let crash_err = with_forced_log_lock_failure(|| {
            append_bounded_file(&crash, b"CRASH unguarded_must_not_land\n", 128)
        })
        .expect_err("append_bounded_file must fail closed when lock acquisition fails");
        assert_eq!(crash_err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            fs::read(&crash).unwrap(),
            b"CRASH baseline\n",
            "failed-lock append_bounded_file must not modify crash.log"
        );

        // 3b. TeeWriter must also surface write failures via health counters without unguarded write.
        let before = log_health_counters();
        let rot = Arc::new(Mutex::new(
            BoundedRotatingLogFile::open(active.clone(), prev.clone(), 128).unwrap(),
        ));
        let mut tee = TeeWriter {
            file: Some(rot),
            write_stderr: false,
            buf: Vec::new(),
            discard_until_newline: false,
        };
        with_forced_log_lock_failure(|| {
            tee.write_all(b"INFO tee_must_not_bypass_lock\n").unwrap();
            tee.flush().unwrap();
        });
        let after = log_health_counters();
        assert!(
            after.lock_failures > before.lock_failures,
            "forced TeeWriter lock failure must increment lock_failures"
        );
        assert!(
            after.tee_write_errors > before.tee_write_errors,
            "forced TeeWriter lock failure must increment tee_write_errors"
        );
        assert!(
            after.dropped_file_writes > before.dropped_file_writes,
            "forced TeeWriter lock failure must increment dropped_file_writes"
        );
        assert_eq!(
            fs::read(&active).unwrap(),
            initial,
            "TeeWriter must not write unguarded bytes when cross-process lock fails"
        );

        // 4. Real Win32 mutex contention across threads: 0ms timeout fails closed with TimedOut.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held_path = active.clone();
        let holder = std::thread::spawn(move || {
            let _lock = CrossProcessLogLock::acquire_for_path(&held_path).unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("holder acquired mutex");
        let contended = CrossProcessLogLock::acquire_for_path_with_timeout(&active, 0)
            .err()
            .expect("contended 0ms lock wait must time out fail-closed");
        assert_eq!(contended.kind(), io::ErrorKind::TimedOut);
        let _ = release_tx.send(());
        holder.join().unwrap();

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bounded_fmt_writer_and_panic_fields_cap_before_scrub_and_tracing() {
        struct HugeBacktrace {
            chunks_written: std::cell::Cell<usize>,
        }
        impl std::fmt::Display for HugeBacktrace {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                writeln!(
                    f,
                    "  0: C:\\Users\\PanicUser\\src\\main.rs:10 Authorization: Bearer tok_bt_1"
                )?;
                let chunk = "  frame_padding_0123456789abcdef0123456789abcdef\n";
                for _ in 0..40_000 {
                    // ~2 MiB total if unbounded
                    self.chunks_written.set(self.chunks_written.get() + 1);
                    f.write_str(chunk)?;
                }
                writeln!(f, "  tail_secret=wisp_at_never_allocated_tail_999")
            }
        }

        let huge_bt = HugeBacktrace {
            chunks_written: std::cell::Cell::new(0),
        };
        let huge_payload = format!(
            "panic Authorization: Bearer tok_payload_42 {}",
            "P".repeat(512 * 1024)
        );
        let huge_location = format!(
            r"C:\Users\LocSecretUser\{}\main.rs:99:1",
            "dir_".repeat(4000)
        );

        let (safe_loc, safe_pay, safe_bt) =
            prepare_bounded_scrubbed_panic_fields(&huge_location, &huge_payload, &huge_bt);

        assert!(
            safe_loc.len() <= MAX_PANIC_LOCATION_BYTES + 64,
            "location must be capped before tracing ({} bytes)",
            safe_loc.len()
        );
        assert!(
            safe_pay.len() <= MAX_PANIC_PAYLOAD_BYTES + 64,
            "payload must be capped before tracing ({} bytes)",
            safe_pay.len()
        );
        assert!(
            safe_bt.len() <= MAX_PANIC_BACKTRACE_BYTES + 64,
            "backtrace must be capped during fmt::Write ({} bytes)",
            safe_bt.len()
        );
        assert!(safe_loc.contains("[truncated]"));
        assert!(safe_pay.contains("[truncated]"));
        assert!(safe_bt.contains("[truncated]"));
        assert!(
            huge_bt.chunks_written.get() < 1000,
            "BoundedFmtString must short-circuit huge Display formatters early (wrote {} chunks)",
            huge_bt.chunks_written.get()
        );
        for leaked in [
            "PanicUser",
            "tok_bt_1",
            "tok_payload_42",
            "LocSecretUser",
            "wisp_at_never_allocated_tail_999",
        ] {
            assert!(
                !safe_loc.contains(leaked)
                    && !safe_pay.contains(leaked)
                    && !safe_bt.contains(leaked),
                "secret `{leaked}` leaked in bounded panic fields"
            );
        }
    }

    #[test]
    fn public_crash_report_apis_cap_huge_role_and_header_before_scrub() {
        let tmp =
            std::env::temp_dir().join(format!("wisp_public_crash_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let huge_header = format!(
            "OS: Win11 Authorization: Bearer tok_hdr_99 C:\\Users\\HeaderUser\\doc {}",
            "H".repeat(256 * 1024)
        );
        let safe_header = sanitize_crash_env_header(&huge_header);
        assert!(
            safe_header.len() <= MAX_PANIC_ENV_BYTES + 64,
            "crash env header must be capped before storage ({} bytes)",
            safe_header.len()
        );
        assert!(safe_header.contains("[truncated]"));
        assert!(!safe_header.contains("tok_hdr_99"));
        assert!(!safe_header.contains("HeaderUser"));

        let huge_role = format!(
            "daemon wisp_at_roleSecret99 C:\\Users\\RoleUser\\bin {}",
            "R".repeat(256 * 1024)
        );
        let crash = tmp.join("crash.log");
        let mut stderr_buf = Vec::<u8>::new();
        let report = write_sanitized_panic_report(
            &huge_role,
            "src/main.rs:1:1",
            "boom",
            "bt",
            &crash,
            MAX_CRASH_LOG_BYTES,
            &mut stderr_buf,
        );
        assert!(
            report.len() <= 4096,
            "huge public role must be capped before formatting ({} bytes)",
            report.len()
        );
        assert!(report.contains("[truncated]"));
        assert!(!report.contains("wisp_at_roleSecret99"));
        assert!(!report.contains("RoleUser"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn two_handle_sibling_log_rotation_separates_prev_and_active_cleanly() {
        let tmp = std::env::temp_dir().join(format!("wisp_sibling_rot_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev = tmp.join("wisp.prev.log");
        let cap = 256_u64;

        let mut handle_a = BoundedRotatingLogFile::open(active.clone(), prev.clone(), cap).unwrap();
        let mut handle_b = BoundedRotatingLogFile::open(active.clone(), prev.clone(), cap).unwrap();

        handle_a.write_bounded(b"INFO from_A_gen0\n").unwrap();

        // Sibling B writes enough lines to trigger TWO full rotations while A remains idle with
        // its persistent handle open.
        for seq in 0..16_u32 {
            let line = format!("INFO from_B_seq={seq:02} padding=xxxxxxxxxxxxxxxxxxxxxxxxxxxx\n");
            handle_b.write_bounded(line.as_bytes()).unwrap();
        }
        assert!(prev.exists(), "sibling rotation must populate prev log");

        // Now A writes again: it must detect the generation change, reopen active_path, and never
        // append into the rotated prev_path.
        handle_a
            .write_bounded(b"INFO from_A_after_double_rotation\n")
            .unwrap();

        let active_txt = fs::read_to_string(&active).unwrap();
        let prev_txt = fs::read_to_string(&prev).unwrap();
        assert!(
            active_txt.contains("INFO from_A_after_double_rotation"),
            "handle A must reopen active_path after sibling rotation: {active_txt}"
        );
        assert!(
            !prev_txt.contains("INFO from_A_after_double_rotation"),
            "handle A must never write into rotated prev_path: {prev_txt}"
        );
        assert!(
            !active_txt.contains("INFO from_A_gen0"),
            "active_path must contain only post-rotation entries: {active_txt}"
        );
        assert!(fs::metadata(&active).unwrap().len() <= cap);
        assert!(fs::metadata(&prev).unwrap().len() <= cap);

        // External unlink recovery (`nNumberOfLinks == 0` fallback): remove active_path while A is
        // still open, then write again and verify recreation.
        let _ = fs::remove_file(&active);
        handle_a
            .write_bounded(b"INFO recovered_after_external_delete\n")
            .unwrap();
        let recreated = fs::read_to_string(&active).unwrap();
        assert!(recreated.contains("INFO recovered_after_external_delete"));

        drop(handle_a);
        drop(handle_b);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn single_pass_scrub_zero_allocs_clean_and_matches_all_secret_cases() {
        // 1. Clean & near-match lines must return Cow::Borrowed (zero heap allocations).
        let clean_cases = [
            "",
            "2026-12-30T19:15:11.123Z  INFO wisp::engine: frame captured 1920x1080@160fps p99=124us vram=142MB\n",
            "GPU: Microsoft Basic Render Driver · Microsoft Basic Display Adapter",
            r"C:\Windows\System32\dxgi.dll C:\Users\Public\Documents\note.txt D:\Users\Default\cfg",
            "token_count=128 tokenized=true passwordless=true secret_mode_off=1 my_secret=ignored",
            "eyJshort.eyJshort.sig eyJnot_a_jws wisp_other_12345 at@localhost user@12345.123",
            "12345678-1234-1234-1234-1234567890abX X12345678-1234-1234-1234-1234567890ab",
            "Authorization: Bearer [REDACTED] Authorization: Basic [REDACTED] token=[REDACTED]",
            r#"{"password":"[REDACTED]","access_token":"[REDACTED]"}"#,
            "UTF-8 clean: 日本語 · café · RTX 4090 🚀",
        ];
        for case in clean_cases {
            let cow = scrub_sensitive_text_cow(case);
            assert!(
                matches!(cow, Cow::Borrowed(_)),
                "expected zero-alloc Cow::Borrowed for clean input `{case}`, got Owned(`{cow}`)"
            );
            assert_eq!(cow.as_ref(), case);
        }

        // 2. Comprehensive differential parity cases covering every secret/PII/path/URL/JSON class.
        let cases: &[(&str, &str)] = &[
            (
                r"Path=C:\Users\AliceGamer\AppData\Local\Wisp\license.token",
                r"Path=%USERPROFILE%\AppData\Local\Wisp\license.token",
            ),
            (
                "Posix=d:/users/bob_smith/Videos/clip.mp4",
                "Posix=%USERPROFILE%/Videos/clip.mp4",
            ),
            (
                r#"{"path":"C:\\Users\\JsonUser\\Documents\\wisp.toml"}"#,
                r#"{"path":"%USERPROFILE%\\Documents\\wisp.toml"}"#,
            ),
            (
                "Access=wisp_at_abc123XYZ_secretToken99 Refresh=wisp_rt_987654321_secretRefresh",
                "Access=[REDACTED_WISP_ACCESS_TOKEN] Refresh=[REDACTED_WISP_REFRESH_TOKEN]",
            ),
            (
                "Authorization: Bearer super_secret_bearer_123456",
                "Authorization: Bearer [REDACTED]",
            ),
            (
                "Authorization: Bearer wisp_at_embeddedSecret99",
                "Authorization: Bearer [REDACTED_WISP_ACCESS_TOKEN]",
            ),
            (
                "Proxy-Authorization: Basic plain_word_under_header",
                "Proxy-Authorization: Basic [REDACTED]",
            ),
            (
                r#"hdr="Basic dXNlcjpwYXNz" pad=Basic YWJjZA== gpu=Microsoft Basic Render Driver"#,
                r#"hdr="Basic [REDACTED]" pad=Basic [REDACTED] gpu=Microsoft Basic Render Driver"#,
            ),
            (
                "JWS=eyJhbGciOiJFZERTQSIsImtpZCI6Indpc3AtZWQyNTUxOS12MSJ9.eyJzdWIiOiJ1c3JfMSIsInRpZXIiOiJwcm8ifQ.abcDEF1234567890_signature",
                "JWS=[REDACTED_JWS]",
            ),
            (
                "Email=tester.name+beta@wispreplay.com and mailto:foo@bar.co.uk.",
                "Email=[REDACTED_EMAIL] and mailto:[REDACTED_EMAIL].",
            ),
            (
                "UUID-email=a504de2a-5aac-5b1c-968a-be06b31dca02@wispreplay.com",
                "UUID-email=[REDACTED_EMAIL]",
            ),
            (
                "Subject=a504de2a-5aac-5b1c-968a-be06b31dca02",
                "Subject=[REDACTED_PUUID]",
            ),
            (
                "https://api.wispreplay.com/cb?token=qs_tok_99&api_key=k_123&code_verifier=pkce_xyz&ok=1",
                "https://api.wispreplay.com/cb?token=[REDACTED]&api_key=[REDACTED]&code_verifier=[REDACTED]&ok=1",
            ),
            (
                r#"{"access_token":"a1","refresh_token":"r1","license_token":"l1","auth_token":"au1","x-wisp-token":"xw1","x_wisp_token":"xw2","session_token":"st1","client_secret":"cs1","apikey":"ak1","password":"pw1","passwd":"pw2","secret":"s1","cookie":"ck1","set-cookie":"sc1","account_id":"ac1","user_id":"u1","puuid":"p1","steam_id":"sid1","steamid":"sid2","riot_id":"rid1"}"#,
                r#"{"access_token":"[REDACTED]","refresh_token":"[REDACTED]","license_token":"[REDACTED]","auth_token":"[REDACTED]","x-wisp-token":"[REDACTED]","x_wisp_token":"[REDACTED]","session_token":"[REDACTED]","client_secret":"[REDACTED]","apikey":"[REDACTED]","password":"[REDACTED]","passwd":"[REDACTED]","secret":"[REDACTED]","cookie":"[REDACTED]","set-cookie":"[REDACTED]","account_id":"[REDACTED]","user_id":"[REDACTED]","puuid":"[REDACTED]","steam_id":"[REDACTED]","steamid":"[REDACTED]","riot_id":"[REDACTED]"}"#,
            ),
        ];

        for &(input, expected) in cases {
            let actual = scrub_sensitive_text(input);
            assert_eq!(actual, expected, "scrub mismatch for `{input}`");
            let second = scrub_sensitive_text_cow(&actual);
            assert_eq!(
                second.as_ref(),
                actual,
                "scrub must be idempotent for `{input}`"
            );
            assert!(
                matches!(second, Cow::Borrowed(_)),
                "second scrub pass must be zero-alloc Cow::Borrowed for `{actual}`"
            );
        }
    }

    #[test]
    fn unclosed_and_suffixed_redacted_placeholders_never_blind_scrubbers_or_leak_tails() {
        // 1. Unclosed `token=[REDACTED` and `Bearer [REDACTED` (plus `Basic [REDACTED` and quoted
        //    variants) followed on a later line by secrets, paths, emails, UUIDs, and a later
        //    `[section]` or `]` MUST still redact EVERY secret/path on subsequent lines and fields.
        let unclosed_cases = [
            concat!(
                "token=[REDACTED\n",
                "path=C:\\Users\\AliceSecret\\AppData\\Local\\Wisp\\cfg.toml\n",
                "access=wisp_at_leakToken12345 email=alice.leaked@example.com ",
                "id=a504de2a-5aac-5b1c-968a-be06b31dca02\n",
                "Authorization: Bearer subsequent_bearer_secret_77\n",
                "[section]\n",
            ),
            concat!(
                "Authorization: Bearer [REDACTED\n",
                "path=C:\\Users\\AliceSecret\\Videos\\clip.mp4\n",
                "refresh=wisp_rt_leakRefresh67890 mail=alice.leaked@example.com ",
                "puuid_val=a504de2a-5aac-5b1c-968a-be06b31dca02\n",
                "trailing_bracket]\n",
            ),
            concat!(
                "Authorization: Basic [REDACTED\n",
                "path=C:\\Users\\AliceSecret\\Documents\\notes.txt ",
                "wisp_at_leakToken12345 alice.leaked@example.com ",
                "a504de2a-5aac-5b1c-968a-be06b31dca02 ]\n",
            ),
            concat!(
                "{\"token\":\"[REDACTED\r\n",
                "path=C:\\Users\\AliceSecret\\Desktop\\dump.log ",
                "wisp_at_leakToken12345 alice.leaked@example.com ",
                "a504de2a-5aac-5b1c-968a-be06b31dca02 [section]\n",
            ),
            concat!(
                "{\"token\":\"[REDACTED\",\"path\":\"C:\\\\Users\\\\AliceSecret\\\\wisp.toml\",",
                "\"tok\":\"wisp_at_leakToken12345\",\"mail\":\"alice.leaked@example.com\",",
                "\"sub\":\"a504de2a-5aac-5b1c-968a-be06b31dca02\",\"tag\":\"[ok]\"}",
            ),
            concat!(
                "token=[REDACTED path=C:\\Users\\AliceSecret\\a.txt ",
                "wisp_at_leakToken12345 alice.leaked@example.com ",
                "a504de2a-5aac-5b1c-968a-be06b31dca02 [end]",
            ),
            concat!(
                "Bearer [REDACTED path=C:\\Users\\AliceSecret\\a.txt ",
                "wisp_at_leakToken12345 alice.leaked@example.com ",
                "a504de2a-5aac-5b1c-968a-be06b31dca02 ]",
            ),
        ];

        for sample in unclosed_cases {
            let cleaned = scrub_sensitive_text(sample);
            for leaked in [
                "AliceSecret",
                "wisp_at_leakToken12345",
                "wisp_rt_leakRefresh67890",
                "alice.leaked@example.com",
                "a504de2a-5aac-5b1c-968a-be06b31dca02",
                "subsequent_bearer_secret_77",
            ] {
                assert!(
                    !cleaned.contains(leaked),
                    "unclosed `[REDACTED` blinded scrubber and leaked `{leaked}`:\ninput:\n{sample}\ncleaned:\n{cleaned}"
                );
            }
            assert!(
                cleaned.contains("%USERPROFILE%"),
                "Windows user profile path must still be normalized:\n{cleaned}"
            );
            assert!(
                cleaned.contains("[REDACTED_EMAIL]"),
                "email must still be redacted:\n{cleaned}"
            );
            assert!(
                cleaned.contains("[REDACTED_PUUID]"),
                "UUID must still be redacted:\n{cleaned}"
            );
            let second = scrub_sensitive_text_cow(&cleaned);
            assert_eq!(second.as_ref(), cleaned, "second pass must be idempotent");
            assert!(
                matches!(second, Cow::Borrowed(_)),
                "second pass on scrubbed output must be zero-alloc Cow::Borrowed: {cleaned}"
            );
        }

        // 2. Concatenated suffixes after `]` MUST be redacted (never skipped at the first `]`).
        let suffix_cases: &[(&str, &str)] = &[
            ("token=[REDACTED]real_secret_tail", "token=[REDACTED]"),
            (
                "token=[REDACTED]real_secret_tail, other=ok",
                "token=[REDACTED], other=ok",
            ),
            (
                "token=[REDACTED_TOKEN]real_secret_tail&ok=1",
                "token=[REDACTED]&ok=1",
            ),
            (
                "token=[REDACTED][REDACTED]real_secret_tail",
                "token=[REDACTED]",
            ),
            (
                "Authorization: Bearer [REDACTED]real_secret_tail",
                "Authorization: Bearer [REDACTED]",
            ),
            (
                "Bearer [REDACTED_TOKEN]real_secret_tail, ok=1",
                "Bearer [REDACTED], ok=1",
            ),
            (
                "Authorization: Basic [REDACTED]real_secret_tail",
                "Authorization: Basic [REDACTED]",
            ),
            ("Basic [REDACTED]real_secret_tail", "Basic [REDACTED]"),
            (
                r#"{"token":"[REDACTED]real_secret_tail","ok":true}"#,
                r#"{"token":"[REDACTED]","ok":true}"#,
            ),
            (
                "[log token=[REDACTED]real_secret_tail]",
                "[log token=[REDACTED]]",
            ),
            (
                "[log Bearer [REDACTED]real_secret_tail]",
                "[log Bearer [REDACTED]]",
            ),
        ];
        for &(input, expected) in suffix_cases {
            let cleaned = scrub_sensitive_text(input);
            assert!(
                !cleaned.contains("real_secret_tail"),
                "concatenated suffix leaked for `{input}` -> `{cleaned}`"
            );
            assert_eq!(
                cleaned, expected,
                "unexpected redaction for suffixed placeholder `{input}`"
            );
            let second = scrub_sensitive_text_cow(&cleaned);
            assert_eq!(second.as_ref(), cleaned);
            assert!(
                matches!(second, Cow::Borrowed(_)),
                "second pass must be zero-alloc Cow::Borrowed for `{cleaned}`"
            );
        }

        // 3. Valid closed placeholders remain strictly idempotent with zero heap allocations.
        let valid_placeholders = [
            "token=[REDACTED]",
            "token=[REDACTED_TOKEN]",
            "Bearer [REDACTED_TOKEN]",
            "Bearer [REDACTED_WISP_ACCESS_TOKEN]",
            "Authorization: Bearer [REDACTED]",
            "Authorization: Basic [REDACTED]",
            "token=[REDACTED], other=ok",
            "token=[REDACTED]&other=ok",
            "[log token=[REDACTED]]",
            "[log Bearer [REDACTED_TOKEN]]",
            r#"{"token":"[REDACTED]","access_token":"[REDACTED_WISP_ACCESS_TOKEN]","auth_token":"[REDACTED_TOKEN]"}"#,
            "hdr=\"Bearer [REDACTED_TOKEN]\"",
        ];
        for valid in valid_placeholders {
            let cow = scrub_sensitive_text_cow(valid);
            assert!(
                matches!(cow, Cow::Borrowed(_)),
                "valid closed placeholder `{valid}` must stay zero-alloc Cow::Borrowed, got `{cow}`"
            );
            assert_eq!(cow.as_ref(), valid);
        }
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn rotation_truncation_failure_fails_closed_without_exceeding_max_bytes() {
        let tmp = std::env::temp_dir().join(format!("wisp_rot_failclosed_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev_dir = tmp.join("wisp.prev.log");
        // Make `prev_path` a directory so `fs::rename(active, prev)` and `remove_file(prev)` fail,
        // forcing the in-place truncation fallback path.
        fs::create_dir_all(&prev_dir).unwrap();

        let cap = 128_u64;
        let mut log = BoundedRotatingLogFile::open(active.clone(), prev_dir.clone(), cap).unwrap();
        let initial =
            b"INFO baseline_entry_padding_0123456789abcdefghijklmnopqrstuvwxyz_0123456789\n";
        assert!(initial.len() as u64 <= cap);
        log.write_bounded(initial).unwrap();
        assert_eq!(fs::metadata(&active).unwrap().len(), initial.len() as u64);

        // 1. When rename fails (`prev_path` is a dir) AND truncation succeeds, `active_path`
        //    is truncated cleanly and stays strictly within `cap`.
        let next_line =
            b"INFO truncated_in_place_0123456789abcdefghijklmnopqrstuvwxyz_0123456789\n";
        log.write_bounded(next_line).unwrap();
        assert_eq!(fs::read(&active).unwrap(), next_line);
        assert!(fs::metadata(&active).unwrap().len() <= cap);

        // 2. When BOTH rename (`prev_path` is a dir) AND truncation (`active_path` is read-only)
        //    fail, `write_bounded` MUST fail closed and NEVER append past `cap`.
        let mut perms = fs::metadata(&active).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&active, perms).unwrap();

        let overflow = b"INFO must_fail_closed_0123456789abcdefghijklmnopqrstuvwxyz_0123456789\n";
        let err = log
            .write_bounded(overflow)
            .expect_err("rotation must fail closed when both rename and truncation fail");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Other
            ),
            "unexpected error kind on fail-closed rotation: {err:?}"
        );
        assert_eq!(
            fs::read(&active).unwrap(),
            next_line,
            "failed rotation must not append past max_bytes"
        );
        assert!(fs::metadata(&active).unwrap().len() <= cap);

        // 3. Startup `open()` on an oversized, non-truncatable active file must also fail closed.
        let mut rw = fs::metadata(&active).unwrap().permissions();
        rw.set_readonly(false);
        fs::set_permissions(&active, rw).unwrap();
        fs::write(&active, vec![b'A'; (cap as usize) * 2]).unwrap();
        let mut ro2 = fs::metadata(&active).unwrap().permissions();
        ro2.set_readonly(true);
        fs::set_permissions(&active, ro2).unwrap();

        let open_err = BoundedRotatingLogFile::open(active.clone(), prev_dir.clone(), cap)
            .err()
            .expect("open() must fail closed if oversized active log cannot be truncated");
        assert!(matches!(
            open_err.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Other
        ));

        // Restore write permission so temp directory cleanup succeeds cleanly.
        let mut cleanup_perms = fs::metadata(&active).unwrap().permissions();
        cleanup_perms.set_readonly(false);
        fs::set_permissions(&active, cleanup_perms).unwrap();
        drop(log);
        let _ = fs::remove_dir_all(&tmp);
    }
}
