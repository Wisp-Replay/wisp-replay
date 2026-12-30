//! Storage, app settings, in-app updates, changelog, account, and diagnostics tabs.

use crate::*;

impl ControlApp {
    pub(crate) fn render_storage_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        // ── Clips & Screenshots Save Directory ──────────────────────────────────────
        grid_panel(ui, |ui| {
            mono_label(ui, "CLIPS & SCREENSHOTS FOLDER");
            ui.add_space(8.0);
            let mut dir_str = self.draft.clips_dir.to_string_lossy().to_string();
            let edit = ui.add(
                egui::TextEdit::singleline(&mut dir_str)
                    .font(FontId::monospace(11.5))
                    .desired_width(ui.available_width()),
            );
            if edit.changed() {
                self.draft.clips_dir = PathBuf::from(&dir_str);
            }
            if edit.lost_focus() {
                let trimmed = dir_str.trim();
                if trimmed != dir_str {
                    self.draft.clips_dir = PathBuf::from(trimmed);
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if sharp_button(ui, "BROWSE", false, vec2(74.0, 28.0)).clicked() {
                    let picked = rfd::FileDialog::new()
                        .set_directory(&self.draft.clips_dir)
                        .pick_folder();
                    if let Some(folder) = picked {
                        self.draft.clips_dir = folder;
                        self.commit_config_now(Some("Clips directory updated."));
                        self.refresh_clips();
                    }
                }
                if sharp_button(ui, "OPEN FOLDER", false, vec2(100.0, 28.0)).clicked() {
                    let dir = self.handle.config().clips_dir;
                    let _ = fs::create_dir_all(&dir);
                    (self.callbacks.on_shell_open)(&dir);
                }
                let dir_dirty = self.draft.clips_dir != self.handle.config().clips_dir;
                if dir_dirty && primary_mini_button(ui, "SAVE PATH", vec2(90.0, 28.0)).clicked() {
                    self.commit_config_now(Some("Clips directory updated."));
                    self.refresh_clips();
                }
            });
        });

        ui.add_space(12.0);

        // ── Replay Buffer Storage Mode (`RAM Only` default vs `Disk Cache Low RAM`) ────────
        grid_panel(ui, |ui| {
            let storage_now = self.draft.replay.buffer_storage;
            let lookback_now = self.draft.replay.lookback_secs;
            let est_ram_mb = self.draft.replay.estimated_ring_payload_mb();
            split_setting_row(
                ui,
                228.0,
                |ui| {
                    ui.horizontal(|ui| {
                        mono_label_tip(
                            ui,
                            "REPLAY BUFFER STORAGE MODE",
                            "Disk saves RAM (~50 MB total). RAM Only avoids SSD writes.",
                        );
                    });
                    let desc = match storage_now {
                        BufferStorageMode::RamOnly => {
                            "Default for ≤60s buffers. Keeps the entire replay buffer in contiguous RAM slabs with strictly 0 B/s idle SSD writes."
                        }
                        BufferStorageMode::DiskLowRam => {
                            "Recommended for 3–20 min buffers or low-RAM PCs. Keeps only the active 2s GOP (~3–5 MB) in RAM and rolls finished GOPs to a temp SSD cache (~45–65 MB total app RAM)."
                        }
                    };
                    ui.label(
                        RichText::new(desc)
                            .font(FontId::monospace(10.0))
                            .color(TEXT_LABEL),
                    );
                    if storage_now == BufferStorageMode::RamOnly
                        && lookback_now >= replay_core::DISK_CACHE_RECOMMENDED_MIN_LOOKBACK_SECS
                    {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "TIP: Lookback is {lookback_now}s ({est_ram_mb:.0} MB est. RAM). Switch to DISK (LOW RAM) for 3–20 min buffers or low-RAM PCs."
                            ))
                            .font(FontId::monospace(9.5))
                            .color(AMBER),
                        );
                    }
                },
                |ui| {
                    let mut idx = usize::from(
                        self.draft.replay.buffer_storage == BufferStorageMode::DiskLowRam,
                    );
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[
                            ("RAM ONLY", SegmentTone::Indigo),
                            ("DISK (LOW RAM)", SegmentTone::Emerald),
                        ],
                        110.0,
                        26.0,
                    ) {
                        self.draft.replay.buffer_storage = if idx == 0 {
                            BufferStorageMode::RamOnly
                        } else {
                            BufferStorageMode::DiskLowRam
                        };
                        self.commit_buffer_limits_live();
                        self.show_info_toast(
                            "Buffer Storage Updated",
                            self.draft.replay.buffer_storage.label(),
                        );
                    }
                },
            );

            obs_divider(ui);

            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "BUFFER SIZE CEILING",
                    "Caps max buffer size. Auto scales safely with bitrate and length.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let cap_hint = if self.draft.replay.buffer_max_ram_mb == 0 {
                        format!(
                            "Auto (~{:.0} MB · 1.5x est.)",
                            self.draft.replay.effective_video_ring_max_bytes() as f64
                                / (1024.0 * 1024.0)
                        )
                    } else {
                        format!("Strict {} MB cap", self.draft.replay.buffer_max_ram_mb)
                    };
                    ui.label(
                        RichText::new(cap_hint)
                            .font(FontId::monospace(10.0))
                            .color(TEXT_LABEL),
                    );
                });
            });
            ui.add_space(6.0);
            let caps = [0_u32, 512, 1024, 2048, 4096, 8192];
            let mut cap_idx = caps
                .iter()
                .position(|&c| c == self.draft.replay.buffer_max_ram_mb)
                .unwrap_or(0);
            if segmented_group_toned(
                ui,
                &mut cap_idx,
                &[
                    ("AUTO", SegmentTone::Emerald),
                    ("512M", SegmentTone::Indigo),
                    ("1G", SegmentTone::Indigo),
                    ("2G", SegmentTone::Indigo),
                    ("4G", SegmentTone::Indigo),
                    ("8G", SegmentTone::Indigo),
                ],
                54.0,
                24.0,
            ) {
                self.draft.replay.buffer_max_ram_mb = caps[cap_idx];
                self.commit_buffer_limits_live();
            }

            obs_divider(ui);

            ui.columns(4, |cols| {
                let cap_mb = status.buffer_cap_mb.max(1.0);
                kpi_mini_cell(
                    &mut cols[0],
                    "RING IN RAM",
                    &format!("{:.1}M", status.buffer_ram_mb),
                    (status.buffer_ram_mb / cap_mb).clamp(0.02, 1.0) as f32,
                );
                kpi_mini_cell(
                    &mut cols[1],
                    "RING ON DISK",
                    &format!("{:.1}M", status.buffer_disk_mb),
                    (status.buffer_disk_mb / cap_mb).clamp(0.02, 1.0) as f32,
                );
                kpi_mini_cell(
                    &mut cols[2],
                    "GOPS / EVICTED",
                    &format!(
                        "{} / {}",
                        status.buffer_gop_count, status.buffer_evicted_gops
                    ),
                    (status.buffer_gop_count as f32 / 600.0).clamp(0.08, 1.0),
                );
                kpi_mini_cell(
                    &mut cols[3],
                    "EFF. BITRATE",
                    &format!("{:.1} Mbps", status.effective_bitrate_mbps),
                    (status.effective_bitrate_mbps as f32 / 50.0).clamp(0.08, 1.0),
                );
            });
        });

        ui.add_space(12.0);

        // ── Auto-Cleanup Storage Retention (Max GB / Max Days, protects Favourites) ──
        grid_panel(ui, |ui| {
            let clips_dir = self.handle.config().clips_dir;
            let storage_snap = self.storage_retention_snapshot();
            let clip_cnt = storage_snap.clip_count;
            let total_bytes = storage_snap.total_bytes;
            let fav_cnt = storage_snap.favourite_count;
            let total_gb = total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let preview = storage_snap.preview;

            split_setting_row(
                ui,
                116.0,
                |ui| {
                    mono_label(ui, "AUTO-CLEANUP STORAGE RETENTION");
                    ui.label(
                        RichText::new(
                            "Automatically removes oldest clips exceeding size or age limits after saving. ★ Favourites are always protected.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(self.draft.retention_enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("OFF", SegmentTone::Crimson), ("ON", SegmentTone::Emerald)],
                        54.0,
                        24.0,
                    ) {
                        self.draft.retention_enabled = idx == 1;
                        self.commit_config_now(Some(if self.draft.retention_enabled {
                            "Auto-cleanup retention enabled"
                        } else {
                            "Auto-cleanup retention disabled"
                        }));
                    }
                },
            );

            obs_divider(ui);

            if retention_tier_row(
                ui,
                "MAX CLIPS FOLDER SIZE",
                &mut self.draft.retention_max_gb,
                &[
                    (0, "OFF"),
                    (10, "10G"),
                    (25, "25G"),
                    (50, "50G"),
                    (100, "100G"),
                    (250, "250G"),
                ],
            ) {
                self.commit_config_now(None);
            }

            ui.add_space(8.0);

            if retention_tier_row(
                ui,
                "MAX CLIP AGE",
                &mut self.draft.retention_max_days,
                &[
                    (0, "OFF"),
                    (7, "7D"),
                    (14, "14D"),
                    (30, "30D"),
                    (60, "60D"),
                    (90, "90D"),
                ],
            ) {
                self.commit_config_now(None);
            }

            obs_divider(ui);

            split_setting_row(
                ui,
                140.0,
                |ui| {
                    ui.label(
                        RichText::new(format!(
                            "CURRENT FOLDER: {clip_cnt} clips · {total_gb:.2} GB · ★ {fav_cnt} favourites protected"
                        ))
                        .font(FontId::monospace(10.5))
                        .strong()
                        .color(TEXT_WHITE),
                    );
                    let preview_txt = if preview.total_deleted() > 0 {
                        format!(
                            "Cleanup would remove {} clip(s) and free {:.1} MB (oldest non-favourites first).",
                            preview.total_deleted(),
                            preview.freed_bytes as f64 / (1024.0 * 1024.0)
                        )
                    } else {
                        "All clips are currently within your retention limits.".to_string()
                    };
                    ui.label(
                        RichText::new(preview_txt)
                            .font(FontId::monospace(10.0))
                            .color(if preview.total_deleted() > 0 {
                                AMBER
                            } else {
                                TEXT_LABEL
                            }),
                    );
                },
                |ui| {
                    let can_clean = preview.total_deleted() > 0;
                    if ui
                        .add_enabled(
                            can_clean,
                            egui::Button::new(
                                RichText::new("RUN CLEANUP NOW")
                                    .font(FontId::monospace(10.5))
                                    .strong()
                                    .color(if can_clean { TEXT_WHITE } else { TEXT_LABEL }),
                            )
                            .fill(if can_clean { CRIMSON_BG } else { BG_CELL })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if can_clean {
                                    CRIMSON_BORDER
                                } else {
                                    BORDER_GRID
                                },
                            ))
                            .corner_radius(CornerRadius::same(2))
                            .min_size(vec2(132.0, 28.0)),
                        )
                        .clicked()
                    {
                        let max_gb = self.draft.retention_max_gb;
                        let max_days = self.draft.retention_max_days;
                        let rep = self.mutate_library_meta(|meta| {
                            run_storage_retention(
                                &clips_dir,
                                meta,
                                max_gb,
                                max_days,
                                SystemTime::now(),
                            )
                        });
                        self.refresh_clips();
                        self.show_info_toast(
                            "Storage Cleanup Complete",
                            &format!(
                                "Removed {} clip(s) · freed {:.1} MB · ★ {} protected",
                                rep.total_deleted(),
                                rep.freed_bytes as f64 / (1024.0 * 1024.0),
                                rep.protected_favourites
                            ),
                        );
                    }
                },
            );
        });
    }

    pub(crate) fn render_app_settings_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        // ── App Card (Version, Update Track, Live Progress & What's New) ────────────
        self.render_app_update_card(ui, status);
        ui.add_space(14.0);

        // ── Appearance & Workspace Layout Panel (Obsidian Grid 2.0) ────────────────
        grid_panel(ui, |ui| {
            mono_label(ui, "APPEARANCE & WORKSPACE");
            ui.add_space(10.0);

            split_setting_row(
                ui,
                250.0,
                |ui| {
                    field_label(ui, "UI THEME PRESET");
                    ui.label(
                        RichText::new(
                            "Obsidian Grid uses crisp solid monochrome icons; Obsidian Prism applies diagonal Rune Icons gradients.",
                        )
                        .font(FontId::proportional(11.5))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut theme_idx = UiThemePreset::ALL
                        .iter()
                        .position(|&p| p == self.draft.ui_theme)
                        .unwrap_or(0);
                    if segmented_group_toned(
                        ui,
                        &mut theme_idx,
                        &[
                            ("OBSIDIAN GRID", SegmentTone::Indigo),
                            ("OBSIDIAN PRISM", SegmentTone::Emerald),
                        ],
                        116.0,
                        26.0,
                    ) {
                        let chosen = UiThemePreset::ALL[theme_idx];
                        self.draft.ui_theme = chosen;
                        apply_obsidian_theme_preset(ui.ctx(), chosen);
                        self.commit_config_now(Some(&format!(
                            "UI theme switched to {}.",
                            chosen.label()
                        )));
                    }
                },
            );
        });

        ui.add_space(12.0);

        // ── Pop-up Notifications Panel (4 Corners + Drag Anywhere + 5s Auto-Hide) ───
        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                96.0,
                |ui| {
                    mono_label(ui, "POP-UP NOTIFICATIONS (AUTO-HIDE IN 5S)");
                    ui.label(
                        RichText::new(
                            "Floating non-activating toast on hotkeys & saves · drag anywhere to place",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.notifications_enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.notifications_enabled = idx == 0;
                        (self.callbacks.on_sync_toast_settings)(
                            self.draft.notifications_enabled,
                            self.draft.notification_position,
                            self.draft.notification_custom_x,
                            self.draft.notification_custom_y,
                            self.draft.exclude_overlay_from_capture,
                        );
                        self.commit_config_now(None);
                    }
                },
            );

            ui.add_space(10.0);
            field_label(ui, "SCREEN POSITION");
            ui.add_space(6.0);

            let positions = [
                NotificationPosition::TopLeft,
                NotificationPosition::TopRight,
                NotificationPosition::BottomLeft,
                NotificationPosition::BottomRight,
                NotificationPosition::Custom,
            ];
            let mut pos_idx = positions
                .iter()
                .position(|&p| p == self.draft.notification_position)
                .unwrap_or(1);
            if segmented_group_toned(
                ui,
                &mut pos_idx,
                &[
                    ("TOP-LEFT", SegmentTone::Indigo),
                    ("TOP-RIGHT", SegmentTone::Indigo),
                    ("BOTTOM-LEFT", SegmentTone::Indigo),
                    ("BOTTOM-RIGHT", SegmentTone::Indigo),
                    ("CUSTOM", SegmentTone::Amber),
                ],
                94.0,
                26.0,
            ) {
                self.draft.notification_position = positions[pos_idx];
                self.commit_config_now(None);
                self.show_placement_preview_toast();
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if primary_mini_button(ui, "PREVIEW & DRAG TO PLACE", vec2(174.0, 26.0))
                    .on_hover_text("Show pop-up notification and drag it anywhere on screen")
                    .clicked()
                {
                    self.show_placement_preview_toast();
                }
                ui.add_space(8.0);
                let loc_hint = match self.draft.notification_position {
                    NotificationPosition::Custom => match (
                        self.draft.notification_custom_x,
                        self.draft.notification_custom_y,
                    ) {
                        (Some(x), Some(y)) => {
                            format!("Custom coordinates ({x}, {y}) · drag any popup to move")
                        }
                        _ => "Drag the preview popup anywhere on screen to save coordinates"
                            .to_string(),
                    },
                    corner => {
                        format!(
                            "Anchored to {} · drag any popup to switch to Custom",
                            corner.label()
                        )
                    }
                };
                ui.label(
                    RichText::new(loc_hint)
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                );
            });
        });

        ui.add_space(12.0);

        // ── Overlay & Startup Behavior Panel ────────────────────────────────────────
        grid_panel(ui, |ui| {
            mono_label(ui, "OVERLAY & STARTUP");
            ui.add_space(10.0);

            if on_off_setting_row(
                ui,
                "HIDE OVERLAY FROM CAPTURE",
                Some("Keeps Wisp's HUD out of clips and streams."),
                "Hide HUD from recordings (note: also hides from Snipping Tool / ShareX)",
                &mut self.draft.exclude_overlay_from_capture,
            ) {
                (self.callbacks.on_set_capture_excluded)(self.draft.exclude_overlay_from_capture);
                (self.callbacks.on_sync_toast_settings)(
                    self.draft.notifications_enabled,
                    self.draft.notification_position,
                    self.draft.notification_custom_x,
                    self.draft.notification_custom_y,
                    self.draft.exclude_overlay_from_capture,
                );
                self.commit_config_now(None);
            }

            obs_divider(ui);

            if on_off_setting_row(
                ui,
                "AUTO-START INSTANT REPLAY",
                None,
                "Begin buffering immediately when Wisp launches",
                &mut self.draft.auto_start_replay,
            ) {
                self.commit_config_now(None);
            }

            obs_divider(ui);

            if on_off_setting_row(
                ui,
                "START MINIMIZED TO TRAY",
                None,
                "Hide window on launch for ~0% background UI overhead",
                &mut self.draft.start_minimized,
            ) {
                self.commit_config_now(None);
            }

            obs_divider(ui);

            if on_off_setting_row(
                ui,
                "RESET BUFFER AFTER MANUAL SAVE",
                Some("Clears old footage after Save so double-clicks don't duplicate clips."),
                "Clear replay history after manual SHORT/LONG saves (skipped if auto-clips are pending)",
                &mut self.draft.consume_buffer_on_manual_save,
            ) {
                self.commit_config_now(None);
            }

            obs_divider(ui);

            if on_off_setting_row(
                ui,
                "LAUNCH ON WINDOWS STARTUP",
                None,
                "Register in HKCU\\Run to start minimized on Windows sign-in",
                &mut self.draft.launch_on_startup,
            ) {
                self.commit_config_now(Some(if self.draft.launch_on_startup {
                    "Enabled launch on Windows startup (minimized)."
                } else {
                    "Disabled launch on Windows startup."
                }));
            }
        });

        ui.add_space(14.0);
        self.render_privacy_telemetry_card(ui);
    }

    pub(crate) fn render_privacy_telemetry_card(&mut self, ui: &mut egui::Ui) {
        let tel = self.handle.telemetry();
        let locked = tel.lock_reason.is_some();

        grid_panel(ui, |ui| {
            ui.label(
                RichText::new("Privacy and telemetry")
                    .font(FontId::proportional(14.0))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "First-party product usage and hardware diagnostics sent directly to api.wispreplay.com. Clips, audio, file paths, window titles, and game account IDs are never collected.",
                )
                .font(FontId::proportional(11.5))
                .color(TEXT_LABEL),
            );
            ui.add_space(10.0);

            split_setting_row(
                ui,
                220.0,
                |ui| {
                    ui.label(
                        RichText::new("Telemetry level")
                            .font(FontId::proportional(13.0))
                            .strong()
                            .color(TEXT_WHITE),
                    );
                    ui.add_space(2.0);
                    let desc = match tel.effective_level {
                        TelemetryLevel::Off => {
                            "Zero telemetry sent. Queued events are discarded and telemetry.id is deleted."
                        }
                        TelemetryLevel::Minimal => {
                            "Sends hashed install ID, version, track, OS bucket, GPU vendor, encoder, codec, updater result, and session feature counts."
                        }
                        TelemetryLevel::Full => {
                            "Adds coarse GPU model, display resolution/Hz bucket, scrubbed encode and audio perf summaries, and stripped error codes with source line."
                        }
                    };
                    ui.label(
                        RichText::new(desc)
                            .font(FontId::proportional(11.5))
                            .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = TelemetryLevel::ALL
                        .iter()
                        .position(|&lvl| lvl == self.draft.telemetry_level)
                        .unwrap_or(1);
                    ui.add_enabled_ui(!locked, |ui| {
                        if segmented_group_toned(
                            ui,
                            &mut idx,
                            &[
                                ("Off", SegmentTone::Crimson),
                                ("Minimal", SegmentTone::Indigo),
                                ("Full", SegmentTone::Emerald),
                            ],
                            68.0,
                            26.0,
                        ) {
                            let chosen = TelemetryLevel::ALL[idx];
                            self.draft.telemetry_level = chosen;
                            self.commit_config_now(Some(&format!(
                                "Telemetry level set to {}.",
                                chosen.label()
                            )));
                        }
                    });
                },
            );

            if let Some(ref reason) = tel.lock_reason {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("Environment override active: {reason}"))
                        .font(FontId::proportional(11.5))
                        .color(AMBER),
                );
            }

            if tel.effective_level != TelemetryLevel::Off {
                ui.add_space(8.0);
                obs_divider(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let toggle_lbl = if self.telemetry_payload_expanded {
                        "Hide payload preview"
                    } else {
                        "Inspect payload"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(toggle_lbl)
                                    .font(FontId::proportional(11.5))
                                    .color(TEXT_WHITE),
                            )
                            .fill(BG_CELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                            .corner_radius(CornerRadius::same(4))
                            .min_size(vec2(124.0, 24.0)),
                        )
                        .clicked()
                    {
                        self.telemetry_payload_expanded = !self.telemetry_payload_expanded;
                    }

                    if let Some(ref json) = tel.last_payload_json
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Copy JSON")
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_SECONDARY),
                                )
                                .fill(BG_CELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                                .corner_radius(CornerRadius::same(4))
                                .min_size(vec2(84.0, 24.0)),
                            )
                            .clicked()
                    {
                        ui.ctx().copy_text(json.clone());
                        self.show_info_toast(
                            "Telemetry Payload Copied",
                            "Copied JSON preview to clipboard.",
                        );
                    }

                    if let Some(ref prefix) = tel.install_hash_prefix {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("Hash {prefix}…"))
                                    .font(FontId::monospace(11.0))
                                    .color(TEXT_LABEL),
                            );
                        });
                    }
                });

                if self.telemetry_payload_expanded {
                    ui.add_space(6.0);
                    let preview_text = tel.last_payload_json.as_deref().unwrap_or(
                        "No payload buffered yet. Payloads appear here before and after sending.",
                    );
                    egui::ScrollArea::vertical()
                        .id_salt("telemetry_payload_preview_scroll")
                        .max_height(180.0)
                        .show(ui, |ui| {
                            let mut text = preview_text.to_string();
                            ui.add(
                                egui::TextEdit::multiline(&mut text)
                                    .font(FontId::monospace(10.5))
                                    .desired_width(ui.available_width())
                                    .interactive(false),
                            );
                        });
                }
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if icon_sharp_button(ui, WispIcon::Flag, "Report bug", false, vec2(114.0, 26.0))
                    .clicked()
                {
                    self.open_feedback_modal(
                        ui.ctx(),
                        FeedbackDraftContext {
                            kind: FeedbackKind::Bug,
                            category: FeedbackCategory::Other,
                            trigger_source: FeedbackTriggerSource::ManualSettings,
                            ..Default::default()
                        },
                    );
                }
                ui.label(
                    RichText::new(
                        "Manual only, works signed-out, full payload preview before sending.",
                    )
                    .font(FontId::proportional(11.0))
                    .color(TEXT_LABEL),
                );
            });
        });
    }

    pub(crate) fn render_app_update_card(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let updater = self.handle.updater();

        // Card header row (`App` title + What's New trigger)
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("App")
                    .font(FontId::proportional(14.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let notes_label = if updater.has_available_update() {
                    "What's New"
                } else {
                    "Release Notes"
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(notes_label)
                                .font(FontId::proportional(11.5))
                                .color(if updater.has_available_update() {
                                    EMERALD
                                } else {
                                    TEXT_SECONDARY
                                }),
                        )
                        .fill(BG_CELL)
                        .stroke(Stroke::new(
                            1.0_f32,
                            if updater.has_available_update() {
                                EMERALD_BORDER
                            } else {
                                BORDER_GRID
                            },
                        ))
                        .corner_radius(CornerRadius::same(4))
                        .min_size(vec2(92.0, 24.0)),
                    )
                    .on_hover_text("View in-app patch notes and update details")
                    .clicked()
                {
                    self.changelog_selected_version =
                        updater.release.as_ref().map(|r| r.version.clone());
                    self.changelog_modal_open = true;
                }
            });
        });
        ui.add_space(6.0);

        // Clean 2-row bordered App card matching Obsidian Grid 2.0
        Frame::NONE
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER_GRID))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::ZERO)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // ── Row 1: Version & Update Status/Action ───────────────────────────
                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        split_setting_row(
                            ui,
                            230.0,
                            |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        RichText::new("Version")
                                            .font(FontId::proportional(13.0))
                                            .strong()
                                            .color(TEXT_WHITE),
                                    );
                                    ui.label(
                                        RichText::new(&updater.current_version)
                                            .font(FontId::monospace(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                                if matches!(
                                    updater.phase,
                                    UpdaterPhase::UpdateAvailable | UpdaterPhase::SwitchToStable
                                ) && let Some(ref rel) = updater.release
                                {
                                    ui.add_space(2.0);
                                    let next_lbl = if updater.phase == UpdaterPhase::SwitchToStable
                                    {
                                        format!("Stable release available: v{}", rel.version)
                                    } else {
                                        format!(
                                            "{} update available: v{}",
                                            updater.track.label(),
                                            rel.version
                                        )
                                    };
                                    ui.label(
                                        RichText::new(next_lbl)
                                            .font(FontId::monospace(11.0))
                                            .color(if updater.phase == UpdaterPhase::SwitchToStable {
                                                AMBER
                                            } else {
                                                INDIGO_BORDER
                                            }),
                                    );
                                }
                            },
                            |ui| {
                                self.render_update_action_control(ui, &updater);
                            },
                        );

                        // Contextual inline progress / verification / error detail under Row 1
                        match &updater.phase {
                            UpdaterPhase::Downloading {
                                bytes_downloaded,
                                total_bytes,
                                ..
                            } => {
                                ui.add_space(10.0);
                                let frac = total_bytes
                                    .filter(|&t| t > 0)
                                    .map(|t| (*bytes_downloaded as f32 / t as f32).clamp(0.0, 1.0))
                                    .unwrap_or(0.0);
                                paint_update_progress_bar(ui, frac);
                                ui.add_space(4.0);
                                let size_txt = match total_bytes {
                                    Some(total) if *total > 0 => format!(
                                        "Downloading {} ({} / {})",
                                        updater.install_kind.artifact_label(),
                                        format_update_bytes(*bytes_downloaded),
                                        format_update_bytes(*total),
                                    ),
                                    _ => format!(
                                        "Downloading {} ({})",
                                        updater.install_kind.artifact_label(),
                                        format_update_bytes(*bytes_downloaded),
                                    ),
                                };
                                ui.label(
                                    RichText::new(size_txt)
                                        .font(FontId::monospace(10.0))
                                        .color(TEXT_SECONDARY),
                                );
                            }
                            UpdaterPhase::UpdateAvailable | UpdaterPhase::SwitchToStable => {
                                if let Some(ref rel) = updater.release {
                                    if status.is_recording {
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(
                                                "Active recording detected. The update will download and wait until you restart.",
                                            )
                                            .font(FontId::proportional(11.0))
                                            .color(AMBER),
                                        );
                                    } else if rel.attestation_verified {
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new("Signed release attestation verified")
                                                .font(FontId::monospace(10.0))
                                                .color(EMERALD),
                                        );
                                    }
                                }
                            }
                            UpdaterPhase::ReadyToRestart { version } => {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!(
                                        "Wisp v{version} is verified and ready to install on restart."
                                    ))
                                    .font(FontId::proportional(11.0))
                                    .color(EMERALD),
                                );
                            }
                            UpdaterPhase::NoReleasePublished { message } => {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(message)
                                        .font(FontId::proportional(11.0))
                                        .color(TEXT_LABEL),
                                );
                            }
                            UpdaterPhase::ReadyInFolder { message, .. } => {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(message)
                                        .font(FontId::proportional(11.0))
                                        .color(AMBER),
                                );
                            }
                            UpdaterPhase::Error { message } => {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(message)
                                        .font(FontId::proportional(11.0))
                                        .color(CRIMSON),
                                );
                            }
                            _ => {}
                        }
                    });

                // Crisp full-width hairline divider between Row 1 and Row 2
                let (div_rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                ui.painter().line_segment(
                    [div_rect.left_center(), div_rect.right_center()],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );

                // ── Row 2: Update Track Selector (`Stable` / `Nightly`) ────────────────
                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let track_locked = matches!(
                            updater.phase,
                            UpdaterPhase::Downloading { .. }
                                | UpdaterPhase::Verifying { .. }
                                | UpdaterPhase::Installing { .. }
                        );
                        split_setting_row(
                            ui,
                            140.0,
                            |ui| {
                                ui.label(
                                    RichText::new("Update track")
                                        .font(FontId::proportional(13.0))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(
                                        "Choose between Stable and Nightly releases.",
                                    )
                                    .font(FontId::proportional(11.5))
                                    .color(TEXT_LABEL),
                                );
                            },
                            |ui| {
                                let mut chosen = self.draft.update_track;
                                ui.add_enabled_ui(!track_locked, |ui| {
                                    egui::ComboBox::from_id_salt("app_update_track_combo")
                                        .width(118.0)
                                        .selected_text(
                                            RichText::new(chosen.label())
                                                .font(FontId::proportional(12.0))
                                                .color(TEXT_WHITE),
                                        )
                                        .show_ui(ui, |ui| {
                                            for &track in UpdateTrack::ALL {
                                                ui.selectable_value(
                                                    &mut chosen,
                                                    track,
                                                    track.label(),
                                                );
                                            }
                                        });
                                });
                                if chosen != self.draft.update_track {
                                    self.draft.update_track = chosen;
                                    self.commit_config_now(None);
                                    (self.callbacks.on_check_updates)(Some(chosen));
                                }
                            },
                        );

                        ui.add_space(8.0);
                        obs_divider(ui);
                        ui.add_space(8.0);

                        if on_off_setting_row(
                            ui,
                            "Automatic update checks",
                            Some("Turn off to check GitHub Releases only when you click Check for Updates."),
                            "Check GitHub Releases automatically on startup and every 6 hours",
                            &mut self.draft.auto_check_updates,
                        ) {
                            self.commit_config_now(Some(if self.draft.auto_check_updates {
                                "Enabled automatic update checks."
                            } else {
                                "Disabled automatic update checks."
                            }));
                        }
                    });
            });
    }

    pub(crate) fn render_update_action_control(
        &mut self,
        ui: &mut egui::Ui,
        updater: &UpdaterStatusSnapshot,
    ) {
        ui.spacing_mut().item_spacing.x = 6.0;
        match &updater.phase {
            UpdaterPhase::Checking => {
                ui.label(
                    RichText::new("Checking…")
                        .font(FontId::proportional(12.0))
                        .color(TEXT_SECONDARY),
                );
                ui.spinner();
            }
            UpdaterPhase::UpToDate => {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Up to Date")
                                .font(FontId::proportional(12.0))
                                .color(EMERALD),
                        )
                        .fill(EMERALD_BG)
                        .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(96.0, 26.0)),
                    )
                    .on_hover_text("Click to check for updates again")
                    .clicked()
                {
                    (self.callbacks.on_check_updates)(Some(self.draft.update_track));
                }
            }
            UpdaterPhase::NoReleasePublished { .. } => {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Check Again")
                                .font(FontId::proportional(12.0))
                                .color(TEXT_WHITE),
                        )
                        .fill(BG_CELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(104.0, 26.0)),
                    )
                    .on_hover_text("Check GitHub Releases again")
                    .clicked()
                {
                    (self.callbacks.on_check_updates)(Some(self.draft.update_track));
                }
            }
            UpdaterPhase::UpdateAvailable => {
                let ver = updater
                    .release
                    .as_ref()
                    .map(|r| r.version.as_str())
                    .unwrap_or("");
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Install Update")
                                .font(FontId::proportional(12.0))
                                .strong()
                                .color(TEXT_WHITE),
                        )
                        .fill(INDIGO_SOLID)
                        .stroke(Stroke::new(1.0_f32, INDIGO_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(120.0, 26.0)),
                    )
                    .on_hover_text(format!(
                        "Download, verify SHA-256, and update in place to v{ver}"
                    ))
                    .clicked()
                    && let Err(err) = (self.callbacks.on_start_update_download)()
                {
                    self.show_error_toast("Update Failed", &err);
                }
            }
            UpdaterPhase::SwitchToStable => {
                let ver = updater
                    .release
                    .as_ref()
                    .map(|r| r.version.as_str())
                    .unwrap_or("");
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Switch to Stable")
                                .font(FontId::proportional(12.0))
                                .strong()
                                .color(AMBER),
                        )
                        .fill(AMBER_BG)
                        .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(132.0, 26.0)),
                    )
                    .on_hover_text(format!("Switch to Stable release v{ver}"))
                    .clicked()
                    && let Err(err) = (self.callbacks.on_start_update_download)()
                {
                    self.show_error_toast("Switch Failed", &err);
                }
            }
            UpdaterPhase::Downloading {
                bytes_downloaded, ..
            } => {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Cancel")
                                .font(FontId::proportional(11.5))
                                .color(CRIMSON),
                        )
                        .fill(CRIMSON_BG)
                        .stroke(Stroke::new(1.0_f32, CRIMSON_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(64.0, 26.0)),
                    )
                    .clicked()
                {
                    (self.callbacks.on_cancel_update_download)();
                }
                let progress_lbl = match updater.download_progress_pct() {
                    Some(pct) => format!("Downloading {pct}%…"),
                    None => format!("Downloading {}…", format_update_bytes(*bytes_downloaded)),
                };
                ui.label(
                    RichText::new(progress_lbl)
                        .font(FontId::monospace(11.0))
                        .color(TEXT_WHITE),
                );
            }
            UpdaterPhase::Verifying { .. } => {
                ui.label(
                    RichText::new("Verifying…")
                        .font(FontId::proportional(12.0))
                        .color(EMERALD),
                );
                ui.spinner();
            }
            UpdaterPhase::ReadyToRestart { .. } => {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Restart to Update")
                                .font(FontId::proportional(12.0))
                                .strong()
                                .color(EMERALD),
                        )
                        .fill(EMERALD_BG)
                        .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(138.0, 26.0)),
                    )
                    .on_hover_text("Apply staged update instantly and relaunch Wisp")
                    .clicked()
                    && let Err(err) = (self.callbacks.on_start_update_download)()
                {
                    self.show_error_toast("Update Failed", &err);
                }
            }
            UpdaterPhase::Installing { .. } => {
                ui.label(
                    RichText::new("Installing…")
                        .font(FontId::proportional(12.0))
                        .color(EMERALD),
                );
                ui.spinner();
            }
            UpdaterPhase::ReadyInFolder { folder_path, .. } => {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Open Update Folder")
                                .font(FontId::proportional(12.0))
                                .color(AMBER),
                        )
                        .fill(AMBER_BG)
                        .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(142.0, 26.0)),
                    )
                    .clicked()
                {
                    (self.callbacks.on_shell_open)(folder_path);
                }
            }
            UpdaterPhase::Idle
            | UpdaterPhase::BetaSignInRequired
            | UpdaterPhase::BetaAccessRequired { .. }
            | UpdaterPhase::Error { .. } => {
                let lbl = if matches!(updater.phase, UpdaterPhase::Error { .. }) {
                    "Retry Check"
                } else {
                    "Check for Updates"
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(lbl)
                                .font(FontId::proportional(12.0))
                                .color(TEXT_WHITE),
                        )
                        .fill(BG_CELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(126.0, 26.0)),
                    )
                    .clicked()
                {
                    (self.callbacks.on_check_updates)(Some(self.draft.update_track));
                }
            }
        }
    }

    pub(crate) fn render_changelog_modal(&mut self, ctx: &egui::Context, status: &EngineStatus) {
        let updater = self.handle.updater();
        let screen = ctx.screen_rect();

        // Dimmed interactive backdrop (click outside modal to dismiss)
        egui::Area::new(egui::Id::new("wisp_changelog_backdrop"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(180));
                if resp.clicked() {
                    self.changelog_modal_open = false;
                }
            });

        // Build selectable release list (active release first + history deduplicated)
        let mut entries: Vec<ReleaseSummaryEntry> = Vec::new();
        if let Some(ref active) = updater.release {
            entries.push(active.to_summary_entry());
        }
        for hist in &updater.release_history {
            if !entries.iter().any(|e| e.version == hist.version) {
                entries.push(hist.clone());
            }
        }
        let selected_idx = self
            .changelog_selected_version
            .as_deref()
            .and_then(|v| entries.iter().position(|e| e.version == v))
            .unwrap_or(0);
        let active_entry = entries.get(selected_idx).cloned();
        let viewing_latest = active_entry.as_ref().is_some_and(|e| {
            updater
                .release
                .as_ref()
                .is_some_and(|r| r.version == e.version)
        });

        let modal_w = (screen.width() - 64.0).clamp(400.0, 580.0);
        let modal_max_h = (screen.height() - 80.0).clamp(320.0, 600.0);

        egui::Area::new(egui::Id::new("wisp_changelog_modal"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(56, 56, 76)))
                    .corner_radius(CornerRadius::same(8))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 32,
                        spread: 4,
                        color: Color32::from_black_alpha(160),
                    })
                    .inner_margin(Margin::ZERO)
                    .show(ui, |ui| {
                        ui.set_width(modal_w);
                        ui.set_max_height(modal_max_h);

                        // ── Modal Header ───────────────────────────────────────────
                        Frame::NONE
                            .inner_margin(Margin::symmetric(18, 14))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let heading = if viewing_latest
                                        && matches!(updater.phase, UpdaterPhase::UpdateAvailable)
                                    {
                                        "Update Available"
                                    } else if viewing_latest
                                        && matches!(updater.phase, UpdaterPhase::SwitchToStable)
                                    {
                                        "Switch to Stable"
                                    } else {
                                        "What's New"
                                    };
                                    ui.label(
                                        RichText::new(heading)
                                            .font(FontId::proportional(16.0))
                                            .strong()
                                            .color(TEXT_WHITE),
                                    );
                                    if let Some(ref entry) = active_entry {
                                        ui.label(
                                            RichText::new(format!("v{}", entry.version))
                                                .font(FontId::monospace(12.5))
                                                .strong()
                                                .color(TEXT_SECONDARY),
                                        );
                                        let (badge_txt, bg, bd, fg) = match entry.track {
                                            UpdateTrack::Stable => {
                                                ("STABLE".to_string(), EMERALD_BG, EMERALD_BORDER, EMERALD)
                                            }
                                            UpdateTrack::Nightly => {
                                                let lbl = match entry.wave.as_deref() {
                                                    Some(w) if !w.is_empty() => {
                                                        format!("NIGHTLY · {w}")
                                                    }
                                                    _ => "NIGHTLY".to_string(),
                                                };
                                                (lbl, INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
                                            }
                                        };
                                        status_pill(ui, &badge_txt, bg, bd, fg);
                                    }

                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if icon_only_button(
                                            ui,
                                            WispIcon::Close,
                                            13.0,
                                            TEXT_SECONDARY,
                                            false,
                                            vec2(26.0, 26.0),
                                        )
                                        .on_hover_text("Close (Esc)")
                                        .clicked()
                                        {
                                            self.changelog_modal_open = false;
                                        }
                                        if let Some(ref entry) = active_entry
                                            && let Some(date_str) =
                                                format_published_date(&entry.published_at)
                                        {
                                            ui.add_space(6.0);
                                            ui.label(
                                                RichText::new(date_str)
                                                    .font(FontId::monospace(10.5))
                                                    .color(TEXT_LABEL),
                                            );
                                        }
                                    });
                                });

                                // Optional recent release history switcher tabs
                                if entries.len() > 1 {
                                    ui.add_space(10.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                        for (idx, entry) in entries.iter().enumerate() {
                                            let selected = idx == selected_idx;
                                            if sharp_button(
                                                ui,
                                                &format!("v{}", entry.version),
                                                selected,
                                                vec2(58.0, 22.0),
                                            )
                                            .clicked()
                                            {
                                                self.changelog_selected_version =
                                                    Some(entry.version.clone());
                                            }
                                        }
                                    });
                                }
                            });

                        let (h_div, _) = ui
                            .allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [h_div.left_center(), h_div.right_center()],
                            Stroke::new(1.0_f32, BORDER_GRID),
                        );

                        // ── Modal Scrollable Patch Notes Body ──────────────────────
                        let body_max_h = (modal_max_h - 150.0).clamp(160.0, 380.0);
                        egui::ScrollArea::vertical()
                            .id_salt("changelog_modal_body_scroll")
                            .max_height(body_max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                Frame::NONE
                                    .inner_margin(Margin::symmetric(18, 14))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        if let Some(ref entry) = active_entry {
                                            render_release_notes_body(ui, entry);

                                            if viewing_latest
                                                && let Some(ref rel) = updater.release
                                            {
                                                let sha = rel.expected_sha256(updater.install_kind);
                                                if !sha.is_empty() {
                                                    let short_sha: String =
                                                        sha.chars().take(16).collect();
                                                    ui.add_space(12.0);
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            vec2(6.0, 4.0);
                                                        if rel.attestation_verified {
                                                            status_pill(
                                                                ui,
                                                                "ED25519 VERIFIED",
                                                                EMERALD_BG,
                                                                EMERALD_BORDER,
                                                                EMERALD,
                                                            );
                                                        }
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{} · SHA-256 {short_sha}…",
                                                                updater
                                                                    .install_kind
                                                                    .artifact_label()
                                                            ))
                                                            .font(FontId::monospace(10.0))
                                                            .color(TEXT_LABEL),
                                                        );
                                                    });
                                                }
                                            }
                                        } else if matches!(updater.phase, UpdaterPhase::Checking) {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label(
                                                    RichText::new("Fetching latest release notes…")
                                                        .font(FontId::proportional(12.0))
                                                        .color(TEXT_SECONDARY),
                                                );
                                            });
                                        } else {
                                            ui.label(
                                                RichText::new(
                                                    "No release notes are loaded yet for this track. Check for updates to load the latest release details.",
                                                )
                                                .font(FontId::proportional(12.0))
                                                .color(TEXT_SECONDARY),
                                            );
                                            ui.add_space(10.0);
                                            if sharp_button(
                                                ui,
                                                "Check for Updates",
                                                true,
                                                vec2(138.0, 26.0),
                                            )
                                            .clicked()
                                            {
                                                (self.callbacks.on_check_updates)(Some(
                                                    self.draft.update_track,
                                                ));
                                            }
                                        }
                                    });
                            });

                        let (f_div, _) = ui
                            .allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter().line_segment(
                            [f_div.left_center(), f_div.right_center()],
                            Stroke::new(1.0_f32, BORDER_GRID),
                        );

                        // ── Modal Footer (Progress + Full Changelog Link + Install CTA) ─
                        Frame::NONE
                            .inner_margin(Margin::symmetric(18, 12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());

                                match &updater.phase {
                                    UpdaterPhase::Downloading {
                                        bytes_downloaded,
                                        total_bytes,
                                        ..
                                    } => {
                                        let frac = total_bytes
                                            .filter(|&t| t > 0)
                                            .map(|t| {
                                                (*bytes_downloaded as f32 / t as f32)
                                                    .clamp(0.0, 1.0)
                                            })
                                            .unwrap_or(0.0);
                                        paint_update_progress_bar(ui, frac);
                                        ui.add_space(6.0);
                                    }
                                    UpdaterPhase::Error { message } => {
                                        ui.label(
                                            RichText::new(message)
                                                .font(FontId::proportional(11.0))
                                                .color(CRIMSON),
                                        );
                                        ui.add_space(6.0);
                                    }
                                    UpdaterPhase::ReadyInFolder { message, .. } => {
                                        ui.label(
                                            RichText::new(message)
                                                .font(FontId::proportional(11.0))
                                                .color(AMBER),
                                        );
                                        ui.add_space(6.0);
                                    }
                                    _ if status.is_recording && updater.is_actionable_update() => {
                                        ui.label(
                                            RichText::new(
                                                "Recording is active — installing will save and stop it cleanly first.",
                                            )
                                            .font(FontId::proportional(11.0))
                                            .color(AMBER),
                                        );
                                        ui.add_space(6.0);
                                    }
                                    _ => {}
                                }

                                ui.horizontal(|ui| {
                                    let changelog_url = active_entry
                                        .as_ref()
                                        .map(|e| e.changelog_url.as_str())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| updater.active_changelog_url());
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Full Changelog ↗")
                                                    .font(FontId::proportional(12.0))
                                                    .color(TEXT_SECONDARY),
                                            )
                                            .fill(Color32::TRANSPARENT)
                                            .stroke(Stroke::NONE),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        (self.callbacks.on_open_url)(changelog_url);
                                    }

                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        match &updater.phase {
                                            UpdaterPhase::UpdateAvailable => {
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new("Install Update")
                                                                .font(FontId::proportional(12.5))
                                                                .strong()
                                                                .color(TEXT_WHITE),
                                                        )
                                                        .fill(INDIGO_SOLID)
                                                        .stroke(Stroke::new(1.0_f32, INDIGO_BORDER))
                                                        .corner_radius(CornerRadius::same(5))
                                                        .min_size(vec2(118.0, 28.0)),
                                                    )
                                                    .clicked()
                                                    && let Err(err) =
                                                        (self.callbacks.on_start_update_download)()
                                                {
                                                    self.show_error_toast("Update Failed", &err);
                                                }
                                            }
                                            UpdaterPhase::SwitchToStable => {
                                                let ver = updater
                                                    .release
                                                    .as_ref()
                                                    .map(|r| r.version.as_str())
                                                    .unwrap_or("");
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new(format!(
                                                                "Switch to Stable v{ver}"
                                                            ))
                                                            .font(FontId::proportional(12.0))
                                                            .strong()
                                                            .color(AMBER),
                                                        )
                                                        .fill(AMBER_BG)
                                                        .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                                                        .corner_radius(CornerRadius::same(5))
                                                        .min_size(vec2(154.0, 28.0)),
                                                    )
                                                    .clicked()
                                                    && let Err(err) =
                                                        (self.callbacks.on_start_update_download)()
                                                {
                                                    self.show_error_toast("Switch Failed", &err);
                                                }
                                            }
                                            UpdaterPhase::Downloading {
                                                bytes_downloaded, ..
                                            } => {
                                                if sharp_button(
                                                    ui,
                                                    "Cancel",
                                                    false,
                                                    vec2(72.0, 28.0),
                                                )
                                                .clicked()
                                                {
                                                    (self.callbacks.on_cancel_update_download)();
                                                }
                                                let lbl = match updater.download_progress_pct() {
                                                    Some(pct) => format!("Downloading {pct}%…"),
                                                    None => format!(
                                                        "Downloading {}…",
                                                        format_update_bytes(*bytes_downloaded)
                                                    ),
                                                };
                                                ui.label(
                                                    RichText::new(lbl)
                                                        .font(FontId::monospace(11.0))
                                                        .color(TEXT_WHITE),
                                                );
                                            }
                                            UpdaterPhase::Verifying { .. } => {
                                                ui.label(
                                                    RichText::new("Verifying SHA-256…")
                                                        .font(FontId::proportional(12.0))
                                                        .color(EMERALD),
                                                );
                                                ui.spinner();
                                            }
                                            UpdaterPhase::ReadyToRestart { .. } => {
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new("Restart to Update")
                                                                .font(FontId::proportional(12.5))
                                                                .strong()
                                                                .color(EMERALD),
                                                        )
                                                        .fill(EMERALD_BG)
                                                        .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                                                        .corner_radius(CornerRadius::same(5))
                                                        .min_size(vec2(142.0, 28.0)),
                                                    )
                                                    .clicked()
                                                    && let Err(err) =
                                                        (self.callbacks.on_start_update_download)()
                                                {
                                                    self.show_error_toast("Update Failed", &err);
                                                }
                                            }
                                            UpdaterPhase::Installing { .. } => {
                                                ui.label(
                                                    RichText::new("Installing…")
                                                        .font(FontId::proportional(12.0))
                                                        .color(EMERALD),
                                                );
                                                ui.spinner();
                                            }
                                            UpdaterPhase::ReadyInFolder { folder_path, .. } => {
                                                if sharp_button(
                                                    ui,
                                                    "Open Update Folder",
                                                    true,
                                                    vec2(146.0, 28.0),
                                                )
                                                .clicked()
                                                {
                                                    (self.callbacks.on_shell_open)(folder_path);
                                                }
                                            }
                                            _ => {
                                                if sharp_button(ui, "Close", false, vec2(74.0, 28.0))
                                                    .clicked()
                                                {
                                                    self.changelog_modal_open = false;
                                                }
                                                if matches!(updater.phase, UpdaterPhase::UpToDate) {
                                                    status_pill(
                                                        ui,
                                                        "UP TO DATE",
                                                        EMERALD_BG,
                                                        EMERALD_BORDER,
                                                        EMERALD,
                                                    );
                                                }
                                            }
                                        }
                                    });
                                });
                            });
                    });
            });
    }

    pub(crate) fn render_extensions_tab(&mut self, ui: &mut egui::Ui) {
        let ext_dir = dirs::data_local_dir()
            .map(|d| d.join("Wisp").join("extensions"))
            .unwrap_or_else(|| PathBuf::from("extensions"));
        let account = (self.callbacks.on_account_snapshot)();
        if !account.signed_in {
            self.account_auto_refresh_triggered = false;
        } else if !account.access_checked
            && !account.is_busy()
            && !self.account_auto_refresh_triggered
        {
            self.account_auto_refresh_triggered = true;
            (self.callbacks.on_account_refresh)();
        }
        let installed_version = match &account.state {
            AccountAddonState::Installed { version } => Some(version.as_str()),
            _ => None,
        };
        let just_installed = should_force_extension_rescan(
            &mut self.last_seen_installed_addon_version,
            installed_version,
        );
        self.refresh_extensions_if_stale(just_installed);
        let discovered = self.cached_extensions.clone();
        if self.logo_texture.is_none() {
            self.logo_texture = load_wisp_logo_texture(ui.ctx());
        }
        let logo_tex = self.logo_texture.clone();

        let installed_analytics = discovered
            .iter()
            .find(|e| e.manifest.id == "wisp-analytics")
            .cloned();
        let other_extensions: Vec<&wisp_ipc::DiscoveredExtension> = discovered
            .iter()
            .filter(|e| e.manifest.id != "wisp-analytics")
            .collect();
        let analytics_action =
            classify_analytics_row_action(installed_analytics.as_ref(), &account);
        let analytics_has_primary = matches!(
            analytics_action,
            AnalyticsRowAction::Open { .. }
                | AnalyticsRowAction::Update { .. }
                | AnalyticsRowAction::Install { .. }
                | AnalyticsRowAction::ApplyForBeta
                | AnalyticsRowAction::SignInToInstall
                | AnalyticsRowAction::SignInToUpdate
        );
        let busy_installing = matches!(
            account.state,
            AccountAddonState::Downloading { .. }
                | AccountAddonState::Verifying
                | AccountAddonState::Installing
        );
        let checking_account = account.signed_in
            && (!account.access_checked || matches!(account.state, AccountAddonState::Checking));

        // ── Unified Extensions Panel (Dominant Surface) ─────────────────────────────
        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                132.0,
                |ui| {
                    ui.label(
                        RichText::new("Extensions")
                            .font(FontId::proportional(14.0))
                            .strong()
                            .color(TEXT_WHITE),
                    );
                },
                |ui| {
                    let theme = active_theme(ui.ctx());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add_enabled_ui(!account.is_busy(), |ui| {
                            let refresh_tip = if account.signed_in {
                                "Refresh installed extensions and check for updates"
                            } else {
                                "Rescan installed extensions"
                            };
                            if ext_secondary_button(ui, "Refresh", 76.0)
                                .on_hover_text(refresh_tip)
                                .clicked()
                            {
                                self.refresh_extensions_if_stale(true);
                                if account.signed_in {
                                    (self.callbacks.on_account_refresh)();
                                }
                            }
                        });

                        let folder_tip = format!("Open extensions folder ({})", ext_dir.display());
                        if icon_only_button(
                            ui,
                            WispIcon::FolderOpen,
                            14.0,
                            theme.icon_muted,
                            false,
                            vec2(28.0, 28.0),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(folder_tip)
                        .clicked()
                        {
                            let _ = fs::create_dir_all(&ext_dir);
                            (self.callbacks.on_shell_open)(&ext_dir);
                        }
                    });
                },
            );

            obs_divider(ui);

            // ── Wisp Analytics (Single Unified Row) ─────────────────────────────────
            let action_col_w = match &analytics_action {
                AnalyticsRowAction::Open {
                    can_reinstall: true,
                } => 176.0,
                AnalyticsRowAction::Update { can_open: true, .. } => 176.0,
                AnalyticsRowAction::SignInToInstall => 218.0,
                AnalyticsRowAction::ApplyForBeta => 192.0,
                AnalyticsRowAction::SigningIn => 210.0,
                AnalyticsRowAction::Checking => 152.0,
                _ => 148.0,
            };

            split_setting_row(
                ui,
                action_col_w,
                |ui| {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        paint_extension_app_icon(ui, logo_tex.as_ref(), None);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(
                                    RichText::new("Wisp Analytics")
                                        .font(FontId::proportional(13.5))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                if let Some(ref ext) = installed_analytics {
                                    ui.label(
                                        RichText::new(format!(
                                            "v{}",
                                            normalize_extension_version(&ext.manifest.version)
                                        ))
                                        .font(FontId::monospace(10.5))
                                        .color(TEXT_LABEL),
                                    );
                                } else if account.beta_approved
                                    && account.addon_available
                                    && let Some(ver) = account.addon_version.as_deref()
                                {
                                    ui.label(
                                        RichText::new(format!(
                                            "v{}",
                                            normalize_extension_version(ver)
                                        ))
                                        .font(FontId::monospace(10.5))
                                        .color(TEXT_LABEL),
                                    );
                                }

                                // Exception / noteworthy badges only (never noisy default pills).
                                if installed_analytics
                                    .as_ref()
                                    .is_some_and(|e| !e.protocol_compatible)
                                {
                                    ext_badge(ui, "Update required", AMBER_BG, AMBER_BORDER, AMBER);
                                } else if let AnalyticsRowAction::Update {
                                    target_version, ..
                                } = &analytics_action
                                {
                                    ext_badge(
                                        ui,
                                        &format!("v{target_version} available"),
                                        EMERALD_BG,
                                        EMERALD_BORDER,
                                        EMERALD,
                                    );
                                } else if installed_analytics.is_none()
                                    && account.signed_in
                                    && !checking_account
                                    && !account.beta_approved
                                    && account.application_status.as_deref() == Some("pending")
                                {
                                    ext_badge(
                                        ui,
                                        "Pending approval",
                                        AMBER_BG,
                                        AMBER_BORDER,
                                        AMBER,
                                    );
                                } else if installed_analytics.is_none() && !account.signed_in {
                                    ext_badge(
                                        ui,
                                        "Closed Beta",
                                        BG_CELL,
                                        BORDER_GRID,
                                        TEXT_SECONDARY,
                                    );
                                }
                            });
                            ui.label(
                                RichText::new("VALORANT match review, aim trace, and live overlay")
                                    .font(FontId::proportional(11.5))
                                    .color(TEXT_SECONDARY),
                            );
                        });
                    });
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        match &analytics_action {
                            AnalyticsRowAction::Open { can_reinstall } => {
                                if *can_reinstall {
                                    let ver_tip = account
                                        .addon_version
                                        .as_deref()
                                        .map(|v| {
                                            format!(
                                                "Reinstall Wisp Analytics v{}",
                                                normalize_extension_version(v)
                                            )
                                        })
                                        .unwrap_or_else(|| "Reinstall Wisp Analytics".to_string());
                                    ui.add_enabled_ui(!account.is_busy(), |ui| {
                                        if ext_secondary_button(ui, "Reinstall", 76.0)
                                            .on_hover_text(ver_tip)
                                            .clicked()
                                            && let Err(err) =
                                                (self.callbacks.on_install_beta_addon)()
                                        {
                                            self.show_error_toast("Reinstall Failed", &err);
                                        }
                                    });
                                }
                                ui.add_enabled_ui(!busy_installing, |ui| {
                                    if ext_primary_button(ui, "Open", 76.0).clicked() {
                                        (self.callbacks.on_launch_companion)(
                                            "wisp-analytics".to_string(),
                                            wisp_ipc::CompanionAction::OpenReview,
                                            None,
                                            None,
                                        );
                                    }
                                });
                            }
                            AnalyticsRowAction::Update {
                                target_version,
                                can_open,
                            } => {
                                if *can_open {
                                    ui.add_enabled_ui(!busy_installing, |ui| {
                                        if ext_secondary_button(ui, "Open", 68.0).clicked() {
                                            (self.callbacks.on_launch_companion)(
                                                "wisp-analytics".to_string(),
                                                wisp_ipc::CompanionAction::OpenReview,
                                                None,
                                                None,
                                            );
                                        }
                                    });
                                }
                                ui.add_enabled_ui(!account.is_busy(), |ui| {
                                    if ext_primary_button(ui, "Update", 84.0)
                                        .on_hover_text(format!(
                                            "Update Wisp Analytics to v{target_version}"
                                        ))
                                        .clicked()
                                        && let Err(err) = (self.callbacks.on_install_beta_addon)()
                                    {
                                        self.show_error_toast("Update Failed", &err);
                                    }
                                });
                            }
                            AnalyticsRowAction::Install { target_version } => {
                                ui.add_enabled_ui(!account.is_busy(), |ui| {
                                    if ext_primary_button(ui, "Install", 86.0)
                                        .on_hover_text(format!(
                                            "Download and install Wisp Analytics v{target_version}"
                                        ))
                                        .clicked()
                                        && let Err(err) = (self.callbacks.on_install_beta_addon)()
                                    {
                                        self.show_error_toast("Install Failed", &err);
                                    }
                                });
                            }
                            AnalyticsRowAction::ApplyForBeta => {
                                if ext_primary_button(ui, "Apply or redeem code ↗", 174.0)
                                    .clicked()
                                {
                                    (self.callbacks.on_open_url)(&account.beta_portal_url);
                                }
                            }
                            AnalyticsRowAction::SignInToInstall => {
                                if ext_secondary_button(ui, "Apply ↗", 72.0)
                                    .on_hover_text("Apply for Closed Beta on wispreplay.com")
                                    .clicked()
                                {
                                    (self.callbacks.on_open_url)(&account.beta_portal_url);
                                }
                                if ext_primary_button(ui, "Sign in to install", 132.0)
                                    .on_hover_text(
                                        "Wisp makes zero network requests until you sign in.",
                                    )
                                    .clicked()
                                {
                                    (self.callbacks.on_account_sign_in)();
                                }
                            }
                            AnalyticsRowAction::SignInToUpdate => {
                                if ext_primary_button(ui, "Sign in to update", 132.0)
                                    .on_hover_text(
                                        "Sign in with your Wisp account to download a compatible update.",
                                    )
                                    .clicked()
                                {
                                    (self.callbacks.on_account_sign_in)();
                                }
                            }
                            AnalyticsRowAction::SigningIn => {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Waiting for browser...")
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_SECONDARY),
                                );
                                if ext_secondary_button(ui, "Cancel", 70.0).clicked() {
                                    (self.callbacks.on_account_cancel_sign_in)();
                                }
                            }
                            AnalyticsRowAction::Checking => {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Checking access...")
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_SECONDARY),
                                );
                            }
                            AnalyticsRowAction::RetryCheck => {
                                if ext_secondary_button(ui, "Retry", 76.0).clicked() {
                                    self.refresh_extensions_if_stale(true);
                                    (self.callbacks.on_account_refresh)();
                                }
                            }
                            AnalyticsRowAction::Unavailable => {
                                ui.label(
                                    RichText::new("No build available")
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_LABEL),
                                );
                            }
                            AnalyticsRowAction::IncompatibleUnavailable => {
                                ui.label(
                                    RichText::new("Update unavailable")
                                        .font(FontId::proportional(11.5))
                                        .color(AMBER),
                                );
                            }
                        }
                    });
                },
            );

            // Inline progress, confirmation, or error directly inside the Wisp Analytics row.
            match &account.state {
                AccountAddonState::Downloading {
                    bytes_downloaded,
                    total_bytes,
                } => {
                    ui.add_space(10.0);
                    let frac = total_bytes
                        .filter(|&t| t > 0)
                        .map(|t| (*bytes_downloaded as f32 / t as f32).clamp(0.0, 1.0))
                        .unwrap_or(0.0);
                    paint_update_progress_bar(ui, frac);
                    ui.add_space(4.0);
                    let lbl = match (account.download_progress_pct(), total_bytes) {
                        (Some(pct), Some(total)) => format!(
                            "Downloading — {pct}% ({} / {})",
                            format_update_bytes(*bytes_downloaded),
                            format_update_bytes(*total),
                        ),
                        _ => format!(
                            "Downloading ({})...",
                            format_update_bytes(*bytes_downloaded)
                        ),
                    };
                    ui.label(
                        RichText::new(lbl)
                            .font(FontId::monospace(10.5))
                            .color(TEXT_SECONDARY),
                    );
                }
                AccountAddonState::Verifying | AccountAddonState::Installing => {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(
                                account
                                    .status_message
                                    .as_deref()
                                    .unwrap_or("Verifying and installing Wisp Analytics..."),
                            )
                            .font(FontId::proportional(11.5))
                            .color(EMERALD),
                        );
                    });
                }
                AccountAddonState::Installed { version } => {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "Installed v{}.",
                            normalize_extension_version(version)
                        ))
                        .font(FontId::proportional(11.5))
                        .color(EMERALD),
                    );
                }
                AccountAddonState::Error { message } => {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(message)
                            .font(FontId::proportional(11.5))
                            .color(AMBER),
                    );
                }
                _ => {
                    if let Some(ref msg) = account.status_message
                        && !checking_account
                        && !matches!(account.state, AccountAddonState::SigningIn)
                    {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(msg)
                                .font(FontId::proportional(11.5))
                                .color(TEXT_SECONDARY),
                        );
                    }
                }
            }

            // ── Any Additional Local Extensions ─────────────────────────────────────
            for (idx, ext) in other_extensions.iter().enumerate() {
                obs_divider(ui);
                let use_primary = !analytics_has_primary && idx == 0;
                split_setting_row(
                    ui,
                    96.0,
                    |ui| {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 12.0;
                            paint_extension_app_icon(ui, None, Some(WispIcon::Activity));
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        RichText::new(&ext.manifest.display_name)
                                            .font(FontId::proportional(13.5))
                                            .strong()
                                            .color(TEXT_WHITE),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "v{}",
                                            normalize_extension_version(&ext.manifest.version)
                                        ))
                                        .font(FontId::monospace(10.5))
                                        .color(TEXT_LABEL),
                                    );
                                    if !ext.protocol_compatible {
                                        ext_badge(
                                            ui,
                                            "Update required",
                                            AMBER_BG,
                                            AMBER_BORDER,
                                            AMBER,
                                        );
                                    }
                                });
                                let cap_summary =
                                    format_extension_capabilities(&ext.manifest.capabilities);
                                if !cap_summary.is_empty() {
                                    ui.label(
                                        RichText::new(cap_summary)
                                            .font(FontId::proportional(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                }
                            });
                        });
                    },
                    |ui| {
                        if ext.protocol_compatible {
                            let btn = if use_primary {
                                ext_primary_button(ui, "Open", 76.0)
                            } else {
                                ext_secondary_button(ui, "Open", 76.0)
                            };
                            if btn.clicked() {
                                (self.callbacks.on_launch_companion)(
                                    ext.manifest.id.clone(),
                                    wisp_ipc::CompanionAction::OpenReview,
                                    None,
                                    None,
                                );
                            }
                        }
                    },
                );
            }
        });

        // ── Compact Account Strip (Shown Only When Signed In or Add-On Installed) ──
        let show_account_bar = account.signed_in
            || (installed_analytics.is_some()
                && !matches!(
                    analytics_action,
                    AnalyticsRowAction::SignInToUpdate | AnalyticsRowAction::SigningIn
                ));
        if show_account_bar {
            ui.add_space(12.0);
            grid_panel(ui, |ui| {
                let show_account_apply = account.signed_in
                    && !account.beta_approved
                    && !checking_account
                    && !matches!(account.state, AccountAddonState::Error { .. })
                    && installed_analytics.is_some();
                let right_w = if !account.signed_in {
                    if matches!(account.state, AccountAddonState::SigningIn) {
                        180.0
                    } else {
                        84.0
                    }
                } else if show_account_apply {
                    240.0
                } else {
                    88.0
                };

                split_setting_row(
                    ui,
                    right_w,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new("Account")
                                    .font(FontId::proportional(12.0))
                                    .color(TEXT_LABEL),
                            );
                            if account.signed_in {
                                let ident = account
                                    .email
                                    .as_deref()
                                    .or(account.display_name.as_deref())
                                    .unwrap_or("Signed in");
                                ui.label(
                                    RichText::new(ident)
                                        .font(FontId::proportional(12.5))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                if checking_account {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("Checking access...")
                                            .font(FontId::proportional(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                } else if account.is_admin {
                                    ext_badge(ui, "Admin", EMERALD_BG, EMERALD_BORDER, EMERALD);
                                } else if account.beta_approved {
                                    ext_badge(
                                        ui,
                                        "Closed Beta",
                                        EMERALD_BG,
                                        EMERALD_BORDER,
                                        EMERALD,
                                    );
                                } else if matches!(account.state, AccountAddonState::Error { .. }) {
                                    ext_badge(ui, "Check failed", AMBER_BG, AMBER_BORDER, AMBER);
                                } else {
                                    let lbl = match account.application_status.as_deref() {
                                        Some("pending") => "Beta pending",
                                        Some("rejected") => "Not approved",
                                        _ => "Invite required",
                                    };
                                    ext_badge(ui, lbl, AMBER_BG, AMBER_BORDER, AMBER);
                                }
                            } else {
                                ui.label(
                                    RichText::new("Sign in to check for add-on updates")
                                        .font(FontId::proportional(12.0))
                                        .color(TEXT_SECONDARY),
                                );
                            }
                        });
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if !account.signed_in {
                                if matches!(account.state, AccountAddonState::SigningIn) {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("Waiting...")
                                            .font(FontId::proportional(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                    if ext_secondary_button(ui, "Cancel", 70.0).clicked() {
                                        (self.callbacks.on_account_cancel_sign_in)();
                                    }
                                } else if ext_secondary_button(ui, "Sign in", 74.0)
                                    .on_hover_text(
                                        "Account sign-in is optional and stays disabled until you click Sign in.",
                                    )
                                    .clicked()
                                {
                                    (self.callbacks.on_account_sign_in)();
                                }
                            } else {
                                if show_account_apply
                                    && ext_secondary_button(ui, "Apply / Redeem ↗", 132.0).clicked()
                                {
                                    (self.callbacks.on_open_url)(&account.beta_portal_url);
                                }
                                ui.add_enabled_ui(!account.is_busy(), |ui| {
                                    if ext_secondary_button(ui, "Sign out", 78.0).clicked() {
                                        (self.callbacks.on_account_sign_out)();
                                    }
                                });
                            }
                        });
                    },
                );
            });
        }
    }

    pub(crate) fn render_diagnostics_tab(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        status: &EngineStatus,
    ) {
        if !self.diag_log_loaded && !self.diag_log_job.is_busy() {
            self.trigger_refresh_log_tail(ctx);
        }

        let panel_w = ui.available_width();
        let inner_w = (panel_w - 2.0).max(160.0);

        // ── Diagnostics Actions & Hardware Readout ──────────────────────────────────
        let diag_frame = Frame::NONE
            .fill(Color32::from_rgb(0x0C, 0x0C, 0x10))
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        split_setting_row(
                            ui,
                            184.0,
                            |ui| {
                                ui.label(
                                    RichText::new("Diagnostics")
                                        .font(FontId::proportional(14.5))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new("Send a scrubbed bug report or export local logs.")
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_LABEL),
                                );
                            },
                            |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(
                                        RichText::new("Log level")
                                            .font(FontId::proportional(11.5))
                                            .color(TEXT_LABEL),
                                    )
                                    .on_hover_text("Write verbose diagnostic entries to wisp.log.");
                                    let mut idx = usize::from(self.draft.debug_logging);
                                    if segmented_group_toned(
                                        ui,
                                        &mut idx,
                                        &[
                                            ("Info", SegmentTone::Indigo),
                                            ("Debug", SegmentTone::Amber),
                                        ],
                                        52.0,
                                        24.0,
                                    ) {
                                        self.draft.debug_logging = idx == 1;
                                        self.commit_config_now(Some(if self.draft.debug_logging {
                                            "Verbose debug logging enabled."
                                        } else {
                                            "Switched log level back to Info."
                                        }));
                                    }
                                });
                            },
                        );

                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                            if icon_white_primary_button(
                                ui,
                                WispIcon::Flag,
                                "Report bug",
                                vec2(124.0, 30.0),
                            )
                            .clicked()
                            {
                                let last_err = status
                                    .last_error
                                    .as_deref()
                                    .map(sanitize_ui_diagnostic_text)
                                    .filter(|s| !s.is_empty());
                                self.open_feedback_modal(
                                    ctx,
                                    FeedbackDraftContext {
                                        kind: FeedbackKind::Bug,
                                        category: FeedbackCategory::Capture,
                                        trigger_source: FeedbackTriggerSource::ManualSettings,
                                        banner_headline: last_err
                                            .as_ref()
                                            .map(|e| format!("Recent engine error: {e}")),
                                        actual_hint: last_err,
                                        ..Default::default()
                                    },
                                );
                            }

                            let export_lbl = if self.diag_export_job.is_busy() {
                                "Exporting..."
                            } else {
                                "Export zip"
                            };
                            ui.add_enabled_ui(!self.diag_export_job.is_busy(), |ui| {
                                if icon_sharp_button(
                                    ui,
                                    WispIcon::Archive,
                                    export_lbl,
                                    false,
                                    vec2(108.0, 30.0),
                                )
                                .on_hover_text(
                                    "Save hardware specs, redacted config, and logs into a local .zip archive.",
                                )
                                .clicked()
                                {
                                    self.trigger_export_diagnostics(ctx);
                                }
                            });

                            let summary_lbl = if self.diag_summary_job.is_busy() {
                                "Copying..."
                            } else {
                                "Copy summary"
                            };
                            ui.add_enabled_ui(!self.diag_summary_job.is_busy(), |ui| {
                                if icon_sharp_button(
                                    ui,
                                    WispIcon::Copy,
                                    summary_lbl,
                                    false,
                                    vec2(124.0, 30.0),
                                )
                                .on_hover_text(
                                    "Copy a concise hardware, encoder, and codec summary to the clipboard.",
                                )
                                .clicked()
                                {
                                    self.trigger_copy_diagnostics_summary(ctx);
                                }
                            });

                            if icon_sharp_button(
                                ui,
                                WispIcon::FolderOpen,
                                "Open logs folder",
                                false,
                                vec2(138.0, 30.0),
                            )
                            .clicked()
                                && let Some(dir) = self.callbacks.log_file_path.parent()
                            {
                                let _ = fs::create_dir_all(dir);
                                (self.callbacks.on_shell_open)(dir);
                            }
                        });

                        if let Some(ref last_zip) = self.last_diag_export {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("Saved {last_zip}"))
                                    .font(FontId::monospace(10.0))
                                    .color(EMERALD),
                            );
                        }
                    });

                // Flush 1px horizontal hairline separating actions from 3-column hardware strip
                let (line_rect, _) = ui.allocate_exact_size(vec2(inner_w, 1.0), Sense::hover());
                ui.painter().line_segment(
                    [line_rect.left_center(), line_rect.right_center()],
                    Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                );

                // Compact 3-column hairline-divided hardware & encoder readout
                let strip_h = 56.0;
                let (strip_rect, _) =
                    ui.allocate_exact_size(vec2(inner_w, strip_h), Sense::hover());
                if ui.is_rect_visible(strip_rect) {
                    let p = ui.painter();
                    let col_w = strip_rect.width() / 3.0;
                    let divider_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28));

                    let gpu_val = if status.gpu_name.is_empty() {
                        "—"
                    } else {
                        status.gpu_name.as_str()
                    };
                    let enc_val = if status.encoder_name.is_empty() {
                        "—"
                    } else {
                        status.encoder_name.as_str()
                    };

                    // Col 0: GPU, Col 1: Active encoder
                    for (idx, (label, val)) in
                        [("GPU", gpu_val), ("Active encoder", enc_val)].into_iter().enumerate()
                    {
                        let x0 = strip_rect.left() + col_w * (idx as f32);
                        if idx > 0 {
                            p.line_segment(
                                [pos2(x0, strip_rect.top()), pos2(x0, strip_rect.bottom())],
                                divider_stroke,
                            );
                        }
                        let cell_rect = Rect::from_min_max(
                            pos2(x0 + 16.0, strip_rect.top()),
                            pos2(x0 + col_w - 12.0, strip_rect.bottom()),
                        );
                        let cp = p.with_clip_rect(cell_rect);
                        cp.text(
                            pos2(cell_rect.left(), strip_rect.top() + 11.0),
                            egui::Align2::LEFT_TOP,
                            label,
                            FontId::proportional(10.5),
                            TEXT_LABEL,
                        );
                        cp.text(
                            pos2(cell_rect.left(), strip_rect.top() + 29.0),
                            egui::Align2::LEFT_TOP,
                            val,
                            FontId::monospace(11.5),
                            TEXT_WHITE,
                        );
                    }

                    // Col 2: Hardware codecs (zero `·` bullets; supported bright, unsupported muted)
                    let x2 = strip_rect.left() + col_w * 2.0;
                    p.line_segment(
                        [pos2(x2, strip_rect.top()), pos2(x2, strip_rect.bottom())],
                        divider_stroke,
                    );
                    let codec_rect = Rect::from_min_max(
                        pos2(x2 + 16.0, strip_rect.top()),
                        pos2(strip_rect.right() - 12.0, strip_rect.bottom()),
                    );
                    let cp = p.with_clip_rect(codec_rect);
                    cp.text(
                        pos2(codec_rect.left(), strip_rect.top() + 11.0),
                        egui::Align2::LEFT_TOP,
                        "Hardware codecs",
                        FontId::proportional(10.5),
                        TEXT_LABEL,
                    );
                    let mut cursor_x = codec_rect.left();
                    for (name, supported) in [
                        ("H.264", status.available_codecs.h264),
                        ("HEVC", status.available_codecs.hevc),
                        ("AV1", status.available_codecs.av1),
                    ] {
                        let col = if supported {
                            TEXT_WHITE
                        } else {
                            Color32::from_rgb(0x47, 0x4E, 0x62)
                        };
                        let galley = cp.layout_no_wrap(
                            name.to_string(),
                            FontId::monospace(11.5),
                            col,
                        );
                        let w = galley.size().x;
                        cp.galley(pos2(cursor_x, strip_rect.top() + 29.0), galley, col);
                        cursor_x += w + 14.0;
                    }
                }

                // Exception-only error row (hidden when healthy)
                if let Some(ref err) = status.last_error {
                    let (err_line, _) = ui.allocate_exact_size(vec2(inner_w, 1.0), Sense::hover());
                    ui.painter().line_segment(
                        [err_line.left_center(), err_line.right_center()],
                        Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                    );
                    Frame::NONE
                        .inner_margin(Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                icon_widget(ui, WispIcon::CircleAlert, 13.0, RED);
                                ui.label(
                                    RichText::new("Last error")
                                        .font(FontId::proportional(11.5))
                                        .strong()
                                        .color(CRIMSON),
                                );
                                ui.label(
                                    RichText::new(sanitize_ui_diagnostic_text(err))
                                        .font(FontId::monospace(10.5))
                                        .color(RED),
                                );
                            });
                        });
                }
            });
        ui.painter().rect_stroke(
            diag_frame.response.rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
            egui::StrokeKind::Inside,
        );

        ui.add_space(12.0);

        // ── Live Redacted Log Tail Viewer (flat matte container, zero nested borders) ──
        let log_frame = Frame::NONE
            .fill(Color32::from_rgb(0x0C, 0x0C, 0x10))
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            icon_widget(ui, WispIcon::FileText, 13.5, TEXT_SECONDARY);
                            ui.label(
                                RichText::new("Recent logs")
                                    .font(FontId::proportional(13.0))
                                    .strong()
                                    .color(TEXT_WHITE),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Redacted")
                                    .font(FontId::monospace(10.0))
                                    .color(TEXT_LABEL),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let refresh_lbl = if self.diag_log_job.is_busy() {
                                    "Loading..."
                                } else {
                                    "Refresh"
                                };
                                ui.add_enabled_ui(!self.diag_log_job.is_busy(), |ui| {
                                    if icon_sharp_button(
                                        ui,
                                        WispIcon::Refresh,
                                        refresh_lbl,
                                        false,
                                        vec2(86.0, 24.0),
                                    )
                                    .clicked()
                                    {
                                        self.trigger_refresh_log_tail(ctx);
                                    }
                                });
                            });
                        });
                    });

                let (div_rect, _) = ui.allocate_exact_size(vec2(inner_w, 1.0), Sense::hover());
                ui.painter().line_segment(
                    [div_rect.left_center(), div_rect.right_center()],
                    Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                );

                Frame::NONE
                    .fill(Color32::from_rgb(0x07, 0x07, 0x0A))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width((inner_w - 28.0).max(120.0));
                        egui::ScrollArea::both()
                            .id_salt("diag_log_scroll")
                            .max_height(280.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&self.diag_log_tail)
                                        .font(FontId::monospace(10.0))
                                        .color(TEXT_SECONDARY),
                                );
                            });
                    });
            });
        ui.painter().rect_stroke(
            log_frame.response.rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
            egui::StrokeKind::Inside,
        );
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AnalyticsRowAction {
    Open {
        can_reinstall: bool,
    },
    Update {
        target_version: String,
        can_open: bool,
    },
    Install {
        target_version: String,
    },
    ApplyForBeta,
    SignInToInstall,
    SignInToUpdate,
    SigningIn,
    Checking,
    RetryCheck,
    Unavailable,
    IncompatibleUnavailable,
}

fn normalize_extension_version(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ExtensionSemVer<'a> {
    major: &'a str,
    minor: &'a str,
    patch: &'a str,
    pre: Option<&'a str>,
}

fn is_valid_semver_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

fn is_valid_semver_numeric_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && !(s.len() > 1 && s.starts_with('0'))
}

fn compare_numeric_idents(a: &str, b: &str) -> std::cmp::Ordering {
    // Valid SemVer numeric identifiers have no leading zeros, so length then ASCII byte order
    // is exact arbitrary-precision integer comparison without u64/u128 overflow.
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn parse_extension_semver(raw: &str) -> Option<ExtensionSemVer<'_>> {
    let normalized = normalize_extension_version(raw);
    if normalized.is_empty() {
        return None;
    }
    // SemVer 2.0.0 §10: build metadata (`+...`) must contain non-empty `[0-9A-Za-z-]+`
    // dot-separated identifiers and is ignored when determining precedence.
    let without_build = match normalized.split_once('+') {
        Some((before, build)) => {
            if build.is_empty()
                || build
                    .split('.')
                    .any(|id| id.is_empty() || !id.bytes().all(is_valid_semver_ident_char))
            {
                return None;
            }
            before
        }
        None => normalized,
    };
    // SemVer 2.0.0 §9: pre-release identifiers must be non-empty `[0-9A-Za-z-]+`, and
    // numeric identifiers must not include leading zeros.
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => {
            if p.is_empty() {
                return None;
            }
            for id in p.split('.') {
                if id.is_empty() || !id.bytes().all(is_valid_semver_ident_char) {
                    return None;
                }
                if id.bytes().all(|b| b.is_ascii_digit()) && id.len() > 1 && id.starts_with('0') {
                    return None;
                }
            }
            (c, Some(p))
        }
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some()
        || !is_valid_semver_numeric_ident(major)
        || !is_valid_semver_numeric_ident(minor)
        || !is_valid_semver_numeric_ident(patch)
    {
        return None;
    }
    Some(ExtensionSemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_extension_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ap), Some(bp)) => {
                if ap == bp {
                    continue;
                }
                let a_num = ap.bytes().all(|b| b.is_ascii_digit());
                let b_num = bp.bytes().all(|b| b.is_ascii_digit());
                let ord = match (a_num, b_num) {
                    (true, true) => compare_numeric_idents(ap, bp),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Returns `true` strictly when `remote` is a newer SemVer 2.0.0 version than `installed`.
/// Fails closed (`false`) if either side is not a valid SemVer string so downgrades or
/// unparseable versions never falsely promote an Update action.
fn is_newer_extension_version(installed: &str, remote: &str) -> bool {
    use std::cmp::Ordering;

    let (Some(cur), Some(cand)) = (
        parse_extension_semver(installed),
        parse_extension_semver(remote),
    ) else {
        return false;
    };
    let core = compare_numeric_idents(cur.major, cand.major)
        .then_with(|| compare_numeric_idents(cur.minor, cand.minor))
        .then_with(|| compare_numeric_idents(cur.patch, cand.patch));
    if core != Ordering::Equal {
        return core == Ordering::Less;
    }
    match (cur.pre, cand.pre) {
        (None, None) => false,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(ap), Some(bp)) => compare_extension_prerelease(ap, bp) == Ordering::Less,
    }
}

fn format_extension_capabilities(capabilities: &[String]) -> String {
    let mut labels = Vec::new();
    for cap in capabilities {
        let pretty = match cap.trim().to_ascii_lowercase().as_str() {
            "" => continue,
            "overlay" => "Live overlay".to_string(),
            "clip-review" | "clip_review" => "Clip review".to_string(),
            "analytics" | "match-review" | "match_review" => "Match analytics".to_string(),
            "aim-trace" | "aim_trace" => "Aim trace".to_string(),
            other => other.replace(['-', '_'], " "),
        };
        if !labels.contains(&pretty) {
            labels.push(pretty);
        }
    }
    labels.join(", ")
}

fn classify_analytics_row_action(
    installed: Option<&wisp_ipc::DiscoveredExtension>,
    account: &AccountAddonSnapshot,
) -> AnalyticsRowAction {
    let raw_remote_ver = account
        .addon_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let display_remote_ver = raw_remote_ver
        .map(normalize_extension_version)
        .filter(|v| !v.is_empty());

    if let Some(ext) = installed {
        if !ext.protocol_compatible {
            if account.beta_approved && account.addon_available {
                return AnalyticsRowAction::Update {
                    target_version: display_remote_ver.unwrap_or("latest").to_string(),
                    can_open: false,
                };
            }
            if !account.signed_in {
                return if matches!(account.state, AccountAddonState::SigningIn) {
                    AnalyticsRowAction::SigningIn
                } else {
                    AnalyticsRowAction::SignInToUpdate
                };
            }
            return AnalyticsRowAction::IncompatibleUnavailable;
        }

        if account.beta_approved
            && account.addon_available
            && let Some(raw_rv) = raw_remote_ver
            && is_newer_extension_version(&ext.manifest.version, raw_rv)
        {
            return AnalyticsRowAction::Update {
                target_version: normalize_extension_version(raw_rv).to_string(),
                can_open: true,
            };
        }

        return AnalyticsRowAction::Open {
            can_reinstall: account.signed_in && account.beta_approved && account.addon_available,
        };
    }

    if !account.signed_in {
        return if matches!(account.state, AccountAddonState::SigningIn) {
            AnalyticsRowAction::SigningIn
        } else {
            AnalyticsRowAction::SignInToInstall
        };
    }

    if !account.access_checked || matches!(account.state, AccountAddonState::Checking) {
        return AnalyticsRowAction::Checking;
    }

    if account.beta_approved {
        return if account.addon_available {
            AnalyticsRowAction::Install {
                target_version: display_remote_ver.unwrap_or("beta").to_string(),
            }
        } else {
            AnalyticsRowAction::Unavailable
        };
    }

    if matches!(account.state, AccountAddonState::Error { .. }) {
        return AnalyticsRowAction::RetryCheck;
    }

    AnalyticsRowAction::ApplyForBeta
}

fn ext_primary_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::proportional(12.5))
                .strong()
                .color(TEXT_WHITE),
        )
        .fill(INDIGO_SOLID)
        .stroke(Stroke::new(1.0_f32, INDIGO_BORDER))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(min_w, 28.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ext_secondary_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::proportional(12.0))
                .color(TEXT_SECONDARY),
        )
        .fill(BG_CELL)
        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(min_w, 28.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ext_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .font(FontId::proportional(10.5))
                .strong()
                .color(fg),
        )
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(4))
        .sense(Sense::hover()),
    )
}

fn paint_extension_app_icon(
    ui: &mut egui::Ui,
    logo_tex: Option<&TextureHandle>,
    fallback_icon: Option<WispIcon>,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
    let p = ui.painter();
    if let Some(tex) = logo_tex {
        p.image(
            tex.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        p.rect(
            rect,
            CornerRadius::same(6),
            BG_CELL,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
        let theme = active_theme(ui.ctx());
        let icon = fallback_icon.unwrap_or(WispIcon::Activity);
        paint_icon_centered(p, ui.ctx(), rect.center(), 15.0, icon, theme.icon_accent);
    }
}

#[cfg(test)]
mod extensions_tab_tests {
    use super::*;

    fn fake_analytics_ext(version: &str, compatible: bool) -> wisp_ipc::DiscoveredExtension {
        wisp_ipc::DiscoveredExtension {
            manifest_path: PathBuf::from(
                r"C:\Users\Test\AppData\Local\Wisp\extensions\wisp-analytics.json",
            ),
            manifest: wisp_ipc::ExtensionManifest {
                schema_version: 1,
                id: "wisp-analytics".to_string(),
                display_name: "Wisp Analytics".to_string(),
                version: version.to_string(),
                executable_path: PathBuf::from(
                    r"C:\Users\Test\AppData\Local\Wisp\addons\wisp-analytics\wisp-analytics.exe",
                ),
                default_args: Vec::new(),
                capabilities: vec![
                    "overlay".to_string(),
                    "clip-review".to_string(),
                    "analytics".to_string(),
                ],
                min_protocol: 1,
                max_protocol: Some(1),
            },
            protocol_compatible: compatible,
        }
    }

    #[test]
    fn installed_and_up_to_date_promotes_open_with_secondary_reinstall() {
        let ext = fake_analytics_ext("0.1.0-beta.2", true);
        let account = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some("v0.1.0-beta.2".to_string()),
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &account),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );
    }

    #[test]
    fn installed_with_newer_remote_version_promotes_update_and_keeps_open() {
        let ext = fake_analytics_ext("0.1.0-beta.2", true);
        let account = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some("0.1.0-beta.3".to_string()),
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &account),
            AnalyticsRowAction::Update {
                target_version: "0.1.0-beta.3".to_string(),
                can_open: true,
            }
        );

        let account_beta10 = AccountAddonSnapshot {
            addon_version: Some("0.1.0-beta.10".to_string()),
            ..account.clone()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &account_beta10),
            AnalyticsRowAction::Update {
                target_version: "0.1.0-beta.10".to_string(),
                can_open: true,
            }
        );

        let account_stable = AccountAddonSnapshot {
            addon_version: Some("0.1.0".to_string()),
            ..account
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &account_stable),
            AnalyticsRowAction::Update {
                target_version: "0.1.0".to_string(),
                can_open: true,
            }
        );
    }

    #[test]
    fn installed_newer_than_remote_does_not_prompt_downgrade_update() {
        let ext = fake_analytics_ext("0.1.0-beta.2", true);
        let older_remote = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some("0.1.0-beta.1".to_string()),
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &older_remote),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );

        let ext_beta10 = fake_analytics_ext("0.1.0-beta.10", true);
        let remote_beta2 = AccountAddonSnapshot {
            addon_version: Some("0.1.0-beta.2".to_string()),
            ..older_remote.clone()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext_beta10), &remote_beta2),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );

        let ext_stable = fake_analytics_ext("0.1.0", true);
        let remote_pre = AccountAddonSnapshot {
            addon_version: Some("0.1.0-beta.9".to_string()),
            ..older_remote.clone()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext_stable), &remote_pre),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );

        let remote_invalid = AccountAddonSnapshot {
            addon_version: Some("not-a-semver".to_string()),
            ..older_remote
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &remote_invalid),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );
    }

    #[test]
    fn strict_semver_rejects_malformed_versions_and_handles_huge_numeric_prereleases() {
        let base_ext = fake_analytics_ext("1.0.0", true);
        let mk_account = |ver: &str| AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some(ver.to_string()),
            ..AccountAddonSnapshot::default()
        };

        // Malformed SemVer 2.0.0 strings must fail closed (never offer Update).
        for bad in [
            "1.0.01",
            "01.0.0",
            "1.0.1-01",
            "1.0.1-rc_1",
            "1.0.1+build..1",
            "1.0.1+",
            "1.0.1+bad_meta",
            "+1.0.1",
            "vv1.0.1",
        ] {
            assert_eq!(
                classify_analytics_row_action(Some(&base_ext), &mk_account(bad)),
                AnalyticsRowAction::Open {
                    can_reinstall: true
                },
                "malformed remote version {bad:?} must fail closed"
            );
        }

        // Valid build metadata is accepted and ignored in precedence.
        assert!(!is_newer_extension_version(
            "1.0.0+build.1",
            "1.0.0+build.2"
        ));
        assert!(is_newer_extension_version("1.0.0+build.1", "1.0.1+build.2"));

        // Numeric prerelease identifiers exceeding u64 must compare numerically without overflow.
        let huge_installed = fake_analytics_ext("1.0.0-100000000000000000000", true);
        assert_eq!(
            classify_analytics_row_action(
                Some(&huge_installed),
                &mk_account("1.0.0-99999999999999999999")
            ),
            AnalyticsRowAction::Open {
                can_reinstall: true
            }
        );
        let smaller_huge_installed = fake_analytics_ext("1.0.0-99999999999999999999", true);
        assert_eq!(
            classify_analytics_row_action(
                Some(&smaller_huge_installed),
                &mk_account("1.0.0-100000000000000000000")
            ),
            AnalyticsRowAction::Update {
                target_version: "1.0.0-100000000000000000000".to_string(),
                can_open: true,
            }
        );
    }

    #[test]
    fn installed_and_signed_out_stays_openable_offline() {
        let ext = fake_analytics_ext("0.1.0-beta.2", true);
        let account = AccountAddonSnapshot::default();
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &account),
            AnalyticsRowAction::Open {
                can_reinstall: false
            }
        );
    }

    #[test]
    fn installed_incompatible_offers_update_when_available_or_sign_in_when_signed_out() {
        let ext = fake_analytics_ext("0.1.0-beta.1", false);
        let signed_out = AccountAddonSnapshot::default();
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &signed_out),
            AnalyticsRowAction::SignInToUpdate
        );

        let approved = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some("0.1.0-beta.2".to_string()),
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(Some(&ext), &approved),
            AnalyticsRowAction::Update {
                target_version: "0.1.0-beta.2".to_string(),
                can_open: false,
            }
        );
    }

    #[test]
    fn not_installed_states_map_cleanly_without_false_apply_on_error() {
        let signed_out = AccountAddonSnapshot::default();
        assert_eq!(
            classify_analytics_row_action(None, &signed_out),
            AnalyticsRowAction::SignInToInstall
        );

        let checking = AccountAddonSnapshot {
            signed_in: true,
            access_checked: false,
            state: AccountAddonState::Checking,
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(None, &checking),
            AnalyticsRowAction::Checking
        );

        let approved = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: true,
            addon_available: true,
            addon_version: Some("0.1.0-beta.2".to_string()),
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(None, &approved),
            AnalyticsRowAction::Install {
                target_version: "0.1.0-beta.2".to_string()
            }
        );

        let check_err = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: false,
            state: AccountAddonState::Error {
                message: "timeout".to_string(),
            },
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(None, &check_err),
            AnalyticsRowAction::RetryCheck
        );

        let not_approved = AccountAddonSnapshot {
            signed_in: true,
            access_checked: true,
            beta_approved: false,
            state: AccountAddonState::SignedIn,
            ..AccountAddonSnapshot::default()
        };
        assert_eq!(
            classify_analytics_row_action(None, &not_approved),
            AnalyticsRowAction::ApplyForBeta
        );
    }

    #[test]
    fn capability_labels_are_human_readable_and_deduplicated() {
        let formatted = format_extension_capabilities(&[
            "overlay".into(),
            "clip-review".into(),
            "analytics".into(),
            "match-review".into(),
        ]);
        assert_eq!(formatted, "Live overlay, Clip review, Match analytics");
    }
}
