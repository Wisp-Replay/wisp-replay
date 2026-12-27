use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

use crate::wgc::CaptureError;

/// RAII guard for multithreaded WinRT/COM initialization on the current thread.
///
/// Automatically balances `RoInitialize` with `RoUninitialize` on drop, unless the thread
/// was already initialized in another apartment mode (`RPC_E_CHANGED_MODE`).
#[derive(Debug)]
pub struct WinRtGuard {
    should_uninit: bool,
}

impl WinRtGuard {
    /// Initialize WinRT/COM in multithreaded apartment mode on the current thread.
    pub fn init_mta() -> Result<Self, CaptureError> {
        // SAFETY: `RoInitialize` is safe to call once per thread; its HRESULT is checked below
        // and paired with `RoUninitialize` in `Drop` only when initialization succeeded.
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Ok(Self {
                should_uninit: true,
            }),
            Err(err) if err.code() == S_FALSE => Ok(Self {
                should_uninit: true,
            }),
            Err(err) if err.code() == RPC_E_CHANGED_MODE => Ok(Self {
                should_uninit: false,
            }),
            Err(err) => Err(CaptureError::Win32 {
                context: "RoInitialize(RO_INIT_MULTITHREADED)",
                source: err,
            }),
        }
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches the successful `RoInitialize` call made on this thread in `init_mta`.
            unsafe {
                RoUninitialize();
            }
        }
    }
}
