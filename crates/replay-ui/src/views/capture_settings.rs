//! Capture quality, hotkeys, and auto-clips configuration tabs.

use crate::*;

impl ControlApp {
    pub(crate) fn render_quality_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        self.sync_draft_derived_fields();
        let active_target = self.handle.config().target;

        // ── 1. Quality Preset Selector (Low / Standard / High / Ultra / Custom) ─────
        grid_panel(ui, |ui| {
            mono_label(ui, "PRESET");
            ui.add_space(10.0);

            let current_preset = self.draft.replay.detect_preset();
            let presets = [
                QualityPreset::Low,
                QualityPreset::Standard,
                QualityPreset::High,
                QualityPreset::Ultra,
                QualityPreset::Custom,
            ];
            let avail_w = ui.available_width();
            let gap = 8.0_f32;
            let card_w = ((avail_w - gap * 4.0) / 5.0).max(80.0);

            ui.horizontal(|ui| {
                ui.set_max_width(avail_w);
                ui.spacing_mut().item_spacing.x = gap;
                for preset in presets {
                    let selected = current_preset == preset;
                    let (fill, stroke, title_col) = if selected {
                        (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
                    } else {
                        (BG_CELL, BORDER_GRID, TEXT_SECONDARY)
                    };
                    let inner_w = (card_w - 16.0).max(60.0);
                    let resp = ui
                        .scope_builder(
                            egui::UiBuilder::new()
                                .id_salt(("preset_card", preset.label()))
                                .sense(Sense::click()),
                            |ui| {
                                Frame::NONE
                                    .fill(fill)
                                    .stroke(Stroke::new(1.0_f32, stroke))
                                    .corner_radius(CornerRadius::same(2))
                                    .inner_margin(Margin::symmetric(8, 8))
                                    .show(ui, |ui| {
                                        ui.allocate_ui_with_layout(
                                            vec2(inner_w, 48.0),
                                            Layout::top_down(Align::LEFT),
                                            |ui| {
                                                ui.set_width(inner_w);
                                                ui.set_max_width(inner_w);
                                                ui.style_mut().wrap_mode =
                                                    Some(egui::TextWrapMode::Wrap);
                                                ui.label(
                                                    RichText::new(preset.label())
                                                        .font(FontId::proportional(13.0))
                                                        .strong()
                                                        .color(title_col),
                                                );
                                                ui.add_space(2.0);
                                                ui.label(
                                                    RichText::new(preset.subtitle())
                                                        .font(FontId::monospace(9.0))
                                                        .color(if selected {
                                                            TEXT_SECONDARY
                                                        } else {
                                                            TEXT_LABEL
                                                        }),
                                                );
                                            },
                                        );
                                    });
                            },
                        )
                        .response;
                    if resp.clicked() && preset != QualityPreset::Custom {
                        self.draft.replay.apply_preset(preset);
                    }
                }
            });

            obs_divider(ui);

            // ── 2. Resolution ("Scaled on the GPU, never upscaled") ─────────────────
            let (src_w, src_h) = if status.capture_resolution.0 > 0 {
                status.capture_resolution
            } else if let Some((_, _, mw, mh, _)) = self.monitors.iter().find(|m| m.4) {
                (*mw, *mh)
            } else {
                status.resolution
            };
            let (out_w, out_h) = self.draft.replay.resolution.resolve_dimensions_for_codec(
                src_w,
                src_h,
                self.draft.replay.codec,
            );
            let src_short = src_w.min(src_h);
            let res_right_w = if src_short >= 2160 { 276.0 } else { 238.0 };

            let prev_rec_br = self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
            let was_preset_or_rec = self.draft.replay.bitrate_mbps == prev_rec_br
                || self.draft.replay.detect_preset() != QualityPreset::Custom;
            let res_now = self.draft.replay.resolution;
            split_setting_row(
                ui,
                res_right_w,
                |ui| {
                    field_label(ui, "RESOLUTION");
                    let res_hint = if src_w > 0 && src_h > 0 {
                        if res_now == OutputResolution::Native || (out_w, out_h) == (src_w, src_h) {
                            format!("Scaled on the GPU, never upscaled · Native {src_w}×{src_h}")
                        } else {
                            format!(
                                "Scaled on the GPU, never upscaled · {src_w}×{src_h} → {out_w}×{out_h}"
                            )
                        }
                    } else {
                        "Scaled on the GPU, never upscaled".to_string()
                    };
                    ui.label(
                        RichText::new(res_hint)
                            .font(FontId::monospace(10.0))
                            .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let (res_vals, res_labels, btn_w): (
                        &[OutputResolution],
                        &[(&str, SegmentTone)],
                        f32,
                    ) = if src_short >= 2160 {
                        (
                            &[
                                OutputResolution::Native,
                                OutputResolution::P2160,
                                OutputResolution::P1440,
                                OutputResolution::P1080,
                                OutputResolution::P720,
                            ],
                            &[
                                ("NATIVE", SegmentTone::Emerald),
                                ("4K", SegmentTone::Indigo),
                                ("1440P", SegmentTone::Indigo),
                                ("1080P", SegmentTone::Indigo),
                                ("720P", SegmentTone::Indigo),
                            ],
                            54.0,
                        )
                    } else {
                        (
                            &[
                                OutputResolution::Native,
                                OutputResolution::P1440,
                                OutputResolution::P1080,
                                OutputResolution::P720,
                            ],
                            &[
                                ("NATIVE", SegmentTone::Emerald),
                                ("1440P", SegmentTone::Indigo),
                                ("1080P", SegmentTone::Indigo),
                                ("720P", SegmentTone::Indigo),
                            ],
                            58.0,
                        )
                    };
                    let mut res_idx = res_vals
                        .iter()
                        .position(|&r| r == self.draft.replay.resolution)
                        .unwrap_or(0);
                    if segmented_group_toned(ui, &mut res_idx, res_labels, btn_w, 24.0) {
                        self.draft.replay.resolution = res_vals[res_idx];
                        if was_preset_or_rec {
                            self.draft.replay.bitrate_mbps =
                                self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
                        }
                    }
                },
            );

            obs_divider(ui);

            // ── 3. Frame Rate (30 – 160 FPS) ────────────────────────────────────────
            ui.horizontal(|ui| {
                field_label(ui, "FRAME RATE (UP TO 160 FPS)");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let fps_vals = [30_u32, 60, 90, 120, 144, 160];
                    let mut fps_idx = fps_vals
                        .iter()
                        .position(|&f| f == self.draft.replay.fps)
                        .unwrap_or(99);
                    if segmented_group_toned(
                        ui,
                        &mut fps_idx,
                        &[
                            ("30", SegmentTone::Indigo),
                            ("60", SegmentTone::Indigo),
                            ("90", SegmentTone::Indigo),
                            ("120", SegmentTone::Indigo),
                            ("144", SegmentTone::Indigo),
                            ("160", SegmentTone::Indigo),
                        ],
                        42.0,
                        24.0,
                    ) && let Some(&picked) = fps_vals.get(fps_idx)
                    {
                        self.draft.replay.fps = picked;
                        if was_preset_or_rec {
                            self.draft.replay.bitrate_mbps =
                                self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
                        }
                    }
                });
            });
            ui.add_space(6.0);
            let mut fps_f = self.draft.replay.fps.clamp(15, MAX_TARGET_FPS) as f32;
            if obs_slider(ui, &mut fps_f, 15.0..=(MAX_TARGET_FPS as f32), |v| {
                format!("{} FPS", v.round() as u32)
            })
            .changed()
            {
                self.draft.replay.fps = (fps_f.round() as u32).clamp(15, MAX_TARGET_FPS);
                if was_preset_or_rec {
                    self.draft.replay.bitrate_mbps =
                        self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
                }
            }

            obs_divider(ui);

            // ── 4. Bitrate (Mbps) ───────────────────────────────────────────────────
            let (eff_w, eff_h) = self.draft.replay.resolution.resolve_dimensions_for_codec(
                src_w,
                src_h,
                self.draft.replay.codec,
            );
            let rec_br = self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
            let bitrate_low = self.draft.replay.bitrate_mbps < (rec_br * 75) / 100;
            ui.horizontal(|ui| {
                field_label(ui, "BITRATE");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.draft.replay.bitrate_mbps != rec_br {
                        let btn_lbl = format!("Set {rec_br} Mbps");
                        if sharp_button(ui, &btn_lbl, bitrate_low, vec2(104.0, 22.0)).clicked() {
                            self.draft.replay.bitrate_mbps = rec_br;
                        }
                    }
                });
            });
            ui.add_space(4.0);
            let mut br = self.draft.replay.bitrate_mbps as f32;
            if obs_slider(ui, &mut br, 5.0..=200.0, |v| {
                format!("{} Mbps", v.round() as u32)
            })
            .changed()
            {
                self.draft.replay.bitrate_mbps = (br.round() as u32).clamp(1, 200);
            }
            ui.add_space(4.0);
            let br_hint = if bitrate_low {
                format!(
                    "Low for {eff_w}×{eff_h} at {} FPS ({}). Recommended: {rec_br} Mbps.",
                    self.draft.replay.fps,
                    self.draft.replay.codec.label()
                )
            } else {
                format!(
                    "Recommended for {eff_w}×{eff_h} at {} FPS ({}): {rec_br} Mbps.",
                    self.draft.replay.fps,
                    self.draft.replay.codec.label()
                )
            };
            ui.label(
                RichText::new(br_hint)
                    .font(FontId::monospace(10.0))
                    .color(if bitrate_low { AMBER } else { TEXT_LABEL }),
            );

            obs_divider(ui);

            // ── 5. Smart Bitrate & Smart Bitrate Quality ────────────────────────────
            split_setting_row(
                ui,
                96.0,
                |ui| {
                    field_label_tip(
                        ui,
                        "SMART BITRATE",
                        "Uses extra bitrate in fast fights, less in menus. Sharper action.",
                    );
                    ui.label(
                        RichText::new(
                            "Busy moments (running, driving, fights) can go well above the bitrate, calm moments use much less. Clips stay about the same size, but action looks sharper.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.replay.smart_bitrate);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.replay.smart_bitrate = idx == 0;
                        self.draft.replay.sync_rate_control_from_smart();
                    }
                },
            );

            if self.draft.replay.smart_bitrate {
                ui.add_space(10.0);
                let sb_desc = self.draft.replay.smart_bitrate_quality.description();
                split_setting_row(
                    ui,
                    236.0,
                    |ui| {
                        field_label(ui, "SMART BITRATE QUALITY");
                        ui.label(
                            RichText::new(sb_desc)
                                .font(FontId::monospace(10.0))
                                .color(TEXT_LABEL),
                        );
                    },
                    |ui| {
                        let tiers = [
                            SmartBitrateQuality::Balanced,
                            SmartBitrateQuality::High,
                            SmartBitrateQuality::VeryHigh,
                        ];
                        let mut t_idx = tiers
                            .iter()
                            .position(|&t| t == self.draft.replay.smart_bitrate_quality)
                            .unwrap_or(1);
                        if segmented_group_toned(
                            ui,
                            &mut t_idx,
                            &[
                                ("BALANCED", SegmentTone::Indigo),
                                ("HIGH", SegmentTone::Emerald),
                                ("VERY HIGH", SegmentTone::Indigo),
                            ],
                            76.0,
                            24.0,
                        ) {
                            self.draft.replay.smart_bitrate_quality = tiers[t_idx];
                            self.draft.replay.sync_rate_control_from_smart();
                        }
                    },
                );
            }

            obs_divider(ui);

            // Keyframe interval (advanced compact row)
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "KEYFRAME INTERVAL (GOP)",
                    "Lower = tighter clip trim cuts. 2 sec is the sweet spot.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let gop_vals = [1_u8, 2, 4];
                    let mut gop_idx = gop_vals
                        .iter()
                        .position(|&g| g == self.draft.replay.gop_secs)
                        .unwrap_or(1);
                    if segmented_group_toned(
                        ui,
                        &mut gop_idx,
                        &[
                            ("1 SEC", SegmentTone::Indigo),
                            ("2 SEC", SegmentTone::Indigo),
                            ("4 SEC", SegmentTone::Indigo),
                        ],
                        54.0,
                        24.0,
                    ) {
                        self.draft.replay.gop_secs = gop_vals[gop_idx];
                    }
                });
            });
        });

        ui.add_space(12.0);

        // ── 6. Capture Panel (Monitor + HDR note, Mouse Pointer, Video Format H.264/HEVC/AV1)
        grid_panel(ui, |ui| {
            let (kind_badge, target_label) = describe_capture_target(&self.draft.target);
            let target_changed = self.draft.target != active_target;

            ui.horizontal(|ui| {
                mono_label(ui, "CAPTURE");
                if target_changed {
                    ui.add_space(6.0);
                    Frame::NONE
                        .fill(AMBER_BG)
                        .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::symmetric(6, 1))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("PENDING APPLY")
                                    .font(FontId::monospace(9.5))
                                    .strong()
                                    .color(AMBER),
                            );
                        });
                }
            });
            ui.add_space(10.0);

            let capture_hint = if let EngineState::WaitingForTarget(ref target) = status.state
                && !target_changed
            {
                format!("Waiting for {target} to open. Reattaches automatically when launched.")
            } else if let Some(exe) = self.draft.target.window_exe_name() {
                format!("Reattaches automatically to {exe} if closed and reopened.")
            } else {
                "HDR monitors are converted to normal colours automatically.".to_string()
            };
            let capture_hint_col =
                if matches!(status.state, EngineState::WaitingForTarget(_)) && !target_changed {
                    AMBER
                } else {
                    TEXT_LABEL
                };

            // Monitor selector + Discord-style source picker trigger
            split_setting_row(
                ui,
                304.0,
                |ui| {
                    field_label(ui, "MONITOR");
                    ui.label(
                        RichText::new(&capture_hint)
                            .font(FontId::monospace(10.0))
                            .color(capture_hint_col),
                    );
                },
                |ui| {
                    let toggle_lbl = if self.show_source_picker {
                        "CLOSE PICKER"
                    } else {
                        "PICK WINDOW"
                    };
                    if sharp_button(ui, toggle_lbl, self.show_source_picker, vec2(98.0, 26.0))
                        .clicked()
                    {
                        self.show_source_picker = !self.show_source_picker;
                        if self.show_source_picker {
                            self.trigger_source_refresh();
                        } else {
                            self.source_cards.clear();
                        }
                    }

                    let selected_text = match &self.draft.target {
                        CaptureTarget::PrimaryMonitor => "Main monitor".to_string(),
                        CaptureTarget::MonitorIndex(idx) => {
                            self.monitors.iter().find(|m| m.0 == *idx).map_or_else(
                                || format!("Monitor {}", idx + 1),
                                |m| {
                                    if m.4 {
                                        format!("Main monitor ({}×{})", m.2, m.3)
                                    } else {
                                        format!("Monitor {} ({}×{})", m.0 + 1, m.2, m.3)
                                    }
                                },
                            )
                        }
                        CaptureTarget::WindowTitleContains(_) | CaptureTarget::WindowApp { .. } => {
                            format!("{kind_badge}: {target_label}")
                        }
                    };
                    egui::ComboBox::from_id_salt("quality_monitor_combo")
                        .width(196.0)
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.target,
                                CaptureTarget::PrimaryMonitor,
                                "Main monitor",
                            );
                            for (idx, _, mw, mh, is_primary) in &self.monitors {
                                let label = if *is_primary {
                                    format!("Main monitor ({mw}×{mh})")
                                } else {
                                    format!("Monitor {} ({mw}×{mh})", idx + 1)
                                };
                                ui.selectable_value(
                                    &mut self.draft.target,
                                    CaptureTarget::MonitorIndex(*idx),
                                    label,
                                );
                            }
                        });
                },
            );

            // Optional expandable window/screen visual thumbnail picker
            if self.show_source_picker {
                obs_divider(ui);

                let app_count = self
                    .source_cards
                    .iter()
                    .filter(|c| c.meta.kind == CaptureSourceKind::Application)
                    .count();
                let scr_count = self
                    .source_cards
                    .iter()
                    .filter(|c| c.meta.kind == CaptureSourceKind::Screen)
                    .count();

                ui.horizontal(|ui| {
                    let app_lbl = format!("APPLICATIONS ({app_count})");
                    let scr_lbl = format!("SCREENS ({scr_count})");
                    let mut sub_idx = usize::from(self.source_sub_tab == SourceSubTab::Screens);
                    if segmented_group_toned(
                        ui,
                        &mut sub_idx,
                        &[
                            (app_lbl.as_str(), SegmentTone::Indigo),
                            (scr_lbl.as_str(), SegmentTone::Indigo),
                        ],
                        116.0,
                        24.0,
                    ) {
                        self.source_sub_tab = if sub_idx == 1 {
                            SourceSubTab::Screens
                        } else {
                            SourceSubTab::Applications
                        };
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let refresh_label = if self.sources_loading {
                            "SCANNING..."
                        } else {
                            "REFRESH"
                        };
                        if sharp_button(ui, refresh_label, false, vec2(78.0, 24.0)).clicked() {
                            self.trigger_source_refresh();
                        }
                    });
                });

                ui.add_space(10.0);

                let want_kind = match self.source_sub_tab {
                    SourceSubTab::Applications => CaptureSourceKind::Application,
                    SourceSubTab::Screens => CaptureSourceKind::Screen,
                };
                let indices: Vec<usize> = self
                    .source_cards
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| (c.meta.kind == want_kind).then_some(i))
                    .collect();

                if self.sources_loading && indices.is_empty() {
                    ui.label(
                        RichText::new("Scanning open windows & displays...")
                            .font(FontId::monospace(11.0))
                            .color(TEXT_SECONDARY),
                    );
                } else if indices.is_empty() {
                    ui.label(
                        RichText::new("No visible sources detected. Click REFRESH to re-scan.")
                            .font(FontId::monospace(11.0))
                            .color(TEXT_LABEL),
                    );
                } else {
                    let avail_w = ui.available_width();
                    let cols = if avail_w >= 620.0 { 3 } else { 2 };
                    let gap = 10.0_f32;
                    let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(150.0);
                    let mut picked_target: Option<CaptureTarget> = None;

                    for chunk in indices.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for &idx in chunk {
                                let card = &self.source_cards[idx];
                                let is_selected = self.draft.target == card.meta.target;
                                let is_active = active_target == card.meta.target;
                                if render_source_preview_card(
                                    ui,
                                    card,
                                    card_w,
                                    is_selected,
                                    is_active,
                                ) {
                                    picked_target = Some(card.meta.target.clone());
                                }
                            }
                        });
                        ui.add_space(8.0);
                    }

                    if let Some(target) = picked_target {
                        match &target {
                            CaptureTarget::WindowTitleContains(s) => {
                                self.manual_window_filter = s.clone();
                            }
                            CaptureTarget::WindowApp { title_hint, .. } => {
                                self.manual_window_filter = title_hint.clone();
                            }
                            _ => {}
                        }
                        self.draft.target = target;
                    }
                }

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    field_label(ui, "CUSTOM FILTER");
                    ui.add_space(6.0);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.manual_window_filter)
                            .font(FontId::monospace(11.0))
                            .desired_width((ui.available_width() - 96.0).max(120.0))
                            .hint_text("e.g. VALORANT, Counter-Strike 2"),
                    );
                    if edit.changed() && !self.manual_window_filter.trim().is_empty() {
                        self.draft.target = CaptureTarget::WindowTitleContains(
                            self.manual_window_filter.trim().into(),
                        );
                    }
                    if sharp_button(
                        ui,
                        "USE FILTER",
                        matches!(self.draft.target, CaptureTarget::WindowTitleContains(_)),
                        vec2(84.0, 22.0),
                    )
                    .clicked()
                        && !self.manual_window_filter.trim().is_empty()
                    {
                        self.draft.target = CaptureTarget::WindowTitleContains(
                            self.manual_window_filter.trim().into(),
                        );
                    }
                });
            }

            obs_divider(ui);

            // Mouse pointer toggle
            split_setting_row(
                ui,
                96.0,
                |ui| {
                    field_label(ui, "MOUSE POINTER");
                    ui.label(
                        RichText::new(
                            "Show the pointer in clips, e.g. in menus, phones and inventories. Games that hide it while you play stay clean.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.replay.capture_cursor);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.replay.capture_cursor = idx == 0;
                    }
                },
            );

            obs_divider(ui);

            // Video format (`H.264`, `HEVC`, `AV1`) with live GPU availability feedback
            let codec_now = self.draft.replay.codec;
            split_setting_row(
                ui,
                226.0,
                |ui| {
                    field_label_tip(
                        ui,
                        "VIDEO FORMAT",
                        "H.264 plays everywhere. HEVC/AV1 shrink files and unlock HDR.",
                    );
                    let fmt_note = if !status.available_codecs.supports(codec_now)
                        && matches!(status.state, EngineState::Running)
                    {
                        format!(
                            "{} hardware encoder not detected on this GPU — select a supported codec.",
                            codec_now.label()
                        )
                    } else {
                        codec_now.description().to_string()
                    };
                    let note_col = if !status.available_codecs.supports(codec_now)
                        && matches!(status.state, EngineState::Running)
                    {
                        AMBER
                    } else {
                        TEXT_LABEL
                    };
                    ui.label(
                        RichText::new(fmt_note)
                            .font(FontId::monospace(10.0))
                            .color(note_col),
                    );
                },
                |ui| {
                    let codecs = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
                    let mut c_idx = codecs
                        .iter()
                        .position(|&c| c == self.draft.replay.codec)
                        .unwrap_or(0);
                    let av1_lbl = if status.available_codecs.av1 {
                        "AV1"
                    } else {
                        "AV1 (N/A)"
                    };
                    let hevc_lbl = if status.available_codecs.hevc {
                        "HEVC"
                    } else {
                        "HEVC (N/A)"
                    };
                    if segmented_group_toned(
                        ui,
                        &mut c_idx,
                        &[
                            ("H.264", SegmentTone::Indigo),
                            (hevc_lbl, SegmentTone::Emerald),
                            (av1_lbl, SegmentTone::Amber),
                        ],
                        72.0,
                        24.0,
                    ) {
                        let (src_w, src_h) = if status.capture_resolution.0 > 0 {
                            status.capture_resolution
                        } else if let Some((_, _, mw, mh, _)) = self.monitors.iter().find(|m| m.4) {
                            (*mw, *mh)
                        } else {
                            status.resolution
                        };
                        let prev_rec = self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
                        let follow_rec = self.draft.replay.bitrate_mbps == prev_rec;
                        self.draft.replay.codec = codecs[c_idx];
                        if self.draft.replay.codec == VideoCodec::H264 {
                            self.draft.replay.hdr_10bit = false;
                        }
                        if follow_rec {
                            self.draft.replay.bitrate_mbps =
                                self.draft.replay.recommended_bitrate_mbps(src_w, src_h);
                        }
                    }
                },
            );

            obs_divider(ui);

            // 10-bit HDR (`P010` BT.2020 PQ) capture & encoding toggle
            {
                let codec_ok =
                    matches!(self.draft.replay.codec, VideoCodec::Hevc | VideoCodec::Av1);
                let hw_10bit_ok = !matches!(status.state, EngineState::Running)
                    || status
                        .available_codecs
                        .supports_10bit(self.draft.replay.codec);
                let hdr_now = self.draft.replay.hdr_10bit;
                split_setting_row(
                    ui,
                    176.0,
                    |ui| {
                        ui.horizontal(|ui| {
                            field_label_tip(
                                ui,
                                "COLOR DEPTH / HDR",
                                "10-bit keeps true HDR highlights. 8-bit shares cleanest on Discord.",
                            );
                            if status.display_hdr_capable {
                                ui.add_space(6.0);
                                status_pill(ui, "HDR DISPLAY", EMERALD_BG, EMERALD_BORDER, EMERALD);
                            }
                        });
                        let hdr_note = if !codec_ok {
                            "10-bit HDR requires HEVC or AV1 video format."
                        } else if !hw_10bit_ok {
                            "Active GPU does not support 10-bit HDR for this video format."
                        } else if hdr_now {
                            "Captures true 10-bit HDR colors and highlights."
                        } else {
                            "Standard 8-bit SDR (widest compatibility for Discord & web)."
                        };
                        ui.label(RichText::new(hdr_note).font(FontId::monospace(10.0)).color(
                            if !codec_ok || !hw_10bit_ok {
                                AMBER
                            } else {
                                TEXT_LABEL
                            },
                        ));
                    },
                    |ui| {
                        let mut hdr_idx = usize::from(self.draft.replay.hdr_10bit && codec_ok);
                        ui.add_enabled_ui(codec_ok && hw_10bit_ok, |ui| {
                            if segmented_group_toned(
                                ui,
                                &mut hdr_idx,
                                &[
                                    ("8-BIT SDR", SegmentTone::Indigo),
                                    ("10-BIT HDR", SegmentTone::Emerald),
                                ],
                                84.0,
                                24.0,
                            ) {
                                self.draft.replay.hdr_10bit = hdr_idx == 1;
                            }
                        });
                    },
                );
            }
        });

        ui.add_space(12.0);

        let dirty = self.video_settings_dirty();
        let rec_locked = status.is_recording;
        let apply_enabled = dirty && !rec_locked;
        ui.horizontal(|ui| {
            let label = if rec_locked && dirty {
                "STOP RECORDING TO APPLY CHANGES"
            } else if dirty {
                "APPLY QUALITY & CAPTURE SETTINGS"
            } else {
                "QUALITY & CAPTURE UP TO DATE"
            };
            if ui
                .add_enabled(
                    apply_enabled,
                    egui::Button::new(
                        RichText::new(label)
                            .font(FontId::monospace(11.0))
                            .strong()
                            .color(if apply_enabled {
                                TEXT_WHITE
                            } else {
                                TEXT_LABEL
                            }),
                    )
                    .fill(if apply_enabled { INDIGO_SOLID } else { BG_CELL })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if apply_enabled {
                            INDIGO_BORDER
                        } else {
                            BORDER_GRID
                        },
                    ))
                    .corner_radius(CornerRadius::same(2))
                    .min_size(vec2(252.0, 32.0)),
                )
                .on_disabled_hover_text(if rec_locked {
                    "Stop active continuous recording before restarting the hardware encoder or changing source"
                } else {
                    "No pending video quality or source changes"
                })
                .clicked()
            {
                self.commit_config_now(Some("Quality & capture settings applied."));
                self.show_source_picker = false;
                self.source_cards.clear();
            }
            if dirty && sharp_button(ui, "REVERT", false, vec2(74.0, 32.0)).clicked() {
                let active = self.handle.config();
                self.draft.replay = active.replay;
                self.draft.target = active.target;
                self.manual_window_filter = match &self.draft.target {
                    CaptureTarget::WindowTitleContains(s) => s.clone(),
                    CaptureTarget::WindowApp { title_hint, .. } => title_hint.clone(),
                    _ => String::new(),
                };
            }
        });

        ui.add_space(12.0);

        // ── 7. Replay Buffer Length (15s – 20m, live resize), Long Clip & Short Clip ──
        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                mono_label_tip(
                    ui,
                    "REPLAY BUFFER LENGTH (UP TO 20 MIN)",
                    "How far back Save Clip reaches. Longer uses more buffer space.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "~{:.0} MB est. @ {} Mbps · {}",
                            self.draft.replay.estimated_ring_payload_mb(),
                            self.draft.replay.bitrate_mbps,
                            self.draft.replay.buffer_storage.label()
                        ))
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                });
            });
            ui.label(
                RichText::new(
                    "Rolling history kept in memory/cache · independent of Long & Short clip lengths",
                )
                .font(FontId::monospace(10.0))
                .color(TEXT_LABEL),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                let presets = [30_u16, 60, 120, 300, 600, 900, 1200];
                let mut p_idx = presets
                    .iter()
                    .position(|&s| s == self.draft.replay.lookback_secs)
                    .unwrap_or(99);
                if segmented_group_toned(
                    ui,
                    &mut p_idx,
                    &[
                        ("30S", SegmentTone::Indigo),
                        ("1M", SegmentTone::Indigo),
                        ("2M", SegmentTone::Indigo),
                        ("5M", SegmentTone::Indigo),
                        ("10M", SegmentTone::Indigo),
                        ("15M", SegmentTone::Indigo),
                        ("20M", SegmentTone::Indigo),
                    ],
                    44.0,
                    24.0,
                ) && let Some(&secs) = presets.get(p_idx)
                {
                    self.draft.replay.lookback_secs = secs;
                    self.commit_buffer_limits_live();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if sharp_button(ui, "+1M", false, vec2(40.0, 24.0)).clicked() {
                        self.draft.replay.lookback_secs = self
                            .draft
                            .replay
                            .lookback_secs
                            .saturating_add(60)
                            .min(MAX_LOOKBACK_SECS);
                        self.commit_buffer_limits_live();
                    }
                    if sharp_button(ui, "-1M", false, vec2(40.0, 24.0)).clicked() {
                        self.draft.replay.lookback_secs = self
                            .draft
                            .replay
                            .lookback_secs
                            .saturating_sub(60)
                            .max(MIN_LOOKBACK_SECS);
                        self.commit_buffer_limits_live();
                    }
                });
            });

            ui.add_space(8.0);
            let mut secs = f32::from(self.draft.replay.lookback_secs);
            let buf_resp = obs_slider(
                ui,
                &mut secs,
                f32::from(MIN_LOOKBACK_SECS)..=f32::from(MAX_LOOKBACK_SECS),
                |v| format_mm_ss(((v / 5.0).round() as u16) * 5),
            );
            if buf_resp.changed() {
                self.draft.replay.lookback_secs =
                    (((secs / 5.0).round() as u16) * 5).clamp(MIN_LOOKBACK_SECS, MAX_LOOKBACK_SECS);
                self.draft.clamp_long_clip_to_buffer();
            }
            if buf_resp.drag_stopped() || buf_resp.clicked() {
                self.commit_buffer_limits_live();
            }

            obs_divider(ui);

            // ── Independent Long Clip Length (15s ..= lookback_secs) ──────────────────
            let buf_max_secs = self
                .draft
                .replay
                .lookback_secs
                .clamp(MIN_LONG_CLIP_SECS, MAX_LOOKBACK_SECS);
            self.draft.clamp_long_clip_to_buffer();
            let long_hotkey_lbl = self.draft.save_hotkey.trim().to_string();
            ui.horizontal(|ui| {
                mono_label(
                    ui,
                    &format!(
                        "LONG CLIP LENGTH (UP TO {})",
                        format_compact_dur(buf_max_secs)
                    ),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} of {} buffer",
                            format_mm_ss(self.draft.long_clip_secs),
                            format_mm_ss(buf_max_secs)
                        ))
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                });
            });
            let long_desc = if long_hotkey_lbl.is_empty() {
                "Long highlight · independent slice from the tail of the replay buffer".to_string()
            } else {
                format!(
                    "Long highlight ({long_hotkey_lbl}) · independent slice from the tail of the replay buffer"
                )
            };
            ui.label(
                RichText::new(long_desc)
                    .font(FontId::monospace(10.0))
                    .color(TEXT_LABEL),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let long_presets: [(&str, u16); 7] = [
                    ("30S", 30),
                    ("1M", 60),
                    ("2M", 120),
                    ("5M", 300),
                    ("10M", 600),
                    ("15M", 900),
                    ("20M", 1200),
                ];
                let mut long_changed_commit = false;
                for (lbl, preset_secs) in long_presets {
                    let allowed = preset_secs <= buf_max_secs;
                    let selected = self.draft.long_clip_secs == preset_secs;
                    let (fill, stroke, text_col) = if !allowed {
                        (BG_OBSIDIAN, BORDER_GRID, Color32::from_rgb(72, 72, 88))
                    } else if selected {
                        (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
                    } else {
                        (BG_CELL, BORDER_GRID, TEXT_SECONDARY)
                    };
                    let btn = ui.add_enabled(
                        allowed,
                        egui::Button::new(
                            RichText::new(lbl)
                                .font(FontId::monospace(10.0))
                                .strong()
                                .color(text_col),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(1.0_f32, stroke))
                        .corner_radius(CornerRadius::ZERO)
                        .min_size(vec2(44.0, 24.0)),
                    );
                    let btn = if !allowed {
                        btn.on_disabled_hover_text(format!(
                            "Increase Replay Buffer Length to at least {} to use this preset",
                            format_compact_dur(preset_secs)
                        ))
                    } else {
                        btn
                    };
                    if btn.clicked() {
                        self.draft.long_clip_secs = preset_secs;
                        long_changed_commit = true;
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let is_full = self.draft.long_clip_secs == buf_max_secs;
                    if sharp_button(ui, "FULL BUF", is_full, vec2(74.0, 24.0))
                        .on_hover_text("Match full Replay Buffer Length")
                        .clicked()
                    {
                        self.draft.long_clip_secs = buf_max_secs;
                        long_changed_commit = true;
                    }
                });

                if long_changed_commit {
                    self.commit_config_now(None);
                }
            });

            ui.add_space(8.0);
            if buf_max_secs > MIN_LONG_CLIP_SECS {
                let mut l_secs = f32::from(self.draft.long_clip_secs);
                let l_resp = obs_slider(
                    ui,
                    &mut l_secs,
                    f32::from(MIN_LONG_CLIP_SECS)..=f32::from(buf_max_secs),
                    |v| {
                        format_mm_ss(
                            (((v / 5.0).round() as u16) * 5)
                                .clamp(MIN_LONG_CLIP_SECS, buf_max_secs),
                        )
                    },
                );
                if l_resp.changed() {
                    self.draft.long_clip_secs = (((l_secs / 5.0).round() as u16) * 5)
                        .clamp(MIN_LONG_CLIP_SECS, buf_max_secs);
                }
                if l_resp.drag_stopped() || l_resp.clicked() {
                    self.commit_config_now(None);
                }
            } else {
                ui.label(
                    RichText::new(
                        "Fixed at 00:15 (raise Replay Buffer Length above 15s for longer clips)",
                    )
                    .font(FontId::monospace(10.0))
                    .color(TEXT_LABEL),
                );
            }

            obs_divider(ui);

            let short_hotkey_lbl = self.draft.short_clip_hotkey.trim().to_string();
            split_setting_row(
                ui,
                184.0,
                |ui| {
                    mono_label(ui, "SHORT CLIP LENGTH (10–30S)");
                    let short_desc = if short_hotkey_lbl.is_empty() {
                        "Quick highlight · slices tail of replay buffer".to_string()
                    } else {
                        format!(
                            "Quick highlight ({short_hotkey_lbl}) · slices tail of replay buffer"
                        )
                    };
                    ui.label(
                        RichText::new(short_desc)
                            .font(FontId::monospace(10.0))
                            .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let presets = [10_u16, 15, 20, 30];
                    let mut p_idx = presets
                        .iter()
                        .position(|&s| s == self.draft.short_clip_secs)
                        .unwrap_or(99);
                    if segmented_group_toned(
                        ui,
                        &mut p_idx,
                        &[
                            ("10S", SegmentTone::Indigo),
                            ("15S", SegmentTone::Indigo),
                            ("20S", SegmentTone::Indigo),
                            ("30S", SegmentTone::Indigo),
                        ],
                        44.0,
                        24.0,
                    ) && let Some(&secs) = presets.get(p_idx)
                    {
                        self.draft.short_clip_secs = secs;
                        self.commit_config_now(None);
                    }
                },
            );
            ui.add_space(8.0);
            let mut s_secs = f32::from(self.draft.short_clip_secs);
            let s_resp = obs_slider(
                ui,
                &mut s_secs,
                f32::from(MIN_SHORT_CLIP_SECS)..=f32::from(MAX_SHORT_CLIP_SECS),
                |v| format!("{}s", v.round() as u16),
            );
            if s_resp.changed() {
                self.draft.short_clip_secs =
                    (s_secs.round() as u16).clamp(MIN_SHORT_CLIP_SECS, MAX_SHORT_CLIP_SECS);
            }
            if s_resp.drag_stopped() {
                self.commit_config_now(None);
            }
        });
    }

    pub(crate) fn render_hotkeys_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let mut commit_msg: Option<&'static str> = None;

        // Capture a live key combination when a row is listening.
        if let Some(slot) = self.recording_keybind
            && let Some(captured) = capture_egui_keybind(ui.ctx())
        {
            match captured {
                CapturedKeybind::Cancel => {
                    self.recording_keybind = None;
                }
                CapturedKeybind::Disable => {
                    let prev = slot.value(&self.draft).trim().to_string();
                    if !prev.is_empty() {
                        self.last_bound_keybinds.insert(slot, prev);
                    }
                    slot.value_mut(&mut self.draft).clear();
                    self.recording_keybind = None;
                    commit_msg = Some("Keybind disabled.");
                }
                CapturedKeybind::Shortcut(shortcut) => {
                    self.last_bound_keybinds.insert(slot, shortcut.clone());
                    *slot.value_mut(&mut self.draft) = shortcut;
                    self.recording_keybind = None;
                    commit_msg = Some("Keybind updated.");
                }
            }
        }

        let conflicts = status.conflicting_hotkeys(&self.draft);
        if !conflicts.is_empty() {
            let list = conflicts
                .iter()
                .map(|(lbl, key)| format!("{lbl} ({key})"))
                .collect::<Vec<_>>()
                .join(", ");
            Frame::NONE
                .fill(AMBER_BG)
                .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width((ui.available_width()).max(160.0));
                    ui.label(
                        RichText::new("Shortcut conflict")
                            .font(FontId::proportional(12.5))
                            .strong()
                            .color(AMBER),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(format!(
                            "Another app is already using {list}. Click a highlighted shortcut to rebind it or turn it off."
                        ))
                        .font(FontId::proportional(11.5))
                        .color(TEXT_SECONDARY),
                    );
                });
            ui.add_space(12.0);
        }

        let defaults = AppConfig::default();
        let any_non_default = KeybindSlot::ALL.iter().any(|&slot| {
            !slot
                .value(&self.draft)
                .trim()
                .eq_ignore_ascii_case(slot.value(&defaults))
        });

        let mut interacted_any_recorder = false;

        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                124.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 28.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Keybinds")
                                    .font(FontId::proportional(14.0))
                                    .strong()
                                    .color(TEXT_WHITE),
                            );
                        },
                    );
                },
                |ui| {
                    ui.add_enabled_ui(any_non_default, |ui| {
                        if ui_secondary_button(ui, "Reset defaults", 112.0)
                            .on_hover_text("Restore all default keybinds")
                            .clicked()
                        {
                            for &slot in KeybindSlot::ALL {
                                let default_val = slot.value(&defaults).to_string();
                                *slot.value_mut(&mut self.draft) = default_val;
                            }
                            self.last_bound_keybinds.clear();
                            self.recording_keybind = None;
                            self.custom_keybind_edit = None;
                            commit_msg = Some("Default keybinds restored.");
                        }
                    });
                },
            );

            for &slot in KeybindSlot::ALL {
                obs_divider(ui);

                let current = slot.value(&self.draft).trim().to_string();
                let is_enabled = !current.is_empty();
                let is_recording = self.recording_keybind == Some(slot);
                let has_conflict =
                    status.hotkeys_checked && is_enabled && !slot.is_registered(status);
                let row_label = slot.label(&self.draft);
                let row_tip = slot.tooltip();

                split_setting_row(
                    ui,
                    226.0,
                    |ui| {
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), 28.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let lbl_resp = ui.label(
                                    RichText::new(row_label)
                                        .font(FontId::proportional(13.0))
                                        .color(if is_enabled {
                                            TEXT_WHITE
                                        } else {
                                            TEXT_SECONDARY
                                        }),
                                );
                                if !row_tip.is_empty() {
                                    lbl_resp.on_hover_text(row_tip);
                                }
                                if has_conflict {
                                    ui_badge(ui, "In use", AMBER_BG, AMBER_BORDER, AMBER)
                                        .on_hover_text(
                                            "Another application already owns this shortcut. Rebind or turn it off.",
                                        );
                                }
                            },
                        );
                    },
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            // 1. Click-to-bind shortcut box (fixed width so all rows align cleanly)
                            let rec_resp = keybind_capture_button(
                                ui,
                                &current,
                                is_recording,
                                has_conflict,
                                144.0,
                            );
                            if rec_resp.hovered() || rec_resp.clicked() {
                                interacted_any_recorder = true;
                            }
                            if rec_resp.clicked() {
                                self.recording_keybind =
                                    if is_recording { None } else { Some(slot) };
                            }

                            // 2. Presets & custom shortcut popover button
                            let theme = active_theme(ui.ctx());
                            let menu_btn = icon_only_button(
                                ui,
                                WispIcon::ChevronDown,
                                12.0,
                                theme.icon_muted,
                                false,
                                vec2(26.0, 28.0),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Presets and custom shortcut");
                            if menu_btn.clicked() {
                                self.recording_keybind = None;
                                self.custom_keybind_edit = Some((slot, current.clone()));
                            }

                            egui::Popup::from_toggle_button_response(&menu_btn)
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                .gap(4.0)
                                .width(220.0)
                                .frame(
                                    Frame::NONE
                                        .fill(BG_SURFACE)
                                        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(Margin::same(8)),
                                )
                                .show(|ui| {
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    for &preset in slot.presets() {
                                        let active = current.eq_ignore_ascii_case(preset);
                                        if keybind_menu_option(ui, preset, active, true) {
                                            self.last_bound_keybinds
                                                .insert(slot, preset.to_string());
                                            *slot.value_mut(&mut self.draft) = preset.to_string();
                                            commit_msg = Some("Keybind updated.");
                                            egui::Popup::close_all(ui.ctx());
                                        }
                                    }

                                    obs_divider(ui);

                                    let edit_buf = match self.custom_keybind_edit {
                                        Some((s, ref mut text)) if s == slot => text,
                                        _ => {
                                            self.custom_keybind_edit =
                                                Some((slot, current.clone()));
                                            &mut self
                                                .custom_keybind_edit
                                                .as_mut()
                                                .expect("just initialized")
                                                .1
                                        }
                                    };

                                    let trimmed = edit_buf.trim().to_string();
                                    let valid =
                                        trimmed.is_empty() || parse_hotkey_spec(&trimmed).is_ok();
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let te = ui.add(
                                            egui::TextEdit::singleline(edit_buf)
                                                .font(FontId::monospace(11.0))
                                                .desired_width(136.0)
                                                .hint_text("e.g. PrintScreen"),
                                        );
                                        let enter_pressed = te.lost_focus()
                                            && ui.input(|i| i.key_pressed(Key::Enter));
                                        let apply_clicked = ui
                                            .add_enabled(
                                                valid,
                                                egui::Button::new(
                                                    RichText::new("Apply")
                                                        .font(FontId::proportional(11.5))
                                                        .color(if valid {
                                                            TEXT_WHITE
                                                        } else {
                                                            TEXT_LABEL
                                                        }),
                                                )
                                                .fill(if valid { INDIGO_SOLID } else { BG_CELL })
                                                .stroke(Stroke::new(
                                                    1.0_f32,
                                                    if valid { INDIGO_BORDER } else { BORDER_GRID },
                                                ))
                                                .corner_radius(CornerRadius::same(4))
                                                .min_size(vec2(54.0, 24.0)),
                                            )
                                            .on_hover_cursor(if valid {
                                                egui::CursorIcon::PointingHand
                                            } else {
                                                egui::CursorIcon::Default
                                            })
                                            .clicked();

                                        if (apply_clicked || enter_pressed) && valid {
                                            if trimmed.is_empty() {
                                                if !current.is_empty() {
                                                    self.last_bound_keybinds
                                                        .insert(slot, current.clone());
                                                }
                                                slot.value_mut(&mut self.draft).clear();
                                                commit_msg = Some("Keybind disabled.");
                                            } else {
                                                self.last_bound_keybinds
                                                    .insert(slot, trimmed.clone());
                                                *slot.value_mut(&mut self.draft) = trimmed;
                                                commit_msg = Some("Keybind updated.");
                                            }
                                            egui::Popup::close_all(ui.ctx());
                                        }
                                    });
                                    if !valid {
                                        ui.label(
                                            RichText::new("Use e.g. Ctrl+Shift+F9 or PrintScreen")
                                                .font(FontId::proportional(10.5))
                                                .color(AMBER),
                                        );
                                    }

                                    if is_enabled {
                                        obs_divider(ui);
                                        if keybind_menu_option(ui, "Disable keybind", false, false)
                                        {
                                            self.last_bound_keybinds.insert(slot, current.clone());
                                            slot.value_mut(&mut self.draft).clear();
                                            commit_msg = Some("Keybind disabled.");
                                            egui::Popup::close_all(ui.ctx());
                                        }
                                    }
                                });

                            ui.add_space(4.0);

                            // 3. Enable / disable toggle switch (far right)
                            let mut enabled_toggle = is_enabled;
                            let toggle_resp = ui_toggle_switch(ui, &mut enabled_toggle)
                                .on_hover_text(if is_enabled {
                                    "Disable keybind"
                                } else {
                                    "Enable keybind"
                                });
                            if toggle_resp.clicked() {
                                self.recording_keybind = None;
                                if enabled_toggle {
                                    let restored = self
                                        .last_bound_keybinds
                                        .get(&slot)
                                        .filter(|s| {
                                            !s.trim().is_empty() && parse_hotkey_spec(s).is_ok()
                                        })
                                        .cloned()
                                        .unwrap_or_else(|| slot.enable_fallback().to_string());
                                    *slot.value_mut(&mut self.draft) = restored;
                                    commit_msg = Some("Keybind enabled.");
                                } else {
                                    if !current.is_empty() {
                                        self.last_bound_keybinds.insert(slot, current.clone());
                                    }
                                    slot.value_mut(&mut self.draft).clear();
                                    commit_msg = Some("Keybind disabled.");
                                }
                            }
                        });
                    },
                );
            }
        });

        if self.recording_keybind.is_some()
            && !interacted_any_recorder
            && ui.input(|i| i.pointer.any_pressed())
        {
            self.recording_keybind = None;
        }

        if let Some(msg) = commit_msg {
            self.commit_config_now(Some(msg));
        }
    }

    pub(crate) fn render_tbd_games_tab(&mut self, ui: &mut egui::Ui) {
        if render_roadmap_card(
            ui,
            "GAMES & PER-TITLE PROFILES",
            "PLANNED",
            "Available today: Instant Replay captures any game window or monitor, and Valorant & CS2 (Beta) auto-clipping are ready under Settings → Auto-Clips. Per-game presets are planned.",
            &[
                "Automatic game detection with zero game injection",
                "Per-game quality, FPS, resolution, and replay buffer presets",
                "Auto-organize saved clips and screenshots into per-game folders",
                "Apex Legends passive auto-clipping adapter",
            ],
            Some("OPEN AUTO-CLIPS"),
        ) {
            self.settings_tab = SettingsTab::AutoClips;
        }
    }

    pub(crate) fn render_autoclips_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        // ── Game Icon Selector Strip ────────────────────────────────────────────────
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            for &game in AutoClipGame::ALL {
                let selected = self.selected_autoclip_game == game;
                let (state_text, state_color) = match game {
                    AutoClipGame::Valorant => {
                        if self.draft.valorant_auto_clip.enabled {
                            ("Enabled".to_string(), EMERALD)
                        } else {
                            ("Off".to_string(), TEXT_LABEL)
                        }
                    }
                    AutoClipGame::Cs2 => {
                        if !self.draft.cs2_auto_clip.enabled {
                            ("Off".to_string(), TEXT_LABEL)
                        } else {
                            cs2_status_summary(&status.cs2_gsi_status)
                        }
                    }
                };
                if autoclip_game_icon_tile(
                    ui,
                    game.icon_key(),
                    game.display_name(),
                    &state_text,
                    state_color,
                    selected,
                )
                .clicked()
                {
                    self.selected_autoclip_game = game;
                }
            }
        });

        ui.add_space(12.0);

        match self.selected_autoclip_game {
            AutoClipGame::Valorant => self.render_valorant_autoclip_panel(ui),
            AutoClipGame::Cs2 => self.render_cs2_autoclip_panel(ui, status),
        }
    }

    fn render_valorant_autoclip_panel(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;

        grid_panel(ui, |ui| {
            split_setting_row(
                ui,
                60.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Valorant")
                                    .font(FontId::proportional(14.5))
                                    .strong()
                                    .color(TEXT_WHITE),
                            )
                            .on_hover_text(
                                "Detects kills passively from captured frames with no game injection. Compatible with Streamer Mode and performance graphs.",
                            );
                        },
                    );
                },
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(44.0, 24.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if ui_toggle_switch(ui, &mut self.draft.valorant_auto_clip.enabled)
                                .on_hover_text(if self.draft.valorant_auto_clip.enabled {
                                    "Turn off Valorant auto-clips"
                                } else {
                                    "Turn on Valorant auto-clips"
                                })
                                .clicked()
                            {
                                changed = true;
                            }
                        },
                    );
                },
            );

            obs_divider(ui);

            split_setting_row(
                ui,
                168.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Triggers")
                                    .font(FontId::proportional(12.5))
                                    .strong()
                                    .color(TEXT_WHITE),
                            );
                        },
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui_compact_button(ui, "2K+", 46.0)
                            .on_hover_text("Select 2K through Ace plus knife and ability kills")
                            .clicked()
                        {
                            let v = &mut self.draft.valorant_auto_clip;
                            v.kill = false;
                            v.double_kill = true;
                            v.triple_kill = true;
                            v.quadra_kill = true;
                            v.ace = true;
                            v.death = false;
                            v.assist = false;
                            v.knife_kill = true;
                            v.utility_kill = true;
                            changed = true;
                        }
                        if ui_compact_button(ui, "All", 42.0).clicked() {
                            let v = &mut self.draft.valorant_auto_clip;
                            v.kill = true;
                            v.double_kill = true;
                            v.triple_kill = true;
                            v.quadra_kill = true;
                            v.ace = true;
                            v.death = true;
                            v.assist = true;
                            v.knife_kill = true;
                            v.utility_kill = true;
                            changed = true;
                        }
                        if ui_compact_button(ui, "Clear", 52.0).clicked() {
                            let v = &mut self.draft.valorant_auto_clip;
                            v.kill = false;
                            v.double_kill = false;
                            v.triple_kill = false;
                            v.quadra_kill = false;
                            v.ace = false;
                            v.death = false;
                            v.assist = false;
                            v.knife_kill = false;
                            v.utility_kill = false;
                            changed = true;
                        }
                    });
                },
            );
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let v = &mut self.draft.valorant_auto_clip;
                for (label, flag) in [
                    ("Kill", &mut v.kill),
                    ("Double kill", &mut v.double_kill),
                    ("Triple kill", &mut v.triple_kill),
                    ("Quadra kill", &mut v.quadra_kill),
                    ("Ace", &mut v.ace),
                ] {
                    if trigger_toggle_chip(ui, label, *flag) {
                        *flag = !*flag;
                        changed = true;
                    }
                }
            });
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let v = &mut self.draft.valorant_auto_clip;
                for (label, flag) in [
                    ("Knife kill", &mut v.knife_kill),
                    ("Ability kill", &mut v.utility_kill),
                    ("Assist", &mut v.assist),
                    ("Death", &mut v.death),
                ] {
                    if trigger_toggle_chip(ui, label, *flag) {
                        *flag = !*flag;
                        changed = true;
                    }
                }
            });

            if self.draft.valorant_auto_clip.enabled
                && !self.draft.valorant_auto_clip.any_event_enabled()
            {
                autoclip_empty_triggers_notice(ui);
            }

            obs_divider(ui);

            ui.label(
                RichText::new("Clip timing")
                    .font(FontId::proportional(12.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(8.0);

            changed |= timing_slider_row(
                ui,
                "Before event",
                "Seconds captured before the first kill or event.",
                &mut self.draft.valorant_auto_clip.pre_sec,
                4..=60,
            );
            ui.add_space(6.0);

            changed |= timing_slider_row(
                ui,
                "After event",
                "Seconds kept after the last kill. Shortened to 2 seconds when a round ends.",
                &mut self.draft.valorant_auto_clip.post_sec,
                2..=20,
            );
            ui.add_space(6.0);

            changed |= timing_slider_row(
                ui,
                "Merge window",
                "Maximum extra duration when combining chained kills into a single clip.",
                &mut self.draft.valorant_auto_clip.merge_window_sec,
                10..=90,
            );
        });

        if changed {
            self.commit_config_now(Some("Valorant auto-clip settings saved."));
        }
    }

    fn render_cs2_autoclip_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let mut cs2_changed = false;
        let detected_cs2 = self
            .cs2_detected_dir
            .get_or_insert_with(|| {
                replay_triggers::cs2::discover_cs2_install_dir(
                    self.draft.cs2_auto_clip.custom_cs2_dir.as_deref(),
                )
            })
            .clone();

        grid_panel(ui, |ui| {
            let cs2_active = self.draft.cs2_auto_clip.enabled;
            split_setting_row(
                ui,
                60.0,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new("Counter-Strike 2")
                                .font(FontId::proportional(14.5))
                                .strong()
                                .color(TEXT_WHITE),
                        )
                        .on_hover_text(
                            "Uses Valve Game State Integration locally on 127.0.0.1. Warmup and spectated teammates are ignored automatically.",
                        );
                        ui_badge(ui, "Beta", BG_CELL, BORDER_GRID, TEXT_SECONDARY).on_hover_text(
                            "Valve GSI listener and automatic config setup are live; additional game update testing is ongoing.",
                        );
                        if cs2_active
                            && let Some((badge_text, bg, bd, fg, tip)) =
                                cs2_status_badge(&status.cs2_gsi_status)
                        {
                            let resp = ui_badge(ui, &badge_text, bg, bd, fg);
                            if let Some(tip) = tip {
                                resp.on_hover_text(tip);
                            }
                        }
                    });
                },
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(44.0, 24.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if ui_toggle_switch(ui, &mut self.draft.cs2_auto_clip.enabled)
                                .on_hover_text(if self.draft.cs2_auto_clip.enabled {
                                    "Turn off Counter-Strike 2 auto-clips"
                                } else {
                                    "Turn on Counter-Strike 2 auto-clips"
                                })
                                .clicked()
                            {
                                cs2_changed = true;
                            }
                        },
                    );
                },
            );

            obs_divider(ui);

            split_setting_row(
                ui,
                220.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Triggers")
                                    .font(FontId::proportional(12.5))
                                    .strong()
                                    .color(TEXT_WHITE),
                            );
                        },
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui_compact_button(ui, "2K+", 46.0)
                            .on_hover_text("Select 2K through Ace plus special weapon kills")
                            .clicked()
                        {
                            let c = &mut self.draft.cs2_auto_clip;
                            c.kill = false;
                            c.double_kill = true;
                            c.triple_kill = true;
                            c.quadra_kill = true;
                            c.ace = true;
                            c.headshot = false;
                            c.knife_kill = true;
                            c.zeus_kill = true;
                            c.utility_kill = true;
                            c.mvp = false;
                            c.death = false;
                            cs2_changed = true;
                        }
                        if ui_compact_button(ui, "3K+", 46.0)
                            .on_hover_text("Select 3K through Ace plus special weapon kills")
                            .clicked()
                        {
                            let c = &mut self.draft.cs2_auto_clip;
                            c.kill = false;
                            c.double_kill = false;
                            c.triple_kill = true;
                            c.quadra_kill = true;
                            c.ace = true;
                            c.headshot = false;
                            c.knife_kill = true;
                            c.zeus_kill = true;
                            c.utility_kill = true;
                            c.mvp = false;
                            c.death = false;
                            cs2_changed = true;
                        }
                        if ui_compact_button(ui, "All", 42.0).clicked() {
                            let c = &mut self.draft.cs2_auto_clip;
                            c.kill = true;
                            c.double_kill = true;
                            c.triple_kill = true;
                            c.quadra_kill = true;
                            c.ace = true;
                            c.headshot = true;
                            c.knife_kill = true;
                            c.zeus_kill = true;
                            c.utility_kill = true;
                            c.mvp = true;
                            c.death = true;
                            cs2_changed = true;
                        }
                        if ui_compact_button(ui, "Clear", 52.0).clicked() {
                            let c = &mut self.draft.cs2_auto_clip;
                            c.kill = false;
                            c.double_kill = false;
                            c.triple_kill = false;
                            c.quadra_kill = false;
                            c.ace = false;
                            c.headshot = false;
                            c.knife_kill = false;
                            c.zeus_kill = false;
                            c.utility_kill = false;
                            c.mvp = false;
                            c.death = false;
                            cs2_changed = true;
                        }
                    });
                },
            );
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let c = &mut self.draft.cs2_auto_clip;
                for (label, flag) in [
                    ("Kill", &mut c.kill),
                    ("Double kill", &mut c.double_kill),
                    ("Triple kill", &mut c.triple_kill),
                    ("Quadra kill", &mut c.quadra_kill),
                    ("Ace", &mut c.ace),
                ] {
                    if trigger_toggle_chip(ui, label, *flag) {
                        *flag = !*flag;
                        cs2_changed = true;
                    }
                }
            });
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let c = &mut self.draft.cs2_auto_clip;
                for (label, flag) in [
                    ("Headshot", &mut c.headshot),
                    ("Knife kill", &mut c.knife_kill),
                    ("Zeus kill", &mut c.zeus_kill),
                    ("Utility kill", &mut c.utility_kill),
                    ("Round MVP", &mut c.mvp),
                    ("Death", &mut c.death),
                ] {
                    if trigger_toggle_chip(ui, label, *flag) {
                        *flag = !*flag;
                        cs2_changed = true;
                    }
                }
            });

            if self.draft.cs2_auto_clip.enabled && !self.draft.cs2_auto_clip.any_event_enabled() {
                autoclip_empty_triggers_notice(ui);
            }

            obs_divider(ui);

            ui.label(
                RichText::new("Clip timing")
                    .font(FontId::proportional(12.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(8.0);

            cs2_changed |= timing_slider_row(
                ui,
                "Before event",
                "Seconds captured before the first kill in a clip.",
                &mut self.draft.cs2_auto_clip.pre_sec,
                4..=60,
            );
            ui.add_space(6.0);

            cs2_changed |= timing_slider_row(
                ui,
                "After event",
                "Seconds kept after the last kill. Shortened to 3 seconds when a round ends.",
                &mut self.draft.cs2_auto_clip.post_sec,
                2..=20,
            );
            ui.add_space(6.0);

            cs2_changed |= timing_slider_row(
                ui,
                "Merge window",
                "Maximum extra duration when combining chained kills across a round.",
                &mut self.draft.cs2_auto_clip.merge_window_sec,
                10..=90,
            );

            obs_divider(ui);

            ui.label(
                RichText::new("Game State Integration")
                    .font(FontId::proportional(12.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(8.0);

            split_setting_row(
                ui,
                60.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 22.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Deathmatch streaks")
                                    .font(FontId::proportional(12.5))
                                    .color(TEXT_WHITE),
                            )
                            .on_hover_text(
                                "Track life streaks in Deathmatch. Resets on death; off by default to avoid frequent clips.",
                            );
                        },
                    );
                },
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(44.0, 22.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if ui_toggle_switch(ui, &mut self.draft.cs2_auto_clip.clip_deathmatch)
                                .clicked()
                            {
                                cs2_changed = true;
                            }
                        },
                    );
                },
            );
            ui.add_space(10.0);

            let path_lbl = match (&self.draft.cs2_auto_clip.custom_cs2_dir, &detected_cs2) {
                (Some(custom), _) => custom.display().to_string(),
                (None, Some(auto)) => auto.display().to_string(),
                (None, None) => "Not detected automatically".into(),
            };
            split_setting_row(
                ui,
                168.0,
                |ui| {
                    ui.label(
                        RichText::new("CS2 folder")
                            .font(FontId::proportional(12.5))
                            .color(TEXT_WHITE),
                    )
                    .on_hover_text(
                        "Wisp writes gamestate_integration_wisp.cfg into Counter-Strike 2's cfg directory. Restart CS2 once if it is already running.",
                    );
                    ui.label(
                        RichText::new(&path_lbl)
                            .font(FontId::monospace(10.0))
                            .color(if detected_cs2.is_some() {
                                TEXT_LABEL
                            } else {
                                AMBER
                            }),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if self.draft.cs2_auto_clip.custom_cs2_dir.is_some()
                            && ui_secondary_button(ui, "Auto", 56.0)
                                .on_hover_text("Revert to automatic Steam detection")
                                .clicked()
                        {
                            self.draft.cs2_auto_clip.custom_cs2_dir = None;
                            self.cs2_detected_dir = None;
                            cs2_changed = true;
                        }
                        if ui_secondary_button(ui, "Browse...", 84.0).clicked()
                            && let Some(folder) = rfd::FileDialog::new()
                                .set_title("Select Counter-Strike Global Offensive folder")
                                .pick_folder()
                        {
                            self.draft.cs2_auto_clip.custom_cs2_dir = Some(folder);
                            self.cs2_detected_dir = None;
                            cs2_changed = true;
                        }
                    });
                },
            );
            ui.add_space(10.0);

            let port_parsed = self
                .cs2_port_text
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&p| p >= MIN_CS2_GSI_PORT);
            split_setting_row(
                ui,
                168.0,
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new("Local port")
                                    .font(FontId::proportional(12.5))
                                    .color(TEXT_WHITE),
                            )
                            .on_hover_text(
                                "Localhost 127.0.0.1 port for Valve Game State Integration (default 47392). Change only if another tool uses this port.",
                            );
                        },
                    );
                    if port_parsed.is_none() {
                        ui.label(
                            RichText::new("Enter a port from 1024 to 65535")
                                .font(FontId::proportional(10.5))
                                .color(AMBER),
                        );
                    }
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.cs2_port_text)
                                .font(FontId::monospace(11.0))
                                .desired_width(82.0),
                        );
                        let dirty = port_parsed.is_some_and(|p| p != self.draft.cs2_auto_clip.port);
                        let apply_clicked =
                            dirty && ui_primary_compact_button(ui, "Apply", 64.0).clicked();
                        let enter_pressed =
                            dirty && edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if (apply_clicked || enter_pressed)
                            && let Some(p) = port_parsed
                        {
                            self.draft.cs2_auto_clip.port = p;
                            cs2_changed = true;
                        }
                    });
                },
            );
        });

        if cs2_changed {
            self.commit_config_now(Some("Counter-Strike 2 auto-clip settings saved."));
        }
    }
}

/// Every configurable global keybind row in Settings -> Keybinds.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum KeybindSlot {
    Overlay,
    CompanionOverlay,
    ShortClip,
    LongClip,
    Recording,
    Screenshot,
    Bookmark,
    MicMute,
    AudioProfile,
}

impl KeybindSlot {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Overlay,
        Self::CompanionOverlay,
        Self::ShortClip,
        Self::LongClip,
        Self::Recording,
        Self::Screenshot,
        Self::Bookmark,
        Self::MicMute,
        Self::AudioProfile,
    ];

    fn label(self, cfg: &AppConfig) -> String {
        match self {
            Self::Overlay => "Overlay".to_string(),
            Self::CompanionOverlay => "Companion overlay".to_string(),
            Self::ShortClip => format!("Short clip ({}s)", cfg.short_clip_secs),
            Self::LongClip => {
                let secs = cfg.effective_long_clip_secs();
                if secs >= 60 && secs.is_multiple_of(60) {
                    format!("Long clip ({}m)", secs / 60)
                } else {
                    format!("Long clip ({secs}s)")
                }
            }
            Self::Recording => "Recording".to_string(),
            Self::Screenshot => "Screenshot".to_string(),
            Self::Bookmark => "Bookmark".to_string(),
            Self::MicMute => "Mute microphone".to_string(),
            Self::AudioProfile => "Switch audio profile".to_string(),
        }
    }

    const fn tooltip(self) -> &'static str {
        match self {
            Self::Overlay => {
                "Show or hide the floating Wisp HUD. Games must use Windowed Fullscreen or Borderless to display it without Alt-Tabbing."
            }
            Self::CompanionOverlay => "Show or hide the companion analytics overlay.",
            Self::ShortClip => "Save a short clip from the replay buffer.",
            Self::LongClip => "Save a long clip from the replay buffer.",
            Self::Recording => "Start or stop continuous recording to disk.",
            Self::Screenshot => "Capture a PNG screenshot.",
            Self::Bookmark => "Drop a timestamp marker on the active replay timeline.",
            Self::MicMute => "Mute or restore your microphone globally.",
            Self::AudioProfile => "Cycle Gaming, Streaming, Clean VOD, and Meeting audio mixes.",
        }
    }

    const fn enable_fallback(self) -> &'static str {
        match self {
            Self::Overlay => "Alt+X",
            Self::CompanionOverlay => "Alt+C",
            Self::ShortClip => "Ctrl+Shift+F9",
            Self::LongClip => "Ctrl+Shift+F10",
            Self::Recording => "Ctrl+Shift+F8",
            Self::Screenshot => "Ctrl+Shift+F11",
            Self::Bookmark => "Ctrl+Shift+B",
            Self::MicMute => "Ctrl+Shift+M",
            Self::AudioProfile => "Ctrl+Shift+P",
        }
    }

    const fn presets(self) -> &'static [&'static str] {
        match self {
            Self::Overlay => &["Alt+X", "Alt+Z", "Ctrl+Shift+O", "F8"],
            Self::CompanionOverlay => &["Alt+C", "Alt+V", "Ctrl+Shift+C", "F6"],
            Self::ShortClip => &["Ctrl+Shift+F9", "Alt+F8", "F7"],
            Self::LongClip => &["Ctrl+Shift+F10", "Alt+F9", "F9"],
            Self::Recording => &["Ctrl+Shift+F8", "Alt+F10", "F10"],
            Self::Screenshot => &["Ctrl+Shift+F11", "Alt+F11", "PrintScreen"],
            Self::Bookmark => &["Ctrl+Shift+B", "Alt+B", "F12"],
            Self::MicMute => &["Ctrl+Shift+M", "Alt+M", "Ctrl+Alt+M"],
            Self::AudioProfile => &["Ctrl+Shift+P", "Alt+P", "Ctrl+Alt+P"],
        }
    }

    fn value(self, cfg: &AppConfig) -> &str {
        match self {
            Self::Overlay => &cfg.overlay_hotkey,
            Self::CompanionOverlay => &cfg.cope_overlay_hotkey,
            Self::ShortClip => &cfg.short_clip_hotkey,
            Self::LongClip => &cfg.save_hotkey,
            Self::Recording => &cfg.record_hotkey,
            Self::Screenshot => &cfg.screenshot_hotkey,
            Self::Bookmark => &cfg.bookmark_hotkey,
            Self::MicMute => &cfg.mic_mute_hotkey,
            Self::AudioProfile => &cfg.audio_profile_hotkey,
        }
    }

    fn value_mut(self, cfg: &mut AppConfig) -> &mut String {
        match self {
            Self::Overlay => &mut cfg.overlay_hotkey,
            Self::CompanionOverlay => &mut cfg.cope_overlay_hotkey,
            Self::ShortClip => &mut cfg.short_clip_hotkey,
            Self::LongClip => &mut cfg.save_hotkey,
            Self::Recording => &mut cfg.record_hotkey,
            Self::Screenshot => &mut cfg.screenshot_hotkey,
            Self::Bookmark => &mut cfg.bookmark_hotkey,
            Self::MicMute => &mut cfg.mic_mute_hotkey,
            Self::AudioProfile => &mut cfg.audio_profile_hotkey,
        }
    }

    const fn is_registered(self, status: &EngineStatus) -> bool {
        match self {
            Self::Overlay => status.overlay_hotkey_registered,
            Self::CompanionOverlay => status.cope_overlay_hotkey_registered,
            Self::ShortClip => status.short_clip_hotkey_registered,
            Self::LongClip => status.hotkey_registered,
            Self::Recording => status.record_hotkey_registered,
            Self::Screenshot => status.screenshot_hotkey_registered,
            Self::Bookmark => status.bookmark_hotkey_registered,
            Self::MicMute => status.mic_mute_hotkey_registered,
            Self::AudioProfile => status.audio_profile_hotkey_registered,
        }
    }
}

/// Games that currently support live auto-clipping triggers in Wisp.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum AutoClipGame {
    #[default]
    Valorant,
    Cs2,
}

impl AutoClipGame {
    pub(crate) const ALL: &'static [Self] = &[Self::Valorant, Self::Cs2];

    pub(crate) fn default_for_config(cfg: &AppConfig) -> Self {
        if cfg.cs2_auto_clip.enabled && !cfg.valorant_auto_clip.enabled {
            Self::Cs2
        } else {
            Self::Valorant
        }
    }

    pub(crate) const fn icon_key(self) -> &'static str {
        match self {
            Self::Valorant => "Valorant",
            Self::Cs2 => "CS2",
        }
    }

    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::Valorant => "Valorant",
            Self::Cs2 => "Counter-Strike 2",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CapturedKeybind {
    Cancel,
    Disable,
    Shortcut(String),
}

fn format_captured_keybind(modifiers: egui::Modifiers, key: Key) -> Option<CapturedKeybind> {
    if key == Key::Escape {
        return Some(CapturedKeybind::Cancel);
    }
    if matches!(key, Key::Backspace | Key::Delete)
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.shift
    {
        return Some(CapturedKeybind::Disable);
    }
    let key_name = egui_key_to_hotkey_name(key)?;
    let mut parts = Vec::with_capacity(4);
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    parts.push(key_name);
    let combo = parts.join("+");
    parse_hotkey_spec(&combo)
        .ok()
        .map(|_| CapturedKeybind::Shortcut(combo))
}

fn capture_egui_keybind(ctx: &egui::Context) -> Option<CapturedKeybind> {
    ctx.input(|i| {
        for event in &i.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = event
                && let Some(captured) = format_captured_keybind(*modifiers, *key)
            {
                return Some(captured);
            }
        }
        None
    })
}

const fn egui_key_to_hotkey_name(key: Key) -> Option<&'static str> {
    match key {
        Key::A => Some("A"),
        Key::B => Some("B"),
        Key::C => Some("C"),
        Key::D => Some("D"),
        Key::E => Some("E"),
        Key::F => Some("F"),
        Key::G => Some("G"),
        Key::H => Some("H"),
        Key::I => Some("I"),
        Key::J => Some("J"),
        Key::K => Some("K"),
        Key::L => Some("L"),
        Key::M => Some("M"),
        Key::N => Some("N"),
        Key::O => Some("O"),
        Key::P => Some("P"),
        Key::Q => Some("Q"),
        Key::R => Some("R"),
        Key::S => Some("S"),
        Key::T => Some("T"),
        Key::U => Some("U"),
        Key::V => Some("V"),
        Key::W => Some("W"),
        Key::X => Some("X"),
        Key::Y => Some("Y"),
        Key::Z => Some("Z"),
        Key::Num0 => Some("0"),
        Key::Num1 => Some("1"),
        Key::Num2 => Some("2"),
        Key::Num3 => Some("3"),
        Key::Num4 => Some("4"),
        Key::Num5 => Some("5"),
        Key::Num6 => Some("6"),
        Key::Num7 => Some("7"),
        Key::Num8 => Some("8"),
        Key::Num9 => Some("9"),
        Key::F1 => Some("F1"),
        Key::F2 => Some("F2"),
        Key::F3 => Some("F3"),
        Key::F4 => Some("F4"),
        Key::F5 => Some("F5"),
        Key::F6 => Some("F6"),
        Key::F7 => Some("F7"),
        Key::F8 => Some("F8"),
        Key::F9 => Some("F9"),
        Key::F10 => Some("F10"),
        Key::F11 => Some("F11"),
        Key::F12 => Some("F12"),
        Key::F13 => Some("F13"),
        Key::F14 => Some("F14"),
        Key::F15 => Some("F15"),
        Key::F16 => Some("F16"),
        Key::F17 => Some("F17"),
        Key::F18 => Some("F18"),
        Key::F19 => Some("F19"),
        Key::F20 => Some("F20"),
        Key::F21 => Some("F21"),
        Key::F22 => Some("F22"),
        Key::F23 => Some("F23"),
        Key::F24 => Some("F24"),
        Key::Tab => Some("Tab"),
        Key::Backtick => Some("`"),
        Key::Insert => Some("Insert"),
        Key::Home => Some("Home"),
        Key::End => Some("End"),
        Key::PageUp => Some("PageUp"),
        Key::PageDown => Some("PageDown"),
        _ => None,
    }
}

fn cs2_status_summary(status: &Cs2GsiStatus) -> (String, Color32) {
    match status {
        Cs2GsiStatus::Connected { map, .. } => {
            if map.is_empty() {
                ("Connected".to_string(), EMERALD)
            } else {
                (format!("Live ({map})"), EMERALD)
            }
        }
        Cs2GsiStatus::Ready {
            needs_restart: false,
            ..
        } => ("Enabled".to_string(), EMERALD),
        Cs2GsiStatus::Ready {
            needs_restart: true,
            ..
        } => ("Restart CS2".to_string(), AMBER),
        Cs2GsiStatus::GameNotFound => ("CS2 not found".to_string(), AMBER),
        Cs2GsiStatus::PortInUse { .. } => ("Port busy".to_string(), CRIMSON),
        Cs2GsiStatus::ConfigWriteFailed { .. } => ("Config error".to_string(), CRIMSON),
        Cs2GsiStatus::Disabled => ("Off".to_string(), TEXT_LABEL),
    }
}

fn cs2_status_badge(
    status: &Cs2GsiStatus,
) -> Option<(String, Color32, Color32, Color32, Option<String>)> {
    match status {
        Cs2GsiStatus::Connected { map, round, .. } => {
            let label = if map.is_empty() {
                "Connected".to_string()
            } else if *round > 0 {
                format!("Live on {map} (R{round})")
            } else {
                format!("Live on {map}")
            };
            Some((label, EMERALD_BG, EMERALD_BORDER, EMERALD, None))
        }
        Cs2GsiStatus::Ready {
            port,
            needs_restart: true,
            ..
        } => Some((
            "Restart CS2".to_string(),
            AMBER_BG,
            AMBER_BORDER,
            AMBER,
            Some(format!(
                "Config installed for port {port}. Restart Counter-Strike 2 to connect."
            )),
        )),
        Cs2GsiStatus::Ready {
            needs_restart: false,
            ..
        }
        | Cs2GsiStatus::Disabled => None,
        Cs2GsiStatus::GameNotFound => Some((
            "CS2 not found".to_string(),
            AMBER_BG,
            AMBER_BORDER,
            AMBER,
            Some("Select your Counter-Strike 2 folder below.".to_string()),
        )),
        Cs2GsiStatus::PortInUse { port } => Some((
            format!("Port {port} busy"),
            CRIMSON_BG,
            CRIMSON_BORDER,
            CRIMSON,
            Some("Change the local port below to an unused port.".to_string()),
        )),
        Cs2GsiStatus::ConfigWriteFailed { detail } => Some((
            "Config error".to_string(),
            CRIMSON_BG,
            CRIMSON_BORDER,
            CRIMSON,
            Some(sanitize_ui_diagnostic_text(detail)),
        )),
    }
}

fn ui_toggle_switch(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        *value = !*value;
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (track_fill, track_stroke, thumb_fill) = if *value {
            (
                if hovered {
                    INDIGO_SOLID_HOVER
                } else {
                    INDIGO_SOLID
                },
                INDIGO_BORDER,
                TEXT_WHITE,
            )
        } else {
            (
                if hovered { BG_CELL_HOVER } else { BG_CELL },
                if hovered { INDIGO_BORDER } else { BORDER_GRID },
                if hovered { TEXT_SECONDARY } else { TEXT_LABEL },
            )
        };
        let p = ui.painter();
        let radius = rect.height() * 0.5;
        p.rect_filled(rect, CornerRadius::same(radius as u8), track_fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(radius as u8),
            Stroke::new(1.0_f32, track_stroke),
            egui::StrokeKind::Inside,
        );
        let thumb_r = radius - 3.0;
        let thumb_x = if *value {
            rect.right() - radius
        } else {
            rect.left() + radius
        };
        p.circle_filled(pos2(thumb_x, rect.center().y), thumb_r, thumb_fill);
    }
    resp
}

fn ui_secondary_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    let enabled = ui.is_enabled();
    let resp = ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::proportional(12.0))
                .color(if enabled { TEXT_SECONDARY } else { TEXT_LABEL }),
        )
        .fill(BG_CELL)
        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(min_w, 28.0)),
    );
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn ui_compact_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::proportional(11.5))
                .color(TEXT_SECONDARY),
        )
        .fill(BG_CELL)
        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(min_w, 24.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ui_primary_compact_button(ui: &mut egui::Ui, label: &str, min_w: f32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::proportional(11.5))
                .strong()
                .color(TEXT_WHITE),
        )
        .fill(INDIGO_SOLID)
        .stroke(Stroke::new(1.0_f32, INDIGO_BORDER))
        .corner_radius(CornerRadius::same(4))
        .min_size(vec2(min_w, 24.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ui_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
) -> egui::Response {
    Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(FontId::proportional(10.5))
                    .strong()
                    .color(fg),
            )
        })
        .response
}

fn keybind_capture_button(
    ui: &mut egui::Ui,
    current: &str,
    recording: bool,
    has_conflict: bool,
    width: f32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let is_empty = current.is_empty();

    let (fill, stroke, text_col) = if recording {
        (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
    } else if has_conflict {
        (AMBER_BG, AMBER_BORDER, AMBER)
    } else if hovered {
        (BG_CELL_HOVER, INDIGO_BORDER, TEXT_WHITE)
    } else if is_empty {
        (BG_OBSIDIAN, BORDER_GRID, TEXT_LABEL)
    } else {
        (BG_CELL, BORDER_GRID, TEXT_WHITE)
    };

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(4), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, stroke),
            egui::StrokeKind::Inside,
        );
        let (display, font) = if recording {
            ("Press keys...", FontId::proportional(11.5))
        } else if is_empty {
            ("Disabled", FontId::proportional(11.5))
        } else {
            (current, FontId::monospace(11.0))
        };
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            display,
            font,
            text_col,
        );
    }

    resp.on_hover_text(if recording {
        "Press a key combination, Backspace to disable, or Esc to cancel"
    } else {
        "Click and press a key combination to rebind"
    })
}

fn keybind_menu_option(ui: &mut egui::Ui, label: &str, active: bool, monospace: bool) -> bool {
    let w = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if active {
            INDIGO_TINT
        } else if resp.hovered() {
            BG_CELL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(4), fill);
        }
        let font = if monospace {
            FontId::monospace(11.0)
        } else {
            FontId::proportional(12.0)
        };
        let fg = if active || resp.hovered() {
            TEXT_WHITE
        } else {
            TEXT_SECONDARY
        };
        p.text(
            pos2(rect.left() + 8.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
        if active {
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(rect.right() - 12.0, rect.center().y),
                12.0,
                WispIcon::Check,
                active_theme(ui.ctx()).icon_accent,
            );
        }
    }
    resp.clicked()
}

fn autoclip_game_icon_tile(
    ui: &mut egui::Ui,
    icon_key: &str,
    name: &str,
    status_text: &str,
    status_color: Color32,
    selected: bool,
) -> egui::Response {
    let tile_size = vec2(204.0, 56.0);
    let (rect, resp) = ui.allocate_exact_size(tile_size, Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if selected {
            INDIGO_TINT
        } else if hovered {
            BG_CELL_HOVER
        } else {
            BG_SURFACE
        };
        let border = if selected {
            INDIGO_BORDER
        } else if hovered {
            Color32::from_rgb(56, 56, 76)
        } else {
            BORDER_GRID
        };
        let stroke_w = if selected { 1.5_f32 } else { 1.0_f32 };

        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(stroke_w, border),
            egui::StrokeKind::Inside,
        );

        let icon_rect = Rect::from_min_size(
            pos2(rect.left() + 10.0, rect.center().y - 18.0),
            vec2(36.0, 36.0),
        );
        paint_game_icon(p, ui.ctx(), icon_rect, icon_key);

        let text_x = icon_rect.right() + 10.0;
        p.text(
            pos2(text_x, rect.center().y - 8.0),
            egui::Align2::LEFT_CENTER,
            name,
            FontId::proportional(13.0),
            if selected || hovered {
                TEXT_WHITE
            } else {
                TEXT_SECONDARY
            },
        );
        p.text(
            pos2(text_x, rect.center().y + 10.0),
            egui::Align2::LEFT_CENTER,
            status_text,
            FontId::proportional(11.0),
            status_color,
        );
    }

    resp
}

fn trigger_toggle_chip(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    let font = FontId::proportional(12.0);
    let text_w = ui.fonts(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), TEXT_WHITE)
            .size()
            .x
    });
    // Reserve consistent width for the checkmark slot so toggling never causes layout shift.
    let chip_w = (text_w + 38.0).ceil().max(84.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(chip_w, 32.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if enabled {
            INDIGO_TINT
        } else if hovered {
            BG_CELL_HOVER
        } else {
            BG_CELL
        };
        let border = if enabled {
            INDIGO_BORDER
        } else if hovered {
            Color32::from_rgb(56, 56, 76)
        } else {
            BORDER_GRID
        };
        let fg = if enabled || hovered {
            TEXT_WHITE
        } else {
            TEXT_SECONDARY
        };

        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(4), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );

        let icon_center = pos2(rect.left() + 14.0, rect.center().y);
        if enabled {
            paint_icon_centered(
                p,
                ui.ctx(),
                icon_center,
                12.0,
                WispIcon::Check,
                active_theme(ui.ctx()).icon_accent,
            );
        } else {
            p.circle_stroke(icon_center, 4.5, Stroke::new(1.0_f32, BORDER_GRID));
        }

        p.text(
            pos2(rect.left() + 26.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    }

    resp.clicked()
}

fn autoclip_empty_triggers_notice(ui: &mut egui::Ui) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        icon_widget(
            ui,
            WispIcon::AlertTriangle,
            13.0,
            active_theme(ui.ctx()).icon_warning,
        );
        ui.label(
            RichText::new("Select at least one trigger to record auto-clips.")
                .font(FontId::proportional(11.5))
                .color(AMBER),
        );
    });
}

fn timing_slider_row<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    title: &str,
    tooltip: &str,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
) -> bool {
    let mut commit = false;
    split_setting_row(
        ui,
        220.0,
        |ui| {
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), 22.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(title)
                            .font(FontId::proportional(12.5))
                            .color(TEXT_WHITE),
                    )
                    .on_hover_text(tooltip);
                },
            );
        },
        |ui| {
            let mut val = *value;
            let resp = ui.add(egui::Slider::new(&mut val, range).suffix(" s"));
            if resp.changed() {
                *value = val;
            }
            if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                commit = true;
            }
        },
    );
    commit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_keybinds_format_shortcuts_cancel_and_disable() {
        assert_eq!(
            format_captured_keybind(egui::Modifiers::NONE, Key::Escape),
            Some(CapturedKeybind::Cancel)
        );
        assert_eq!(
            format_captured_keybind(egui::Modifiers::NONE, Key::Backspace),
            Some(CapturedKeybind::Disable)
        );
        assert_eq!(
            format_captured_keybind(egui::Modifiers::NONE, Key::Delete),
            Some(CapturedKeybind::Disable)
        );
        assert_eq!(
            format_captured_keybind(
                egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..egui::Modifiers::NONE
                },
                Key::F10,
            ),
            Some(CapturedKeybind::Shortcut("Ctrl+Shift+F10".to_string()))
        );
        assert_eq!(
            format_captured_keybind(
                egui::Modifiers {
                    alt: true,
                    ..egui::Modifiers::NONE
                },
                Key::X,
            ),
            Some(CapturedKeybind::Shortcut("Alt+X".to_string()))
        );
        assert_eq!(
            format_captured_keybind(egui::Modifiers::NONE, Key::Space),
            None
        );
    }

    #[test]
    fn keybind_slot_fallbacks_and_presets_are_all_valid() {
        let mut cfg = AppConfig::default();
        for &slot in KeybindSlot::ALL {
            assert!(
                parse_hotkey_spec(slot.enable_fallback()).is_ok(),
                "fallback for {slot:?} must parse cleanly"
            );
            for &preset in slot.presets() {
                assert!(
                    parse_hotkey_spec(preset).is_ok(),
                    "preset {preset} for {slot:?} must parse cleanly"
                );
            }
            slot.value_mut(&mut cfg).clear();
            assert!(slot.value(&cfg).is_empty());
        }
        assert_eq!(cfg.validate(), Ok(()));
    }

    #[test]
    fn autoclip_game_defaults_to_enabled_game() {
        let mut cfg = AppConfig::default();
        assert_eq!(
            AutoClipGame::default_for_config(&cfg),
            AutoClipGame::Valorant
        );
        cfg.cs2_auto_clip.enabled = true;
        assert_eq!(AutoClipGame::default_for_config(&cfg), AutoClipGame::Cs2);
        cfg.valorant_auto_clip.enabled = true;
        assert_eq!(
            AutoClipGame::default_for_config(&cfg),
            AutoClipGame::Valorant
        );
    }

    #[test]
    fn initial_tab_and_unbound_keybind_labels_format_cleanly() {
        assert_eq!(InitialTab::parse("keybinds"), InitialTab::Hotkeys);
        assert_eq!(InitialTab::parse("hotkeys"), InitialTab::Hotkeys);
        assert_eq!(InitialTab::parse("capture-hotkeys"), InitialTab::Hotkeys);
        assert_eq!(
            format_label_with_keybind("Take Screenshot", ""),
            "Take Screenshot"
        );
        assert_eq!(
            format_label_with_keybind("Take Screenshot", "   "),
            "Take Screenshot"
        );
        assert_eq!(
            format_label_with_keybind("Take Screenshot", "PrintScreen"),
            "Take Screenshot (PrintScreen)"
        );
    }

    #[test]
    fn keybind_and_autoclip_widgets_render_headlessly_without_panic() {
        let ctx = egui::Context::default();
        let mut enabled = true;
        let mut pre_sec: u16 = 15;

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ui_toggle_switch(ui, &mut enabled);
                let _ = keybind_capture_button(ui, "Ctrl+Shift+F10", false, false, 144.0);
                let _ = keybind_capture_button(ui, "", false, false, 144.0);
                let _ = keybind_capture_button(ui, "Alt+X", true, true, 144.0);
                let _ =
                    autoclip_game_icon_tile(ui, "Valorant", "Valorant", "Enabled", EMERALD, true);
                let _ = autoclip_game_icon_tile(
                    ui,
                    "CS2",
                    "Counter-Strike 2",
                    "Off",
                    TEXT_LABEL,
                    false,
                );
                let _ = trigger_toggle_chip(ui, "Double kill", true);
                let _ = trigger_toggle_chip(ui, "Headshot", false);
                let _ = timing_slider_row(ui, "Before event", "Tip", &mut pre_sec, 4..=60);
            });
        });

        assert_eq!(
            cs2_status_badge(&Cs2GsiStatus::Disabled),
            None,
            "disabled CS2 must not show a status badge"
        );
        assert_eq!(
            cs2_status_badge(&Cs2GsiStatus::Ready {
                port: 47392,
                cfg_installed: true,
                needs_restart: false,
            }),
            None,
            "ready CS2 without restart needed must not show a noisy badge"
        );
        let restart_badge = cs2_status_badge(&Cs2GsiStatus::Ready {
            port: 47392,
            cfg_installed: true,
            needs_restart: true,
        })
        .expect("restart-needed status should surface an exception badge");
        assert_eq!(restart_badge.0, "Restart CS2");
    }
}
