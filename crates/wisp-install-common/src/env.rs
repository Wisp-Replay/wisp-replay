//! Pluggable OS integration backend separating production Windows HKCU/Shell/LocalAppData access
//! from isolated in-memory + temp-directory test environments (`R7`, `R4`, `L11`).
//!
//! Guarantees that running `cargo test` NEVER reads or modifies the developer/CI machine's live
//! `HKCU` registry, Start Menu, Desktop, or `%LOCALAPPDATA%\Wisp` directories.

use std::path::{Path, PathBuf};

use crate::identity::InstallError;
use crate::manifest::InstalledFileRecord;
use crate::paths::{logs_root_dir, maintenance_root_dir, updates_root_dir};
use crate::registry::{
    HkcuMutationPlan, HkcuSnapshot, apply_hkcu_mutation_plan_checked_under, capture_hkcu_snapshot,
    is_autostart_registered_for_dir, plan_native_hkcu_registration, plan_owned_hkcu_removal,
    read_legacy_inno_install_location, read_native_registered_install_location,
    read_native_uninstall_string, register_native_hkcu, remove_legacy_inno_registration_if_owned,
    remove_owned_hkcu_entries, restore_hkcu_mutations, restore_hkcu_snapshot,
    validate_hkcu_mutation_plan,
};
use crate::shortcuts::{
    has_owned_desktop_shortcut, remove_owned_shortcuts, sync_install_shortcuts,
};

/// Abstraction over Windows per-user OS integration (`HKCU`, shell shortcuts, and data roots).
pub trait OsIntegrationEnv {
    fn maintenance_root(&self) -> PathBuf;
    fn updates_root(&self) -> PathBuf;
    fn logs_root(&self) -> PathBuf;
    fn is_process_elevated(&self) -> Result<bool, InstallError>;

    fn read_native_install_location(&self) -> Option<PathBuf>;
    fn read_native_uninstall_string(&self) -> Option<String>;
    fn read_legacy_inno_install_location(&self) -> Option<PathBuf>;
    fn is_autostart_registered_for_dir(&self, install_dir: &Path) -> bool;
    fn has_owned_desktop_shortcut(&self, install_dir: &Path) -> bool;

    fn capture_hkcu_snapshot(&self) -> Result<HkcuSnapshot, InstallError>;
    fn plan_native_hkcu_registration(
        &self,
        install_dir: &Path,
        version: &str,
        installed_bytes: u64,
        autostart: bool,
    ) -> Result<HkcuMutationPlan, InstallError>;
    fn plan_owned_hkcu_removal(&self, install_dir: &Path)
    -> Result<HkcuMutationPlan, InstallError>;
    fn restore_hkcu_snapshot(&self, snap: &HkcuSnapshot) -> Result<(), InstallError>;
    fn restore_hkcu_mutations(
        &self,
        install_dir: &Path,
        is_uninstall: bool,
        plan: &HkcuMutationPlan,
        fallback_snap: &HkcuSnapshot,
    ) -> Result<(), InstallError>;
    fn apply_hkcu_registration_plan(
        &self,
        install_dir: &Path,
        version: &str,
        installed_bytes: u64,
        autostart: bool,
        plan: &HkcuMutationPlan,
    ) -> Result<(), InstallError>;
    fn apply_hkcu_removal_plan(
        &self,
        install_dir: &Path,
        plan: &HkcuMutationPlan,
    ) -> Result<(), InstallError>;
    fn register_native_hkcu(
        &self,
        install_dir: &Path,
        version: &str,
        installed_bytes: u64,
        autostart: bool,
    ) -> Result<(), InstallError>;
    fn remove_legacy_inno_registration_if_owned(
        &self,
        install_dir: &Path,
    ) -> Result<(), InstallError>;
    fn remove_owned_hkcu_entries(&self, install_dir: &Path) -> Result<(), InstallError>;

    fn sync_install_shortcuts(
        &self,
        install_dir: &Path,
        committed_files: &[InstalledFileRecord],
        desktop_shortcut: bool,
    ) -> Result<Vec<String>, InstallError>;
    fn remove_owned_shortcuts(&self, install_dir: &Path) -> Result<Vec<String>, InstallError>;
}

/// Production Windows per-user integration environment (`HKCU` + COM `IShellLinkW` + `%LOCALAPPDATA%\Wisp`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealWindowsEnv;

impl OsIntegrationEnv for RealWindowsEnv {
    fn maintenance_root(&self) -> PathBuf {
        maintenance_root_dir()
    }

    fn updates_root(&self) -> PathBuf {
        updates_root_dir()
    }

    fn logs_root(&self) -> PathBuf {
        logs_root_dir()
    }

    fn is_process_elevated(&self) -> Result<bool, InstallError> {
        crate::maintenance::is_process_elevated()
    }

    fn read_native_install_location(&self) -> Option<PathBuf> {
        read_native_registered_install_location()
    }

    fn read_native_uninstall_string(&self) -> Option<String> {
        read_native_uninstall_string()
    }

    fn read_legacy_inno_install_location(&self) -> Option<PathBuf> {
        read_legacy_inno_install_location()
    }

    fn is_autostart_registered_for_dir(&self, install_dir: &Path) -> bool {
        is_autostart_registered_for_dir(install_dir)
    }

    fn has_owned_desktop_shortcut(&self, install_dir: &Path) -> bool {
        has_owned_desktop_shortcut(install_dir)
    }

    fn capture_hkcu_snapshot(&self) -> Result<HkcuSnapshot, InstallError> {
        capture_hkcu_snapshot()
    }

    fn plan_native_hkcu_registration(
        &self,
        install_dir: &Path,
        version: &str,
        installed_bytes: u64,
        autostart: bool,
    ) -> Result<HkcuMutationPlan, InstallError> {
        plan_native_hkcu_registration(install_dir, version, installed_bytes, autostart)
    }

    fn plan_owned_hkcu_removal(
        &self,
        install_dir: &Path,
    ) -> Result<HkcuMutationPlan, InstallError> {
        plan_owned_hkcu_removal(install_dir)
    }

    fn restore_hkcu_snapshot(&self, snap: &HkcuSnapshot) -> Result<(), InstallError> {
        restore_hkcu_snapshot(snap)
    }

    fn restore_hkcu_mutations(
        &self,
        install_dir: &Path,
        is_uninstall: bool,
        plan: &HkcuMutationPlan,
        fallback_snap: &HkcuSnapshot,
    ) -> Result<(), InstallError> {
        // Distinguish a valid per-value plan (either explicitly `recorded: true` — even if empty —
        // OR a populated legacy plan with entries) from a truly pre-H6 evidence record lacking any
        // plan (`H6`). Never discard a populated legacy plan in favor of broad snapshot restore!
        if !plan.has_authoritative_plan() {
            restore_hkcu_snapshot(fallback_snap)
        } else {
            validate_hkcu_mutation_plan(plan, install_dir, is_uninstall)?;
            restore_hkcu_mutations(plan)
        }
    }

    fn apply_hkcu_registration_plan(
        &self,
        install_dir: &Path,
        _version: &str,
        _installed_bytes: u64,
        _autostart: bool,
        plan: &HkcuMutationPlan,
    ) -> Result<(), InstallError> {
        apply_hkcu_mutation_plan_checked_under("", plan, install_dir, false)
    }

    fn apply_hkcu_removal_plan(
        &self,
        install_dir: &Path,
        plan: &HkcuMutationPlan,
    ) -> Result<(), InstallError> {
        apply_hkcu_mutation_plan_checked_under("", plan, install_dir, true)
    }

    fn register_native_hkcu(
        &self,
        install_dir: &Path,
        version: &str,
        installed_bytes: u64,
        autostart: bool,
    ) -> Result<(), InstallError> {
        register_native_hkcu(install_dir, version, installed_bytes, autostart)
    }

    fn remove_legacy_inno_registration_if_owned(
        &self,
        install_dir: &Path,
    ) -> Result<(), InstallError> {
        remove_legacy_inno_registration_if_owned(install_dir)
    }

    fn remove_owned_hkcu_entries(&self, install_dir: &Path) -> Result<(), InstallError> {
        remove_owned_hkcu_entries(install_dir)
    }

    fn sync_install_shortcuts(
        &self,
        install_dir: &Path,
        committed_files: &[InstalledFileRecord],
        desktop_shortcut: bool,
    ) -> Result<Vec<String>, InstallError> {
        sync_install_shortcuts(install_dir, committed_files, desktop_shortcut)
    }

    fn remove_owned_shortcuts(&self, install_dir: &Path) -> Result<Vec<String>, InstallError> {
        remove_owned_shortcuts(install_dir)
    }
}

/// Completely isolated in-memory + temp-dir test environment (`R7`).
/// Never reads or writes real Windows HKCU, Start Menu, Desktop, or `%LOCALAPPDATA%\Wisp`!
#[cfg(any(test, feature = "test-helpers"))]
pub mod isolated {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use crate::identity::{
        ExitReason, InstallError, PRIMARY_EXE_NAME, PROTOCOL_SUBKEY, RUN_SUBKEY, UNINSTALL_SUBKEY,
    };
    use crate::manifest::InstalledFileRecord;
    use crate::paths::paths_equal_case_insensitive;
    use crate::registry::{
        HkcuMutationDecision, HkcuMutationPlan, HkcuSnapshot, HkcuValueMutation, RegRawValue,
        command_line_targets_exe, evaluate_hkcu_mutation_decision, validate_hkcu_mutation_plan,
    };

    use super::OsIntegrationEnv;

    #[derive(Clone, Debug, Default)]
    pub struct IsolatedOsState {
        pub hkcu: HkcuSnapshot,
        pub legacy_inno_location: Option<PathBuf>,
        pub desktop_shortcut_target: Option<PathBuf>,
        pub start_menu_shortcuts: BTreeMap<String, (PathBuf, String)>,
        pub fail_capture_hkcu: bool,
        pub fail_register_hkcu: bool,
        pub fail_sync_shortcuts: bool,
        pub fail_remove_legacy_inno: bool,
        pub fail_remove_hkcu: bool,
        pub simulated_elevated: bool,
    }

    #[derive(Clone, Debug)]
    pub struct IsolatedTestEnv {
        pub root: PathBuf,
        pub state: Arc<Mutex<IsolatedOsState>>,
    }

    impl IsolatedTestEnv {
        pub fn new(root: PathBuf) -> Self {
            Self {
                root,
                state: Arc::new(Mutex::new(IsolatedOsState::default())),
            }
        }

        pub fn snapshot_state(&self) -> IsolatedOsState {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn decode_sz(opt: Option<&RegRawValue>) -> Option<String> {
            let v = opt?;
            if v.data.len() < 2 || !v.data.len().is_multiple_of(2) {
                return None;
            }
            let units: Vec<u16> = v
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(units.strip_suffix(&[0]).unwrap_or(&units)).ok()
        }

        fn decode_dw(opt: Option<&RegRawValue>) -> Option<u32> {
            let v = opt?;
            v.data.as_slice().try_into().ok().map(u32::from_le_bytes)
        }

        /// Checked per-value HKCU executor sharing production's exact `evaluate_hkcu_mutation_decision`
        /// (idempotent re-apply, skip external edits on removal, fail closed on write conflict)
        /// (`Round-8 Low #1` / `H6`).
        fn apply_isolated_plan_checked(
            &self,
            install_dir: &Path,
            is_uninstall: bool,
            plan: &HkcuMutationPlan,
        ) -> Result<(), InstallError> {
            validate_hkcu_mutation_plan(plan, install_dir, is_uninstall)?;
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if is_uninstall && st.fail_remove_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected HKCU uninstall removal failure.",
                ));
            }
            let proto_cmd_key = format!("{PROTOCOL_SUBKEY}\\shell\\open\\command");
            for m in &plan.value_mutations {
                if !is_uninstall
                    && st.fail_register_hkcu
                    && m.subkey.eq_ignore_ascii_case(UNINSTALL_SUBKEY)
                {
                    return Err(InstallError::new(
                        ExitReason::IntegrationFailed,
                        "Injected isolated HKCU registration failure.",
                    ));
                }
                let current_raw: Option<RegRawValue> = if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("Wisp")
                {
                    st.hkcu.run_wisp.as_deref().map(RegRawValue::from_sz)
                } else if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("ClippingVidApp")
                {
                    st.hkcu
                        .run_legacy_clipping
                        .as_deref()
                        .map(RegRawValue::from_sz)
                } else if m.subkey.eq_ignore_ascii_case(&proto_cmd_key) {
                    st.hkcu
                        .protocol_command
                        .as_deref()
                        .map(RegRawValue::from_sz)
                } else if m.subkey.eq_ignore_ascii_case(UNINSTALL_SUBKEY) {
                    match m.value_name.as_str() {
                        "DisplayName" => st
                            .hkcu
                            .uninstall_display_name
                            .as_deref()
                            .map(RegRawValue::from_sz),
                        "DisplayVersion" => st
                            .hkcu
                            .uninstall_display_version
                            .as_deref()
                            .map(RegRawValue::from_sz),
                        "InstallLocation" => st
                            .hkcu
                            .uninstall_install_location
                            .as_deref()
                            .map(RegRawValue::from_sz),
                        "UninstallString" => st
                            .hkcu
                            .uninstall_string
                            .as_deref()
                            .map(RegRawValue::from_sz),
                        "QuietUninstallString" => st
                            .hkcu
                            .quiet_uninstall_string
                            .as_deref()
                            .map(RegRawValue::from_sz),
                        "EstimatedSize" => st
                            .hkcu
                            .uninstall_estimated_size
                            .map(RegRawValue::from_dword),
                        _ => continue,
                    }
                } else {
                    continue;
                };

                match evaluate_hkcu_mutation_decision(current_raw.as_ref(), m) {
                    HkcuMutationDecision::AlreadyApplied
                    | HkcuMutationDecision::SkipExternalEditOnRemoval => continue,
                    HkcuMutationDecision::Conflict => {
                        return Err(InstallError::new(
                            ExitReason::IntegrationFailed,
                            format!(
                                "Isolated HKCU value '{}\\{}' changed concurrently between planning and apply.",
                                m.subkey, m.value_name
                            ),
                        ));
                    }
                    HkcuMutationDecision::Apply => {}
                }

                if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("Wisp")
                {
                    st.hkcu.run_wisp = Self::decode_sz(m.expected_new_value.as_ref());
                } else if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("ClippingVidApp")
                {
                    st.hkcu.run_legacy_clipping = Self::decode_sz(m.expected_new_value.as_ref());
                } else if m.subkey.eq_ignore_ascii_case(&proto_cmd_key) {
                    st.hkcu.protocol_command = Self::decode_sz(m.expected_new_value.as_ref());
                    st.hkcu.protocol_present = st.hkcu.protocol_command.is_some();
                } else if m.subkey.eq_ignore_ascii_case(UNINSTALL_SUBKEY) {
                    match m.value_name.as_str() {
                        "DisplayName" => {
                            st.hkcu.uninstall_display_name =
                                Self::decode_sz(m.expected_new_value.as_ref());
                        }
                        "DisplayVersion" => {
                            st.hkcu.uninstall_display_version =
                                Self::decode_sz(m.expected_new_value.as_ref());
                        }
                        "InstallLocation" => {
                            st.hkcu.uninstall_install_location =
                                Self::decode_sz(m.expected_new_value.as_ref());
                            st.hkcu.uninstall_present =
                                st.hkcu.uninstall_install_location.is_some();
                        }
                        "UninstallString" => {
                            st.hkcu.uninstall_string =
                                Self::decode_sz(m.expected_new_value.as_ref());
                        }
                        "QuietUninstallString" => {
                            st.hkcu.quiet_uninstall_string =
                                Self::decode_sz(m.expected_new_value.as_ref());
                        }
                        "EstimatedSize" => {
                            st.hkcu.uninstall_estimated_size =
                                Self::decode_dw(m.expected_new_value.as_ref());
                        }
                        _ => {}
                    }
                }
            }
            if !is_uninstall && st.fail_register_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected isolated HKCU registration failure.",
                ));
            }
            Ok(())
        }
    }

    impl OsIntegrationEnv for IsolatedTestEnv {
        fn maintenance_root(&self) -> PathBuf {
            self.root.join("maintenance")
        }

        fn updates_root(&self) -> PathBuf {
            self.root.join("updates")
        }

        fn logs_root(&self) -> PathBuf {
            self.root.join("logs")
        }

        fn is_process_elevated(&self) -> Result<bool, InstallError> {
            Ok(self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .simulated_elevated)
        }

        fn read_native_install_location(&self) -> Option<PathBuf> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.hkcu
                .uninstall_install_location
                .as_deref()
                .map(PathBuf::from)
        }

        fn read_native_uninstall_string(&self) -> Option<String> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.hkcu.uninstall_string.clone()
        }

        fn read_legacy_inno_install_location(&self) -> Option<PathBuf> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.legacy_inno_location.clone()
        }

        fn is_autostart_registered_for_dir(&self, install_dir: &Path) -> bool {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.hkcu.run_wisp.as_deref().is_some_and(|cmd| {
                command_line_targets_exe(cmd, &install_dir.join(PRIMARY_EXE_NAME))
            })
        }

        fn has_owned_desktop_shortcut(&self, install_dir: &Path) -> bool {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.desktop_shortcut_target.as_deref().is_some_and(|t| {
                paths_equal_case_insensitive(t, &install_dir.join(PRIMARY_EXE_NAME))
            })
        }

        fn capture_hkcu_snapshot(&self) -> Result<HkcuSnapshot, InstallError> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_capture_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected isolated HKCU snapshot capture failure.",
                ));
            }
            Ok(st.hkcu.clone())
        }

        fn plan_native_hkcu_registration(
            &self,
            install_dir: &Path,
            version: &str,
            installed_bytes: u64,
            autostart: bool,
        ) -> Result<HkcuMutationPlan, InstallError> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_capture_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected isolated HKCU snapshot capture failure.",
                ));
            }
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            let exe_str = exe.to_string_lossy().into_owned();
            let mut muts = Vec::new();
            if autostart {
                muts.push(HkcuValueMutation {
                    subkey: RUN_SUBKEY.into(),
                    value_name: "Wisp".into(),
                    old_value: st.hkcu.run_wisp.as_deref().map(RegRawValue::from_sz),
                    expected_new_value: Some(RegRawValue::from_sz(&format!(
                        "\"{exe_str}\" --minimized"
                    ))),
                });
            } else if st
                .hkcu
                .run_wisp
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                muts.push(HkcuValueMutation {
                    subkey: RUN_SUBKEY.into(),
                    value_name: "Wisp".into(),
                    old_value: st.hkcu.run_wisp.as_deref().map(RegRawValue::from_sz),
                    expected_new_value: None,
                });
            }
            muts.push(HkcuValueMutation {
                subkey: format!("{PROTOCOL_SUBKEY}\\shell\\open\\command"),
                value_name: String::new(),
                old_value: st
                    .hkcu
                    .protocol_command
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz(&format!(
                    "\"{exe_str}\" --auth-callback \"%1\""
                ))),
            });
            let size_kb = u32::try_from(installed_bytes.div_ceil(1024)).unwrap_or(u32::MAX);
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "DisplayName".into(),
                old_value: st
                    .hkcu
                    .uninstall_display_name
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz("Wisp")),
            });
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "DisplayVersion".into(),
                old_value: st
                    .hkcu
                    .uninstall_display_version
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz(version)),
            });
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "InstallLocation".into(),
                old_value: st
                    .hkcu
                    .uninstall_install_location
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz(&install_dir.to_string_lossy())),
            });
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "UninstallString".into(),
                old_value: st
                    .hkcu
                    .uninstall_string
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz(&format!(
                    "\"{exe_str}\" --uninstall"
                ))),
            });
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "QuietUninstallString".into(),
                old_value: st
                    .hkcu
                    .quiet_uninstall_string
                    .as_deref()
                    .map(RegRawValue::from_sz),
                expected_new_value: Some(RegRawValue::from_sz(&format!(
                    "\"{exe_str}\" --uninstall --silent"
                ))),
            });
            muts.push(HkcuValueMutation {
                subkey: UNINSTALL_SUBKEY.into(),
                value_name: "EstimatedSize".into(),
                old_value: st
                    .hkcu
                    .uninstall_estimated_size
                    .map(RegRawValue::from_dword),
                expected_new_value: Some(RegRawValue::from_dword(size_kb)),
            });
            Ok(HkcuMutationPlan {
                recorded: true,
                value_mutations: muts,
                created_subkeys: Vec::new(),
            })
        }

        fn plan_owned_hkcu_removal(
            &self,
            install_dir: &Path,
        ) -> Result<HkcuMutationPlan, InstallError> {
            let st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_capture_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected isolated HKCU snapshot capture failure.",
                ));
            }
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            let mut muts = Vec::new();
            if st
                .hkcu
                .run_wisp
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                muts.push(HkcuValueMutation {
                    subkey: RUN_SUBKEY.into(),
                    value_name: "Wisp".into(),
                    old_value: st.hkcu.run_wisp.as_deref().map(RegRawValue::from_sz),
                    expected_new_value: None,
                });
            }
            if st
                .hkcu
                .protocol_command
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                muts.push(HkcuValueMutation {
                    subkey: format!("{PROTOCOL_SUBKEY}\\shell\\open\\command"),
                    value_name: String::new(),
                    old_value: st
                        .hkcu
                        .protocol_command
                        .as_deref()
                        .map(RegRawValue::from_sz),
                    expected_new_value: None,
                });
            }
            if st
                .hkcu
                .uninstall_install_location
                .as_deref()
                .is_some_and(|loc| paths_equal_case_insensitive(Path::new(loc), install_dir))
            {
                if let Some(ref v) = st.hkcu.uninstall_display_name {
                    muts.push(HkcuValueMutation {
                        subkey: UNINSTALL_SUBKEY.into(),
                        value_name: "DisplayName".into(),
                        old_value: Some(RegRawValue::from_sz(v)),
                        expected_new_value: None,
                    });
                }
                if let Some(ref v) = st.hkcu.uninstall_display_version {
                    muts.push(HkcuValueMutation {
                        subkey: UNINSTALL_SUBKEY.into(),
                        value_name: "DisplayVersion".into(),
                        old_value: Some(RegRawValue::from_sz(v)),
                        expected_new_value: None,
                    });
                }
                muts.push(HkcuValueMutation {
                    subkey: UNINSTALL_SUBKEY.into(),
                    value_name: "InstallLocation".into(),
                    old_value: st
                        .hkcu
                        .uninstall_install_location
                        .as_deref()
                        .map(RegRawValue::from_sz),
                    expected_new_value: None,
                });
                if let Some(ref v) = st.hkcu.uninstall_string {
                    muts.push(HkcuValueMutation {
                        subkey: UNINSTALL_SUBKEY.into(),
                        value_name: "UninstallString".into(),
                        old_value: Some(RegRawValue::from_sz(v)),
                        expected_new_value: None,
                    });
                }
                if let Some(ref v) = st.hkcu.quiet_uninstall_string {
                    muts.push(HkcuValueMutation {
                        subkey: UNINSTALL_SUBKEY.into(),
                        value_name: "QuietUninstallString".into(),
                        old_value: Some(RegRawValue::from_sz(v)),
                        expected_new_value: None,
                    });
                }
                if let Some(v) = st.hkcu.uninstall_estimated_size {
                    muts.push(HkcuValueMutation {
                        subkey: UNINSTALL_SUBKEY.into(),
                        value_name: "EstimatedSize".into(),
                        old_value: Some(RegRawValue::from_dword(v)),
                        expected_new_value: None,
                    });
                }
            }
            Ok(HkcuMutationPlan {
                recorded: true,
                value_mutations: muts,
                created_subkeys: Vec::new(),
            })
        }

        fn restore_hkcu_snapshot(&self, snap: &HkcuSnapshot) -> Result<(), InstallError> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .hkcu = snap.clone();
            Ok(())
        }

        fn restore_hkcu_mutations(
            &self,
            install_dir: &Path,
            is_uninstall: bool,
            plan: &HkcuMutationPlan,
            fallback_snap: &HkcuSnapshot,
        ) -> Result<(), InstallError> {
            if !plan.has_authoritative_plan() {
                return self.restore_hkcu_snapshot(fallback_snap);
            }
            validate_hkcu_mutation_plan(plan, install_dir, is_uninstall)?;
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let proto_cmd_key = format!("{PROTOCOL_SUBKEY}\\shell\\open\\command");
            for m in &plan.value_mutations {
                let decode_sz = |opt: Option<&RegRawValue>| -> Option<String> {
                    let v = opt?;
                    if v.data.len() < 2 || !v.data.len().is_multiple_of(2) {
                        return None;
                    }
                    let units: Vec<u16> = v
                        .data
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_le_bytes(*c))
                        .collect();
                    String::from_utf16(units.strip_suffix(&[0]).unwrap_or(&units)).ok()
                };
                let decode_dw = |opt: Option<&RegRawValue>| -> Option<u32> {
                    let v = opt?;
                    v.data.as_slice().try_into().ok().map(u32::from_le_bytes)
                };
                if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("Wisp")
                {
                    if st.hkcu.run_wisp == decode_sz(m.expected_new_value.as_ref()) {
                        st.hkcu.run_wisp = decode_sz(m.old_value.as_ref());
                    }
                } else if m.subkey.eq_ignore_ascii_case(RUN_SUBKEY)
                    && m.value_name.eq_ignore_ascii_case("ClippingVidApp")
                {
                    if st.hkcu.run_legacy_clipping == decode_sz(m.expected_new_value.as_ref()) {
                        st.hkcu.run_legacy_clipping = decode_sz(m.old_value.as_ref());
                    }
                } else if m.subkey.eq_ignore_ascii_case(&proto_cmd_key) {
                    if st.hkcu.protocol_command == decode_sz(m.expected_new_value.as_ref()) {
                        st.hkcu.protocol_command = decode_sz(m.old_value.as_ref());
                        st.hkcu.protocol_present = st.hkcu.protocol_command.is_some();
                    }
                } else if m.subkey.eq_ignore_ascii_case(UNINSTALL_SUBKEY) {
                    match m.value_name.as_str() {
                        "DisplayName" => {
                            if st.hkcu.uninstall_display_name
                                == decode_sz(m.expected_new_value.as_ref())
                            {
                                st.hkcu.uninstall_display_name = decode_sz(m.old_value.as_ref());
                            }
                        }
                        "DisplayVersion" => {
                            if st.hkcu.uninstall_display_version
                                == decode_sz(m.expected_new_value.as_ref())
                            {
                                st.hkcu.uninstall_display_version = decode_sz(m.old_value.as_ref());
                            }
                        }
                        "InstallLocation" => {
                            if st.hkcu.uninstall_install_location
                                == decode_sz(m.expected_new_value.as_ref())
                            {
                                st.hkcu.uninstall_install_location =
                                    decode_sz(m.old_value.as_ref());
                                st.hkcu.uninstall_present =
                                    st.hkcu.uninstall_install_location.is_some();
                            }
                        }
                        "UninstallString" => {
                            if st.hkcu.uninstall_string == decode_sz(m.expected_new_value.as_ref())
                            {
                                st.hkcu.uninstall_string = decode_sz(m.old_value.as_ref());
                            }
                        }
                        "QuietUninstallString" => {
                            if st.hkcu.quiet_uninstall_string
                                == decode_sz(m.expected_new_value.as_ref())
                            {
                                st.hkcu.quiet_uninstall_string = decode_sz(m.old_value.as_ref());
                            }
                        }
                        "EstimatedSize"
                            if st.hkcu.uninstall_estimated_size
                                == decode_dw(m.expected_new_value.as_ref()) =>
                        {
                            st.hkcu.uninstall_estimated_size = decode_dw(m.old_value.as_ref());
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        }

        fn apply_hkcu_registration_plan(
            &self,
            install_dir: &Path,
            _version: &str,
            _installed_bytes: u64,
            _autostart: bool,
            plan: &HkcuMutationPlan,
        ) -> Result<(), InstallError> {
            self.apply_isolated_plan_checked(install_dir, false, plan)
        }

        fn apply_hkcu_removal_plan(
            &self,
            install_dir: &Path,
            plan: &HkcuMutationPlan,
        ) -> Result<(), InstallError> {
            self.apply_isolated_plan_checked(install_dir, true, plan)
        }

        fn register_native_hkcu(
            &self,
            install_dir: &Path,
            version: &str,
            installed_bytes: u64,
            autostart: bool,
        ) -> Result<(), InstallError> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            let exe_str = exe.to_string_lossy().into_owned();
            // Simulate partial write before injected failure so HKCU rollback is genuinely tested!
            if autostart {
                st.hkcu.run_wisp = Some(format!("\"{exe_str}\" --minimized"));
            } else if st
                .hkcu
                .run_wisp
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                st.hkcu.run_wisp = None;
            }
            st.hkcu.protocol_present = true;
            st.hkcu.protocol_command = Some(format!("\"{exe_str}\" --auth-callback \"%1\""));
            if st.fail_register_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected isolated HKCU registration failure.",
                ));
            }
            st.hkcu.uninstall_present = true;
            st.hkcu.uninstall_display_name = Some("Wisp".to_string());
            st.hkcu.uninstall_display_version = Some(version.to_string());
            st.hkcu.uninstall_install_location = Some(install_dir.to_string_lossy().into_owned());
            st.hkcu.uninstall_string = Some(format!("\"{exe_str}\" --uninstall"));
            st.hkcu.quiet_uninstall_string = Some(format!("\"{exe_str}\" --uninstall --silent"));
            st.hkcu.uninstall_estimated_size =
                Some(u32::try_from(installed_bytes.div_ceil(1024)).unwrap_or(u32::MAX));
            Ok(())
        }

        fn remove_legacy_inno_registration_if_owned(
            &self,
            install_dir: &Path,
        ) -> Result<(), InstallError> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_remove_legacy_inno {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected legacy Inno registry deletion failure.",
                ));
            }
            if st
                .legacy_inno_location
                .as_deref()
                .is_some_and(|loc| paths_equal_case_insensitive(loc, install_dir))
            {
                st.legacy_inno_location = None;
            }
            Ok(())
        }

        fn remove_owned_hkcu_entries(&self, install_dir: &Path) -> Result<(), InstallError> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_remove_hkcu {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected HKCU uninstall removal failure.",
                ));
            }
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            if st
                .hkcu
                .run_wisp
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                st.hkcu.run_wisp = None;
            }
            if st
                .hkcu
                .protocol_command
                .as_deref()
                .is_some_and(|c| command_line_targets_exe(c, &exe))
            {
                st.hkcu.protocol_present = false;
                st.hkcu.protocol_command = None;
            }
            if st
                .hkcu
                .uninstall_install_location
                .as_deref()
                .is_some_and(|loc| paths_equal_case_insensitive(Path::new(loc), install_dir))
            {
                st.hkcu.uninstall_present = false;
                st.hkcu.uninstall_install_location = None;
                st.hkcu.uninstall_string = None;
                st.hkcu.quiet_uninstall_string = None;
                st.hkcu.uninstall_display_version = None;
            }
            Ok(())
        }

        fn sync_install_shortcuts(
            &self,
            install_dir: &Path,
            committed_files: &[InstalledFileRecord],
            desktop_shortcut: bool,
        ) -> Result<Vec<String>, InstallError> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.fail_sync_shortcuts {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected shortcut sync failure.",
                ));
            }
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            st.start_menu_shortcuts
                .insert("Wisp.lnk".into(), (exe.clone(), String::new()));
            st.start_menu_shortcuts.insert(
                "Uninstall Wisp.lnk".into(),
                (exe.clone(), "--uninstall".into()),
            );
            if committed_files
                .iter()
                .any(|f| f.name.eq_ignore_ascii_case("run-encoder-check.bat"))
            {
                st.start_menu_shortcuts.insert(
                    "Wisp Hardware Encoder Check.lnk".into(),
                    (install_dir.join("run-encoder-check.bat"), String::new()),
                );
            } else {
                st.start_menu_shortcuts
                    .remove("Wisp Hardware Encoder Check.lnk");
            }
            if desktop_shortcut {
                st.desktop_shortcut_target = Some(exe);
            } else if st
                .desktop_shortcut_target
                .as_deref()
                .is_some_and(|t| paths_equal_case_insensitive(t, &exe))
            {
                st.desktop_shortcut_target = None;
            }
            Ok(Vec::new())
        }

        fn remove_owned_shortcuts(&self, install_dir: &Path) -> Result<Vec<String>, InstallError> {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let exe = install_dir.join(PRIMARY_EXE_NAME);
            st.start_menu_shortcuts
                .retain(|_, (target, _)| !crate::paths::path_is_within(target, install_dir));
            if st
                .desktop_shortcut_target
                .as_deref()
                .is_some_and(|t| paths_equal_case_insensitive(t, &exe))
            {
                st.desktop_shortcut_target = None;
            }
            Ok(Vec::new())
        }
    }
}
