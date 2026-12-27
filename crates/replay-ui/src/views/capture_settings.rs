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
            }

            obs_divider(ui);

            // ── 4. Bitrate (Mbps) ───────────────────────────────────────────────────
            field_label(ui, "BITRATE");
            ui.add_space(4.0);
            let mut br = self.draft.replay.bitrate_mbps as f32;
            if obs_slider(ui, &mut br, 5.0..=150.0, |v| {
                format!("{} Mbps", v.round() as u32)
            })
            .changed()
            {
                self.draft.replay.bitrate_mbps = br.round() as u32;
            }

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

            // Monitor selector + Discord-style source picker trigger
            split_setting_row(
                ui,
                304.0,
                |ui| {
                    field_label(ui, "MONITOR");
                    ui.label(
                        RichText::new(
                            "HDR monitors are converted to normal colours automatically.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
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
                        CaptureTarget::WindowTitleContains(_) => {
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
                        if let CaptureTarget::WindowTitleContains(ref s) = target {
                            self.manual_window_filter = s.clone();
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
                        self.draft.replay.codec = codecs[c_idx];
                        if self.draft.replay.codec == VideoCodec::H264 {
                            self.draft.replay.hdr_10bit = false;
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
            let long_hotkey_lbl = self.draft.save_hotkey.clone();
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
            ui.label(
                RichText::new(format!(
                    "Long highlight ({long_hotkey_lbl}) · independent slice from the tail of the replay buffer"
                ))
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

            let short_hotkey_lbl = self.draft.short_clip_hotkey.clone();
            split_setting_row(
                ui,
                184.0,
                |ui| {
                    mono_label(ui, "SHORT CLIP LENGTH (10–30S)");
                    ui.label(
                        RichText::new(format!(
                            "Quick highlight ({short_hotkey_lbl}) · slices tail of replay buffer"
                        ))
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
                .corner_radius(CornerRadius::same(3))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("GLOBAL HOTKEY CONFLICT · {list}"))
                            .font(FontId::monospace(10.5))
                            .strong()
                            .color(AMBER),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(
                            "Windows reported that another application (for example NVIDIA, AMD, or Discord overlay) already owns this shortcut. Choose a different preset or type a custom key combo below.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_SECONDARY),
                    );
                });
            ui.add_space(10.0);
        }

        grid_panel(ui, |ui| {
            mono_label(ui, "CAPTURE HOTKEYS (ZERO INJECTION · ANTI-CHEAT SAFE)");
            ui.add_space(10.0);

            let mut commit_msg: Option<&'static str> = None;

            if render_hotkey_row(
                ui,
                "OVERLAY TOGGLE",
                !status.hotkeys_checked || status.overlay_hotkey_registered,
                &mut self.draft.overlay_hotkey,
                &["Alt+X", "Alt+Z", "Ctrl+Shift+O", "F8"],
            ) {
                commit_msg = Some("Overlay hotkey updated.");
            }
            obs_divider(ui);

            if render_hotkey_row(
                ui,
                "VALORANT MALD OVERLAY · EXPERIMENTAL",
                !status.hotkeys_checked || status.cope_overlay_hotkey_registered,
                &mut self.draft.cope_overlay_hotkey,
                &["Alt+C", "Alt+V", "Ctrl+Shift+C", "F6"],
            ) {
                commit_msg = Some("Valorant MALD overlay hotkey updated.");
            }
            obs_divider(ui);

            let short_title = format!("SHORT CLIP ({}S)", self.draft.short_clip_secs);
            if render_hotkey_row(
                ui,
                &short_title,
                !status.hotkeys_checked || status.short_clip_hotkey_registered,
                &mut self.draft.short_clip_hotkey,
                &["Ctrl+Shift+F9", "Alt+F8", "F7"],
            ) {
                commit_msg = Some("Short clip hotkey updated.");
            }
            obs_divider(ui);

            let long_title = format!(
                "LONG CLIP ({})",
                format_compact_dur(self.draft.effective_long_clip_secs())
            );
            if render_hotkey_row(
                ui,
                &long_title,
                !status.hotkeys_checked || status.hotkey_registered,
                &mut self.draft.save_hotkey,
                &["Ctrl+Shift+F10", "Alt+F9", "F9"],
            ) {
                commit_msg = Some("Long clip hotkey updated.");
            }
            obs_divider(ui);

            if render_hotkey_row(
                ui,
                "CONTINUOUS RECORDING (START / STOP)",
                status.record_hotkey_registered,
                &mut self.draft.record_hotkey,
                &["Ctrl+Shift+F8", "Alt+F10", "F10"],
            ) {
                commit_msg = Some("Continuous recording hotkey updated.");
            }
            obs_divider(ui);

            if render_hotkey_row(
                ui,
                "SCREENSHOT (PNG)",
                !status.hotkeys_checked || status.screenshot_hotkey_registered,
                &mut self.draft.screenshot_hotkey,
                &["Ctrl+Shift+F11", "Alt+F11", "PrintScreen"],
            ) {
                commit_msg = Some("Screenshot hotkey updated.");
            }
            obs_divider(ui);

            if render_hotkey_row(
                ui,
                "BOOKMARK MARKER",
                !status.hotkeys_checked || status.bookmark_hotkey_registered,
                &mut self.draft.bookmark_hotkey,
                &["Ctrl+Shift+B", "Alt+B", "F12"],
            ) {
                commit_msg = Some("Bookmark hotkey updated.");
            }
            obs_divider(ui);

            if render_optional_hotkey_row(
                ui,
                "MUTE / UNMUTE MIC",
                "Mutes or restores your mic globally without opening Wisp.",
                status.mic_mute_hotkey_registered,
                &mut self.draft.mic_mute_hotkey,
                &["Ctrl+Shift+M", "Alt+M", "Ctrl+Alt+M"],
            ) {
                commit_msg = Some("Mic mute hotkey updated.");
            }
            obs_divider(ui);

            if render_optional_hotkey_row(
                ui,
                "SWITCH AUDIO PROFILE",
                "Cycles Gaming, Streaming, Clean VOD, and Meeting audio mixes.",
                status.audio_profile_hotkey_registered,
                &mut self.draft.audio_profile_hotkey,
                &["Ctrl+Shift+P", "Alt+P", "Ctrl+Alt+P"],
            ) {
                commit_msg = Some("Audio profile hotkey updated.");
            }

            if let Some(msg) = commit_msg {
                self.commit_config_now(Some(msg));
            }
        });
    }

    pub(crate) fn render_tbd_games_tab(&self, ui: &mut egui::Ui) {
        render_roadmap_card(
            ui,
            "GAMES & PER-TITLE PROFILES",
            "INCOMPLETE · PLANNED",
            "Works today: Instant Replay works on any game window or monitor, plus Valorant & CS2 (Beta) in Auto-Clips. Still planned: per-game recording presets & automatic profile switching.",
            &[
                "Automatic game detection with zero game injection",
                "Per-game quality, FPS, resolution, and replay buffer presets (e.g. Valorant 160 FPS vs casual 60 FPS)",
                "Auto-organize saved clips and screenshots into per-game folders",
                "Apex Legends auto-clipping support (INCOMPLETE · PLANNED)",
            ],
        );
    }

    pub(crate) fn render_autoclips_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let mut changed = false;

        // ── Valorant Zero-Injection Auto-Clipping Card ──────────────────────────────
        grid_panel(ui, |ui| {
            let active = self.draft.valorant_auto_clip.enabled;
            split_setting_row(
                ui,
                104.0,
                |ui| {
                    ui.horizontal(|ui| {
                        mono_label(ui, "VALORANT AUTO-CLIPPING");
                        ui.add_space(6.0);
                        Frame::NONE
                            .fill(if active { EMERALD_BG } else { BG_CELL })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if active { EMERALD_BORDER } else { BORDER_GRID },
                            ))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("ZERO-INJECTION · PASSIVE ROI")
                                        .font(FontId::monospace(9.0))
                                        .strong()
                                        .color(if active { EMERALD } else { TEXT_LABEL }),
                                );
                            });
                    });
                    ui.label(
                        RichText::new(
                            "Detects kills passively from your screen with zero game injection · Vanguard-safe · 0% cost when off",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.valorant_auto_clip.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        46.0,
                        24.0,
                    ) {
                        self.draft.valorant_auto_clip.enabled = idx == 0;
                        changed = true;
                    }
                },
            );

            obs_divider(ui);

            ui.horizontal(|ui| {
                field_label(ui, "EVENT TRIGGERS");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if sharp_button(ui, "CLEAR", false, vec2(52.0, 22.0)).clicked() {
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
                    if sharp_button(ui, "EVERYTHING", false, vec2(84.0, 22.0)).clicked() {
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
                    if sharp_button(ui, "2K+ & SPECIALS", false, vec2(106.0, 22.0)).clicked() {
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
                });
            });
            ui.add_space(6.0);

            // Row 1: Kill Streak Tiers (Kill -> 2K -> 3K -> 4K -> Ace)
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let v = &mut self.draft.valorant_auto_clip;
                for (title, sub, flag, bg, bd, fg) in [
                    (
                        "KILL",
                        "Single 1K",
                        &mut v.kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "2K",
                        "Double Kill",
                        &mut v.double_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "3K",
                        "Triple Kill",
                        &mut v.triple_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "4K",
                        "Quadra Kill",
                        &mut v.quadra_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "ACE / 5K+",
                        "5K Ace / DM 5K+",
                        &mut v.ace,
                        EMERALD_BG,
                        EMERALD_BORDER,
                        EMERALD,
                    ),
                ] {
                    if autoclip_event_chip(ui, title, sub, *flag, bg, bd, fg) {
                        *flag = !*flag;
                        changed = true;
                    }
                }
            });
            ui.add_space(8.0);

            // Row 2: Special Kills, Assist & Death
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let v = &mut self.draft.valorant_auto_clip;
                for (title, sub, flag, bg, bd, fg) in [
                    (
                        "KNIFE KILL",
                        "Melee Elim",
                        &mut v.knife_kill,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "UTILITY KILL",
                        "Ability / Molly",
                        &mut v.utility_kill,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "ASSIST",
                        "Killfeed Assist",
                        &mut v.assist,
                        AMBER_BG,
                        AMBER_BORDER,
                        AMBER,
                    ),
                    (
                        "DEATH",
                        "Own Death VOD",
                        &mut v.death,
                        CRIMSON_BG,
                        CRIMSON_BORDER,
                        CRIMSON,
                    ),
                ] {
                    if autoclip_event_chip(ui, title, sub, *flag, bg, bd, fg) {
                        *flag = !*flag;
                        changed = true;
                    }
                }
            });

            if self.draft.valorant_auto_clip.enabled
                && !self.draft.valorant_auto_clip.any_event_enabled()
            {
                empty_triggers_warning(
                    ui,
                    "Auto-clipping is ON, but no event triggers are selected above.",
                );
            }

            obs_divider(ui);

            field_label(ui, "CLIP WINDOW & FULL-ROUND SINGLE-CLIP MERGING");
            ui.label(
                RichText::new(
                    "Round-based matches hold ONE full-round clip across your replay buffer (up to ~2 min) with exact kill-by-kill Skull / Crosshair markers, saving silently to logs with zero in-game pop-ups.",
                )
                .font(FontId::monospace(10.0))
                .color(TEXT_LABEL),
            );
            ui.add_space(8.0);

            changed |= clip_window_slider_row(
                ui,
                "PRE-EVENT LOOKBACK",
                "Seconds captured before the first kill / event",
                &mut self.draft.valorant_auto_clip.pre_sec,
                4..=60,
            );
            ui.add_space(4.0);

            changed |= clip_window_slider_row(
                ui,
                "POST-EVENT TAIL",
                "Seconds kept after the last kill (shortened to 2s on round end)",
                &mut self.draft.valorant_auto_clip.post_sec,
                2..=20,
            );
            ui.add_space(4.0);

            changed |= clip_window_slider_row(
                ui,
                "MULTI-KILL MERGE CAP",
                "Max extra span when extending one clip across chained kills",
                &mut self.draft.valorant_auto_clip.merge_window_sec,
                10..=90,
            );

            ui.add_space(8.0);
            Frame::NONE
                .fill(BG_OBSIDIAN)
                .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "COMPATIBILITY: Works with Streamer Mode ON and in-game Performance Stats Graphs ON (uses outer gold highlight + bottom kill emblem fallback). Also tags manual & auto clips with Match ID + Round so Library playback syncs directly to the match's .vrf MALD timeline.",
                        )
                        .font(FontId::monospace(9.5))
                        .color(TEXT_SECONDARY),
                    );
                });
        });

        if changed {
            self.commit_config_now(Some("Valorant auto-clip settings saved."));
        }

        ui.add_space(12.0);

        // ── Counter-Strike 2 Official Valve GSI Auto-Clipping Card ──────────────────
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
            let (st_bg, st_bd, st_fg) = match &status.cs2_gsi_status {
                Cs2GsiStatus::Connected { .. } => (EMERALD_BG, EMERALD_BORDER, EMERALD),
                Cs2GsiStatus::Ready {
                    needs_restart: false,
                    ..
                } => (CYAN_BG, CYAN_BORDER, CYAN),
                Cs2GsiStatus::Ready {
                    needs_restart: true,
                    ..
                }
                | Cs2GsiStatus::GameNotFound => (AMBER_BG, AMBER_BORDER, AMBER),
                Cs2GsiStatus::ConfigWriteFailed { .. } | Cs2GsiStatus::PortInUse { .. } => {
                    (CRIMSON_BG, CRIMSON_BORDER, CRIMSON)
                }
                Cs2GsiStatus::Disabled => (BG_CELL, BORDER_GRID, TEXT_LABEL),
            };
            let status_badge = if cs2_active {
                status.cs2_gsi_status.short_label()
            } else {
                "OFFICIAL VALVE GSI · VAC-SAFE".to_string()
            };

            split_setting_row(
                ui,
                104.0,
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        mono_label(ui, "COUNTER-STRIKE 2 AUTO-CLIPPING");
                        ui.add_space(6.0);
                        Frame::NONE
                            .fill(AMBER_BG)
                            .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("BETA · INCOMPLETE")
                                        .font(FontId::monospace(9.0))
                                        .strong()
                                        .color(AMBER),
                                )
                                .on_hover_text(
                                    "Works today: Valve GSI localhost listener, auto cfg setup, and CS2 .dem COPE parsing. Still in progress: full live-match verification across CS2 updates and tactical parity with Valorant.",
                                );
                            });
                        Frame::NONE
                            .fill(st_bg)
                            .stroke(Stroke::new(1.0_f32, st_bd))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&status_badge)
                                        .font(FontId::monospace(9.0))
                                        .strong()
                                        .color(st_fg),
                                );
                            });
                    });
                    ui.label(
                        RichText::new(
                            "Uses Valve's official Game State Integration · VAC-safe, local-only · 0% cost when off",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let mut idx = usize::from(!self.draft.cs2_auto_clip.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        46.0,
                        24.0,
                    ) {
                        self.draft.cs2_auto_clip.enabled = idx == 0;
                        cs2_changed = true;
                    }
                },
            );

            obs_divider(ui);

            ui.horizontal(|ui| {
                field_label(ui, "EVENT TRIGGERS");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if sharp_button(ui, "CLEAR", false, vec2(52.0, 22.0)).clicked() {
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
                    if sharp_button(ui, "EVERYTHING", false, vec2(84.0, 22.0)).clicked() {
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
                    if sharp_button(ui, "3K+ HIGHLIGHTS", false, vec2(104.0, 22.0)).clicked() {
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
                    if sharp_button(ui, "2K+ & SPECIALS", false, vec2(106.0, 22.0)).clicked() {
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
                });
            });
            ui.add_space(6.0);

            // Row 1: Kill Streak Tiers (Kill -> 2K -> 3K -> 4K -> Ace)
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let c = &mut self.draft.cs2_auto_clip;
                for (title, sub, flag, bg, bd, fg) in [
                    (
                        "KILL",
                        "Every Kill",
                        &mut c.kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "2K",
                        "Double Kill",
                        &mut c.double_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "3K",
                        "Triple Kill",
                        &mut c.triple_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "4K",
                        "Quadra Kill",
                        &mut c.quadra_kill,
                        INDIGO_TINT,
                        INDIGO_BORDER,
                        TEXT_WHITE,
                    ),
                    (
                        "ACE / 5K+",
                        "5K Ace Round",
                        &mut c.ace,
                        EMERALD_BG,
                        EMERALD_BORDER,
                        EMERALD,
                    ),
                ] {
                    if autoclip_event_chip(ui, title, sub, *flag, bg, bd, fg) {
                        *flag = !*flag;
                        cs2_changed = true;
                    }
                }
            });
            ui.add_space(8.0);

            // Row 2: Special Kills, MVP & Death
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                let c = &mut self.draft.cs2_auto_clip;
                for (title, sub, flag, bg, bd, fg) in [
                    (
                        "HEADSHOT",
                        "HS Kill",
                        &mut c.headshot,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "KNIFE KILL",
                        "Melee Elim",
                        &mut c.knife_kill,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "ZEUS KILL",
                        "Zeus x27",
                        &mut c.zeus_kill,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "UTILITY",
                        "HE / Molly",
                        &mut c.utility_kill,
                        CYAN_BG,
                        CYAN_BORDER,
                        CYAN,
                    ),
                    (
                        "ROUND MVP",
                        "MVP Star",
                        &mut c.mvp,
                        AMBER_BG,
                        AMBER_BORDER,
                        AMBER,
                    ),
                    (
                        "DEATH",
                        "Own Death VOD",
                        &mut c.death,
                        CRIMSON_BG,
                        CRIMSON_BORDER,
                        CRIMSON,
                    ),
                ] {
                    if autoclip_event_chip(ui, title, sub, *flag, bg, bd, fg) {
                        *flag = !*flag;
                        cs2_changed = true;
                    }
                }
            });

            if self.draft.cs2_auto_clip.enabled && !self.draft.cs2_auto_clip.any_event_enabled() {
                empty_triggers_warning(
                    ui,
                    "CS2 auto-clipping is ON, but no event triggers are selected above.",
                );
            }

            obs_divider(ui);

            field_label(ui, "CLIP WINDOW, DEATHMATCH & GSI CONNECTION");
            ui.add_space(6.0);

            split_setting_row(
                ui,
                104.0,
                |ui| {
                    ui.label(
                        RichText::new("CLIP DEATHMATCH STREAKS")
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new("Track life-streaks in Deathmatch (resets on death; off by default to avoid spam)")
                            .font(FontId::monospace(9.5))
                            .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    if on_off_toggle(
                        ui,
                        &mut self.draft.cs2_auto_clip.clip_deathmatch,
                        46.0,
                        22.0,
                    ) {
                        cs2_changed = true;
                    }
                },
            );
            ui.add_space(6.0);

            cs2_changed |= clip_window_slider_row(
                ui,
                "PRE-EVENT LOOKBACK",
                "Seconds captured before Kill #1 (multi-kills auto-backdate to Kill #1)",
                &mut self.draft.cs2_auto_clip.pre_sec,
                4..=60,
            );
            ui.add_space(4.0);

            cs2_changed |= clip_window_slider_row(
                ui,
                "POST-EVENT TAIL",
                "Seconds kept after the last kill (shortened to 3s when round ends)",
                &mut self.draft.cs2_auto_clip.post_sec,
                2..=20,
            );
            ui.add_space(4.0);

            cs2_changed |= clip_window_slider_row(
                ui,
                "MULTI-KILL MERGE CAP",
                "Max extra span when merging chained kills across a full round",
                &mut self.draft.cs2_auto_clip.merge_window_sec,
                10..=90,
            );
            ui.add_space(6.0);

            split_setting_row(
                ui,
                168.0,
                |ui| {
                    ui.label(
                        RichText::new("LOCALHOST GSI PORT (127.0.0.1)")
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new(
                            "Default 47392 · change only if another local tool binds the same port",
                        )
                        .font(FontId::monospace(9.5))
                        .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    ui.horizontal(|ui| {
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.cs2_port_text)
                                .font(FontId::monospace(10.5))
                                .desired_width(82.0),
                        );
                        let parsed = self
                            .cs2_port_text
                            .trim()
                            .parse::<u16>()
                            .ok()
                            .filter(|&p| p >= MIN_CS2_GSI_PORT);
                        let dirty = parsed.is_some_and(|p| p != self.draft.cs2_auto_clip.port);
                        let apply_clicked =
                            dirty && primary_mini_button(ui, "APPLY", vec2(66.0, 22.0)).clicked();
                        let enter_pressed =
                            dirty && edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if (apply_clicked || enter_pressed)
                            && let Some(p) = parsed
                        {
                            self.draft.cs2_auto_clip.port = p;
                            cs2_changed = true;
                        }
                    });
                },
            );
            ui.add_space(6.0);

            let path_lbl = match (&self.draft.cs2_auto_clip.custom_cs2_dir, &detected_cs2) {
                (Some(custom), _) => format!("Custom: {}", custom.display()),
                (None, Some(auto)) => format!("Auto-detected: {}", auto.display()),
                (None, None) => {
                    "Not auto-detected via Steam — click BROWSE to select CS2 folder".into()
                }
            };
            split_setting_row(
                ui,
                182.0,
                |ui| {
                    ui.label(
                        RichText::new("CS2 INSTALL FOLDER")
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(TEXT_SECONDARY),
                    );
                    ui.label(RichText::new(&path_lbl).font(FontId::monospace(9.5)).color(
                        if detected_cs2.is_some() {
                            TEXT_LABEL
                        } else {
                            AMBER
                        },
                    ));
                },
                |ui| {
                    ui.horizontal(|ui| {
                        if sharp_button(ui, "BROWSE...", false, vec2(84.0, 22.0)).clicked()
                            && let Some(folder) = rfd::FileDialog::new()
                                .set_title("Select Counter-Strike Global Offensive folder")
                                .pick_folder()
                        {
                            self.draft.cs2_auto_clip.custom_cs2_dir = Some(folder);
                            self.cs2_detected_dir = None;
                            cs2_changed = true;
                        }
                        if self.draft.cs2_auto_clip.custom_cs2_dir.is_some()
                            && sharp_button(ui, "AUTO", false, vec2(52.0, 22.0)).clicked()
                        {
                            self.draft.cs2_auto_clip.custom_cs2_dir = None;
                            self.cs2_detected_dir = None;
                            cs2_changed = true;
                        }
                    });
                },
            );

            ui.add_space(8.0);
            Frame::NONE
                .fill(BG_OBSIDIAN)
                .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "HOW IT WORKS: Wisp writes Valve's official gamestate_integration_wisp.cfg into Counter-Strike 2's cfg folder (restart CS2 once if already open). Spectated teammates and warmup are always ignored, chained kills merge into one clip with weapon + [HS] bookmarks, and CS2 .dem replays work directly in Library → Replays & MALD (34% velocity model in native u/s).",
                        )
                        .font(FontId::monospace(9.5))
                        .color(TEXT_SECONDARY),
                    );
                });
        });

        if cs2_changed {
            self.commit_config_now(Some("CS2 GSI auto-clip settings saved."));
        }

        ui.add_space(12.0);
        render_roadmap_card(
            ui,
            "UPCOMING GAMES (APEX LEGENDS & MORE)",
            "INCOMPLETE · PLANNED",
            "Next zero-injection game auto-clipping adapters tracked for upcoming Phase 2 milestones.",
            &[
                "Apex Legends (INCOMPLETE · PLANNED): Passive killfeed, knockdown & squad-wipe auto-clipping (zero game injection, EAC-safe)",
            ],
        );
    }
}
