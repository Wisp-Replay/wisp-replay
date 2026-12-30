//! Home dashboard tab and live right-rail telemetry panel.

use crate::*;

impl ControlApp {
    pub(crate) fn render_home_tab(
        &mut self,
        ui: &mut egui::Ui,
        status: &EngineStatus,
        is_running: bool,
    ) {
        let cfg = self.handle.config();
        let review_ext = self
            .find_compatible_extension_with_capability("analytics")
            .or_else(|| self.find_compatible_extension_with_capability("clip-review"))
            .map(|e| (e.manifest.id.clone(), e.manifest.display_name.clone()));
        let hero_right_w = if review_ext.is_some() { 292.0 } else { 134.0 };
        // ── Hero Live Status & Quick Capture Card ───────────────────────────────────
        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                hero_right_w,
                |ui| {
                    mono_label(ui, "WISP INSTANT REPLAY");
                    ui.add_space(4.0);
                    let headline = match &status.state {
                        EngineState::Running if status.is_recording && status.replay_buffering => {
                            format!(
                                "Recording {} + Replay LIVE · {}×{} @ {} FPS · single HW stream",
                                format_rec_elapsed(status.recording_elapsed_secs),
                                status.resolution.0,
                                status.resolution.1,
                                status.target_fps,
                            )
                        }
                        EngineState::Running if status.is_recording => format!(
                            "Continuous Recording {} · {}×{} @ {} FPS · {} (Replay OFF)",
                            format_rec_elapsed(status.recording_elapsed_secs),
                            status.resolution.0,
                            status.resolution.1,
                            status.target_fps,
                            status.active_codec.label(),
                        ),
                        EngineState::Running => format!(
                            "Buffering {} · {}×{} @ {} FPS · {}",
                            status.active_codec.label(),
                            status.resolution.0,
                            status.resolution.1,
                            status.target_fps,
                            status.buffer_storage.label()
                        ),
                        EngineState::Starting => {
                            "Starting hardware capture pipeline...".to_string()
                        }
                        EngineState::WaitingForTarget(target) => {
                            format!("Waiting for {target} to open")
                        }
                        EngineState::Stopped => {
                            "Wisp is OFF — click LIVE for Instant Replay or ● REC to record"
                                .to_string()
                        }
                        EngineState::Error(e) => format!("Pipeline warning: {e}"),
                    };
                    ui.label(
                        RichText::new(headline)
                            .font(FontId::proportional(14.0))
                            .strong()
                            .color(
                                if matches!(
                                    status.state,
                                    EngineState::Error(_) | EngineState::WaitingForTarget(_)
                                ) {
                                    AMBER
                                } else {
                                    TEXT_WHITE
                                },
                            ),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        if let Some((ref ext_id, ref display_name)) = review_ext {
                            let lbl = format!("OPEN {}", display_name.to_ascii_uppercase());
                            if sharp_button(ui, &lbl, false, vec2(154.0, 28.0))
                                .on_hover_text(format!(
                                    "Launch installed companion ({display_name})"
                                ))
                                .clicked()
                            {
                                (self.callbacks.on_launch_companion)(
                                    ext_id.clone(),
                                    wisp_ipc::CompanionAction::OpenReview,
                                    None,
                                    None,
                                );
                            }
                        }
                        if primary_mini_button(ui, "QUALITY SETTINGS", vec2(128.0, 28.0)).clicked()
                        {
                            self.main_tab = MainTab::Settings;
                            self.settings_tab = SettingsTab::Quality;
                        }
                    });
                },
            );

            if let EngineState::WaitingForTarget(ref target) = status.state {
                ui.add_space(10.0);
                let mut switch_to_primary = false;
                Frame::NONE
                    .fill(AMBER_BG)
                    .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        split_setting_row(
                            ui,
                            166.0,
                            |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Capture is set to {target}. Open that app to auto-attach, or switch back to Main monitor."
                                    ))
                                    .font(FontId::monospace(10.5))
                                    .color(AMBER),
                                );
                            },
                            |ui| {
                                if sharp_button(
                                    ui,
                                    "Switch to Main monitor",
                                    false,
                                    vec2(158.0, 24.0),
                                )
                                .clicked()
                                {
                                    switch_to_primary = true;
                                }
                            },
                        );
                    });
                if switch_to_primary {
                    self.switch_target_to_primary_monitor();
                }
            }

            if status.is_recording {
                ui.add_space(10.0);
                Frame::NONE
                    .fill(CRIMSON_BG)
                    .stroke(Stroke::new(1.0_f32, CRIMSON_BORDER))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(if status.recording_starting {
                                    "● STARTING CONTINUOUS RECORDING…"
                                } else {
                                    "● CONTINUOUS RECORDING DIRECT TO DISK"
                                })
                                .font(FontId::monospace(10.5))
                                .strong()
                                .color(CRIMSON),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!(
                                    "{} · {:.1} MB · Crash-safe GOP journal",
                                    format_rec_elapsed(status.recording_elapsed_secs),
                                    status.recording_bytes as f64 / (1024.0 * 1024.0),
                                ))
                                .font(FontId::monospace(10.5))
                                .color(TEXT_WHITE),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("■ STOP RECORDING")
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(TEXT_WHITE),
                                        )
                                        .fill(Color32::from_rgb(153, 27, 27))
                                        .stroke(Stroke::new(1.0_f32, RED))
                                        .corner_radius(CornerRadius::same(2))
                                        .min_size(vec2(126.0, 24.0)),
                                    )
                                    .clicked()
                                {
                                    let _ = self.handle.send(EngineCommand::StopRecording);
                                }
                            });
                        });
                    });
            }

            ui.add_space(10.0);
            let fill_frac = if status.target_lookback_secs > 0 {
                (status.buffered_secs as f32 / f32::from(status.target_lookback_secs))
                    .clamp(0.0, 1.0)
            } else {
                0.0
            };
            mini_segmented_bar(ui, fill_frac, 44, ui.available_width(), 10.0);
            ui.add_space(8.0);

            ui.columns(4, |cols| {
                kpi_mini_cell(
                    &mut cols[0],
                    "CPU",
                    &format!("{:.1}%", status.cpu_pct),
                    (status.cpu_pct as f32 / 10.0).clamp(0.0, 1.0),
                );
                kpi_mini_cell(
                    &mut cols[1],
                    "APP RAM",
                    &format!("{:.0}M", status.ram_mb),
                    (status.ram_mb as f32 / 300.0).clamp(0.0, 1.0),
                );
                kpi_mini_cell(
                    &mut cols[2],
                    "RING RAM / DISK",
                    &format!(
                        "{:.0}M / {:.0}M",
                        status.buffer_ram_mb, status.buffer_disk_mb
                    ),
                    (status.buffer_mb as f32 / status.buffer_cap_mb.max(1.0) as f32)
                        .clamp(0.0, 1.0),
                );
                kpi_mini_cell(
                    &mut cols[3],
                    "EFF. BITRATE",
                    &format!("{:.1}M", status.effective_bitrate_mbps),
                    (status.effective_bitrate_mbps as f32 / 50.0).clamp(0.0, 1.0),
                );
            });
        });

        ui.add_space(12.0);

        // ── Quick Actions & Hardware Capabilities Card ──────────────────────────────
        grid_panel(ui, |ui| {
            mono_label(ui, "QUICK ACTIONS & HARDWARE");
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let rec_btn_lbl = if status.is_recording {
                    format!(
                        "■ STOP REC ({})",
                        format_rec_elapsed(status.recording_elapsed_secs)
                    )
                } else {
                    format_label_with_keybind("● START RECORDING", &cfg.record_hotkey)
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(rec_btn_lbl)
                                .font(FontId::monospace(10.5))
                                .strong()
                                .color(if status.is_recording {
                                    TEXT_WHITE
                                } else {
                                    CRIMSON
                                }),
                        )
                        .fill(if status.is_recording {
                            Color32::from_rgb(153, 27, 27)
                        } else {
                            CRIMSON_BG
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if status.is_recording {
                                RED
                            } else {
                                CRIMSON_BORDER
                            },
                        ))
                        .corner_radius(CornerRadius::same(2))
                        .min_size(vec2(174.0, 30.0)),
                    )
                    .clicked()
                {
                    let _ = self.handle.send(EngineCommand::ToggleRecording);
                }
                if sharp_button(ui, "SHOW HUD OVERLAY", false, vec2(138.0, 30.0)).clicked() {
                    (self.callbacks.on_show_overlay)();
                }
                if sharp_button(ui, "OPEN LIBRARY", false, vec2(114.0, 30.0)).clicked() {
                    self.main_tab = MainTab::Library;
                    self.refresh_clips();
                }
                let diag_btn_lbl = if self.diag_export_job.is_busy() {
                    "EXPORTING..."
                } else {
                    "EXPORT DIAGNOSTICS"
                };
                ui.add_enabled_ui(!self.diag_export_job.is_busy(), |ui| {
                    if sharp_button(ui, diag_btn_lbl, false, vec2(148.0, 30.0)).clicked() {
                        self.trigger_export_diagnostics(ui.ctx());
                    }
                });
                if sharp_button(ui, "STORAGE & BUFFER", false, vec2(132.0, 30.0)).clicked() {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Storage;
                }
            });

            obs_divider(ui);

            let codec_str = format!(
                "H.264 {}  ·  HEVC {}  ·  AV1 {}",
                if status.available_codecs.h264 {
                    "READY"
                } else {
                    "N/A"
                },
                if status.available_codecs.hevc {
                    "READY"
                } else {
                    "N/A"
                },
                if status.available_codecs.av1 {
                    "READY"
                } else {
                    "N/A"
                },
            );
            spec_row(
                ui,
                "GPU",
                if status.gpu_name.is_empty() {
                    "Detecting..."
                } else {
                    &status.gpu_name
                },
                TEXT_WHITE,
            );
            spec_row(ui, "HW CODECS", &codec_str, EMERALD);
            spec_row(
                ui,
                "PRESET",
                &format!(
                    "{} ({})",
                    cfg.replay.detect_preset().label(),
                    cfg.replay.detect_preset().subtitle()
                ),
                TEXT_WHITE,
            );
            spec_row(
                ui,
                "SMART BITRATE",
                if cfg.replay.smart_bitrate {
                    cfg.replay.smart_bitrate_quality.label()
                } else {
                    "Off (CBR)"
                },
                if cfg.replay.smart_bitrate {
                    EMERALD
                } else {
                    TEXT_SECONDARY
                },
            );
            spec_row(
                ui,
                "STATE",
                if status.is_recording && status.replay_buffering {
                    "Replay LIVE + Recording"
                } else if status.is_recording {
                    "Continuous Recording"
                } else if matches!(status.state, EngineState::WaitingForTarget(_)) {
                    "Waiting for window"
                } else if is_running {
                    "Buffering live"
                } else {
                    "Idle / Stopped"
                },
                if status.is_recording {
                    RED
                } else if matches!(status.state, EngineState::WaitingForTarget(_)) {
                    AMBER
                } else if is_running {
                    EMERALD
                } else {
                    CRIMSON
                },
            );
        });

        ui.add_space(12.0);

        // ── Recent Clips Strip ──────────────────────────────────────────────────────
        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                mono_label(ui, &format!("RECENT CLIPS ({})", self.clips.len()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if sharp_button(ui, "VIEW ALL IN LIBRARY", false, vec2(142.0, 24.0)).clicked() {
                        self.main_tab = MainTab::Library;
                        self.media_sub_tab = MediaSubTab::Clips;
                        self.refresh_clips();
                    }
                });
            });
            ui.add_space(8.0);
            if self.clips.is_empty() {
                let empty_hint = match (cfg.short_clip_hotkey.trim(), cfg.save_hotkey.trim()) {
                    ("", "") => {
                        "No clips saved yet. Click SHORT or LONG in the top bar to save a replay."
                            .to_string()
                    }
                    (short, "") => {
                        format!(
                            "No clips saved yet. Press {short} (Short) or click LONG to save a replay."
                        )
                    }
                    ("", long) => {
                        format!(
                            "No clips saved yet. Press {long} (Long) or click SHORT to save a replay."
                        )
                    }
                    (short, long) => {
                        format!(
                            "No clips saved yet. Press {short} (Short) or {long} (Long) to save a replay."
                        )
                    }
                };
                ui.label(
                    RichText::new(empty_hint)
                        .font(FontId::monospace(10.5))
                        .color(TEXT_LABEL),
                );
            } else {
                let recent: Vec<ClipEntry> = self.clips.iter().take(4).cloned().collect();
                for clip in recent {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(friendly_clip_title(&clip.name))
                                .font(FontId::monospace(11.0))
                                .strong()
                                .color(TEXT_WHITE),
                        );
                        ui.label(
                            RichText::new(format!("{:.1} MB", clip.size_mb))
                                .font(FontId::monospace(10.0))
                                .color(TEXT_LABEL),
                        );
                        if !clip.bookmarks.is_empty() {
                            let ui_theme = active_theme(ui.ctx());
                            icon_widget(ui, WispIcon::BookmarkFilled, 11.0, ui_theme.icon_warning);
                            ui.label(
                                RichText::new(format!("{}", clip.bookmarks.len()))
                                    .font(FontId::monospace(10.0))
                                    .color(AMBER),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_primary_button(
                                ui,
                                WispIcon::PlayFilled,
                                "PLAY",
                                vec2(62.0, 22.0),
                            )
                            .clicked()
                            {
                                (self.callbacks.on_shell_open)(&clip.path);
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            }
        });
    }

    pub(crate) fn trigger_export_diagnostics(&mut self, ctx: &egui::Context) {
        let cb = Arc::clone(&self.callbacks.on_export_diagnostics);
        let wake_ctx = ctx.clone();
        if let Err(err) = self.diag_export_job.trigger(
            "wisp-diag-export",
            move || cb(),
            move || {
                wake_ctx.request_repaint();
            },
        ) {
            self.show_error_toast("Diagnostics Export Failed", &err);
        }
    }

    pub(crate) fn trigger_copy_diagnostics_summary(&mut self, ctx: &egui::Context) {
        let cb = Arc::clone(&self.callbacks.on_build_diagnostics_summary);
        let wake_ctx = ctx.clone();
        if let Err(err) = self.diag_summary_job.trigger(
            "wisp-diag-summary",
            move || cb(),
            move || {
                wake_ctx.request_repaint();
            },
        ) {
            self.show_error_toast("Diagnostics Summary Failed", &err);
        }
    }

    pub(crate) fn trigger_refresh_log_tail(&mut self, ctx: &egui::Context) {
        let cb = Arc::clone(&self.callbacks.on_read_log_tail);
        let wake_ctx = ctx.clone();
        if let Err(err) = self.diag_log_job.trigger(
            "wisp-diag-logs",
            move || cb(),
            move || {
                wake_ctx.request_repaint();
            },
        ) {
            self.diag_log_loaded = true;
            let safe_err = sanitize_ui_diagnostic_text(&err);
            self.diag_log_tail = format!("Failed to load log tail: {safe_err}");
            self.show_error_toast("Log Refresh Failed", &safe_err);
        }
    }

    pub(crate) fn poll_diagnostics_jobs(&mut self, ctx: &egui::Context) {
        if let Some(job_res) = self.diag_export_job.poll() {
            let res = match job_res {
                Ok(inner) => inner,
                Err(()) => Err("diagnostics export worker exited unexpectedly".into()),
            };
            match res {
                Ok(zip_path) => {
                    let fname = ui_display_path_basename(&zip_path);
                    self.last_diag_export = Some(fname.clone());
                    (self.callbacks.on_reveal_in_explorer)(&zip_path);
                    (self.callbacks.on_show_toast)(ToastMessage {
                        tone: ToastTone::Success,
                        badge: "DIAGNOSTICS".to_string(),
                        title: "Exported privacy-filtered .zip".to_string(),
                        subtitle: fname,
                        primary_action: None,
                        folder_path: zip_path.parent().map(Path::to_path_buf),
                        force_show: true,
                        duration_ms: DEFAULT_TOAST_DURATION_MS,
                    });
                }
                Err(err) => {
                    let safe_err = sanitize_ui_diagnostic_text(&err);
                    self.show_error_toast("Diagnostics Export Failed", &safe_err);
                }
            }
        }

        if let Some(summary_res) = self.diag_summary_job.poll() {
            match summary_res {
                Ok(summary) => {
                    ctx.copy_text(summary);
                    self.show_info_toast(
                        "Copied Diagnostics Summary",
                        "Paste directly into Discord or an issue report",
                    );
                }
                Err(()) => {
                    self.show_error_toast(
                        "Diagnostics Summary Failed",
                        "summary worker exited unexpectedly",
                    );
                }
            }
        }

        if let Some(log_res) = self.diag_log_job.poll() {
            self.diag_log_loaded = true;
            match log_res {
                Ok(tail) => {
                    self.diag_log_tail = tail;
                }
                Err(()) => {
                    self.diag_log_tail =
                        "Failed to load log tail: worker exited unexpectedly.".to_string();
                    self.show_error_toast(
                        "Log Refresh Failed",
                        "log reader worker exited unexpectedly",
                    );
                }
            }
        }
    }

    pub(crate) fn render_right_rail(
        &self,
        ui: &mut egui::Ui,
        status: &EngineStatus,
        can_collapse: bool,
    ) -> bool {
        let mut collapse_clicked = false;
        let rail_w = ui.available_width();
        ui.set_max_width(rail_w);

        // ── Continuous Recording Live Indicator (shown whenever actively recording) ─
        if status.is_recording {
            Frame::NONE
                .fill(CRIMSON_BG)
                .stroke(Stroke::new(1.0_f32, CRIMSON_BORDER))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(8, 7))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (drect, _) = ui.allocate_exact_size(vec2(7.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(drect.center(), 3.0, RED);
                        ui.label(
                            RichText::new(if status.recording_starting {
                                "REC STARTING"
                            } else {
                                "RECORDING"
                            })
                            .font(FontId::monospace(9.5))
                            .strong()
                            .color(CRIMSON),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{:.1} MB",
                                    status.recording_bytes as f64 / (1024.0 * 1024.0)
                                ))
                                .font(FontId::monospace(10.0))
                                .color(TEXT_SECONDARY),
                            );
                        });
                    });
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(format_rec_elapsed(status.recording_elapsed_secs))
                            .font(FontId::proportional(20.0))
                            .strong()
                            .color(TEXT_WHITE),
                    );
                });
            obs_divider(ui);
        }

        // ── Buffer Fill Header ───────────────────────────────────────────────────────
        ui.horizontal(|ui| {
            mono_label(ui, "REPLAY BUFFER");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if can_collapse {
                    let collapse_tip = format!(
                        "Buffer {} / {} ({:.1} MB) · CPU {:.1}% · RAM {:.0}M · VRAM {:.0}M\nClick to hide Buffer sidebar",
                        format_mm_ss(status.buffered_secs as u16),
                        format_mm_ss(status.target_lookback_secs),
                        status.buffer_mb,
                        status.cpu_pct,
                        status.ram_mb,
                        status.vram_mb,
                    );
                    if ui
                        .add_sized(
                            vec2(22.0, 20.0),
                            egui::Button::new(
                                RichText::new("▶")
                                    .font(FontId::monospace(8.5))
                                    .strong()
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(BG_CELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                            .corner_radius(CornerRadius::same(3)),
                        )
                        .on_hover_text(collapse_tip)
                        .clicked()
                    {
                        collapse_clicked = true;
                    }
                    ui.add_space(4.0);
                }
                let (dot_color, bg, border, text) = match &status.state {
                    EngineState::Running if status.replay_buffering => {
                        (EMERALD, EMERALD_BG, EMERALD_BORDER, "LIVE")
                    }
                    EngineState::Running => (CRIMSON, CRIMSON_BG, CRIMSON_BORDER, "OFF"),
                    EngineState::Starting => (AMBER, AMBER_BG, AMBER_BORDER, "INIT"),
                    EngineState::WaitingForTarget(_) => (AMBER, AMBER_BG, AMBER_BORDER, "WAIT"),
                    EngineState::Stopped => (CRIMSON, CRIMSON_BG, CRIMSON_BORDER, "OFF"),
                    EngineState::Error(_) => (RED, CRIMSON_BG, CRIMSON_BORDER, "ERR"),
                };
                Frame::NONE
                    .fill(bg)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(7, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(
                                RichText::new(text)
                                    .font(FontId::monospace(9.5))
                                    .strong()
                                    .color(dot_color),
                            );
                            let (drect, _) =
                                ui.allocate_exact_size(vec2(6.0, 10.0), Sense::hover());
                            ui.painter().circle_filled(drect.center(), 2.8, dot_color);
                        });
                    });
            });
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format_mm_ss(status.buffered_secs as u16))
                    .font(FontId::proportional(24.0))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.label(
                RichText::new(format!("/ {}", format_mm_ss(status.target_lookback_secs)))
                    .font(FontId::monospace(11.5))
                    .color(TEXT_LABEL),
            );
            ui.with_layout(Layout::right_to_left(Align::BOTTOM), |ui| {
                ui.label(
                    RichText::new(format!("{:.1} MB", status.buffer_mb))
                        .font(FontId::monospace(11.0))
                        .color(TEXT_SECONDARY),
                );
            });
        });
        ui.add_space(8.0);
        let fill_frac = if status.target_lookback_secs > 0 {
            (status.buffered_secs as f32 / f32::from(status.target_lookback_secs)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        mini_segmented_bar(ui, fill_frac, 30, ui.available_width(), 9.0);

        obs_divider(ui);

        // ── 3-Column KPI Strip (strict vertical cells via `ui.columns(3)` — never overflows!) ──
        ui.columns(3, |cols| {
            kpi_mini_cell(
                &mut cols[0],
                "CPU",
                &format!("{:.1}%", status.cpu_pct),
                (status.cpu_pct as f32 / 10.0).clamp(0.0, 1.0),
            );
            kpi_mini_cell(
                &mut cols[1],
                "RAM",
                &format!("{:.0}M", status.ram_mb),
                (status.ram_mb as f32 / 400.0).clamp(0.0, 1.0),
            );
            kpi_mini_cell(
                &mut cols[2],
                "VRAM",
                &format!("{:.0}M", status.vram_mb),
                (status.vram_mb as f32 / 250.0).clamp(0.0, 1.0),
            );
        });

        obs_divider(ui);

        // ── Live Audio Signal Monitors ───────────────────────────────────────────────
        mono_label(ui, "LIVE SIGNAL");
        ui.add_space(10.0);

        let sys_on = self.draft.capture_desktop_audio;
        rail_audio_meter(
            ui,
            "SYSTEM OUT",
            status.system_audio_db,
            sys_on,
            if sys_on && !status.audio_device_name.is_empty() {
                status.audio_device_name.as_str()
            } else if sys_on {
                "Default playback"
            } else {
                "Muted"
            },
        );

        ui.add_space(12.0);

        let mic_on = self.draft.mic_mode.is_enabled();
        let mic_active = self.draft.mic_mode == MicInputMode::AlwaysOn
            || (self.draft.mic_mode == MicInputMode::PushToTalk && status.mic_ptt_active);
        let mic_tag = match self.draft.mic_mode {
            MicInputMode::Off => "MIC IN · OFF",
            MicInputMode::AlwaysOn => "MIC IN · ON",
            MicInputMode::PushToTalk if status.mic_ptt_active => "MIC IN · TX",
            MicInputMode::PushToTalk => "MIC IN · PTT",
        };
        rail_audio_meter(
            ui,
            mic_tag,
            status.mic_audio_db,
            mic_on && mic_active,
            if mic_on && !status.mic_device_name.is_empty() {
                status.mic_device_name.as_str()
            } else if mic_on {
                "Default microphone"
            } else {
                "Off"
            },
        );

        obs_divider(ui);

        // ── Pipeline Specs Table (cleanly fitted inside `rail_w`) ───────────────────
        mono_label(ui, "PIPELINE");
        ui.add_space(8.0);
        let enc_short = if status.encoder_name.is_empty() {
            "—".to_string()
        } else {
            status
                .encoder_name
                .replace(" Encoder MFT", "")
                .replace("NVIDIA ", "NVENC ")
        };
        let res_str = if status.resolution.0 > 0 {
            if status.capture_resolution.0 > 0 && status.capture_resolution != status.resolution {
                format!(
                    "{}x{}→{}x{}@{}",
                    status.capture_resolution.0,
                    status.capture_resolution.1,
                    status.resolution.0,
                    status.resolution.1,
                    status.target_fps
                )
            } else {
                format!(
                    "{}x{}@{}fps",
                    status.resolution.0, status.resolution.1, status.target_fps
                )
            }
        } else {
            format!("{} fps", status.target_fps)
        };
        let cfg_live = self.handle.config();
        let format_hotkey = |key: &str, registered: bool| -> (String, Color32) {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                ("Disabled".to_string(), TEXT_LABEL)
            } else if status.hotkeys_checked && !registered {
                (format!("{trimmed} (In use)"), AMBER)
            } else {
                (trimmed.to_string(), EMERALD)
            }
        };
        let (hk_str, hk_color) = format_hotkey(&cfg_live.save_hotkey, status.hotkey_registered);
        let (rec_hk_str, rec_hk_color) =
            format_hotkey(&cfg_live.record_hotkey, status.record_hotkey_registered);
        let (ov_str, ov_color) =
            format_hotkey(&cfg_live.overlay_hotkey, status.overlay_hotkey_registered);

        spec_row(
            ui,
            "ENCODER",
            &format!("{enc_short} ({})", status.active_codec.label()),
            TEXT_WHITE,
        );
        spec_row(ui, "CAPTURE", &res_str, TEXT_WHITE);
        spec_row(
            ui,
            "BUFFER",
            &format!(
                "{} ({:.0}M RAM / {:.0}M DISK)",
                if status.buffer_storage == BufferStorageMode::DiskLowRam {
                    "Disk"
                } else {
                    "RAM"
                },
                status.buffer_ram_mb,
                status.buffer_disk_mb
            ),
            TEXT_SECONDARY,
        );
        spec_row(
            ui,
            "DROPPED",
            &format!("{}", status.dropped_frames),
            if status.dropped_frames == 0 {
                EMERALD
            } else {
                AMBER
            },
        );
        spec_row(ui, "SAVE KEY", &hk_str, hk_color);
        spec_row(ui, "REC KEY", &rec_hk_str, rec_hk_color);
        spec_row(ui, "OVERLAY", &ov_str, ov_color);

        collapse_clicked
    }
}
