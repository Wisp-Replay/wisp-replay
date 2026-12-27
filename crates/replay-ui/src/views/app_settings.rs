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
            let (clip_cnt, total_bytes, fav_cnt) =
                compute_clips_folder_usage(&clips_dir, &self.library_meta);
            let total_gb = total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let preview = preview_storage_retention(
                &clips_dir,
                &self.library_meta,
                self.draft.retention_max_gb,
                self.draft.retention_max_days,
                SystemTime::now(),
            );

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
                        let rep = run_storage_retention(
                            &clips_dir,
                            &mut self.library_meta,
                            self.draft.retention_max_gb,
                            self.draft.retention_max_days,
                            SystemTime::now(),
                        );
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

            obs_divider(ui);

            split_setting_row(
                ui,
                160.0,
                |ui| {
                    field_label(ui, "TELEMETRY RAIL AUTO-HIDE");
                    ui.label(
                        RichText::new(
                            "Automatically hides the 268 px Right Telemetry Rail on Match Analytics & Theater Mode for +35% canvas width. Toggle anytime from the titlebar live chip.",
                        )
                        .font(FontId::proportional(11.5))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    status_pill(ui, "AUTO · +268 PX", EMERALD_BG, EMERALD_BORDER, EMERALD);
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
        let just_installed = matches!(account.state, AccountAddonState::Installed { .. });
        self.refresh_extensions_if_stale(just_installed);
        let discovered = self.cached_extensions.clone();

        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                190.0,
                |ui| {
                    mono_label(ui, "COMPANION EXTENSIONS (wisp-ipc v1)");
                    ui.label(
                        RichText::new(
                            "Optional out-of-process companions register JSON manifests in %LOCALAPPDATA%\\Wisp\\extensions and talk to Wisp over loopback JSON IPC.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        if sharp_button(ui, "REFRESH", false, vec2(74.0, 26.0)).clicked() {
                            self.refresh_extensions_if_stale(true);
                        }
                        if sharp_button(ui, "OPEN FOLDER", false, vec2(104.0, 26.0)).clicked() {
                            let _ = fs::create_dir_all(&ext_dir);
                            (self.callbacks.on_shell_open)(&ext_dir);
                        }
                    });
                },
            );
            obs_divider(ui);
            if discovered.is_empty() {
                ui.label(
                    RichText::new(
                        "No companion extensions installed. Wisp Replay runs standalone with no account or external services required.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_SECONDARY),
                );
            } else {
                for ext in &discovered {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&ext.manifest.display_name)
                                .font(FontId::proportional(12.5))
                                .strong()
                                .color(TEXT_WHITE),
                        );
                        status_pill(
                            ui,
                            &format!("v{}", ext.manifest.version),
                            BG_CELL,
                            BORDER_GRID,
                            TEXT_SECONDARY,
                        );
                        if ext.protocol_compatible {
                            status_pill(ui, "COMPATIBLE", EMERALD_BG, EMERALD_BORDER, EMERALD);
                        } else {
                            status_pill(ui, "UPDATE REQUIRED", AMBER_BG, AMBER_BORDER, AMBER);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ext.protocol_compatible
                                && sharp_button(ui, "OPEN", true, vec2(68.0, 24.0)).clicked()
                            {
                                (self.callbacks.on_launch_companion)(
                                    ext.manifest.id.clone(),
                                    wisp_ipc::CompanionAction::OpenReview,
                                    None,
                                    None,
                                );
                            }
                        });
                    });
                    if !ext.manifest.capabilities.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "Capabilities: {}",
                                ext.manifest.capabilities.join(", ")
                            ))
                            .font(FontId::monospace(9.5))
                            .color(TEXT_LABEL),
                        );
                    }
                    ui.add_space(6.0);
                }
            }
        });

        ui.add_space(12.0);

        // ── Opt-In Wisp Account & Closed Beta Companion Add-On Installer ────────────
        let installed_analytics_ver = discovered
            .iter()
            .find(|e| e.manifest.id == "wisp-analytics")
            .map(|e| e.manifest.version.clone());

        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                210.0,
                |ui| {
                    mono_label(ui, "WISP ACCOUNT & CLOSED BETA ADD-ONS (OPTIONAL)");
                    ui.label(
                        RichText::new(
                            "Zero network traffic while signed out. Sign in with your Wisp account to install optional closed-beta companions if your account is approved.",
                        )
                        .font(FontId::proportional(11.5))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| match &account.state {
                        AccountAddonState::SigningIn => {
                            if sharp_button(ui, "CANCEL", false, vec2(78.0, 26.0)).clicked() {
                                (self.callbacks.on_account_cancel_sign_in)();
                            }
                        }
                        _ if account.signed_in => {
                            ui.add_enabled_ui(!account.is_busy(), |ui| {
                                if sharp_button(ui, "REFRESH", false, vec2(84.0, 26.0)).clicked() {
                                    (self.callbacks.on_account_refresh)();
                                }
                                if sharp_button(ui, "SIGN OUT", false, vec2(82.0, 26.0)).clicked() {
                                    (self.callbacks.on_account_sign_out)();
                                }
                            });
                        }
                        _ => {
                            if primary_mini_button(ui, "SIGN IN WITH WISP", vec2(150.0, 28.0))
                                .clicked()
                            {
                                (self.callbacks.on_account_sign_in)();
                            }
                        }
                    });
                },
            );

            obs_divider(ui);

            if !account.signed_in {
                match &account.state {
                    AccountAddonState::SigningIn => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Waiting for sign-in in your default browser...")
                                    .font(FontId::proportional(12.0))
                                    .color(TEXT_WHITE),
                            );
                        });
                    }
                    AccountAddonState::Error { message } => {
                        ui.label(
                            RichText::new(message)
                                .font(FontId::proportional(11.5))
                                .color(AMBER),
                        );
                    }
                    _ => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(
                                    "Need Closed Beta access for Wisp Analytics (VALORANT MALD, Aim Trace & Replay Overlay)?",
                                )
                                .font(FontId::proportional(11.5))
                                .color(TEXT_SECONDARY),
                            );
                            if sharp_button(ui, "APPLY ON WISPREPLAY.COM ↗", false, vec2(190.0, 24.0))
                                .clicked()
                            {
                                (self.callbacks.on_open_url)(&account.beta_portal_url);
                            }
                        });
                    }
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    let ident = account
                        .email
                        .as_deref()
                        .or(account.display_name.as_deref())
                        .unwrap_or("Signed-in Wisp account");
                    ui.label(
                        RichText::new(ident)
                            .font(FontId::proportional(12.5))
                            .strong()
                            .color(TEXT_WHITE),
                    );
                    let checking_initial = !account.access_checked
                        || matches!(account.state, AccountAddonState::Checking);
                    if checking_initial {
                        status_pill(ui, "CHECKING ACCESS", BG_CELL, BORDER_GRID, TEXT_SECONDARY);
                    } else if account.beta_approved {
                        status_pill(
                            ui,
                            "CLOSED BETA APPROVED",
                            EMERALD_BG,
                            EMERALD_BORDER,
                            EMERALD,
                        );
                    } else if matches!(account.state, AccountAddonState::Error { .. }) {
                        status_pill(ui, "CHECK FAILED", AMBER_BG, AMBER_BORDER, AMBER);
                    } else {
                        let st_lbl = match account.application_status.as_deref() {
                            Some("pending") => "APPLICATION PENDING",
                            Some("rejected") => "NOT APPROVED",
                            _ => "NO CLOSED BETA ACCESS",
                        };
                        status_pill(ui, st_lbl, AMBER_BG, AMBER_BORDER, AMBER);
                    }
                });

                ui.add_space(8.0);

                match &account.state {
                    _ if !account.access_checked => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Checking account & Closed Beta access...")
                                    .font(FontId::proportional(11.5))
                                    .color(TEXT_SECONDARY),
                            );
                        });
                    }
                    AccountAddonState::Checking => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(
                                    account
                                        .status_message
                                        .as_deref()
                                        .unwrap_or("Checking account & Closed Beta access..."),
                                )
                                .font(FontId::proportional(11.5))
                                .color(TEXT_SECONDARY),
                            );
                        });
                    }
                    AccountAddonState::Downloading {
                        bytes_downloaded,
                        total_bytes,
                    } => {
                        let frac = total_bytes
                            .filter(|&t| t > 0)
                            .map(|t| (*bytes_downloaded as f32 / t as f32).clamp(0.0, 1.0))
                            .unwrap_or(0.0);
                        paint_update_progress_bar(ui, frac);
                        ui.add_space(4.0);
                        let lbl = match (account.download_progress_pct(), total_bytes) {
                            (Some(pct), Some(total)) => format!(
                                "Downloading Wisp Analytics add-on: {pct}% ({} / {})",
                                format_update_bytes(*bytes_downloaded),
                                format_update_bytes(*total),
                            ),
                            _ => format!(
                                "Downloading Wisp Analytics add-on ({})...",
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
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(
                                    account
                                        .status_message
                                        .as_deref()
                                        .unwrap_or("Verifying & installing Wisp Analytics..."),
                                )
                                .font(FontId::proportional(11.5))
                                .color(EMERALD),
                            );
                        });
                    }
                    _ => {
                        if let AccountAddonState::Error { ref message } = account.state {
                            ui.label(
                                RichText::new(message)
                                    .font(FontId::proportional(11.5))
                                    .color(AMBER),
                            );
                            ui.add_space(6.0);
                        } else if let Some(ref msg) = account.status_message {
                            ui.label(RichText::new(msg).font(FontId::proportional(11.5)).color(
                                if matches!(account.state, AccountAddonState::Installed { .. }) {
                                    EMERALD
                                } else {
                                    TEXT_SECONDARY
                                },
                            ));
                            ui.add_space(6.0);
                        }

                        if account.beta_approved && account.addon_available {
                            let target_ver = account.addon_version.as_deref().unwrap_or("beta");
                            let btn_label = match installed_analytics_ver.as_deref() {
                                Some(cur) if cur == target_ver => {
                                    format!("REINSTALL WISP ANALYTICS (v{target_ver})")
                                }
                                Some(cur) => {
                                    format!("UPDATE WISP ANALYTICS (v{cur} -> v{target_ver})")
                                }
                                None => format!("INSTALL WISP ANALYTICS (v{target_ver})"),
                            };
                            ui.horizontal(|ui| {
                                if primary_mini_button(ui, &btn_label, vec2(260.0, 28.0)).clicked()
                                    && let Err(err) = (self.callbacks.on_install_beta_addon)()
                                {
                                    self.show_error_toast("Install Failed", &err);
                                }
                                if installed_analytics_ver.is_some()
                                    && sharp_button(ui, "OPEN ANALYTICS", false, vec2(126.0, 28.0))
                                        .clicked()
                                {
                                    (self.callbacks.on_launch_companion)(
                                        "wisp-analytics".to_string(),
                                        wisp_ipc::CompanionAction::OpenReview,
                                        None,
                                        None,
                                    );
                                }
                            });
                        } else if !account.beta_approved
                            && !matches!(account.state, AccountAddonState::Error { .. })
                        {
                            ui.horizontal(|ui| {
                                if sharp_button(
                                    ui,
                                    "APPLY / REDEEM INVITE CODE ↗",
                                    true,
                                    vec2(214.0, 28.0),
                                )
                                .clicked()
                                {
                                    (self.callbacks.on_open_url)(&account.beta_portal_url);
                                }
                            });
                        }
                    }
                }
            }
        });
    }

    pub(crate) fn render_diagnostics_tab(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        status: &EngineStatus,
    ) {
        // ── One-Click Beta Tester Bundle Export ─────────────────────────────────────
        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                120.0,
                |ui| {
                    mono_label(ui, "BETA TESTER DIAGNOSTICS & CRASH LOGS");
                    ui.label(
                        RichText::new(
                            "Packages hardware info, versioned runtime-telemetry.json, sanitized config, wisp.log & crash.log into one privacy-filtered .zip.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.debug_logging);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("DEBUG", SegmentTone::Amber), ("INFO", SegmentTone::Indigo)],
                        56.0,
                        24.0,
                    ) {
                        self.draft.debug_logging = idx == 0;
                        self.commit_config_now(Some(if self.draft.debug_logging {
                            "Verbose DEBUG logging enabled (applied live)."
                        } else {
                            "Switched log level back to INFO."
                        }));
                    }
                },
            );

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("SCENARIO / RUN ID (OPTIONAL)")
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.diag_scenario_input)
                        .hint_text("e.g. SC-04_win11-26100_r1 (ASCII [A-Za-z0-9._-], max 64)")
                        .char_limit(replay_core::DIAG_SCENARIO_ID_MAX_LEN)
                        .desired_width(280.0),
                );
                if resp.changed() {
                    let trimmed = self.diag_scenario_input.trim();
                    if trimmed.is_empty()
                        || self.handle.set_diag_scenario_id(Some(trimmed)).is_err()
                    {
                        let _ = self.handle.set_diag_scenario_id(None);
                    }
                }
                if !self.diag_scenario_input.trim().is_empty()
                    && replay_core::sanitize_scenario_id(self.diag_scenario_input.trim()).is_none()
                {
                    ui.label(
                        RichText::new(
                            "Invalid ID (ignored; use [A-Za-z0-9._-], no paths/emails/tokens)",
                        )
                        .font(FontId::monospace(9.5))
                        .color(AMBER),
                    );
                }
            });

            if !self.diag_log_loaded && !self.diag_log_job.is_busy() {
                self.trigger_refresh_log_tail(ctx);
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let export_lbl = if self.diag_export_job.is_busy() {
                    "EXPORTING DIAGNOSTICS..."
                } else {
                    "EXPORT DIAGNOSTICS (.ZIP)"
                };
                ui.add_enabled_ui(!self.diag_export_job.is_busy(), |ui| {
                    if primary_mini_button(ui, export_lbl, vec2(196.0, 30.0)).clicked() {
                        self.trigger_export_diagnostics(ctx);
                    }
                });
                let summary_lbl = if self.diag_summary_job.is_busy() {
                    "BUILDING..."
                } else {
                    "COPY SUMMARY"
                };
                ui.add_enabled_ui(!self.diag_summary_job.is_busy(), |ui| {
                    if sharp_button(ui, summary_lbl, false, vec2(114.0, 30.0)).clicked() {
                        self.trigger_copy_diagnostics_summary(ctx);
                    }
                });
                if sharp_button(ui, "OPEN LOG FILE", false, vec2(112.0, 30.0)).clicked() {
                    if self.callbacks.log_file_path.exists() {
                        (self.callbacks.on_shell_open)(&self.callbacks.log_file_path);
                    } else if let Some(dir) = self.callbacks.log_file_path.parent() {
                        let _ = fs::create_dir_all(dir);
                        (self.callbacks.on_shell_open)(dir);
                    }
                }
                if sharp_button(ui, "OPEN LOGS FOLDER", false, vec2(130.0, 30.0)).clicked()
                    && let Some(dir) = self.callbacks.log_file_path.parent()
                {
                    let _ = fs::create_dir_all(dir);
                    (self.callbacks.on_shell_open)(dir);
                }
            });

            if let Some(ref last_zip) = self.last_diag_export {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Last exported: {last_zip}"))
                        .font(FontId::monospace(10.0))
                        .color(EMERALD),
                );
            }

            obs_divider(ui);

            wide_spec_row(
                ui,
                "GPU",
                if status.gpu_name.is_empty() {
                    "—"
                } else {
                    &status.gpu_name
                },
                TEXT_WHITE,
            );
            wide_spec_row(
                ui,
                "ACTIVE ENCODER",
                if status.encoder_name.is_empty() {
                    "—"
                } else {
                    &status.encoder_name
                },
                TEXT_WHITE,
            );
            wide_spec_row(
                ui,
                "HW CODECS",
                &format!(
                    "H.264: {}  ·  HEVC: {}  ·  AV1: {}",
                    if status.available_codecs.h264 {
                        "Yes"
                    } else {
                        "No"
                    },
                    if status.available_codecs.hevc {
                        "Yes"
                    } else {
                        "No"
                    },
                    if status.available_codecs.av1 {
                        "Yes"
                    } else {
                        "No"
                    },
                ),
                EMERALD,
            );
            wide_spec_row(
                ui,
                "LOG FILE",
                &format!(
                    "%APPDATA%\\Wisp\\logs\\{}",
                    ui_display_path_basename(&self.callbacks.log_file_path)
                ),
                TEXT_SECONDARY,
            );
            if let Some(ref err) = status.last_error {
                wide_spec_row(ui, "LAST ERROR", &sanitize_ui_diagnostic_text(err), RED);
            }
        });

        ui.add_space(12.0);

        // ── Live Redacted Log Tail Viewer ───────────────────────────────────────────
        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                mono_label(ui, "RECENT LOG TAIL (REDACTED)");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let refresh_lbl = if self.diag_log_job.is_busy() {
                        "LOADING..."
                    } else {
                        "REFRESH LOGS"
                    };
                    ui.add_enabled_ui(!self.diag_log_job.is_busy(), |ui| {
                        if sharp_button(ui, refresh_lbl, false, vec2(106.0, 24.0)).clicked() {
                            self.trigger_refresh_log_tail(ctx);
                        }
                    });
                });
            });
            ui.add_space(8.0);
            Frame::NONE
                .fill(BG_OBSIDIAN)
                .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    egui::ScrollArea::both()
                        .id_salt("diag_log_scroll")
                        .max_height(260.0)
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
    }
}
