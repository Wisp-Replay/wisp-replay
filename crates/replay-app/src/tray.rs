use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use replay_core::{EngineCommand, EngineHandle, parse_hotkey_spec};
use replay_ui::APP_WINDOW_TITLE;
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumWindows, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetSystemMetrics, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HICON,
    IDI_APPLICATION, IMAGE_ICON, IsIconic, LR_DEFAULTCOLOR, LR_SHARED, LoadIconW, LoadImageW,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SW_RESTORE, SW_SHOWNORMAL,
    SetForegroundWindow, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_ENDSESSION, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_QUERYENDSESSION, WM_RBUTTONUP,
    WNDCLASSW,
};
use windows_core::PCWSTR;

use crate::continuous_rec::format_rec_duration;
use crate::engine::{
    dispatch_bookmark, dispatch_manual_save, dispatch_screenshot, dispatch_short_save,
    dispatch_toggle_recording,
};
use crate::instance::{TRAY_WINDOW_CLASS, TRAY_WINDOW_TITLE};
use crate::logging::default_logs_dir;
use crate::win32_util::{WindowThreadGuard, to_wide_z};

const SAVE_HOTKEY_ID: i32 = 1;
const OVERLAY_HOTKEY_ID: i32 = 2;
const SHORT_CLIP_HOTKEY_ID: i32 = 3;
const SCREENSHOT_HOTKEY_ID: i32 = 4;
const BOOKMARK_HOTKEY_ID: i32 = 5;
const COPE_OVERLAY_HOTKEY_ID: i32 = 6;
const COPE_LOCK_HOTKEY_ID: i32 = 7;
const RECORD_HOTKEY_ID: i32 = 8;
const MIC_MUTE_HOTKEY_ID: i32 = 9;
const AUDIO_PROFILE_HOTKEY_ID: i32 = 10;
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_APP_UPDATE_CONFIG: u32 = WM_APP + 2;
const WM_APP_QUIT: u32 = WM_APP + 3;
const WM_APP_UPDATE_TRAY_TIP: u32 = WM_APP + 4;

const MENU_TOGGLE_OVERLAY: usize = 1001;
const MENU_SAVE_CLIP: usize = 1002;
const MENU_TOGGLE_REPLAY: usize = 1003;
const MENU_OPEN_FOLDER: usize = 1004;
const MENU_QUIT: usize = 1005;
const MENU_OPEN_SETTINGS: usize = 1006;
const MENU_SHORT_CLIP: usize = 1007;
const MENU_SCREENSHOT: usize = 1008;
const MENU_BOOKMARK: usize = 1009;
const MENU_OPEN_LOGS: usize = 1010;
const MENU_OPEN_CLIPS: usize = 1011;
const MENU_EXPORT_DIAG: usize = 1012;
const MENU_TOGGLE_COPE_OVERLAY: usize = 1013;
const MENU_OPEN_REPLAYS: usize = 1014;
const MENU_TOGGLE_COPE_LOCK: usize = 1015;
const MENU_TOGGLE_RECORDING: usize = 1016;
const MENU_UPDATE_ACTION: usize = 1017;
const MENU_SWITCH_MAIN_MONITOR: usize = 1018;

#[derive(Clone)]
struct PendingHotkeys {
    save: String,
    short_clip: String,
    record: String,
    overlay: String,
    screenshot: String,
    bookmark: String,
    cope_overlay: String,
    mic_mute: String,
    audio_profile: String,
}

impl From<&replay_core::AppConfig> for PendingHotkeys {
    fn from(cfg: &replay_core::AppConfig) -> Self {
        Self {
            save: cfg.save_hotkey.clone(),
            short_clip: cfg.short_clip_hotkey.clone(),
            record: cfg.record_hotkey.clone(),
            overlay: cfg.overlay_hotkey.clone(),
            screenshot: cfg.screenshot_hotkey.clone(),
            bookmark: cfg.bookmark_hotkey.clone(),
            cope_overlay: cfg.cope_overlay_hotkey.clone(),
            mic_mute: cfg.mic_mute_hotkey.clone(),
            audio_profile: cfg.audio_profile_hotkey.clone(),
        }
    }
}

/// Callback invoked whenever one or more global Win32 hotkeys fail `RegisterHotKey`.
pub type HotkeyConflictsCallback = Arc<dyn Fn(Vec<(&'static str, String)>) + Send + Sync>;

/// Host callbacks invoked by the Win32 system tray and global hotkey message loop.
pub struct TrayCallbacks {
    pub on_toggle_hud: Arc<dyn Fn() + Send + Sync>,
    pub on_show_hud: Arc<dyn Fn() + Send + Sync>,
    pub on_toggle_cope_overlay: Arc<dyn Fn() + Send + Sync>,
    pub on_toggle_cope_lock: Arc<dyn Fn() + Send + Sync>,
    pub on_open_app_window: Arc<dyn Fn(&str) + Send + Sync>,
    pub on_start_update_download: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub on_set_capture_excluded: Arc<dyn Fn(bool) + Send + Sync>,
    pub on_export_diagnostics: Arc<dyn Fn() + Send + Sync>,
    pub on_hotkey_conflicts: HotkeyConflictsCallback,
    pub on_quit: Arc<dyn Fn() + Send + Sync>,
}

struct TrayGlobalState {
    handle: EngineHandle,
    callbacks: TrayCallbacks,
    pending_hotkeys: Mutex<PendingHotkeys>,
    exclude_from_capture: AtomicBool,
    recording_active: AtomicBool,
    show_ui_msg: u32,
    taskbar_created_msg: u32,
    graceful_exit_msg: u32,
}

static TRAY_STATE: OnceLock<Arc<TrayGlobalState>> = OnceLock::new();

/// Handle to the native Win32 system tray + global hotkey message loop thread.
pub struct TrayGuard {
    guard: WindowThreadGuard,
}

impl TrayGuard {
    /// Start the hidden Win32 tray icon + global hotkey window on its own dedicated thread.
    pub fn spawn(
        handle: EngineHandle,
        initial_cfg: &replay_core::AppConfig,
        callbacks: TrayCallbacks,
    ) -> Self {
        let state = Arc::new(TrayGlobalState {
            handle,
            callbacks,
            pending_hotkeys: Mutex::new(PendingHotkeys::from(initial_cfg)),
            exclude_from_capture: AtomicBool::new(initial_cfg.exclude_overlay_from_capture),
            recording_active: AtomicBool::new(false),
            show_ui_msg: crate::instance::show_ui_window_message(),
            taskbar_created_msg: taskbar_created_window_message(),
            graceful_exit_msg: crate::instance::graceful_exit_window_message(),
        });
        let _ = TRAY_STATE.set(Arc::clone(&state));

        let hwnd_slot = Arc::new(Mutex::new(None));
        let hwnd_for_thread = Arc::clone(&hwnd_slot);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let join = thread::Builder::new()
            .name("win32-tray-hotkey".into())
            .spawn(move || {
                run_tray_loop(hwnd_for_thread, ready_tx);
            })
            .expect("failed to spawn tray/hotkey thread");
        // Wait for `CreateWindowExW` to publish `hwnd_slot` (or exit cleanly) so early
        // `sync_config()`/`stop()`/`Drop` never drop messages or deadlock on `join()`.
        let _ = ready_rx.recv();

        Self {
            guard: WindowThreadGuard::new(hwnd_slot, join, WM_APP_QUIT),
        }
    }

    /// Ask the tray thread to re-register all global hotkeys and update capture exclusion live.
    pub fn sync_config(&self, cfg: &replay_core::AppConfig) {
        if let Some(state) = TRAY_STATE.get() {
            *state
                .pending_hotkeys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = PendingHotkeys::from(cfg);
            state
                .exclude_from_capture
                .store(cfg.exclude_overlay_from_capture, Ordering::SeqCst);
        }
        self.guard.post(WM_APP_UPDATE_CONFIG);
    }

    /// Update the system tray hover tooltip immediately when Continuous Recording starts or stops.
    pub fn sync_recording_state(&self, is_recording: bool) {
        if let Some(state) = TRAY_STATE.get() {
            state.recording_active.store(is_recording, Ordering::SeqCst);
        }
        self.guard.post(WM_APP_UPDATE_TRAY_TIP);
    }

    /// Refresh the system tray hover tooltip when updater availability changes.
    pub fn sync_updater_state(&self) {
        self.guard.post(WM_APP_UPDATE_TRAY_TIP);
    }

    pub fn stop(mut self) {
        self.guard.stop();
    }
}

fn taskbar_created_window_message() -> u32 {
    let name = to_wide_z("TaskbarCreated");
    // SAFETY: Standard Win32 broadcast message ID registered by Explorer whenever the taskbar
    // starts or restarts so tray apps re-register their notification icon.
    unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
}

fn load_tray_hicon() -> HICON {
    // SAFETY: Loads the embedded Wisp icon resource ID 1 at native system small-icon dimensions
    // with `LR_SHARED` so the module resource handle stays valid without leaking across restores.
    unsafe {
        let hinstance = GetModuleHandleW(None).ok().map(Into::into);
        let cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let cy = GetSystemMetrics(SM_CYSMICON).max(16);
        LoadImageW(
            hinstance,
            PCWSTR(std::ptr::without_provenance(1)),
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR | LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .or_else(|_| LoadIconW(hinstance, PCWSTR(std::ptr::without_provenance(1))))
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
        .unwrap_or_default()
    }
}

fn build_tray_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: load_tray_hicon(),
        ..Default::default()
    };
    let tip = to_wide_z("Wisp — Instant Replay");
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    nid
}

fn install_tray_icon(hwnd: HWND, reason: &str) -> NOTIFYICONDATAW {
    let nid = build_tray_nid(hwnd);
    // Retry briefly in case Windows Explorer / taskbar is mid-startup or mid-restart.
    for attempt in 0..5_u32 {
        // SAFETY: Standard Win32 `Shell_NotifyIconW(NIM_ADD)` for our hidden tray window.
        if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
            info!(reason, attempt, "registered Wisp system tray icon");
            return nid;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    warn!(
        reason,
        "Shell_NotifyIconW(NIM_ADD) failed after 5 attempts; will retry on TaskbarCreated"
    );
    nid
}

fn register_hotkey_for_hwnd(hwnd: HWND, id: i32, kind: &str, hotkey_str: &str) -> bool {
    // SAFETY: Unregister any prior binding for `id` before binding the new key combo.
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
    }
    if hotkey_str.trim().is_empty() {
        return false;
    }
    let Ok(spec) = parse_hotkey_spec(hotkey_str) else {
        warn!(
            kind,
            hotkey = hotkey_str,
            "skipping invalid global hotkey string"
        );
        return false;
    };
    let mut mods = MOD_NOREPEAT;
    if spec.alt {
        mods |= MOD_ALT;
    }
    if spec.ctrl {
        mods |= MOD_CONTROL;
    }
    if spec.shift {
        mods |= MOD_SHIFT;
    }
    if spec.win {
        mods |= MOD_WIN;
    }
    // SAFETY: Registers a system-wide non-repeating hotkey delivered via `WM_HOTKEY` to `hwnd`.
    match unsafe { RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(mods.0), spec.vk) } {
        Ok(()) => {
            info!(kind, hotkey = hotkey_str, "registered global hotkey");
            true
        }
        Err(err) => {
            warn!(kind, hotkey = hotkey_str, error = %err, "RegisterHotKey failed (key may already be bound)");
            false
        }
    }
}

fn register_all_hotkeys(hwnd: HWND) {
    let Some(state) = TRAY_STATE.get() else {
        return;
    };
    let hk = state
        .pending_hotkeys
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let save_ok = register_hotkey_for_hwnd(hwnd, SAVE_HOTKEY_ID, "long-clip", &hk.save);
    let short_ok =
        register_hotkey_for_hwnd(hwnd, SHORT_CLIP_HOTKEY_ID, "short-clip", &hk.short_clip);
    let rec_ok = register_hotkey_for_hwnd(hwnd, RECORD_HOTKEY_ID, "continuous-rec", &hk.record);
    let overlay_ok = register_hotkey_for_hwnd(hwnd, OVERLAY_HOTKEY_ID, "overlay", &hk.overlay);
    let shot_ok =
        register_hotkey_for_hwnd(hwnd, SCREENSHOT_HOTKEY_ID, "screenshot", &hk.screenshot);
    let mark_ok = register_hotkey_for_hwnd(hwnd, BOOKMARK_HOTKEY_ID, "bookmark", &hk.bookmark);
    let cope_ok = register_hotkey_for_hwnd(
        hwnd,
        COPE_OVERLAY_HOTKEY_ID,
        "cope-overlay",
        &hk.cope_overlay,
    );
    let cope_lock_binding = if hk.cope_overlay.trim().is_empty() {
        ""
    } else {
        "Alt+Shift+C"
    };
    let _ = register_hotkey_for_hwnd(hwnd, COPE_LOCK_HOTKEY_ID, "cope-lock", cope_lock_binding);
    let mic_mute_ok = register_hotkey_for_hwnd(hwnd, MIC_MUTE_HOTKEY_ID, "mic-mute", &hk.mic_mute);
    let audio_profile_ok = register_hotkey_for_hwnd(
        hwnd,
        AUDIO_PROFILE_HOTKEY_ID,
        "audio-profile",
        &hk.audio_profile,
    );
    state.handle.set_hotkeys_registered(
        save_ok,
        short_ok,
        rec_ok,
        overlay_ok,
        shot_ok,
        mark_ok,
        cope_ok,
        mic_mute_ok,
        audio_profile_ok,
    );
    let conflicts: Vec<(&'static str, String)> = [
        (overlay_ok, "Overlay", &hk.overlay),
        (cope_ok, "Companion overlay", &hk.cope_overlay),
        (short_ok, "Short clip", &hk.short_clip),
        (save_ok, "Long clip", &hk.save),
        (rec_ok, "Recording", &hk.record),
        (shot_ok, "Screenshot", &hk.screenshot),
        (mark_ok, "Bookmark", &hk.bookmark),
        (mic_mute_ok, "Mute microphone", &hk.mic_mute),
        (audio_profile_ok, "Switch audio profile", &hk.audio_profile),
    ]
    .into_iter()
    .filter(|(ok, _, key)| !key.trim().is_empty() && !*ok)
    .map(|(_, label, key)| (label, key.trim().to_string()))
    .collect();
    if !conflicts.is_empty() {
        (state.callbacks.on_hotkey_conflicts)(conflicts);
    }
    info!(
        save = %hk.save,
        save_ok,
        short_clip = %hk.short_clip,
        short_ok,
        record = %hk.record,
        rec_ok,
        overlay = %hk.overlay,
        overlay_ok,
        screenshot = %hk.screenshot,
        shot_ok,
        bookmark = %hk.bookmark,
        mark_ok,
        cope_overlay = %hk.cope_overlay,
        cope_ok,
        mic_mute = %hk.mic_mute,
        mic_mute_ok,
        audio_profile = %hk.audio_profile,
        audio_profile_ok,
        "global hotkey registration summary"
    );
}

fn run_tray_loop(hwnd_slot: Arc<Mutex<Option<isize>>>, ready_tx: std::sync::mpsc::SyncSender<()>) {
    let class_name = to_wide_z(TRAY_WINDOW_CLASS);
    let window_name = to_wide_z(TRAY_WINDOW_TITLE);

    // SAFETY: Standard Win32 hidden message window registration, tray icon install, and message pump.
    unsafe {
        let hinstance = GetModuleHandleW(None).ok().map(Into::into);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.unwrap_or_default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_name.as_ptr()),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) else {
            warn!("failed to create hidden Win32 tray window");
            let _ = ready_tx.send(());
            return;
        };

        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd.0 as isize);
        let _ = ready_tx.send(());

        // Install crisp DPI-matched system tray icon (and auto-restore on Explorer restart).
        let nid = install_tray_icon(hwnd, "startup");

        register_all_hotkeys(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnregisterHotKey(Some(hwnd), SAVE_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), SHORT_CLIP_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), RECORD_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), OVERLAY_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), SCREENSHOT_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), BOOKMARK_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), COPE_OVERLAY_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), COPE_LOCK_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), MIC_MUTE_HOTKEY_ID);
        let _ = UnregisterHotKey(Some(hwnd), AUDIO_PROFILE_HOTKEY_ID);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

fn update_tray_tooltip(hwnd: HWND, state: &TrayGlobalState) {
    let is_recording = state.recording_active.load(Ordering::SeqCst);
    let tip_text = if is_recording {
        "Wisp — ● RECORDING".to_string()
    } else {
        let upd = state.handle.updater();
        match &upd.phase {
            replay_core::UpdaterPhase::ReadyToRestart { version } => {
                format!("Wisp — Restart to update (v{version})")
            }
            replay_core::UpdaterPhase::UpdateAvailable => match upd.release.as_ref() {
                Some(rel) => format!("Wisp — Update available (v{})", rel.version),
                None => "Wisp — Update available".to_string(),
            },
            _ => "Wisp — Instant Replay".to_string(),
        }
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    let tip = to_wide_z(&tip_text);
    let max_chars = nid.szTip.len().saturating_sub(1);
    let copy_len = tip.len().min(max_chars);
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    nid.szTip[copy_len] = 0;
    // SAFETY: Modifies tooltip on our installed tray icon `(hwnd, uID=1)`.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_context_menu(hwnd: HWND) {
    let Some(state) = TRAY_STATE.get() else {
        return;
    };
    let status = state.handle.status();
    let cfg = state.handle.config();
    let upd = state.handle.updater();
    let update_menu_label = match &upd.phase {
        replay_core::UpdaterPhase::ReadyToRestart { version } => {
            Some(format!("Restart to Update (v{version})"))
        }
        replay_core::UpdaterPhase::UpdateAvailable => upd
            .release
            .as_ref()
            .map(|r| format!("Update Available (v{})", r.version)),
        _ => None,
    };
    let toggle_label = if matches!(status.state, replay_core::EngineState::WaitingForTarget(_)) {
        "Stop Instant Replay (Waiting for Window)"
    } else if status.replay_buffering {
        "Stop Instant Replay"
    } else {
        "Start Instant Replay"
    };
    let show_switch_main_monitor = cfg.target.is_window() && !status.is_recording;
    let fmt_menu_key = |label: &str, detail: Option<&str>, key: &str| -> String {
        let key = key.trim();
        match (detail, key.is_empty()) {
            (Some(d), false) => format!("{label} ({d} · {key})"),
            (Some(d), true) => format!("{label} ({d})"),
            (None, false) => format!("{label} ({key})"),
            (None, true) => label.to_string(),
        }
    };
    let rec_label = if status.is_recording {
        if status.recording_starting {
            fmt_menu_key("■ Stop Recording", Some("Starting…"), &cfg.record_hotkey)
        } else {
            let rec_dur = format!("REC {}", format_rec_duration(status.recording_elapsed_secs));
            fmt_menu_key("■ Stop Recording", Some(&rec_dur), &cfg.record_hotkey)
        }
    } else {
        fmt_menu_key("● Start Recording", None, &cfg.record_hotkey)
    };
    let toggle_overlay_label = fmt_menu_key("Toggle Overlay", None, &cfg.overlay_hotkey);
    let short_dur = format!("{}s", cfg.short_clip_secs);
    let short_label = fmt_menu_key("Save Short Clip", Some(&short_dur), &cfg.short_clip_hotkey);
    let long_secs = cfg.effective_long_clip_secs();
    let long_dur = if long_secs >= 60 && long_secs % 60 == 0 {
        format!("{}m", long_secs / 60)
    } else {
        format!("{long_secs}s")
    };
    let save_label = fmt_menu_key("Save Long Clip", Some(&long_dur), &cfg.save_hotkey);
    let shot_label = fmt_menu_key("Take Screenshot", None, &cfg.screenshot_hotkey);
    let mark_label = fmt_menu_key("Add Bookmark", None, &cfg.bookmark_hotkey);

    // SAFETY: Standard Win32 popup menu anchored at current cursor position.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let overlay_w = to_wide_z(&toggle_overlay_label);
        let cope_overlay_label =
            fmt_menu_key("Toggle Companion Overlay", None, &cfg.cope_overlay_hotkey);
        let cope_overlay_w = to_wide_z(&cope_overlay_label);
        let cope_lock_label = if cfg.cope_overlay_hotkey.trim().is_empty() {
            "Lock / Unlock Companion Overlay Click-Through"
        } else {
            "Lock / Unlock Companion Overlay Click-Through (Alt+Shift+C)"
        };
        let cope_lock_w = to_wide_z(cope_lock_label);
        let settings_w = to_wide_z("Open Settings Window");
        let clips_w = to_wide_z("Open Clips & Screenshots");
        let replays_w = to_wide_z("Open Match Analytics [Experimental]");
        let short_w = to_wide_z(&short_label);
        let save_w = to_wide_z(&save_label);
        let rec_w = to_wide_z(&rec_label);
        let shot_w = to_wide_z(&shot_label);
        let mark_w = to_wide_z(&mark_label);
        let toggle_w = to_wide_z(toggle_label);
        let switch_main_w = to_wide_z("Switch Capture to Main Monitor");
        let folder_w = to_wide_z("Open Clips Folder");
        let logs_w = to_wide_z("Open Logs Folder");
        let diag_w = to_wide_z("Export Diagnostics (.zip)");
        let quit_w = to_wide_z("Quit");
        let update_w = update_menu_label.as_deref().map(to_wide_z);

        if let Some(ref uw) = update_w {
            let _ = AppendMenuW(menu, MF_STRING, MENU_UPDATE_ACTION, PCWSTR(uw.as_ptr()));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_OVERLAY,
            PCWSTR(overlay_w.as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_COPE_OVERLAY,
            PCWSTR(cope_overlay_w.as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_COPE_LOCK,
            PCWSTR(cope_lock_w.as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_OPEN_SETTINGS,
            PCWSTR(settings_w.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_CLIPS, PCWSTR(clips_w.as_ptr()));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_OPEN_REPLAYS,
            PCWSTR(replays_w.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_RECORDING,
            PCWSTR(rec_w.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_STRING, MENU_SHORT_CLIP, PCWSTR(short_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SAVE_CLIP, PCWSTR(save_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SCREENSHOT, PCWSTR(shot_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_BOOKMARK, PCWSTR(mark_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_REPLAY,
            PCWSTR(toggle_w.as_ptr()),
        );
        if show_switch_main_monitor {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_SWITCH_MAIN_MONITOR,
                PCWSTR(switch_main_w.as_ptr()),
            );
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_FOLDER, PCWSTR(folder_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_LOGS, PCWSTR(logs_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, MENU_EXPORT_DIAG, PCWSTR(diag_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(quit_w.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}

/// Open an `https://` (or loopback `http://127.0.0.1:`) URL in the user's default system browser.
///
/// Strictly rejects non-HTTP(S) schemes so untrusted URLs can never invoke local executables or shells.
pub fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    let allowed = trimmed.starts_with("https://") || trimmed.starts_with("http://127.0.0.1:");
    if !allowed {
        warn!("refused to open disallowed URL scheme in browser");
        return;
    }
    let verb = to_wide_z("open");
    let target = to_wide_z(trimmed);
    // SAFETY: Standard Win32 `ShellExecuteW` with validated `https://` / loopback URL.
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open a folder in File Explorer or launch a clip in the default Windows media player.
pub fn open_in_windows_shell(path: &Path) {
    if path.is_dir() {
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
        return;
    }
    let verb = to_wide_z("open");
    let target = to_wide_z(&path.to_string_lossy());
    // SAFETY: Standard Win32 `ShellExecuteW` with NUL-terminated UTF-16 paths.
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open File Explorer with `path` selected (ideal for freshly exported diagnostics `.zip` files).
pub fn reveal_in_explorer(path: &Path) {
    let arg = format!("/select,{}", path.display());
    let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
}

/// Find a top-level window titled `APP_WINDOW_TITLE` whose owning process image is verified
/// to match our own `wisp.exe` executable path (NEVER matches unrelated apps named "Wisp").
fn find_verified_own_app_window() -> Option<HWND> {
    let cur_exe = std::env::current_exe().ok()?;
    struct SearchCtx {
        cur_exe: std::path::PathBuf,
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows_core::BOOL {
        // SAFETY: Valid pointer to `SearchCtx` on caller stack for the duration of `EnumWindows`.
        let ctx = unsafe { &mut *(lparam.0 as *mut SearchCtx) };
        let mut buf = [0_u16; 128];
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len <= 0 {
            return true.into();
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title != APP_WINDOW_TITLE {
            return true.into();
        }
        let mut pid = 0_u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != 0
            && pid != std::process::id()
            && wisp_install_common::maintenance::process_matches_exe(pid, &ctx.cur_exe)
        {
            ctx.found = Some(hwnd);
            return false.into();
        }
        true.into()
    }

    let mut ctx = SearchCtx {
        cur_exe,
        found: None,
    };
    // SAFETY: Standard Win32 `EnumWindows` with stack-pinned `SearchCtx`.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize));
    }
    ctx.found
}

/// If the standalone Settings & Clips desktop app window is already open, restore and focus it
/// and return `true` (avoiding duplicate app windows).
pub fn focus_existing_app_window() -> bool {
    let Some(hwnd) = find_verified_own_app_window() else {
        return false;
    };
    // SAFETY: Standard Win32 foreground restore on verified own `--app-window` HWND.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        let _ = SetForegroundWindow(hwnd);
        true
    }
}

/// Ask any open standalone Settings & Clips desktop app window (`--app-window`) owned by this
/// exact `wisp.exe` image to close cleanly when quitting the background daemon.
pub fn close_existing_app_window() {
    let Some(hwnd) = find_verified_own_app_window() else {
        return;
    };
    // SAFETY: Posts `WM_CLOSE` strictly to verified own `--app-window` HWND.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Pick the monitor the user is actively on, returning `(rcMonitor, rcWork, fg_is_fullscreen)`:
/// 1. If the current foreground window (excluding `own_hwnd`) fills >= 90% of its monitor
///    (a borderless/fullscreen game or maximized app), anchor to that monitor.
/// 2. Otherwise anchor to the monitor currently under the mouse cursor (`GetCursorPos`).
pub(crate) fn active_monitor_rects(own_hwnd: Option<HWND>) -> Option<(RECT, RECT, bool)> {
    // SAFETY: Standard Win32 monitor/window queries; read-only.
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() && own_hwnd.is_none_or(|o| fg != o) {
            let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mut fg_rect = RECT::default();
            if GetMonitorInfoW(hmon, &mut mi).as_bool() && GetWindowRect(fg, &mut fg_rect).is_ok() {
                let mon_w = (mi.rcMonitor.right - mi.rcMonitor.left).max(1);
                let mon_h = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1);
                let fg_w = (fg_rect.right - fg_rect.left).max(0);
                let fg_h = (fg_rect.bottom - fg_rect.top).max(0);
                if fg_w * 10 >= mon_w * 9 && fg_h * 10 >= mon_h * 9 {
                    return Some((mi.rcMonitor, mi.rcWork, true));
                }
            }
        }

        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return Some((mi.rcMonitor, mi.rcWork, false));
            }
        }

        if let Some(own) = own_hwnd {
            let hmon = MonitorFromWindow(own, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return Some((mi.rcMonitor, mi.rcWork, false));
            }
        }
        None
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(state) = TRAY_STATE.get() {
        if state.show_ui_msg != 0 && msg == state.show_ui_msg {
            info!("second instance requested focus; showing native Minimal HUD");
            (state.callbacks.on_show_hud)();
            return LRESULT(0);
        }
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            let _ = install_tray_icon(hwnd, "taskbar-recreated");
            return LRESULT(0);
        }
        if state.graceful_exit_msg != 0 && msg == state.graceful_exit_msg {
            info!("installer/uninstaller requested graceful shutdown");
            (state.callbacks.on_quit)();
            return LRESULT(0);
        }
    }
    match msg {
        WM_HOTKEY => {
            if let Some(state) = TRAY_STATE.get() {
                match wparam.0 as i32 {
                    SAVE_HOTKEY_ID => {
                        info!("global long-clip hotkey triggered");
                        dispatch_manual_save(&state.handle);
                    }
                    SHORT_CLIP_HOTKEY_ID => {
                        info!("global short-clip hotkey triggered");
                        dispatch_short_save(&state.handle);
                    }
                    RECORD_HOTKEY_ID => {
                        info!("global continuous recording hotkey triggered");
                        dispatch_toggle_recording(&state.handle);
                    }
                    OVERLAY_HOTKEY_ID => {
                        info!("global overlay hotkey triggered");
                        (state.callbacks.on_toggle_hud)();
                    }
                    SCREENSHOT_HOTKEY_ID => {
                        info!("global screenshot hotkey triggered");
                        dispatch_screenshot(&state.handle);
                    }
                    BOOKMARK_HOTKEY_ID => {
                        info!("global bookmark hotkey triggered");
                        dispatch_bookmark(&state.handle);
                    }
                    COPE_OVERLAY_HOTKEY_ID => {
                        info!("global companion overlay hotkey triggered");
                        (state.callbacks.on_toggle_cope_overlay)();
                    }
                    COPE_LOCK_HOTKEY_ID => {
                        info!(
                            "global companion overlay click-through lock toggle triggered (Alt+Shift+C)"
                        );
                        (state.callbacks.on_toggle_cope_lock)();
                    }
                    MIC_MUTE_HOTKEY_ID => {
                        info!("global mic mute hotkey triggered");
                        let _ = state.handle.send(EngineCommand::ToggleMicMute);
                    }
                    AUDIO_PROFILE_HOTKEY_ID => {
                        info!("global audio profile cycle hotkey triggered");
                        let _ = state.handle.send(EngineCommand::CycleAudioProfile);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let ev = (lparam.0 as u32) & 0xFFFF;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                if let Some(state) = TRAY_STATE.get() {
                    (state.callbacks.on_toggle_hud)();
                }
            } else if ev == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            if let Some(state) = TRAY_STATE.get() {
                match cmd_id {
                    MENU_UPDATE_ACTION => {
                        if matches!(
                            state.handle.updater().phase,
                            replay_core::UpdaterPhase::ReadyToRestart { .. }
                        ) {
                            if (state.callbacks.on_start_update_download)().is_err() {
                                (state.callbacks.on_open_app_window)("app");
                            }
                        } else {
                            (state.callbacks.on_open_app_window)("app");
                        }
                    }
                    MENU_TOGGLE_OVERLAY => (state.callbacks.on_toggle_hud)(),
                    MENU_TOGGLE_COPE_OVERLAY => (state.callbacks.on_toggle_cope_overlay)(),
                    MENU_TOGGLE_COPE_LOCK => (state.callbacks.on_toggle_cope_lock)(),
                    MENU_OPEN_SETTINGS => (state.callbacks.on_open_app_window)("quality"),
                    MENU_OPEN_CLIPS => (state.callbacks.on_open_app_window)("library"),
                    MENU_OPEN_REPLAYS => (state.callbacks.on_open_app_window)("replays"),
                    MENU_TOGGLE_RECORDING => dispatch_toggle_recording(&state.handle),
                    MENU_SHORT_CLIP => dispatch_short_save(&state.handle),
                    MENU_SAVE_CLIP => dispatch_manual_save(&state.handle),
                    MENU_SCREENSHOT => dispatch_screenshot(&state.handle),
                    MENU_BOOKMARK => dispatch_bookmark(&state.handle),
                    MENU_TOGGLE_REPLAY => {
                        let running = state.handle.status().replay_buffering;
                        let _ = state.handle.send(if running {
                            EngineCommand::StopReplay
                        } else {
                            EngineCommand::StartReplay
                        });
                    }
                    MENU_SWITCH_MAIN_MONITOR => {
                        let mut next = state.handle.config();
                        next.target = replay_core::CaptureTarget::PrimaryMonitor;
                        let _ = state
                            .handle
                            .send(EngineCommand::ApplyConfig(Box::new(next)));
                    }
                    MENU_OPEN_FOLDER => {
                        let dir = state.handle.config().clips_dir;
                        let _ = std::fs::create_dir_all(&dir);
                        open_in_windows_shell(&dir);
                    }
                    MENU_OPEN_LOGS => {
                        let dir = default_logs_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        open_in_windows_shell(&dir);
                    }
                    MENU_EXPORT_DIAG => {
                        (state.callbacks.on_export_diagnostics)();
                    }
                    MENU_QUIT => {
                        trigger_daemon_quit_from_window(
                            hwnd,
                            "tray menu Quit selected; shutting down daemon cleanly",
                        );
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_APP_UPDATE_CONFIG => {
            register_all_hotkeys(hwnd);
            if let Some(state) = TRAY_STATE.get() {
                (state.callbacks.on_set_capture_excluded)(
                    state.exclude_from_capture.load(Ordering::SeqCst),
                );
            }
            LRESULT(0)
        }
        WM_APP_UPDATE_TRAY_TIP => {
            if let Some(state) = TRAY_STATE.get() {
                update_tray_tooltip(hwnd, state);
            }
            LRESULT(0)
        }
        WM_APP_QUIT => {
            // SAFETY: Clean shutdown requested by `TrayGuard::stop`.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_QUERYENDSESSION | WM_ENDSESSION => {
            match classify_lifecycle_message(msg, wparam.0) {
                TrayWindowLifecycleAction::QuitDaemon => {
                    let reason = if msg == WM_CLOSE {
                        "tray window received WM_CLOSE (installer upgrade or OS close); quitting daemon cleanly"
                    } else {
                        "tray window received WM_ENDSESSION; finalizing active recordings and shutting down cleanly"
                    };
                    trigger_daemon_quit_from_window(hwnd, reason);
                    LRESULT(0)
                }
                TrayWindowLifecycleAction::AllowEndSession => {
                    info!("tray window received WM_QUERYENDSESSION; allowing clean session end");
                    LRESULT(1)
                }
                TrayWindowLifecycleAction::Ignore => LRESULT(0),
            }
        }
        WM_DESTROY => {
            // SAFETY: Ends the tray message loop cleanly.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: Delegates unhandled messages to default Win32 window procedure.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrayWindowLifecycleAction {
    QuitDaemon,
    AllowEndSession,
    Ignore,
}

#[must_use]
const fn classify_lifecycle_message(msg: u32, wparam: usize) -> TrayWindowLifecycleAction {
    match msg {
        WM_CLOSE => TrayWindowLifecycleAction::QuitDaemon,
        WM_QUERYENDSESSION => TrayWindowLifecycleAction::AllowEndSession,
        WM_ENDSESSION if wparam != 0 => TrayWindowLifecycleAction::QuitDaemon,
        _ => TrayWindowLifecycleAction::Ignore,
    }
}

fn trigger_daemon_quit_from_window(hwnd: HWND, reason: &'static str) {
    if let Some(state) = TRAY_STATE.get() {
        info!("{reason}");
        state.handle.request_quit();
        (state.callbacks.on_quit)();
    }
    // SAFETY: Destroys our own hidden tray window to exit the message pump and release tray/mutex cleanly.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_messages_trigger_clean_daemon_quit() {
        assert_eq!(
            classify_lifecycle_message(WM_CLOSE, 0),
            TrayWindowLifecycleAction::QuitDaemon
        );
        assert_eq!(
            classify_lifecycle_message(WM_QUERYENDSESSION, 0),
            TrayWindowLifecycleAction::AllowEndSession
        );
        assert_eq!(
            classify_lifecycle_message(WM_ENDSESSION, 1),
            TrayWindowLifecycleAction::QuitDaemon
        );
        assert_eq!(
            classify_lifecycle_message(WM_ENDSESSION, 0),
            TrayWindowLifecycleAction::Ignore
        );
    }
}
