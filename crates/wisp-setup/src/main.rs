//! Entry point and strict `args_os()` CLI parser for Wisp's native Windows x64 installer.
//!
//! # Exit-Code Contract (standardized across setup, updater, and silent uninstall)
//! - `0`: Successfully committed
//! - `1`: Unclassified failure
//! - `2`: Invalid arguments
//! - `3`: Unsupported Windows version or architecture
//! - `4`: Installation ownership, path validation, or elevation failure
//! - `5`: Maintenance operation already active
//! - `6`: Application shutdown or active recording conflict
//! - `7`: Payload integrity failure
//! - `8`: Filesystem replacement failure
//! - `9`: Windows integration failure
//! - `10`: Recovery or rollback required
//! - `11`: Installation committed, post-install launch failed
//! - `12`: User cancelled

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod gui;
mod install;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use wisp_install_common::identity::{ExitReason, InstallError};
use wisp_install_common::logging::{
    MaintenanceLogKind, append_maintenance_log, maintenance_log_path,
};
use wisp_install_common::paths::enable_strict_dll_search_policy;
use wisp_install_common::receipt::read_existing_preferences;

use crate::install::{
    EMBEDDED_PAYLOAD_BYTES, EMBEDDED_PAYLOAD_SHA256, HAS_EMBEDDED_PAYLOAD, InstallOptions,
    SETUP_VERSION, run_install, verify_and_extract_embedded_payload,
};

#[derive(Debug)]
enum SetupAction {
    Version,
    Help,
    VerifyPayloadSha256,
    Run { opts: InstallOptions, silent: bool },
}

fn attach_parent_console_if_present() {
    // SAFETY: Best-effort attach to invoking terminal for `--version` / `--silent` / `--help`.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn parse_cli_args(args: &[OsString]) -> Result<SetupAction, InstallError> {
    let mut opts = InstallOptions::default();
    let mut silent = false;
    let mut custom_dir: Option<PathBuf> = None;
    let mut autostart_override: Option<bool> = None;
    let mut desktop_override: Option<bool> = None;
    let mut i = 0usize;

    while i < args.len() {
        let raw_os = &args[i];
        let Some(arg) = raw_os.to_str() else {
            return Err(InstallError::new(
                ExitReason::InvalidArgs,
                "Command-line argument contains invalid UTF-16 Unicode.",
            ));
        };
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "--version" | "-v" => {
                if args.len() != 1 {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        "--version cannot be combined with other options.",
                    ));
                }
                return Ok(SetupAction::Version);
            }
            "--verify-payload-sha256" => {
                if args.len() != 1 {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        "--verify-payload-sha256 cannot be combined with other options.",
                    ));
                }
                return Ok(SetupAction::VerifyPayloadSha256);
            }
            "--help" | "-h" | "/?" => {
                return Ok(SetupAction::Help);
            }
            "--silent" | "/silent" | "/verysilent" => {
                silent = true;
            }
            "--no-autostart" => {
                autostart_override = Some(false);
            }
            "--autostart" => {
                autostart_override = Some(true);
            }
            "--desktop-icon" => {
                desktop_override = Some(true);
            }
            "--no-desktop-icon" => {
                desktop_override = Some(false);
            }
            "--no-launch" => {
                opts.launch_after = false;
            }
            "--repair" => {
                opts.repair = true;
            }
            "--dir" => {
                let Some(next) = args.get(i + 1) else {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        "--dir requires a destination folder path.",
                    ));
                };
                let Some(next_str) = next.to_str() else {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        "--dir path contains invalid UTF-16.",
                    ));
                };
                if next_str.trim().is_empty()
                    || next_str.starts_with("--")
                    || next_str.starts_with('/')
                {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        format!("--dir expected a folder path, got '{next_str}'."),
                    ));
                }
                custom_dir = Some(PathBuf::from(next_str));
                i += 1;
            }
            other if other.starts_with("/dir=") => {
                let raw = arg[5..].trim().trim_matches('"');
                if raw.is_empty() {
                    return Err(InstallError::new(
                        ExitReason::InvalidArgs,
                        "/DIR= requires a non-empty destination folder path.",
                    ));
                }
                custom_dir = Some(PathBuf::from(raw));
            }
            "/sp-" | "/norestart" | "/closeapplications" | "/wisp_relaunch=1" => {
                // Explicit backward-compatible legacy Inno no-op aliases.
            }
            _ => {
                return Err(InstallError::new(
                    ExitReason::InvalidArgs,
                    format!("Unrecognized option '{arg}'. Pass --help to see valid options."),
                ));
            }
        }
        i += 1;
    }

    if let Some(dir) = custom_dir {
        let prefs = read_existing_preferences(&dir);
        opts.install_dir = dir;
        opts.autostart = prefs.autostart;
        opts.desktop_shortcut = prefs.desktop_shortcut;
    }
    if let Some(v) = autostart_override {
        opts.autostart = v;
    }
    if let Some(v) = desktop_override {
        opts.desktop_shortcut = v;
    }

    Ok(SetupAction::Run { opts, silent })
}

fn print_help() {
    println!(
        "Wisp Setup v{SETUP_VERSION}\n\n\
         Usage: Wisp-Setup-v{SETUP_VERSION}-win64.exe [OPTIONS]\n\n\
         Options:\n\
           --silent, /SILENT          Install silently without showing a window\n\
           --dir <PATH>, /DIR=<PATH>  Custom per-user local install directory\n\
           --autostart                Register Windows sign-in auto-start\n\
           --no-autostart             Do not register Windows sign-in auto-start\n\
           --desktop-icon             Create a Desktop shortcut\n\
           --no-desktop-icon          Do not create a Desktop shortcut\n\
           --no-launch                Do not launch Wisp after installing\n\
           --repair                   Re-verify and restore owned Wisp files\n\
           --verify-payload-sha256    Verify embedded release payload and print SHA-256\n\
           --version                  Print installer version and exit\n\n\
         Exit codes:\n\
           0=ok  2=invalid-args  3=unsupported-os  4=ownership/path/elevation\n\
           5=busy  6=shutdown-conflict  7=payload-integrity  8=filesystem\n\
           9=integration  10=recovery-required  11=committed-launch-failed  12=cancelled\n\n\
         Log file: {}",
        maintenance_log_path(MaintenanceLogKind::Install).display()
    );
}

fn main() -> ExitCode {
    // Hardened DLL search policy (`H16`): fail closed if System32-only restriction fails.
    if let Err(err) = enable_strict_dll_search_policy() {
        attach_parent_console_if_present();
        eprintln!("Wisp Setup: {err}");
        return ExitCode::from(err.reason.u8_code());
    }

    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match parse_cli_args(&raw_args) {
        Ok(SetupAction::Version) => {
            attach_parent_console_if_present();
            println!("wisp-setup {SETUP_VERSION}");
            ExitCode::SUCCESS
        }
        Ok(SetupAction::Help) => {
            attach_parent_console_if_present();
            print_help();
            ExitCode::SUCCESS
        }
        Ok(SetupAction::VerifyPayloadSha256) => {
            attach_parent_console_if_present();
            println!("version={SETUP_VERSION}");
            println!("has_payload={}", if HAS_EMBEDDED_PAYLOAD { 1 } else { 0 });
            println!("payload_bytes={EMBEDDED_PAYLOAD_BYTES}");
            println!("payload_sha256={EMBEDDED_PAYLOAD_SHA256}");
            match verify_and_extract_embedded_payload() {
                Ok(files) => {
                    println!(
                        "verified=ok ({EMBEDDED_PAYLOAD_BYTES} bytes, {} files, sha256={EMBEDDED_PAYLOAD_SHA256})",
                        files.len()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("verified=failed: {err}");
                    ExitCode::from(err.reason.u8_code())
                }
            }
        }
        Ok(SetupAction::Run { opts, silent }) => {
            if silent {
                attach_parent_console_if_present();
                match run_install(&opts, |p| {
                    println!("[{:3}%] {}", p.percent, p.step);
                }) {
                    Ok(report) => {
                        for w in &report.warnings {
                            eprintln!("Wisp Setup warning: {w}");
                        }
                        if let Some(launch_err) = report.launch_error {
                            eprintln!(
                                "Wisp installed cleanly to '{}', but launch failed: {launch_err}",
                                report.target_dir.display()
                            );
                            ExitCode::from(ExitReason::CommittedLaunchFailed.u8_code())
                        } else {
                            ExitCode::SUCCESS
                        }
                    }
                    Err(err) => {
                        append_maintenance_log(
                            MaintenanceLogKind::Install,
                            "cli-silent",
                            "silent_install_failed",
                            &err.message,
                            Some(err.reason),
                            err.win32_code,
                        );
                        eprintln!(
                            "Wisp Setup failed (exit {}): {err}\nLog file: {}",
                            err.reason.code(),
                            maintenance_log_path(MaintenanceLogKind::Install).display()
                        );
                        ExitCode::from(err.reason.u8_code())
                    }
                }
            } else {
                let code = gui::run_gui(opts);
                ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
            }
        }
        Err(err) => {
            attach_parent_console_if_present();
            append_maintenance_log(
                MaintenanceLogKind::Install,
                "cli-parse",
                "invalid_arguments",
                &err.message,
                Some(err.reason),
                None,
            );
            eprintln!("Wisp Setup: {err}");
            ExitCode::from(err.reason.u8_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parser_rejects_unknown_flags_and_missing_dir_values() {
        assert!(matches!(
            parse_cli_args(&[OsString::from("--version")]),
            Ok(SetupAction::Version)
        ));
        assert!(matches!(
            parse_cli_args(&[OsString::from("--verify-payload-sha256")]),
            Ok(SetupAction::VerifyPayloadSha256)
        ));
        assert!(matches!(
            parse_cli_args(&[
                OsString::from("--silent"),
                OsString::from("--no-launch"),
                OsString::from("--dir"),
                OsString::from(r"C:\Temp\MyWisp"),
            ]),
            Ok(SetupAction::Run { silent: true, .. })
        ));

        // Unknown switch -> InvalidArgs (2)
        let unk = parse_cli_args(&[OsString::from("--bogus")]).unwrap_err();
        assert_eq!(unk.reason, ExitReason::InvalidArgs);

        // Missing `--dir` value -> InvalidArgs (2)
        let missing = parse_cli_args(&[OsString::from("--dir")]).unwrap_err();
        assert_eq!(missing.reason, ExitReason::InvalidArgs);

        // `--dir` followed by another switch -> InvalidArgs (2)
        let consumed =
            parse_cli_args(&[OsString::from("--dir"), OsString::from("--silent")]).unwrap_err();
        assert_eq!(consumed.reason, ExitReason::InvalidArgs);

        // Empty `/DIR=` -> InvalidArgs (2)
        let empty_dir = parse_cli_args(&[OsString::from("/DIR=")]).unwrap_err();
        assert_eq!(empty_dir.reason, ExitReason::InvalidArgs);

        // Removed `--allow-elevated` bypass -> InvalidArgs (2) (`H25`)
        let elev_bypass = parse_cli_args(&[OsString::from("--allow-elevated")]).unwrap_err();
        assert_eq!(elev_bypass.reason, ExitReason::InvalidArgs);
    }
}
