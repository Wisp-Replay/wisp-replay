//! Home dashboard tab and compact left-sidebar replay buffer dock.

use crate::*;

impl ControlApp {
    pub(crate) fn render_home_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let cfg = self.handle.config();
        let review_ext = self
            .find_compatible_extension_with_capability("analytics")
            .or_else(|| self.find_compatible_extension_with_capability("clip-review"))
            .map(|e| (e.manifest.id.clone(), e.manifest.display_name.clone()));
        let hero_action_reserve = if review_ext.is_some() { 184.0 } else { 0.0 };
        // ── 1. Architectural Hero Replay Buffer + Hairline-Split Stat Grid (Ref 1) ──
        let hero_w = ui.available_width();
        let hero_inner_w = (hero_w - 2.0).max(120.0);
        let fill_frac = if status.target_lookback_secs > 0 {
            (status.buffered_secs as f32 / f32::from(status.target_lookback_secs)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (chip_lbl, chip_fg, chip_bg) = architectural_status_chip(status);
        let tick_tone = architectural_tick_tone(status);

        let hero_frame = Frame::NONE
            .fill(BG_OBSIDIAN)
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(hero_inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Top band: Buffer clock, live status chip, capture summary, optional companion launch, tick bar
                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 14))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let inner_w = ui.available_width();

                        let header_h = 54.0;
                        let (hdr_rect, _) =
                            ui.allocate_exact_size(vec2(inner_w, header_h), Sense::hover());

                        // Left side: muted label + bold tabular clock
                        if ui.is_rect_visible(hdr_rect) {
                            let p = ui.painter();
                            p.text(
                                pos2(hdr_rect.left(), hdr_rect.top()),
                                egui::Align2::LEFT_TOP,
                                "Replay buffer",
                                FontId::monospace(10.0),
                                TEXT_LABEL,
                            );

                            let cur_str = format_mm_ss(status.buffered_secs as u16);
                            let cur_color = match &status.state {
                                EngineState::Running if status.replay_buffering => TEXT_WHITE,
                                _ => TEXT_SECONDARY,
                            };
                            let cur_galley =
                                p.layout_no_wrap(cur_str, FontId::monospace(26.0), cur_color);
                            let cur_size = cur_galley.size();
                            let clock_top = hdr_rect.top() + 18.0;
                            p.galley(pos2(hdr_rect.left(), clock_top), cur_galley, cur_color);
                            p.text(
                                pos2(
                                    hdr_rect.left() + cur_size.x + 6.0,
                                    clock_top + cur_size.y - 3.0,
                                ),
                                egui::Align2::LEFT_BOTTOM,
                                format!("/ {}", format_mm_ss(status.target_lookback_secs)),
                                FontId::monospace(12.0),
                                TEXT_LABEL,
                            );

                            // Right side: soft borderless status chip + capture & size readout
                            let right_meta_x = if hero_action_reserve > 0.0 {
                                hdr_rect.right() - hero_action_reserve
                            } else {
                                hdr_rect.right()
                            };
                            let cap_label = if status.resolution.0 > 0 {
                                format!(
                                    "{}x{} at {} fps",
                                    status.resolution.0, status.resolution.1, status.target_fps
                                )
                            } else {
                                format!("{} fps", status.target_fps)
                            };
                            let cap_galley =
                                p.layout_no_wrap(cap_label, FontId::monospace(10.0), TEXT_LABEL);
                            let cap_w = cap_galley.size().x;
                            let cap_left = (right_meta_x - cap_w).max(hdr_rect.left() + 190.0);
                            p.galley(pos2(cap_left, hdr_rect.top() + 1.0), cap_galley, TEXT_LABEL);
                            paint_soft_status_chip(
                                p,
                                cap_left - 8.0,
                                hdr_rect.top() + 7.5,
                                chip_lbl,
                                chip_fg,
                                chip_bg,
                            );

                            let right_val = match &status.state {
                                EngineState::Error(e) => {
                                    truncate_label(&sanitize_ui_diagnostic_text(e), 28)
                                }
                                EngineState::WaitingForTarget(target) => {
                                    truncate_label(&format!("Waiting for {target}"), 28)
                                }
                                _ => format!("{:.1} MB", status.buffer_mb),
                            };
                            let right_val_col = if matches!(
                                status.state,
                                EngineState::Error(_) | EngineState::WaitingForTarget(_)
                            ) {
                                AMBER
                            } else {
                                TEXT_WHITE
                            };
                            p.text(
                                pos2(right_meta_x, clock_top + cur_size.y - 3.0),
                                egui::Align2::RIGHT_BOTTOM,
                                right_val,
                                FontId::monospace(14.5),
                                right_val_col,
                            );
                        }

                        // Optional companion launcher (only when a companion is installed; no redundant Settings CTA)
                        if let Some((ref ext_id, ref display_name)) = review_ext {
                            let btn_rect = Rect::from_min_max(
                                pos2(hdr_rect.right() - 170.0, hdr_rect.top() + 13.0),
                                pos2(hdr_rect.right(), hdr_rect.top() + 41.0),
                            );
                            ui.scope_builder(
                                egui::UiBuilder::new()
                                    .max_rect(btn_rect)
                                    .layout(Layout::right_to_left(Align::Center)),
                                |ui| {
                                    let lbl = format!("Open {display_name}");
                                    if paint_compact_action_button(ui, WispIcon::ExternalLink, &lbl)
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
                                },
                            );
                        }

                        if let EngineState::WaitingForTarget(ref target) = status.state {
                            ui.add_space(10.0);
                            let mut switch_to_primary = false;
                            Frame::NONE
                                .fill(AMBER_BG)
                                .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                                .corner_radius(CornerRadius::ZERO)
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    split_setting_row(
                                        ui,
                                        176.0,
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Capture is set to {target}. Open that app to auto-attach, or switch back to Main monitor."
                                                ))
                                                .font(FontId::monospace(10.0))
                                                .color(AMBER),
                                            );
                                        },
                                        |ui| {
                                            if obsidian_toolbar_button(
                                                ui,
                                                Some(WispIcon::Monitor),
                                                "Switch to Main monitor",
                                                false,
                                                24.0,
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

                        ui.add_space(12.0);
                        let ticks = ((inner_w / 10.0).round() as usize).clamp(36, 84);
                        let (bar_rect, _) =
                            ui.allocate_exact_size(vec2(inner_w, 10.0), Sense::hover());
                        if ui.is_rect_visible(bar_rect) {
                            paint_architectural_tick_bar(
                                ui.painter(),
                                bar_rect,
                                fill_frac,
                                ticks,
                                tick_tone,
                            );
                        }
                    });

                // Flush 1px horizontal hairline separating Hero from 4-column stat grid
                paint_horizontal_hairline(ui, hero_inner_w);

                // Middle band: 4-column hairline-divided stat grid with signature horizon bars
                let grid_h = 88.0;
                let (grid_rect, _) =
                    ui.allocate_exact_size(vec2(hero_inner_w, grid_h), Sense::hover());
                if ui.is_rect_visible(grid_rect) {
                    let p = ui.painter();
                    let col_w = grid_rect.width() / 4.0;
                    let cpu_accent = if status.cpu_pct >= 15.0 {
                        AMBER
                    } else {
                        INDIGO_BORDER
                    };
                    let cells = [
                        (
                            "CPU",
                            format!("{:.1}%", status.cpu_pct),
                            (status.cpu_pct as f32 / 10.0).clamp(0.0, 1.0),
                            cpu_accent,
                        ),
                        (
                            "APP RAM",
                            format!("{:.0} MB", status.ram_mb),
                            (status.ram_mb as f32 / 300.0).clamp(0.0, 1.0),
                            INDIGO_BORDER,
                        ),
                        (
                            "RING RAM / DISK",
                            format!(
                                "{:.0}M / {:.0}M",
                                status.buffer_ram_mb, status.buffer_disk_mb
                            ),
                            (status.buffer_mb as f32 / status.buffer_cap_mb.max(1.0) as f32)
                                .clamp(0.0, 1.0),
                            INDIGO_BORDER,
                        ),
                        (
                            "BITRATE",
                            format!("{:.1} Mbps", status.effective_bitrate_mbps),
                            (status.effective_bitrate_mbps as f32 / 50.0).clamp(0.0, 1.0),
                            INDIGO_BORDER,
                        ),
                    ];
                    for (idx, (label, val, frac, accent)) in cells.iter().enumerate() {
                        let x0 = grid_rect.left() + col_w * (idx as f32);
                        let x1 = x0 + col_w;
                        if idx > 0 {
                            p.line_segment(
                                [pos2(x0, grid_rect.top()), pos2(x0, grid_rect.bottom())],
                                Stroke::new(1.0_f32, BORDER_GRID),
                            );
                        }
                        let pad_x = 16.0;
                        p.text(
                            pos2(x0 + pad_x, grid_rect.top() + 12.0),
                            egui::Align2::LEFT_TOP,
                            *label,
                            FontId::monospace(9.5),
                            TEXT_LABEL,
                        );
                        p.text(
                            pos2(x0 + pad_x, grid_rect.top() + 28.0),
                            egui::Align2::LEFT_TOP,
                            val,
                            FontId::monospace(16.0),
                            if idx == 0 && status.cpu_pct >= 15.0 {
                                AMBER
                            } else {
                                TEXT_WHITE
                            },
                        );
                        let slot = Rect::from_min_max(
                            pos2(x0 + pad_x, grid_rect.bottom() - 25.0),
                            pos2(x1 - pad_x, grid_rect.bottom() - 11.0),
                        );
                        paint_horizon_bar(p, slot, *frac, *accent, 4.5);
                    }
                }

                // Flush 1px horizontal hairline + compact pipeline footer strip (Ref 1 bottom bar)
                paint_horizontal_hairline(ui, hero_inner_w);
                let footer_h = 30.0;
                let (foot_rect, _) =
                    ui.allocate_exact_size(vec2(hero_inner_w, footer_h), Sense::hover());
                if ui.is_rect_visible(foot_rect) {
                    let p = ui.painter();
                    let enc_short = format_encoder_label(status);
                    p.text(
                        pos2(foot_rect.left() + 16.0, foot_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        format!("{enc_short}   {}", status.buffer_storage.label()),
                        FontId::monospace(10.0),
                        TEXT_LABEL,
                    );
                    let drop_txt = if status.dropped_frames == 0 {
                        "0 dropped frames".to_string()
                    } else {
                        format!("{} dropped frames", status.dropped_frames)
                    };
                    p.text(
                        pos2(foot_rect.right() - 16.0, foot_rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        drop_txt,
                        FontId::monospace(10.0),
                        if status.dropped_frames == 0 {
                            TEXT_LABEL
                        } else {
                            AMBER
                        },
                    );
                }
            });
        paint_card_outline(ui, hero_frame.response.rect);

        ui.add_space(14.0);

        // ── 2. Dot-Grid Clip Activity Heatmap & Size Distribution (Ref 2) ───────────
        self.render_home_clip_telemetry_strip(ui);

        ui.add_space(14.0);

        // ── 3. Compact 4-Column Hardware Strip (zero redundant action buttons) ───────
        let card_w = ui.available_width();
        let card_inner_w = (card_w - 2.0).max(120.0);
        let theme = active_theme(ui.ctx());
        let hw_frame = Frame::NONE
            .fill(BG_OBSIDIAN)
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(card_inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // Single 52 px architectural hairline-split hardware strip (zero truncation)
                let hw_h = 52.0;
                let (hw_rect, _) = ui.allocate_exact_size(vec2(card_inner_w, hw_h), Sense::hover());
                let widths = [
                    card_inner_w * 0.37,
                    card_inner_w * 0.27,
                    card_inner_w * 0.19,
                    card_inner_w
                        - (card_inner_w * 0.37 + card_inner_w * 0.27 + card_inner_w * 0.19),
                ];
                let mut cell_rects = [Rect::NOTHING; 4];
                let mut cx = hw_rect.left();
                for (i, w_i) in widths.iter().enumerate() {
                    cell_rects[i] = Rect::from_min_max(
                        pos2(cx, hw_rect.top()),
                        pos2(cx + *w_i, hw_rect.bottom()),
                    );
                    cx += *w_i;
                }

                // Vertical 1px hairlines between cells
                if ui.is_rect_visible(hw_rect) {
                    let p = ui.painter();
                    for rect in &cell_rects[1..] {
                        p.line_segment(
                            [
                                pos2(rect.left(), hw_rect.top()),
                                pos2(rect.left(), hw_rect.bottom()),
                            ],
                            Stroke::new(1.0_f32, BORDER_GRID),
                        );
                    }
                }

                // Cell 0: GPU
                let gpu_full = if status.gpu_name.is_empty() {
                    "Detecting..."
                } else {
                    status.gpu_name.as_str()
                };
                let r0 = ui.interact(cell_rects[0], ui.id().with("hw_cell_gpu"), Sense::hover());
                if ui.is_rect_visible(cell_rects[0]) {
                    let p = ui.painter();
                    paint_hw_cell_header(
                        p,
                        ui.ctx(),
                        cell_rects[0],
                        WispIcon::Zap,
                        theme.icon_accent,
                        "GPU",
                    );
                    let max_val_w = (cell_rects[0].width() - 28.0).max(60.0);
                    let gpu_fit = fit_mono_text(p, gpu_full, 11.5, max_val_w);
                    p.text(
                        pos2(cell_rects[0].left() + 14.0, cell_rects[0].top() + 28.0),
                        egui::Align2::LEFT_TOP,
                        gpu_fit,
                        FontId::monospace(11.5),
                        TEXT_WHITE,
                    );
                }
                r0.on_hover_text(format!("Graphics adapter\n{gpu_full}"));

                // Cell 1: Hardware codecs (H.264 / HEVC / AV1 inline with status dots)
                let r1 = ui.interact(
                    cell_rects[1],
                    ui.id().with("hw_cell_codecs"),
                    Sense::hover(),
                );
                if ui.is_rect_visible(cell_rects[1]) {
                    let p = ui.painter();
                    paint_hw_cell_header(
                        p,
                        ui.ctx(),
                        cell_rects[1],
                        WispIcon::Video,
                        theme.icon_success,
                        "HW codecs",
                    );
                    let mut x = cell_rects[1].left() + 14.0;
                    let cy = cell_rects[1].top() + 34.5;
                    for (name, ready) in [
                        ("H.264", status.available_codecs.h264),
                        ("HEVC", status.available_codecs.hevc),
                        ("AV1", status.available_codecs.av1),
                    ] {
                        let dot_col = if ready {
                            EMERALD
                        } else {
                            Color32::from_rgb(68, 68, 86)
                        };
                        let txt_col = if ready { TEXT_WHITE } else { TEXT_LABEL };
                        p.circle_filled(pos2(x + 2.5, cy), 2.3, dot_col);
                        x += 8.0;
                        let g =
                            p.layout_no_wrap(name.to_string(), FontId::monospace(11.0), txt_col);
                        let gw = g.size().x;
                        p.galley(pos2(x, cy - g.size().y * 0.5), g, txt_col);
                        x += gw + 10.0;
                    }
                }
                r1.on_hover_text(format!(
                    "Hardware encoders\nH.264: {}\nHEVC: {}\nAV1: {}",
                    if status.available_codecs.h264 {
                        "Ready"
                    } else {
                        "Unavailable"
                    },
                    if status.available_codecs.hevc {
                        "Ready"
                    } else {
                        "Unavailable"
                    },
                    if status.available_codecs.av1 {
                        "Ready"
                    } else {
                        "Unavailable"
                    },
                ));

                // Cell 2: Preset (clickable → Settings -> Quality)
                let preset = cfg.replay.detect_preset();
                let r2 = ui
                    .interact(
                        cell_rects[2],
                        ui.id().with("hw_cell_preset"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if ui.is_rect_visible(cell_rects[2]) {
                    let p = ui.painter();
                    if r2.hovered() {
                        p.rect_filled(
                            cell_rects[2].shrink2(vec2(1.0, 0.0)),
                            CornerRadius::ZERO,
                            Color32::from_rgb(15, 15, 22),
                        );
                    }
                    paint_hw_cell_header(
                        p,
                        ui.ctx(),
                        cell_rects[2],
                        WispIcon::Sliders,
                        theme.icon_muted,
                        "Preset",
                    );
                    let max_val_w = (cell_rects[2].width() - 28.0).max(50.0);
                    let preset_fit = fit_mono_text(p, preset.label(), 11.5, max_val_w);
                    p.text(
                        pos2(cell_rects[2].left() + 14.0, cell_rects[2].top() + 28.0),
                        egui::Align2::LEFT_TOP,
                        preset_fit,
                        FontId::monospace(11.5),
                        TEXT_WHITE,
                    );
                }
                if r2
                    .on_hover_text(format!(
                        "{}\n{}\nClick to open Quality settings",
                        preset.label(),
                        preset.subtitle(),
                    ))
                    .clicked()
                {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Quality;
                }

                // Cell 3: Smart bitrate (clickable → Settings -> Quality)
                let sb_enabled = cfg.replay.smart_bitrate;
                let sb_label = if sb_enabled {
                    cfg.replay.smart_bitrate_quality.label()
                } else {
                    "Off (CBR)"
                };
                let r3 = ui
                    .interact(
                        cell_rects[3],
                        ui.id().with("hw_cell_smart_bitrate"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if ui.is_rect_visible(cell_rects[3]) {
                    let p = ui.painter();
                    if r3.hovered() {
                        p.rect_filled(
                            cell_rects[3].shrink2(vec2(1.0, 0.0)),
                            CornerRadius::ZERO,
                            Color32::from_rgb(15, 15, 22),
                        );
                    }
                    paint_hw_cell_header(
                        p,
                        ui.ctx(),
                        cell_rects[3],
                        WispIcon::Activity,
                        if sb_enabled {
                            theme.icon_success
                        } else {
                            theme.icon_muted
                        },
                        "Smart bitrate",
                    );
                    p.text(
                        pos2(cell_rects[3].left() + 14.0, cell_rects[3].top() + 28.0),
                        egui::Align2::LEFT_TOP,
                        sb_label,
                        FontId::monospace(11.5),
                        if sb_enabled { EMERALD } else { TEXT_SECONDARY },
                    );
                }
                if r3
                    .on_hover_text("Adaptive quality bitrate\nClick to open Quality settings")
                    .clicked()
                {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Quality;
                }
            });
        paint_card_outline(ui, hw_frame.response.rect);

        ui.add_space(12.0);

        // ── 4. Recent Clips Strip (matching matte obsidian architectural frame) ─────
        let recent_w = ui.available_width();
        let recent_inner_w = (recent_w - 2.0).max(120.0);
        let recent_frame = Frame::NONE
            .fill(BG_OBSIDIAN)
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(recent_inner_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                Frame::NONE
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        let inner_w = ui.available_width();
                        let (hdr_rect, _) =
                            ui.allocate_exact_size(vec2(inner_w, 18.0), Sense::hover());
                        if ui.is_rect_visible(hdr_rect) {
                            ui.painter().text(
                                pos2(hdr_rect.left(), hdr_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                format!("Recent clips ({})", self.clips.len()),
                                FontId::monospace(10.0),
                                TEXT_LABEL,
                            );
                        }
                        if self.clips.len() > 4 {
                            let link_rect = Rect::from_min_max(
                                pos2(hdr_rect.right() - 78.0, hdr_rect.top()),
                                hdr_rect.right_bottom(),
                            );
                            let link_resp = ui
                                .interact(
                                    link_rect,
                                    ui.id().with("home_recent_view_all"),
                                    Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if ui.is_rect_visible(link_rect) {
                                let p = ui.painter();
                                let hovered = link_resp.hovered();
                                let col = if hovered { TEXT_WHITE } else { TEXT_SECONDARY };
                                let cy = link_rect.center().y;
                                paint_icon_centered(
                                    p,
                                    ui.ctx(),
                                    pos2(link_rect.right() - 6.0, cy),
                                    11.0,
                                    WispIcon::ChevronRight,
                                    IconFill::solid(col),
                                );
                                p.text(
                                    pos2(link_rect.right() - 15.0, cy),
                                    egui::Align2::RIGHT_CENTER,
                                    "View all",
                                    FontId::proportional(11.5),
                                    col,
                                );
                            }
                            if link_resp.clicked() {
                                self.main_tab = MainTab::Library;
                                self.media_sub_tab = MediaSubTab::Clips;
                                self.refresh_clips();
                            }
                        }
                    });

                paint_horizontal_hairline(ui, recent_inner_w);

                if self.clips.is_empty() {
                    Frame::NONE
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            let empty_hint =
                                match (cfg.short_clip_hotkey.trim(), cfg.save_hotkey.trim()) {
                                    ("", "") => {
                                        "No clips saved yet. Click SHORT or LONG in the top bar to save a replay."
                                            .to_string()
                                    }
                                    (short, "") => format!(
                                        "No clips saved yet. Press {short} (Short) or click LONG to save a replay."
                                    ),
                                    ("", long) => format!(
                                        "No clips saved yet. Press {long} (Long) or click SHORT to save a replay."
                                    ),
                                    (short, long) => format!(
                                        "No clips saved yet. Press {short} (Short) or {long} (Long) to save a replay."
                                    ),
                                };
                            ui.label(
                                RichText::new(empty_hint)
                                    .font(FontId::monospace(10.5))
                                    .color(TEXT_LABEL),
                            );
                        });
                } else {
                    let recent: Vec<ClipEntry> = self.clips.iter().take(4).cloned().collect();
                    for (idx, clip) in recent.into_iter().enumerate() {
                        if idx > 0 {
                            paint_horizontal_hairline(ui, recent_inner_w);
                        }
                        let (row_rect, row_resp) =
                            ui.allocate_exact_size(vec2(recent_inner_w, 32.0), Sense::click());
                        let row_resp = row_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if ui.is_rect_visible(row_rect) {
                            let p = ui.painter();
                            let hovered = row_resp.hovered();
                            if hovered {
                                p.rect_filled(
                                    row_rect,
                                    CornerRadius::ZERO,
                                    Color32::from_rgb(15, 15, 22),
                                );
                            }
                            let cy = row_rect.center().y;
                            let mut x = row_rect.left() + 14.0;
                            let clip_game = self
                                .library_meta
                                .clip_meta(&clip.name)
                                .and_then(|m| m.game.as_deref());
                            if let Some(game) = clip_game {
                                let icon_rect =
                                    Rect::from_center_size(pos2(x + 7.0, cy), vec2(14.0, 14.0));
                                paint_game_icon(p, ui.ctx(), icon_rect, game);
                            } else {
                                paint_icon_centered(
                                    p,
                                    ui.ctx(),
                                    pos2(x + 7.0, cy),
                                    12.0,
                                    WispIcon::Film,
                                    if hovered {
                                        theme.icon_default
                                    } else {
                                        theme.icon_muted
                                    },
                                );
                            }
                            x += 22.0;

                            let title = friendly_clip_title(&clip.name);
                            let tg =
                                p.layout_no_wrap(title, FontId::monospace(11.0), TEXT_WHITE);
                            let tw = tg.size().x;
                            p.galley(pos2(x, cy - tg.size().y * 0.5), tg, TEXT_WHITE);
                            x += tw + 10.0;

                            let size_str = format!("{:.1} MB", clip.size_mb);
                            let sg = p.layout_no_wrap(
                                size_str,
                                FontId::monospace(10.0),
                                TEXT_LABEL,
                            );
                            let sw = sg.size().x;
                            p.galley(pos2(x, cy - sg.size().y * 0.5), sg, TEXT_LABEL);
                            x += sw + 10.0;

                            if !clip.bookmarks.is_empty() {
                                paint_icon_centered(
                                    p,
                                    ui.ctx(),
                                    pos2(x + 5.5, cy),
                                    11.0,
                                    WispIcon::BookmarkFilled,
                                    theme.icon_warning,
                                );
                                p.text(
                                    pos2(x + 14.0, cy),
                                    egui::Align2::LEFT_CENTER,
                                    format!("{}", clip.bookmarks.len()),
                                    FontId::monospace(10.0),
                                    AMBER,
                                );
                            }

                            // Quiet pre-hover play cue on the right (no filled purple pill stack)
                            let cue_col = if hovered { TEXT_WHITE } else { TEXT_LABEL };
                            let cue_icon = if hovered {
                                IconFill::solid(TEXT_WHITE)
                            } else {
                                theme.icon_muted
                            };
                            p.text(
                                pos2(row_rect.right() - 14.0, cy),
                                egui::Align2::RIGHT_CENTER,
                                "Play",
                                FontId::proportional(11.5),
                                cue_col,
                            );
                            paint_icon_centered(
                                p,
                                ui.ctx(),
                                pos2(row_rect.right() - 45.0, cy),
                                11.0,
                                WispIcon::Play,
                                cue_icon,
                            );
                        }
                        if row_resp.on_hover_text("Play clip").clicked() {
                            (self.callbacks.on_shell_open)(&clip.path);
                        }
                    }
                }
            });
        paint_card_outline(ui, recent_frame.response.rect);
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

    pub(crate) fn ensure_home_telemetry_cache(&mut self, now: SystemTime) -> &CachedHomeTelemetry {
        let clips_meta_rev = self.library_meta_rev.get();
        let clips_len = self.clips.len();
        let unix_hour = system_time_unix_hour(now);
        let cache_hit = self.home_telemetry_cache.as_ref().is_some_and(|c| {
            c.clips_meta_rev == clips_meta_rev
                && c.clips_len == clips_len
                && c.unix_hour == unix_hour
        });
        if !cache_hit {
            let heatmap = compute_clip_activity_heatmap(&self.clips, now);
            let size_dist = compute_clip_size_distribution(&self.clips);
            self.home_telemetry_cache = Some(CachedHomeTelemetry {
                clips_meta_rev,
                clips_len,
                unix_hour,
                heatmap,
                size_dist,
            });
        }
        self.home_telemetry_cache
            .as_ref()
            .expect("home telemetry cache initialized")
    }

    fn render_home_clip_telemetry_strip(&mut self, ui: &mut egui::Ui) {
        let total_w = ui.available_width();
        let cached = self.ensure_home_telemetry_cache(SystemTime::now());
        let heatmap = &cached.heatmap;
        let dist = &cached.size_dist;

        Frame::NONE
            .fill(Color32::TRANSPARENT)
            .inner_margin(Margin::symmetric(2, 4))
            .show(ui, |ui| {
                if total_w >= 680.0 {
                    let gap = 24.0;
                    let col_w = ((total_w - gap) * 0.5).max(260.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.allocate_ui_with_layout(
                            vec2(col_w, 166.0),
                            Layout::top_down(Align::Min),
                            |ui| paint_clip_activity_heatmap_panel(ui, col_w, heatmap),
                        );
                        ui.allocate_ui_with_layout(
                            vec2(col_w, 166.0),
                            Layout::top_down(Align::Min),
                            |ui| paint_clip_size_distribution_panel(ui, col_w, dist),
                        );
                    });
                } else {
                    paint_clip_activity_heatmap_panel(ui, total_w, heatmap);
                    ui.add_space(16.0);
                    paint_clip_size_distribution_panel(ui, total_w, dist);
                }
            });
    }

    /// Compact architectural bottom-anchored replay buffer, hairline-split resource
    /// grid, and live audio micro-tick monitor inside the left sidebar above `Show overlay`.
    pub(crate) fn render_sidebar_buffer_dock(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let outer_w = ui.available_width();
        let w = (outer_w - 2.0).max(80.0);
        ui.set_max_width(outer_w);
        let (chip_lbl, chip_fg, chip_bg) = architectural_status_chip(status);
        let tick_tone = architectural_tick_tone(status);

        // Reserve a 1 px inner margin for the crisp 4-sided `StrokeKind::Inside` outline painted
        // afterward so the right border is never clipped by the sidebar panel clip rect.
        let card_frame = Frame::NONE
            .fill(BG_OBSIDIAN)
            .inner_margin(Margin::same(1))
            .show(ui, |ui| {
                ui.set_width(w);
                ui.spacing_mut().item_spacing.y = 0.0;

                // ── Optional Continuous Recording Band (only while actively recording) ──
                if status.is_recording {
                    let rec_mb = status.recording_bytes as f64 / (1024.0 * 1024.0);
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
                    if ui.is_rect_visible(rect) {
                        let p = ui.painter();
                        p.rect_filled(rect, CornerRadius::ZERO, CRIMSON_BG);
                        p.circle_filled(pos2(rect.left() + 10.0, rect.center().y), 2.5, RED);
                        let rec_label = if status.recording_starting {
                            "Starting rec"
                        } else {
                            "Recording"
                        };
                        p.text(
                            pos2(rect.left() + 18.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            rec_label,
                            FontId::monospace(9.5),
                            CRIMSON,
                        );
                        p.text(
                            pos2(rect.right() - 8.0, rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            format!("{rec_mb:.1} MB"),
                            FontId::monospace(9.5),
                            TEXT_WHITE,
                        );
                    }
                    resp.on_hover_text(format!(
                        "Continuous recording active ({}, {rec_mb:.1} MB written)\nStop recording from the top bar",
                        format_rec_elapsed(status.recording_elapsed_secs),
                    ));
                    paint_horizontal_hairline(ui, w);
                }

                // ── Band 1: Hero Replay Buffer (clickable → Settings -> Storage) ────────
                let (buf_rect, buf_resp) = ui.allocate_exact_size(vec2(w, 58.0), Sense::click());
                let buf_resp = buf_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                if ui.is_rect_visible(buf_rect) {
                    let p = ui.painter();
                    if buf_resp.hovered() {
                        p.rect_filled(buf_rect, CornerRadius::ZERO, Color32::from_rgb(15, 15, 22));
                    }

                    let left_x = buf_rect.left() + 8.0;
                    let right_x = buf_rect.right() - 8.0;
                    let top_y = buf_rect.top();

                    // Row 1: Muted label left + soft borderless status chip right
                    p.text(
                        pos2(left_x, top_y + 11.5),
                        egui::Align2::LEFT_CENTER,
                        "Replay buffer",
                        FontId::monospace(9.5),
                        TEXT_LABEL,
                    );
                    paint_soft_status_chip(p, right_x, top_y + 11.5, chip_lbl, chip_fg, chip_bg);

                    // Row 2: Bold tabular clock (`02:03 / 02:00`) + size (or dropped warning)
                    let cur_str = format_mm_ss(status.buffered_secs as u16);
                    let cur_color = match &status.state {
                        EngineState::Running if status.replay_buffering => TEXT_WHITE,
                        _ => TEXT_SECONDARY,
                    };
                    let cur_galley = p.layout_no_wrap(cur_str, FontId::monospace(15.0), cur_color);
                    let cur_size = cur_galley.size();
                    let row2_top = top_y + 22.0;
                    let row2_bottom = row2_top + cur_size.y;
                    p.galley(pos2(left_x, row2_top), cur_galley, cur_color);
                    p.text(
                        pos2(left_x + cur_size.x + 3.0, row2_bottom - 1.5),
                        egui::Align2::LEFT_BOTTOM,
                        format!("/ {}", format_mm_ss(status.target_lookback_secs)),
                        FontId::monospace(9.5),
                        TEXT_LABEL,
                    );

                    if status.dropped_frames > 0 {
                        p.text(
                            pos2(right_x, row2_bottom - 1.5),
                            egui::Align2::RIGHT_BOTTOM,
                            format!("{} drop", status.dropped_frames),
                            FontId::monospace(9.5),
                            AMBER,
                        );
                    } else {
                        p.text(
                            pos2(right_x, row2_bottom - 1.5),
                            egui::Align2::RIGHT_BOTTOM,
                            format!("{:.1} MB", status.buffer_mb),
                            FontId::monospace(9.5),
                            TEXT_WHITE,
                        );
                    }

                    // Row 3: Signature indigo-to-white vertical micro-tick meter bar
                    let fill_frac = if status.target_lookback_secs > 0 {
                        (status.buffered_secs as f32 / f32::from(status.target_lookback_secs))
                            .clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let bar_rect = Rect::from_min_max(
                        pos2(left_x, top_y + 44.0),
                        pos2(right_x, top_y + 52.0),
                    );
                    paint_architectural_tick_bar(p, bar_rect, fill_frac, 28, tick_tone);
                }
                if buf_resp
                    .on_hover_text(format_sidebar_pipeline_tooltip(status))
                    .clicked()
                {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Storage;
                }

                // Flush 1px horizontal hairline dividing Hero from 3-column stat grid
                paint_horizontal_hairline(ui, w);

                // ── Band 2: Hairline-Split 3-Column Stat Grid (CPU | RAM | VRAM) ────────
                paint_sidebar_resource_grid(ui, w, status);

                // Flush 1px horizontal hairline dividing stat grid from live audio rows
                paint_horizontal_hairline(ui, w);

                // ── Band 3: Compact Live Audio Micro-Tick Rows (System & Mic) ───────────
                ui.add_space(3.0);
                let sys_row = sidebar_system_audio_row(self.draft.capture_desktop_audio, status);
                if paint_sidebar_audio_row(ui, w, &sys_row) {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Audio;
                }
                let mic_row = sidebar_mic_audio_row(self.draft.mic_mode, status);
                if paint_sidebar_audio_row(ui, w, &mic_row) {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::Audio;
                }
                ui.add_space(3.0);
            });
        paint_card_outline(ui, card_frame.response.rect);
    }
}

fn paint_card_outline(ui: &egui::Ui, rect: Rect) {
    if ui.is_rect_visible(rect) {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TickBarTone {
    Indigo,
    Amber,
    Crimson,
    Muted,
}

pub(crate) fn architectural_status_chip(status: &EngineStatus) -> (&'static str, Color32, Color32) {
    match &status.state {
        EngineState::Running if status.replay_buffering => {
            ("LIVE", EMERALD, Color32::from_rgb(13, 38, 26))
        }
        EngineState::Starting => ("INIT", AMBER, AMBER_BG),
        EngineState::WaitingForTarget(_) => ("WAIT", AMBER, AMBER_BG),
        EngineState::Error(_) => ("ERR", RED, CRIMSON_BG),
        EngineState::Running | EngineState::Stopped => ("OFF", CRIMSON, CRIMSON_BG),
    }
}

fn architectural_tick_tone(status: &EngineStatus) -> TickBarTone {
    match &status.state {
        EngineState::Running if status.replay_buffering => TickBarTone::Indigo,
        EngineState::Starting | EngineState::WaitingForTarget(_) => TickBarTone::Amber,
        EngineState::Error(_) => TickBarTone::Crimson,
        EngineState::Running | EngineState::Stopped => TickBarTone::Muted,
    }
}

/// Soft borderless status pill (`● LIVE`) right-aligned to `right_x` and centered on `center_y`.
fn paint_soft_status_chip(
    p: &egui::Painter,
    right_x: f32,
    center_y: f32,
    label: &str,
    fg: Color32,
    bg: Color32,
) -> f32 {
    let galley = p.layout_no_wrap(label.to_string(), FontId::monospace(8.5), fg);
    let pad_x = 5.0;
    let dot_zone = 9.0;
    let chip_w = pad_x + dot_zone + galley.size().x + pad_x;
    let chip_h = 15.0;
    let rect = Rect::from_min_size(
        pos2(right_x - chip_w, center_y - chip_h * 0.5),
        vec2(chip_w, chip_h),
    );
    p.rect_filled(rect, CornerRadius::same(2), bg);
    let dot_center = pos2(rect.left() + pad_x + 2.5, center_y);
    p.circle_filled(
        dot_center,
        4.2,
        Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 48),
    );
    p.circle_filled(dot_center, 2.2, fg);
    p.galley(
        pos2(
            rect.left() + pad_x + dot_zone,
            center_y - galley.size().y * 0.5,
        ),
        galley,
        fg,
    );
    chip_w
}

fn paint_horizontal_hairline(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().line_segment(
            [rect.left_center(), rect.right_center()],
            Stroke::new(1.0_f32, BORDER_GRID),
        );
    }
}

fn paint_compact_action_button(ui: &mut egui::Ui, icon: WispIcon, label: &str) -> egui::Response {
    let theme = active_theme(ui.ctx());
    let font = FontId::proportional(11.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), theme.text_primary);
    let icon_sz = 12.0;
    let gap = 5.0;
    let pad_x = 10.0;
    let w = pad_x * 2.0 + icon_sz + gap + galley.size().x;
    let h = 26.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        p.rect(
            rect,
            CornerRadius::same(2),
            if hovered { BG_CELL_HOVER } else { BG_SURFACE },
            Stroke::new(
                1.0_f32,
                if hovered {
                    theme.border_active
                } else {
                    BORDER_GRID
                },
            ),
            egui::StrokeKind::Inside,
        );
        let cy = rect.center().y;
        paint_icon_centered(
            p,
            ui.ctx(),
            pos2(rect.left() + pad_x + icon_sz * 0.5, cy),
            icon_sz,
            icon,
            if hovered {
                theme.icon_on_accent
            } else {
                theme.icon_default
            },
        );
        p.text(
            pos2(rect.left() + pad_x + icon_sz + gap, cy),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            if hovered {
                TEXT_WHITE
            } else {
                theme.text_primary
            },
        );
    }
    resp
}

pub(crate) fn format_encoder_label(status: &EngineStatus) -> String {
    let codec = status.active_codec.label();
    if status.encoder_name.is_empty() {
        return codec.to_string();
    }
    let clean = status
        .encoder_name
        .replace(" Encoder MFT", "")
        .replace("NVIDIA ", "NVENC ");
    if clean
        .to_ascii_lowercase()
        .contains(&codec.to_ascii_lowercase())
    {
        clean
    } else {
        format!("{clean} ({codec})")
    }
}

fn paint_hw_cell_header(
    p: &egui::Painter,
    ctx: &egui::Context,
    rect: Rect,
    icon: WispIcon,
    icon_fill: IconFill,
    label: &str,
) {
    let cy = rect.top() + 14.5;
    paint_icon_centered(p, ctx, pos2(rect.left() + 19.5, cy), 11.0, icon, icon_fill);
    p.text(
        pos2(rect.left() + 29.0, cy),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::monospace(9.0),
        TEXT_LABEL,
    );
}

fn fit_mono_text(p: &egui::Painter, text: &str, font_size: f32, max_w: f32) -> String {
    let font = FontId::monospace(font_size);
    if p.layout_no_wrap(text.to_string(), font.clone(), TEXT_WHITE)
        .size()
        .x
        <= max_w
    {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0_usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if p.layout_no_wrap(cand, font.clone(), TEXT_WHITE).size().x <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

/// Signature architectural vertical segmented meter bar (deep indigo → periwinkle → crisp white).
fn paint_architectural_tick_bar(
    p: &egui::Painter,
    rect: Rect,
    frac: f32,
    ticks: usize,
    tone: TickBarTone,
) {
    if ticks == 0 {
        return;
    }
    let gap = 2.0_f32;
    let tick_w = ((rect.width() - gap * (ticks.saturating_sub(1) as f32)) / ticks as f32).max(1.5);
    let lit = ((frac.clamp(0.0, 1.0) * ticks as f32).round() as usize).min(ticks);
    let unlit = Color32::from_rgb(20, 20, 30);

    for i in 0..ticks {
        let x0 = rect.left() + (i as f32) * (tick_w + gap);
        let r = Rect::from_min_size(pos2(x0, rect.top()), vec2(tick_w, rect.height()));
        let col = if i < lit {
            let u = if lit <= 1 {
                1.0
            } else {
                i as f32 / (lit - 1) as f32
            };
            match tone {
                TickBarTone::Indigo => {
                    let deep = Color32::from_rgb(36, 34, 92);
                    let mid = Color32::from_rgb(107, 110, 226);
                    let tip = Color32::from_rgb(244, 245, 250);
                    if u < 0.68 {
                        theme::lerp_color32(deep, mid, u / 0.68)
                    } else {
                        theme::lerp_color32(mid, tip, (u - 0.68) / 0.32)
                    }
                }
                TickBarTone::Amber => theme::lerp_color32(Color32::from_rgb(92, 58, 12), AMBER, u),
                TickBarTone::Crimson => theme::lerp_color32(Color32::from_rgb(96, 24, 30), RED, u),
                TickBarTone::Muted => {
                    theme::lerp_color32(Color32::from_rgb(44, 44, 58), TEXT_LABEL, u)
                }
            }
        } else {
            unlit
        };
        p.rect_filled(r, CornerRadius::ZERO, col);
    }
}

/// Signature flat-top horizon area bar (dark translucent body + crisp 1.5 px top cap line).
fn paint_horizon_bar(p: &egui::Painter, slot: Rect, frac: f32, accent: Color32, min_height: f32) {
    let clamped = frac.clamp(0.0, 1.0);
    let h = (min_height + clamped * (slot.height() - min_height).max(0.0))
        .clamp(min_height, slot.height());
    let bar_top = slot.bottom() - h;
    let body_rect = Rect::from_min_max(pos2(slot.left(), bar_top), slot.right_bottom());
    p.rect_filled(
        body_rect,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 54),
    );
    let cap_color = theme::lerp_color32(accent, TEXT_WHITE, clamped * 0.28);
    p.rect_filled(
        Rect::from_min_size(pos2(slot.left(), bar_top), vec2(slot.width(), 1.5)),
        CornerRadius::ZERO,
        cap_color,
    );
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SidebarAudioRowState {
    pub icon: WispIcon,
    pub icon_color: Color32,
    pub bar_frac: f32,
    pub readout: String,
    pub readout_color: Color32,
    pub tooltip: String,
}

pub(crate) fn format_sidebar_pipeline_tooltip(status: &EngineStatus) -> String {
    let mut lines = Vec::with_capacity(6);
    match &status.state {
        EngineState::Error(err) => {
            lines.push(format!("Status: {}", sanitize_ui_diagnostic_text(err)));
        }
        EngineState::WaitingForTarget(target) => {
            lines.push(format!("Status: Waiting for {target} to open"));
        }
        _ => {}
    }
    let enc_str = if status.encoder_name.is_empty() {
        "—".to_string()
    } else {
        format_encoder_label(status)
    };
    lines.push(format!("Encoder: {enc_str}"));
    let capture_str = if status.resolution.0 > 0 {
        if status.capture_resolution.0 > 0 && status.capture_resolution != status.resolution {
            format!(
                "{}x{} to {}x{} at {} fps",
                status.capture_resolution.0,
                status.capture_resolution.1,
                status.resolution.0,
                status.resolution.1,
                status.target_fps
            )
        } else {
            format!(
                "{}x{} at {} fps",
                status.resolution.0, status.resolution.1, status.target_fps
            )
        }
    } else {
        format!("{} fps", status.target_fps)
    };
    lines.push(format!("Capture: {capture_str}"));
    let storage_kind = if status.buffer_storage == BufferStorageMode::DiskLowRam {
        "Disk"
    } else {
        "RAM"
    };
    lines.push(format!(
        "Storage: {storage_kind} ({:.0} MB RAM, {:.0} MB disk)",
        status.buffer_ram_mb, status.buffer_disk_mb
    ));
    lines.push(format!("Dropped frames: {}", status.dropped_frames));
    lines.push("Click to open Storage & Buffer".to_string());
    lines.join("\n")
}

fn audio_level_color(db: f32, active: bool) -> Color32 {
    if !active {
        Color32::from_rgb(84, 84, 102)
    } else if db > -2.0 {
        RED
    } else if db > -8.0 {
        AMBER
    } else {
        EMERALD
    }
}

pub(crate) fn sidebar_system_audio_row(
    capture_desktop_audio: bool,
    status: &EngineStatus,
) -> SidebarAudioRowState {
    let device = if capture_desktop_audio && !status.audio_device_name.is_empty() {
        status.audio_device_name.as_str()
    } else if capture_desktop_audio {
        "Default playback"
    } else {
        "Muted"
    };
    let db = status.system_audio_db;
    let audible = capture_desktop_audio && db > -90.0;
    let bar_frac = if audible {
        ((db + 60.0) / 60.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_color = audio_level_color(db, capture_desktop_audio);
    let readout = if !capture_desktop_audio {
        "Muted".to_string()
    } else if !audible {
        "—".to_string()
    } else {
        format!("{db:.0} dB")
    };
    let readout_color = if audible { bar_color } else { TEXT_LABEL };
    let icon = if capture_desktop_audio {
        WispIcon::VolumeHigh
    } else {
        WispIcon::VolumeOff
    };
    let icon_color = if !capture_desktop_audio {
        TEXT_LABEL
    } else if audible && db > -60.0 {
        bar_color
    } else {
        TEXT_SECONDARY
    };
    SidebarAudioRowState {
        icon,
        icon_color,
        bar_frac,
        readout,
        readout_color,
        tooltip: format!("System audio\n{device}\nClick to open Audio settings"),
    }
}

pub(crate) fn sidebar_mic_audio_row(
    mic_mode: MicInputMode,
    status: &EngineStatus,
) -> SidebarAudioRowState {
    let mic_on = mic_mode.is_enabled();
    let mic_active = mic_mode == MicInputMode::AlwaysOn
        || (mic_mode == MicInputMode::PushToTalk && status.mic_ptt_active);
    let mode_label = match mic_mode {
        MicInputMode::Off => "Off",
        MicInputMode::AlwaysOn => "Always on",
        MicInputMode::PushToTalk if status.mic_ptt_active => "Push-to-talk (active)",
        MicInputMode::PushToTalk => "Push-to-talk",
    };
    let device = if mic_on && !status.mic_device_name.is_empty() {
        status.mic_device_name.as_str()
    } else if mic_on {
        "Default microphone"
    } else {
        "Off"
    };
    let db = status.mic_audio_db;
    let audible = mic_active && db > -90.0;
    let bar_frac = if audible {
        ((db + 60.0) / 60.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_color = audio_level_color(db, mic_active);
    let readout = match mic_mode {
        MicInputMode::Off => "Off".to_string(),
        MicInputMode::PushToTalk if !status.mic_ptt_active => "PTT".to_string(),
        _ if !audible => "—".to_string(),
        _ => format!("{db:.0} dB"),
    };
    let readout_color = if audible { bar_color } else { TEXT_LABEL };
    let icon = if mic_on {
        WispIcon::Mic
    } else {
        WispIcon::MicOff
    };
    let icon_color = if !mic_on {
        TEXT_LABEL
    } else if audible && db > -60.0 {
        bar_color
    } else if mic_active {
        TEXT_SECONDARY
    } else {
        TEXT_LABEL
    };
    SidebarAudioRowState {
        icon,
        icon_color,
        bar_frac,
        readout,
        readout_color,
        tooltip: format!("Microphone ({mode_label})\n{device}\nClick to open Audio settings"),
    }
}

fn paint_sidebar_resource_grid(ui: &mut egui::Ui, width: f32, status: &EngineStatus) {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 48.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let col_w = rect.width() / 3.0;
        let cpu_accent = if status.cpu_pct >= 15.0 {
            AMBER
        } else {
            INDIGO_BORDER
        };
        let items = [
            (
                "CPU",
                format!("{:.1}%", status.cpu_pct),
                (status.cpu_pct as f32 / 10.0).clamp(0.0, 1.0),
                cpu_accent,
                if status.cpu_pct >= 15.0 {
                    AMBER
                } else {
                    TEXT_WHITE
                },
            ),
            (
                "RAM",
                format!("{:.0}M", status.ram_mb),
                (status.ram_mb as f32 / 400.0).clamp(0.0, 1.0),
                INDIGO_BORDER,
                TEXT_WHITE,
            ),
            (
                "VRAM",
                format!("{:.0}M", status.vram_mb),
                (status.vram_mb as f32 / 250.0).clamp(0.0, 1.0),
                INDIGO_BORDER,
                TEXT_WHITE,
            ),
        ];
        for (idx, (label, val, frac, accent, val_color)) in items.iter().enumerate() {
            let x0 = rect.left() + col_w * (idx as f32);
            let x1 = x0 + col_w;
            if idx > 0 {
                p.line_segment(
                    [pos2(x0, rect.top()), pos2(x0, rect.bottom())],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            }
            let pad_x = 7.0;
            p.text(
                pos2(x0 + pad_x, rect.top() + 5.0),
                egui::Align2::LEFT_TOP,
                *label,
                FontId::monospace(8.5),
                TEXT_LABEL,
            );
            p.text(
                pos2(x0 + pad_x, rect.top() + 17.0),
                egui::Align2::LEFT_TOP,
                val,
                FontId::monospace(11.5),
                *val_color,
            );
            let slot = Rect::from_min_max(
                pos2(x0 + pad_x, rect.bottom() - 13.0),
                pos2(x1 - pad_x, rect.bottom() - 5.0),
            );
            paint_horizon_bar(p, slot, *frac, *accent, 3.0);
        }
    }
    resp.on_hover_text(format!(
        "CPU: {:.1}%\nApp RAM: {:.0} MB\nVRAM: {:.0} MB\nBuffer: {:.0} MB RAM, {:.0} MB disk",
        status.cpu_pct, status.ram_mb, status.vram_mb, status.buffer_ram_mb, status.buffer_disk_mb,
    ));
}

fn paint_sidebar_audio_row(ui: &mut egui::Ui, width: f32, row: &SidebarAudioRowState) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 17.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(15, 15, 22));
        }
        let cy = rect.center().y;
        paint_icon_centered(
            p,
            ui.ctx(),
            pos2(rect.left() + 13.0, cy),
            11.5,
            row.icon,
            IconFill::solid(row.icon_color),
        );
        let bar_left = rect.left() + 25.0;
        let bar_right = (rect.right() - 47.0).max(bar_left + 20.0);
        let bar_rect = Rect::from_min_max(pos2(bar_left, cy - 2.5), pos2(bar_right, cy + 2.5));
        let ticks = 18_usize;
        let gap = 2.0_f32;
        let tick_w =
            ((bar_rect.width() - gap * (ticks.saturating_sub(1) as f32)) / ticks as f32).max(1.5);
        let lit = ((row.bar_frac.clamp(0.0, 1.0) * ticks as f32).round() as usize).min(ticks);
        let unlit = Color32::from_rgb(20, 20, 30);
        for i in 0..ticks {
            let x0 = bar_rect.left() + (i as f32) * (tick_w + gap);
            let r = Rect::from_min_size(pos2(x0, bar_rect.top()), vec2(tick_w, bar_rect.height()));
            let col = if i < lit {
                let u = i as f32 / (ticks as f32);
                if u > 0.90 {
                    RED
                } else if u > 0.78 {
                    AMBER
                } else if u > 0.35 {
                    EMERALD
                } else {
                    INDIGO_BORDER
                }
            } else {
                unlit
            };
            p.rect_filled(r, CornerRadius::ZERO, col);
        }
        p.text(
            pos2(rect.right() - 7.0, cy),
            egui::Align2::RIGHT_CENTER,
            &row.readout,
            FontId::monospace(9.5),
            row.readout_color,
        );
    }
    resp.on_hover_text(&row.tooltip).clicked()
}

/// Sakamoto's algorithm returning ISO weekday (`0 = Monday .. 6 = Sunday`).
pub(crate) fn weekday_mon0(year: i32, month: u32, day: u32) -> Option<usize> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    const OFFSETS: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    let sun0 = (y + y / 4 - y / 100 + y / 400 + OFFSETS[(month - 1) as usize] + day as i32)
        .rem_euclid(7) as usize;
    Some((sun0 + 6) % 7)
}

pub(crate) struct CachedHomeTelemetry {
    pub(crate) clips_meta_rev: u64,
    pub(crate) clips_len: usize,
    pub(crate) unix_hour: u64,
    pub(crate) heatmap: [[u32; 24]; 7],
    pub(crate) size_dist: ClipSizeDistribution,
}

#[inline]
pub(crate) fn system_time_unix_hour(now: SystemTime) -> u64 {
    now.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 3600)
}

pub(crate) fn compute_clip_activity_heatmap(
    clips: &[ClipEntry],
    now: SystemTime,
) -> [[u32; 24]; 7] {
    const THIRTY_DAYS_SECS: u64 = 30 * 24 * 3600;
    let mut grid = [[0_u32; 24]; 7];
    for clip in clips {
        if let Ok(age) = now.duration_since(clip.modified)
            && age.as_secs() > THIRTY_DAYS_SECS
        {
            continue;
        }
        if let Some((y, m, d, h)) = parse_clip_ymd_hour(&clip.name)
            && let Some(wd) = weekday_mon0(y, m, d)
        {
            grid[wd][h] = grid[wd][h].saturating_add(1);
            continue;
        }
        // Fallback for non-standard clip filenames using Unix UTC day/hour.
        if let Ok(dur) = clip.modified.duration_since(std::time::UNIX_EPOCH) {
            let secs = dur.as_secs();
            let days = (secs / 86_400) as usize;
            let hour = ((secs % 86_400) / 3600) as usize;
            // 1970-01-01 was a Thursday (`3` in Mon=0..Sun=6).
            let wd = (days + 3) % 7;
            grid[wd][hour] = grid[wd][hour].saturating_add(1);
        }
    }
    grid
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClipSizeDistribution {
    pub buckets: [u32; 16],
    /// Size width of each bucket in MB (chosen cleanly from `p95` so bars spread across the chart).
    pub bucket_step_mb: u32,
    pub p50_mb: f64,
    pub p95_mb: f64,
    pub total_mb: f64,
    pub count: usize,
}

pub(crate) fn compute_clip_size_distribution(clips: &[ClipEntry]) -> ClipSizeDistribution {
    let mut sizes: Vec<f64> = Vec::with_capacity(clips.len());
    let mut total_mb = 0.0;
    for clip in clips {
        let mb = clip.size_mb.max(0.0);
        sizes.push(mb);
        total_mb += mb;
    }
    sizes.sort_by(|a, b| a.total_cmp(b));
    let percentile = |pct: f64| -> f64 {
        if sizes.is_empty() {
            return 0.0;
        }
        let idx = (((sizes.len() - 1) as f64) * pct).round() as usize;
        sizes[idx.min(sizes.len() - 1)]
    };
    let p50_mb = percentile(0.50);
    let p95_mb = percentile(0.95);

    // Pick the smallest clean step so `p95` falls inside buckets `0..15` instead of piling up in the last bar.
    const STEPS_MB: [u32; 8] = [5, 10, 15, 20, 25, 50, 100, 200];
    let bucket_step_mb = STEPS_MB
        .iter()
        .copied()
        .find(|&step| f64::from(step * 15) >= p95_mb)
        .unwrap_or(200);

    let mut buckets = [0_u32; 16];
    for &mb in &sizes {
        let idx = ((mb / f64::from(bucket_step_mb)).floor() as usize).min(15);
        buckets[idx] = buckets[idx].saturating_add(1);
    }

    ClipSizeDistribution {
        buckets,
        bucket_step_mb,
        p50_mb,
        p95_mb,
        total_mb,
        count: sizes.len(),
    }
}

fn format_compact_mb(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

fn paint_clip_activity_heatmap_panel(ui: &mut egui::Ui, width: f32, grid: &[[u32; 24]; 7]) {
    ui.spacing_mut().item_spacing.y = 0.0;
    let (hdr_rect, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
    if ui.is_rect_visible(hdr_rect) {
        let p = ui.painter();
        p.text(
            pos2(hdr_rect.left(), hdr_rect.center().y),
            egui::Align2::LEFT_CENTER,
            "When you clip",
            FontId::monospace(10.5),
            TEXT_SECONDARY,
        );
        p.text(
            pos2(hdr_rect.right(), hdr_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            "last 30 days",
            FontId::monospace(9.5),
            TEXT_LABEL,
        );
    }
    ui.add_space(8.0);

    let max_cnt = grid
        .iter()
        .flat_map(|row| row.iter().copied())
        .max()
        .unwrap_or(0);
    let label_w = 32.0;
    let gap = 2.0_f32;
    let avail_w = (width - label_w).max(120.0);
    let cell_w = ((avail_w - gap * 23.0) / 24.0).max(4.0);
    let cell_h = 13.0_f32;
    let matrix_h = 7.0 * cell_h + 6.0 * gap;

    let (mat_rect, mat_resp) = ui.allocate_exact_size(vec2(width, matrix_h + 18.0), Sense::hover());
    const DAYS: [&str; 7] = ["MON", "TUE", "WED", "THU", "FRI", "SAT", "SUN"];
    let mut hovered_cell: Option<(usize, usize, u32)> = None;
    let pointer = mat_resp.hover_pos();

    if ui.is_rect_visible(mat_rect) {
        let p = ui.painter();
        let matrix_left = mat_rect.left() + label_w;
        for (row_idx, day_lbl) in DAYS.iter().enumerate() {
            let y0 = mat_rect.top() + (row_idx as f32) * (cell_h + gap);
            p.text(
                pos2(mat_rect.left(), y0 + cell_h * 0.5),
                egui::Align2::LEFT_CENTER,
                *day_lbl,
                FontId::monospace(8.5),
                TEXT_LABEL,
            );
            for (hour, &cnt) in grid[row_idx].iter().enumerate() {
                let x0 = matrix_left + (hour as f32) * (cell_w + gap);
                let cell_rect = Rect::from_min_size(pos2(x0, y0), vec2(cell_w, cell_h));
                let col = if cnt == 0 || max_cnt == 0 {
                    Color32::from_rgb(20, 20, 30)
                } else {
                    let t = (cnt as f32 / max_cnt as f32).clamp(0.15, 1.0);
                    if t < 0.72 {
                        theme::lerp_color32(
                            Color32::from_rgb(44, 42, 112),
                            Color32::from_rgb(112, 116, 255),
                            t / 0.72,
                        )
                    } else {
                        theme::lerp_color32(
                            Color32::from_rgb(112, 116, 255),
                            TEXT_WHITE,
                            (t - 0.72) / 0.28,
                        )
                    }
                };
                p.rect_filled(cell_rect, CornerRadius::ZERO, col);
                if let Some(pos) = pointer
                    && cell_rect.contains(pos)
                {
                    p.rect_stroke(
                        cell_rect,
                        CornerRadius::ZERO,
                        Stroke::new(1.0_f32, TEXT_WHITE),
                        egui::StrokeKind::Inside,
                    );
                    hovered_cell = Some((row_idx, hour, cnt));
                }
            }
        }

        // Hour axis ticks (`00`, `06`, `12`, `18`, `24`)
        let axis_y = mat_rect.top() + matrix_h + 10.0;
        for (col_idx, lbl, align) in [
            (0.0_f32, "00", egui::Align2::LEFT_CENTER),
            (6.0, "06", egui::Align2::CENTER_CENTER),
            (12.0, "12", egui::Align2::CENTER_CENTER),
            (18.0, "18", egui::Align2::CENTER_CENTER),
            (24.0, "24", egui::Align2::RIGHT_CENTER),
        ] {
            let x = if col_idx >= 24.0 {
                mat_rect.right()
            } else {
                matrix_left + col_idx * (cell_w + gap)
            };
            p.text(
                pos2(x, axis_y),
                align,
                lbl,
                FontId::monospace(8.5),
                TEXT_LABEL,
            );
        }
    }

    if let Some((wd, hour, cnt)) = hovered_cell {
        let plural = if cnt == 1 { "clip" } else { "clips" };
        mat_resp.on_hover_text(format!("{} {hour:02}:00 — {cnt} {plural}", DAYS[wd]));
    }
}

fn paint_clip_size_distribution_panel(ui: &mut egui::Ui, width: f32, dist: &ClipSizeDistribution) {
    ui.spacing_mut().item_spacing.y = 0.0;
    let (hdr_rect, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
    if ui.is_rect_visible(hdr_rect) {
        let p = ui.painter();
        p.text(
            pos2(hdr_rect.left(), hdr_rect.center().y),
            egui::Align2::LEFT_CENTER,
            "Clip size distribution",
            FontId::monospace(10.5),
            TEXT_SECONDARY,
        );
        let right_lbl = if dist.count == 1 {
            "1 clip".to_string()
        } else {
            format!("{} clips", dist.count)
        };
        p.text(
            pos2(hdr_rect.right(), hdr_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            right_lbl,
            FontId::monospace(9.5),
            TEXT_LABEL,
        );
    }
    ui.add_space(8.0);

    let plot_h = 103.0_f32;
    let (plot_rect, plot_resp) = ui.allocate_exact_size(vec2(width, plot_h + 18.0), Sense::hover());
    let max_bucket = dist.buckets.iter().copied().max().unwrap_or(0);
    let pointer = plot_resp.hover_pos();
    let mut hovered_bucket: Option<(usize, u32)> = None;

    if ui.is_rect_visible(plot_rect) {
        let p = ui.painter();
        let n = dist.buckets.len();
        let gap = 3.0_f32;
        let seg_w = ((plot_rect.width() - gap * (n.saturating_sub(1) as f32)) / n as f32).max(4.0);
        let baseline_y = plot_rect.top() + plot_h;
        let max_bar_h = (plot_h - 10.0).max(20.0);

        for (idx, &cnt) in dist.buckets.iter().enumerate() {
            let x0 = plot_rect.left() + (idx as f32) * (seg_w + gap);
            let col_hit = Rect::from_min_max(
                pos2(x0, plot_rect.top()),
                pos2(x0 + seg_w, baseline_y + 2.0),
            );
            let is_hovered = pointer.is_some_and(|pos| col_hit.contains(pos));
            if is_hovered {
                hovered_bucket = Some((idx, cnt));
            }

            if cnt > 0 && max_bucket > 0 {
                let frac = cnt as f32 / max_bucket as f32;
                let bar_h = (frac * max_bar_h).max(5.0);
                let top_y = baseline_y - bar_h;
                let body_col = if is_hovered {
                    Color32::from_rgba_unmultiplied(112, 116, 255, 115)
                } else {
                    Color32::from_rgba_unmultiplied(99, 102, 241, 72)
                };
                p.rect_filled(
                    Rect::from_min_max(pos2(x0, top_y), pos2(x0 + seg_w, baseline_y)),
                    CornerRadius::ZERO,
                    body_col,
                );
                // Crisp 2px white top cap matching Reference Image 2's segmented line
                p.rect_filled(
                    Rect::from_min_size(pos2(x0, top_y), vec2(seg_w, 2.0)),
                    CornerRadius::ZERO,
                    TEXT_WHITE,
                );
            } else {
                // Crisp 2px white baseline dash when empty (exact Reference Image 2 baseline)
                p.rect_filled(
                    Rect::from_min_size(pos2(x0, baseline_y - 2.0), vec2(seg_w, 2.0)),
                    CornerRadius::ZERO,
                    if is_hovered {
                        INDIGO_BORDER
                    } else {
                        TEXT_WHITE
                    },
                );
            }
        }

        // Dynamic round axis labels scaled to `dist.bucket_step_mb`
        let step = dist.bucket_step_mb;
        let axis_y = baseline_y + 10.0;
        for (bucket_pos, lbl, align) in [
            (0.0_f32, "0M".to_string(), egui::Align2::LEFT_CENTER),
            (4.0, format!("{}M", step * 4), egui::Align2::CENTER_CENTER),
            (8.0, format!("{}M", step * 8), egui::Align2::CENTER_CENTER),
            (12.0, format!("{}M", step * 12), egui::Align2::CENTER_CENTER),
            (16.0, format!("{}M+", step * 16), egui::Align2::RIGHT_CENTER),
        ] {
            let x = if bucket_pos >= 16.0 {
                plot_rect.right()
            } else {
                plot_rect.left() + bucket_pos * (seg_w + gap)
            };
            p.text(
                pos2(x, axis_y),
                align,
                lbl,
                FontId::monospace(8.5),
                TEXT_LABEL,
            );
        }
    }

    if let Some((idx, cnt)) = hovered_bucket {
        let step = dist.bucket_step_mb;
        let range = if idx == 15 {
            format!("{}+ MB", step * 15)
        } else {
            format!("{}–{} MB", idx as u32 * step, (idx as u32 + 1) * step)
        };
        let plural = if cnt == 1 { "clip" } else { "clips" };
        plot_resp.on_hover_text(format!("{range} — {cnt} {plural}"));
    }

    ui.add_space(6.0);
    let (stat_rect, _) = ui.allocate_exact_size(vec2(width, 16.0), Sense::hover());
    if ui.is_rect_visible(stat_rect) {
        let p = ui.painter();
        let mut x = stat_rect.left();
        let cy = stat_rect.center().y;
        for (lbl, val) in [
            ("p50", format_compact_mb(dist.p50_mb)),
            ("p95", format_compact_mb(dist.p95_mb)),
            ("total", format_compact_mb(dist.total_mb)),
        ] {
            let lg = p.layout_no_wrap(lbl.to_string(), FontId::monospace(9.5), TEXT_LABEL);
            let lw = lg.size().x;
            p.galley(pos2(x, cy - lg.size().y * 0.5), lg, TEXT_LABEL);
            x += lw + 5.0;
            let vg = p.layout_no_wrap(val, FontId::monospace(10.0), TEXT_WHITE);
            let vw = vg.size().x;
            p.galley(pos2(x, cy - vg.size().y * 0.5), vg, TEXT_WHITE);
            x += vw + 16.0;
        }
    }
}
