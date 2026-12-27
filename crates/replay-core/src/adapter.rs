use thiserror::Error;

/// Pure-Rust description of a DXGI adapter candidate for deterministic selection tests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterCandidate {
    /// Enumeration index in `IDXGIFactory1::EnumAdapters1`.
    pub index: u32,
    /// Human-readable `DXGI_ADAPTER_DESC1::Description`.
    pub name: String,
    /// Packed 64-bit adapter LUID (`((HighPart as u64) << 32) | (LowPart as u64)`).
    pub luid: u64,
    /// `DXGI_ADAPTER_DESC1::DedicatedVideoMemory` in bytes.
    pub dedicated_video_memory: u64,
    /// Whether `DXGI_ADAPTER_FLAG_SOFTWARE` is set.
    pub is_software: bool,
    /// Whether this adapter owns the target `HMONITOR`.
    pub owns_target_output: bool,
}

impl AdapterCandidate {
    /// True if the adapter is likely a software or virtual display adapter (e.g., WARP, MuMuPlayer).
    #[must_use]
    pub fn is_virtual_or_software(&self) -> bool {
        if self.is_software {
            return true;
        }
        let lower = self.name.to_ascii_lowercase();
        let virtual_markers = [
            "microsoft basic render",
            "virtual display",
            "mumuplayer",
            "parsec virtual",
            "iddsampledriver",
            "remote display",
        ];
        if virtual_markers.iter().any(|m| lower.contains(m)) {
            return true;
        }
        // Real discrete/integrated GPUs report dedicated VRAM > 0 (or non-virtual iGPU drivers);
        // software/virtual indirect display adapters routinely report 0 bytes dedicated VRAM.
        self.dedicated_video_memory == 0 && !is_known_hardware_vendor(&lower)
    }
}

fn is_known_hardware_vendor(lower_name: &str) -> bool {
    ["nvidia", "amd", "radeon", "intel"]
        .iter()
        .any(|vendor| lower_name.contains(vendor))
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum AdapterSelectionError {
    #[error("no suitable hardware DXGI adapter found")]
    NoHardwareAdapter,
}

/// Select the best hardware DXGI adapter:
/// 1. Reject software and virtual display adapters (e.g., WARP, MuMuPlayer).
/// 2. Prefer a hardware adapter that owns the target `HMONITOR`.
/// 3. Break ties / fallback by highest `dedicated_video_memory`.
pub fn select_hardware_adapter(
    candidates: &[AdapterCandidate],
) -> Result<&AdapterCandidate, AdapterSelectionError> {
    candidates
        .iter()
        .filter(|c| !c.is_virtual_or_software())
        .max_by_key(|c| {
            (
                c.owns_target_output,
                c.dedicated_video_memory,
                std::cmp::Reverse(c.index),
            )
        })
        .ok_or(AdapterSelectionError::NoHardwareAdapter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mumu_virtual_adapter_and_warp_in_favor_of_rtx_3090() {
        let candidates = vec![
            AdapterCandidate {
                index: 0,
                name: "MuMuPlayer Virtual Display Adapter".into(),
                luid: 1,
                dedicated_video_memory: 0,
                is_software: false,
                owns_target_output: true,
            },
            AdapterCandidate {
                index: 1,
                name: "NVIDIA GeForce RTX 3090".into(),
                luid: 2,
                dedicated_video_memory: 24 * 1024 * 1024 * 1024,
                is_software: false,
                owns_target_output: true,
            },
            AdapterCandidate {
                index: 2,
                name: "Microsoft Basic Render Driver".into(),
                luid: 3,
                dedicated_video_memory: 0,
                is_software: true,
                owns_target_output: false,
            },
        ];

        let chosen = select_hardware_adapter(&candidates).expect("select hardware GPU");
        assert_eq!(chosen.name, "NVIDIA GeForce RTX 3090");
        assert_eq!(chosen.index, 1);
    }

    #[test]
    fn prefers_hardware_adapter_owning_target_monitor() {
        let candidates = vec![
            AdapterCandidate {
                index: 0,
                name: "NVIDIA GeForce RTX 3090".into(),
                luid: 10,
                dedicated_video_memory: 24 * 1024 * 1024 * 1024,
                is_software: false,
                owns_target_output: false,
            },
            AdapterCandidate {
                index: 1,
                name: "Intel(R) UHD Graphics 630".into(),
                luid: 20,
                dedicated_video_memory: 128 * 1024 * 1024,
                is_software: false,
                owns_target_output: true,
            },
        ];

        let chosen = select_hardware_adapter(&candidates).expect("select owning GPU");
        assert_eq!(chosen.name, "Intel(R) UHD Graphics 630");
    }

    #[test]
    fn fails_if_only_virtual_and_software_adapters_exist() {
        let candidates = vec![
            AdapterCandidate {
                index: 0,
                name: "MuMuPlayer Virtual Display Adapter".into(),
                luid: 1,
                dedicated_video_memory: 0,
                is_software: false,
                owns_target_output: false,
            },
            AdapterCandidate {
                index: 1,
                name: "Microsoft Basic Render Driver".into(),
                luid: 2,
                dedicated_video_memory: 0,
                is_software: true,
                owns_target_output: false,
            },
        ];

        assert_eq!(
            select_hardware_adapter(&candidates),
            Err(AdapterSelectionError::NoHardwareAdapter)
        );
    }
}
