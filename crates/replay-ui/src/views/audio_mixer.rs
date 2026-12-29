//! Audio mixer, VST3 rack, remote control, 6x5 routing matrix, mic DSP, and auto-ducking.

use crate::*;

impl ControlApp {
    pub(crate) fn render_audio_pct_slider(
        &mut self,
        ui: &mut egui::Ui,
        field: fn(&mut AppConfig) -> &mut u8,
    ) {
        let mut val = f32::from(*field(&mut self.draft));
        let resp = obs_slider(ui, &mut val, 0.0..=100.0, |v| {
            format!("{}%", v.round() as u8)
        });
        if resp.changed() {
            *field(&mut self.draft) = val.round() as u8;
            self.push_live_audio_mix();
        }
        if resp.drag_stopped() {
            self.commit_config_now(None);
        }
    }

    pub(crate) fn render_audio_tab(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        // ── System Sounds Panel ─────────────────────────────────────────────────────
        let audio_theme = active_theme(ui.ctx());
        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    if self.draft.capture_desktop_audio {
                        WispIcon::VolumeHigh
                    } else {
                        WispIcon::VolumeOff
                    },
                    14.0,
                    if self.draft.capture_desktop_audio {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "SYSTEM SOUNDS",
                    "Records game, browser, and desktop audio.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.capture_desktop_audio);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.capture_desktop_audio = idx == 0;
                        self.commit_config_now(None);
                    }
                    ui.add_space(8.0);
                    if icon_sharp_button(ui, WispIcon::Refresh, "REFRESH", false, vec2(78.0, 24.0))
                        .clicked()
                    {
                        let (pb, mic) = (self.callbacks.on_list_audio_devices)();
                        self.playback_devices = pb;
                        self.mic_devices = mic;
                    }
                });
            });

            if self.draft.capture_desktop_audio {
                ui.add_space(12.0);
                field_label(ui, "SOURCE");
                ui.add_space(4.0);
                if audio_device_selector(
                    ui,
                    "obs_system_source",
                    &self.playback_devices,
                    &status.audio_device_name,
                    "Default Playback Device",
                    "Selected Device (offline)",
                    &mut self.draft.audio_output_device,
                ) {
                    self.commit_config_now(None);
                }

                ui.add_space(12.0);
                full_meter_row(ui, "OUTPUT LEVEL", status.system_audio_db, true);

                ui.add_space(12.0);
                field_label(ui, "VOLUME");
                ui.add_space(4.0);
                self.render_audio_pct_slider(ui, |c| &mut c.system_volume_pct);
            } else {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Desktop loopback audio capture is disabled.")
                        .font(FontId::monospace(11.0))
                        .color(TEXT_LABEL),
                );
            }
        });

        ui.add_space(12.0);

        // ── Microphone Panel ────────────────────────────────────────────────────────
        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                let mic_on = self.draft.mic_mode.is_enabled();
                icon_widget(
                    ui,
                    if mic_on {
                        WispIcon::Mic
                    } else {
                        WispIcon::MicOff
                    },
                    14.0,
                    if mic_on {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "MICROPHONE",
                    "Adds your voice to clips. Always On or hold a key.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let modes = [
                        MicInputMode::Off,
                        MicInputMode::AlwaysOn,
                        MicInputMode::PushToTalk,
                    ];
                    let mut mode_idx = modes
                        .iter()
                        .position(|&m| m == self.draft.mic_mode)
                        .unwrap_or(0);
                    if segmented_group_toned(
                        ui,
                        &mut mode_idx,
                        &[
                            ("OFF", SegmentTone::Crimson),
                            ("ALWAYS ON", SegmentTone::Emerald),
                            ("PUSH TO TALK", SegmentTone::Amber),
                        ],
                        82.0,
                        24.0,
                    ) {
                        self.draft.mic_mode = modes[mode_idx];
                        if !self.draft.mic_mode.is_enabled() {
                            self.mic_monitor_on = false;
                        }
                        self.commit_config_now(None);
                    }
                });
            });

            if self.draft.mic_mode.is_enabled() {
                if self.draft.mic_mode == MicInputMode::PushToTalk {
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        field_label(ui, "PTT KEY");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if status.mic_ptt_active {
                                ui.label(
                                    RichText::new("● TX")
                                        .font(FontId::monospace(11.0))
                                        .strong()
                                        .color(EMERALD),
                                );
                            } else if parse_ptt_key_vk(&self.draft.mic_ptt_key).is_none() {
                                ui.label(
                                    RichText::new("INVALID")
                                        .font(FontId::monospace(10.5))
                                        .color(RED),
                                );
                            }
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.draft.mic_ptt_key)
                                    .font(FontId::monospace(11.5))
                                    .desired_width(84.0),
                            );
                            if edit.changed() && parse_ptt_key_vk(&self.draft.mic_ptt_key).is_some()
                            {
                                self.push_live_audio_mix();
                            }
                            if edit.lost_focus()
                                && parse_ptt_key_vk(&self.draft.mic_ptt_key).is_some()
                            {
                                self.commit_config_now(None);
                            }
                            for preset in ["Mouse5", "Mouse4", "CapsLock", "V"] {
                                let sel = self.draft.mic_ptt_key.eq_ignore_ascii_case(preset);
                                if sharp_button(
                                    ui,
                                    &preset.to_ascii_uppercase(),
                                    sel,
                                    vec2(0.0, 24.0),
                                )
                                .clicked()
                                {
                                    self.draft.mic_ptt_key = preset.to_string();
                                    self.push_live_audio_mix();
                                    self.commit_config_now(None);
                                }
                            }
                        });
                    });
                }

                ui.add_space(12.0);
                field_label(ui, "SOURCE");
                ui.add_space(4.0);
                if audio_device_selector(
                    ui,
                    "obs_mic_source",
                    &self.mic_devices,
                    &status.mic_device_name,
                    "Default Microphone",
                    "Selected Mic (offline)",
                    &mut self.draft.audio_mic_device,
                ) {
                    self.commit_config_now(None);
                }

                ui.add_space(12.0);
                let mic_bar_active = self.draft.mic_mode == MicInputMode::AlwaysOn
                    || (self.draft.mic_mode == MicInputMode::PushToTalk && status.mic_ptt_active);
                full_meter_row(ui, "INPUT LEVEL", status.mic_audio_db, mic_bar_active);

                // Live "Hear yourself" sidetone monitor toggle for testing mic gain, PTT & noise gate
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let (btn_text, fill, border, txt_col) = if self.mic_monitor_on {
                        ("● HEARING YOURSELF", EMERALD_BG, EMERALD_BORDER, EMERALD)
                    } else {
                        ("HEAR YOURSELF", BG_CELL, BORDER_GRID, TEXT_WHITE)
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(btn_text)
                                    .font(FontId::monospace(10.5))
                                    .strong()
                                    .color(txt_col),
                            )
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, border))
                            .corner_radius(CornerRadius::same(2))
                            .min_size(vec2(148.0, 26.0)),
                        )
                        .on_hover_text("Plays your mic back in headphones so you can test it.")
                        .clicked()
                    {
                        self.mic_monitor_on = !self.mic_monitor_on;
                        self.push_live_audio_mix();
                    }
                    ui.add_space(8.0);
                    let hint = if self.mic_monitor_on {
                        if self.draft.mic_mode == MicInputMode::PushToTalk {
                            format!(
                                "Live monitor ON · hold {} to test · auto-off in tray",
                                self.draft.mic_ptt_key
                            )
                        } else {
                            "Live monitor ON (hear volume, noise suppression & Mic Effects) · auto-off in tray"
                                .to_string()
                        }
                    } else {
                        "Test your mic audio through headphones".to_string()
                    };
                    ui.label(RichText::new(hint).font(FontId::monospace(10.0)).color(
                        if self.mic_monitor_on {
                            EMERALD
                        } else {
                            TEXT_LABEL
                        },
                    ));
                });

                ui.add_space(12.0);
                field_label(ui, "VOLUME");
                ui.add_space(4.0);
                self.render_audio_pct_slider(ui, |c| &mut c.mic_volume_pct);

                ui.add_space(10.0);
                field_label_tip(
                    ui,
                    "BOOST (+18 DB MAX)",
                    "Makes a quiet mic louder. Keep low if audio distorts.",
                );
                ui.add_space(4.0);
                self.render_audio_pct_slider(ui, |c| &mut c.mic_boost_pct);

                obs_divider(ui);

                // Input Channel routing row (centers 1-sided audio interface inputs by default)
                ui.horizontal(|ui| {
                    field_label_tip(
                        ui,
                        "INPUT CHANNELS",
                        "Mono centers 1-sided XLR/interface mics in both ears. Pick Left or Right to isolate one input, or Stereo for dual-capsule mics.",
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ch_modes = [
                            MicChannelMode::Mono,
                            MicChannelMode::Left,
                            MicChannelMode::Right,
                            MicChannelMode::Stereo,
                        ];
                        let mut ch_idx = ch_modes
                            .iter()
                            .position(|&m| m == self.draft.mic_channel_mode)
                            .unwrap_or(0);
                        if segmented_group_toned(
                            ui,
                            &mut ch_idx,
                            &[
                                ("MONO", SegmentTone::Emerald),
                                ("LEFT", SegmentTone::Indigo),
                                ("RIGHT", SegmentTone::Indigo),
                                ("STEREO", SegmentTone::Indigo),
                            ],
                            58.0,
                            24.0,
                        ) {
                            self.draft.mic_channel_mode = ch_modes[ch_idx];
                            self.push_live_audio_mix();
                            self.commit_config_now(None);
                        }
                    });
                });

                ui.add_space(10.0);

                // Noise Suppression row (Built-in Gate + pure-Rust RNNoise neural denoiser)
                ui.horizontal(|ui| {
                    field_label_tip(
                        ui,
                        "NOISE SUPPRESSION",
                        "Cuts fan and keyboard noise. RNNoise works best.",
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ns_modes = [
                            NoiseSuppressionMode::Off,
                            NoiseSuppressionMode::NoiseGate,
                            NoiseSuppressionMode::RnNoise,
                        ];
                        let effective_mode = match self.draft.mic_noise_suppression {
                            NoiseSuppressionMode::Krisp => NoiseSuppressionMode::RnNoise,
                            other => other,
                        };
                        let mut ns_idx = ns_modes
                            .iter()
                            .position(|&m| m == effective_mode)
                            .unwrap_or(0);
                        if segmented_group_toned(
                            ui,
                            &mut ns_idx,
                            &[
                                ("OFF", SegmentTone::Crimson),
                                ("GATE", SegmentTone::Emerald),
                                ("RNNOISE", SegmentTone::Emerald),
                            ],
                            66.0,
                            24.0,
                        ) {
                            self.draft.mic_noise_suppression = ns_modes[ns_idx];
                            self.push_live_audio_mix();
                            self.commit_config_now(None);
                        }
                    });
                });
                match self.draft.mic_noise_suppression {
                    NoiseSuppressionMode::RnNoise => {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Built-in RNNoise neural voice noise suppression is active.",
                            )
                            .font(FontId::monospace(10.0))
                            .color(EMERALD),
                        );
                    }
                    NoiseSuppressionMode::Krisp => {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(
                                    "Saved config requested Krisp; using built-in RNNoise automatically.",
                                )
                                .font(FontId::monospace(10.0))
                                .color(AMBER),
                            );
                            if sharp_button(ui, "USE RNNOISE", false, vec2(0.0, 20.0)).clicked() {
                                self.draft.mic_noise_suppression = NoiseSuppressionMode::RnNoise;
                                self.push_live_audio_mix();
                                self.commit_config_now(None);
                            }
                        });
                    }
                    NoiseSuppressionMode::Off | NoiseSuppressionMode::NoiseGate => {}
                }
            } else {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Select ALWAYS ON or PUSH TO TALK to mix microphone audio.")
                        .font(FontId::monospace(11.0))
                        .color(TEXT_LABEL),
                );
            }
        });

        ui.add_space(12.0);

        self.render_mic_dsp_rack_panel(ui, status);

        ui.add_space(12.0);

        self.render_auto_duck_panel(ui, status);

        ui.add_space(12.0);

        // ── Clip Audio Tracks & Quality ────────────────────────────────────────────
        grid_panel(ui, |ui| {
            mono_label(ui, "CLIP AUDIO TRACKS & QUALITY");
            ui.add_space(10.0);

            let track_mode_now = self.draft.audio_track_mode;
            split_setting_row(
                ui,
                228.0,
                |ui| {
                    field_label_tip(
                        ui,
                        "RECORDING TRACKS",
                        "7-Track saves separate app tracks so you can mute Discord or music later.",
                    );
                    let track_hint = match track_mode_now {
                        AudioTrackMode::SingleTrack => "One mixed stereo track (works everywhere)",
                        AudioTrackMode::SeparateTracks => {
                            "2 tracks: Game/Desktop + Microphone (edit separately later)"
                        }
                        AudioTrackMode::SevenTrackPerApp => {
                            "7 tracks (Beta): Separate Game, Voice Chat, Browser, Music & Mic for post-save remixing"
                        }
                    };
                    ui.label(
                        RichText::new(track_hint)
                            .font(FontId::monospace(10.0))
                            .color(if track_mode_now != AudioTrackMode::SingleTrack {
                                EMERALD
                            } else {
                                TEXT_LABEL
                            }),
                    );
                },
                |ui| {
                    let modes = [
                        AudioTrackMode::SingleTrack,
                        AudioTrackMode::SeparateTracks,
                        AudioTrackMode::SevenTrackPerApp,
                    ];
                    let mut track_idx = modes
                        .iter()
                        .position(|&m| m == self.draft.audio_track_mode)
                        .unwrap_or(0);
                    if segmented_group_toned(
                        ui,
                        &mut track_idx,
                        &[
                            ("SINGLE", SegmentTone::Indigo),
                            ("2-TRACK", SegmentTone::Emerald),
                            ("7-TRACK", SegmentTone::Emerald),
                        ],
                        72.0,
                        24.0,
                    ) {
                        self.draft.audio_track_mode = modes[track_idx];
                        let msg = match self.draft.audio_track_mode {
                            AudioTrackMode::SingleTrack => "Switched to single mixed audio track.",
                            AudioTrackMode::SeparateTracks => {
                                "2-track audio enabled (System + Microphone)."
                            }
                            AudioTrackMode::SevenTrackPerApp => {
                                "7-track per-app audio enabled — rebalance or mute tracks after saving clips."
                            }
                        };
                        self.commit_config_now(Some(msg));
                    }
                },
            );

            obs_divider(ui);

            split_setting_row(
                ui,
                272.0,
                |ui| {
                    field_label_tip(
                        ui,
                        "AUDIO QUALITY",
                        "Higher bitrate sounds cleaner. 192K fits almost every clip.",
                    );
                    ui.label(
                        RichText::new("Higher bitrate = clearer clip audio (192K recommended)")
                            .font(FontId::monospace(10.0))
                            .color(TEXT_LABEL),
                    );
                },
                |ui| {
                    let bitrates = [96_u32, 128, 160, 192, 256, 320];
                    let mut br_idx = bitrates
                        .iter()
                        .position(|&b| b == self.draft.audio_bitrate_kbps)
                        .unwrap_or(3);
                    if segmented_group_toned(
                        ui,
                        &mut br_idx,
                        &[
                            ("96K", SegmentTone::Indigo),
                            ("128K", SegmentTone::Indigo),
                            ("160K", SegmentTone::Indigo),
                            ("192K", SegmentTone::Indigo),
                            ("256K", SegmentTone::Indigo),
                            ("320K", SegmentTone::Indigo),
                        ],
                        44.0,
                        24.0,
                    ) {
                        self.draft.audio_bitrate_kbps = bitrates[br_idx];
                        self.commit_config_now(None);
                    }
                },
            );
        });

        ui.add_space(12.0);

        // ── Collapsible Advanced & Streamer Audio Drawer ──────────────────────────
        let active_advanced_count = usize::from(self.draft.routing_matrix.enabled)
            + usize::from(self.draft.vst3_rack.enabled)
            + usize::from(self.draft.remote_control.enabled);
        let adv_tip = "Extra tools for streams, plugins, and Stream Deck. Safe to leave closed.";
        grid_panel(ui, |ui| {
            let mut toggle_advanced = false;
            ui.horizontal(|ui| {
                let arrow = if self.advanced_audio_expanded {
                    "▾"
                } else {
                    "▸"
                };
                let title_resp = ui
                    .add(
                        egui::Label::new(
                            RichText::new(format!("{arrow} ADVANCED & STREAMER AUDIO"))
                                .font(FontId::monospace(10.5))
                                .strong()
                                .color(if self.advanced_audio_expanded {
                                    TEXT_WHITE
                                } else {
                                    TEXT_SECONDARY
                                }),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(adv_tip);
                if title_resp.clicked() {
                    toggle_advanced = true;
                }
                tip_badge(ui, adv_tip);
                if active_advanced_count > 0 {
                    ui.add_space(6.0);
                    let badge_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(format!("{active_advanced_count} ON"))
                                    .font(FontId::monospace(9.5))
                                    .strong()
                                    .color(EMERALD),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if badge_resp.clicked() {
                        toggle_advanced = true;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let lbl = if self.advanced_audio_expanded {
                        "HIDE"
                    } else {
                        "SHOW"
                    };
                    if sharp_button(ui, lbl, self.advanced_audio_expanded, vec2(64.0, 24.0))
                        .clicked()
                    {
                        toggle_advanced = true;
                    }
                });
            });
            ui.add_space(4.0);
            let sub_resp = ui
                .add(
                    egui::Label::new(
                        RichText::new(
                            "Optional tools for streamers and audio setups: separate clip/stream mixes, VST3 plugins, and Stream Deck control.",
                        )
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                    )
                    .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if sub_resp.clicked() {
                toggle_advanced = true;
            }
            if toggle_advanced {
                self.advanced_audio_expanded = !self.advanced_audio_expanded;
            }
        });

        if self.advanced_audio_expanded {
            ui.add_space(12.0);
            self.render_routing_matrix_panel(ui, status);

            ui.add_space(12.0);
            self.render_vst3_rack_panel(ui, status);

            ui.add_space(12.0);
            self.render_remote_control_panel(ui, status);
        }
    }

    pub(crate) fn render_vst3_rack_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        if let Some(ref rx) = self.vst3_scan_rx
            && let Ok(res) = rx.try_recv()
        {
            self.vst3_scan_busy = false;
            self.vst3_scan_rx = None;
            match res {
                Ok(list) => {
                    self.vst3_scan_error = None;
                    let count = list.len();
                    self.vst3_discovered = list;
                    self.show_info_toast(
                        "VST3 Scan Complete",
                        &format!("Found {count} audio effect plugin(s) in sandboxed scan."),
                    );
                }
                Err(err) => {
                    self.vst3_scan_error = Some(err.clone());
                    self.show_error_toast("VST3 Scan Failed", &err);
                }
            }
        }

        let audio_theme = active_theme(ui.ctx());
        let mut commit_needed = false;

        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::Sliders,
                    14.0,
                    if self.draft.vst3_rack.enabled {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "VST3 AUDIO PLUGINS",
                    "Load external .vst3 effects. Crashes stay isolated from clips.",
                );
                ui.add_space(6.0);
                let active_cnt = status
                    .vst3_slots
                    .iter()
                    .filter(|s| matches!(s.state, Vst3SlotState::Active { .. }))
                    .count();
                let crashed_cnt = status
                    .vst3_slots
                    .iter()
                    .filter(|s| matches!(s.state, Vst3SlotState::Crashed { .. }))
                    .count();
                let (badge_txt, badge_col) = if !self.draft.vst3_rack.enabled {
                    ("OFF".to_string(), TEXT_LABEL)
                } else if crashed_cnt > 0 {
                    (format!("{active_cnt} ACTIVE · {crashed_cnt} PAUSED"), AMBER)
                } else {
                    (format!("{active_cnt} ACTIVE"), EMERALD)
                };
                ui.label(
                    RichText::new(badge_txt)
                        .font(FontId::monospace(9.5))
                        .strong()
                        .color(badge_col),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.vst3_rack.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.vst3_rack.enabled = idx == 0;
                        commit_needed = true;
                    }
                });
            });

            if !self.draft.vst3_rack.enabled {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Load third-party studio audio plugins (.vst3) on any channel. Plugins run safely isolated so a crash won't interrupt your clips.",
                    )
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
                );
                if commit_needed {
                    self.commit_config_now(None);
                }
                return;
            }

            ui.add_space(8.0);
            let has_per_app_slot = self.draft.vst3_rack.slots.iter().any(|s| {
                s.enabled
                    && !s.bypassed
                    && MixerChannelId::GROUPABLE_APP_CHANNELS.contains(&s.channel)
            });
            if has_per_app_slot && !self.draft.routing_matrix.enabled {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(
                            "Note: Game/Voice/Browser/Music VST3 slots require Separate Clip & Stream Mixes to process live audio (Mic & Desktop work everywhere).",
                        )
                        .font(FontId::monospace(10.0))
                        .color(AMBER),
                    );
                    if sharp_button(ui, "ENABLE MIXES", false, vec2(0.0, 22.0)).clicked() {
                        self.draft.routing_matrix.enabled = true;
                        self.push_live_audio_mix();
                        commit_needed = true;
                    }
                });
                ui.add_space(6.0);
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                let scan_lbl = if self.vst3_scan_busy {
                    "SCANNING..."
                } else {
                    "SCAN PLUGINS"
                };
                ui.add_enabled_ui(!self.vst3_scan_busy, |ui| {
                    if sharp_button(ui, scan_lbl, false, vec2(0.0, 24.0))
                        .on_hover_text("Scan your Windows VST3 folders for installed audio plugins")
                        .clicked()
                    {
                        self.vst3_scan_busy = true;
                        self.vst3_scan_error = None;
                        let dirs = self.draft.vst3_rack.extra_search_dirs.clone();
                        let scan_fn = Arc::clone(&self.callbacks.on_scan_vst3_plugins);
                        let wake = Arc::clone(&self.ui_wake);
                        let (tx, rx) = mpsc::channel();
                        self.vst3_scan_rx = Some(rx);
                        let _ =
                            thread::Builder::new()
                                .name("vst3-scan-ui".into())
                                .spawn(move || {
                                    let res = scan_fn(&dirs);
                                    let _ = tx.send(res);
                                    (wake)();
                                });
                    }
                });

                let can_add = self.draft.vst3_rack.slots.len() < MAX_VST3_SLOTS;
                ui.add_enabled_ui(can_add, |ui| {
                    if sharp_button(ui, "+ ADD .VST3", false, vec2(0.0, 24.0))
                        .on_hover_text("Browse for a .vst3 audio plugin file")
                        .clicked()
                        && let Some(picked) = rfd::FileDialog::new()
                            .add_filter("VST3 Plugin", &["vst3"])
                            .pick_file()
                    {
                        let name = picked
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("VST3 Plugin")
                            .to_string();
                        self.draft.vst3_rack.slots.push(Vst3SlotConfig {
                            enabled: true,
                            bypassed: false,
                            channel: MixerChannelId::Microphone,
                            binary_path: picked,
                            class_id_hex: String::new(),
                            display_name: name,
                            wet_pct: 100,
                            params: Vec::new(),
                        });
                        commit_needed = true;
                    }
                });

                if sharp_button(ui, "RELOAD PLUGINS", false, vec2(0.0, 24.0))
                    .on_hover_text("Restart audio plugins and retry any paused/crashed slot")
                    .clicked()
                {
                    let _ = self.handle.send(EngineCommand::ReloadVst3);
                    self.show_info_toast(
                        "Reloading VST3 Plugins",
                        "Restarting active audio plugins.",
                    );
                }

                // Optional custom VST3 search directory input
                ui.add(
                    egui::TextEdit::singleline(&mut self.vst3_extra_dir_input)
                        .hint_text("Extra plugin folder...")
                        .desired_width(180.0),
                );
                if sharp_button(ui, "+ DIR", false, vec2(48.0, 24.0)).clicked() {
                    let trimmed = self.vst3_extra_dir_input.trim();
                    if !trimmed.is_empty() {
                        let p = PathBuf::from(trimmed);
                        if !self.draft.vst3_rack.extra_search_dirs.contains(&p) {
                            self.draft.vst3_rack.extra_search_dirs.push(p);
                            commit_needed = true;
                        }
                        self.vst3_extra_dir_input.clear();
                    }
                }
            });

            if let Some(ref err) = self.vst3_scan_error {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(err)
                        .font(FontId::monospace(9.5))
                        .color(CRIMSON),
                );
            }

            // Discovered plugins quick-insert chips
            if !self.vst3_discovered.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("DISCOVERED (CLICK TO INSERT):")
                            .font(FontId::monospace(9.0))
                            .color(TEXT_LABEL),
                    );
                    let mut insert_plugin: Option<Vst3PluginInfo> = None;
                    for p in &self.vst3_discovered {
                        let lbl = if p.vendor.is_empty() {
                            format!("+ {}", p.name)
                        } else {
                            format!("+ {} ({})", p.name, p.vendor)
                        };
                        if ui
                            .add_enabled(
                                self.draft.vst3_rack.slots.len() < MAX_VST3_SLOTS,
                                egui::Button::new(
                                    RichText::new(lbl).font(FontId::monospace(9.5)).color(CYAN),
                                )
                                .fill(CYAN_BG)
                                .stroke(Stroke::new(1.0_f32, CYAN_BORDER))
                                .corner_radius(CornerRadius::same(2)),
                            )
                            .clicked()
                        {
                            insert_plugin = Some(p.clone());
                        }
                    }
                    if let Some(p) = insert_plugin {
                        self.draft.vst3_rack.slots.push(Vst3SlotConfig {
                            enabled: true,
                            bypassed: false,
                            channel: MixerChannelId::Microphone,
                            binary_path: p.binary_path,
                            class_id_hex: p.class_id_hex,
                            display_name: p.name,
                            wet_pct: 100,
                            params: Vec::new(),
                        });
                        commit_needed = true;
                    }
                });
            }

            // Active VST3 insert slots
            ui.add_space(8.0);
            if self.draft.vst3_rack.slots.is_empty() {
                ui.label(
                    RichText::new(
                        "No plugins added yet. Click SCAN PLUGINS or + ADD .VST3 to add up to 4 effects.",
                    )
                    .font(FontId::monospace(10.0))
                    .color(TEXT_LABEL),
                );
            } else {
                let mut remove_idx: Option<usize> = None;
                for idx in 0..self.draft.vst3_rack.slots.len() {
                    let rt_opt = status.vst3_slots.iter().find(|s| s.slot_index == idx);
                    let rt_state = rt_opt.map(|s| s.state.clone()).unwrap_or_default();
                    let rt_params = rt_opt.map(|s| s.params.clone()).unwrap_or_default();

                    Frame::NONE
                        .fill(BG_CELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                        .corner_radius(CornerRadius::same(2))
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            let slot = &mut self.draft.vst3_rack.slots[idx];
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                let slot_expanded = self.vst3_expanded_slot == Some(idx);
                                if !rt_params.is_empty() {
                                    let arrow = if slot_expanded { "▾" } else { "▸" };
                                    let title_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "{arrow} #{} {}",
                                                    idx + 1,
                                                    slot.display_name
                                                ))
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(TEXT_WHITE),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Click to show or hide plugin sliders.");
                                    if title_resp.clicked() {
                                        self.vst3_expanded_slot =
                                            if slot_expanded { None } else { Some(idx) };
                                    }
                                } else {
                                    ui.label(
                                        RichText::new(format!(
                                            "#{} {}",
                                            idx + 1,
                                            slot.display_name
                                        ))
                                        .font(FontId::monospace(10.0))
                                        .strong()
                                        .color(TEXT_WHITE),
                                    );
                                }

                                egui::ComboBox::from_id_salt(format!("vst3_ch_{idx}"))
                                    .width(74.0)
                                    .selected_text(slot.channel.short_label())
                                    .show_ui(ui, |ui| {
                                        for ch in MixerChannelId::ALL {
                                            if ui
                                                .selectable_value(
                                                    &mut slot.channel,
                                                    ch,
                                                    ch.short_label(),
                                                )
                                                .changed()
                                            {
                                                commit_needed = true;
                                            }
                                        }
                                    });

                                let bypass_lbl = if slot.bypassed { "BYPASSED" } else { "BYPASS" };
                                if sharp_button(ui, bypass_lbl, slot.bypassed, vec2(68.0, 20.0))
                                    .clicked()
                                {
                                    slot.bypassed = !slot.bypassed;
                                    commit_needed = true;
                                }

                                ui.label(
                                    RichText::new("WET")
                                        .font(FontId::monospace(9.0))
                                        .color(TEXT_LABEL),
                                );
                                let wet_resp = ui.add(
                                    egui::DragValue::new(&mut slot.wet_pct)
                                        .range(0..=100)
                                        .suffix("%")
                                        .speed(1.0),
                                );
                                if wet_resp.drag_stopped() || wet_resp.lost_focus() {
                                    commit_needed = true;
                                }

                                let st_col = match &rt_state {
                                    Vst3SlotState::Active { .. } => EMERALD,
                                    Vst3SlotState::Bypassed | Vst3SlotState::Loading => AMBER,
                                    Vst3SlotState::Crashed { .. }
                                    | Vst3SlotState::LoadError { .. } => CRIMSON,
                                    Vst3SlotState::Disabled => TEXT_LABEL,
                                };
                                let st_lbl = ui.label(
                                    RichText::new(rt_state.short_label())
                                        .font(FontId::monospace(9.0))
                                        .strong()
                                        .color(st_col),
                                );
                                if let Vst3SlotState::Crashed { reason, .. }
                                | Vst3SlotState::LoadError { reason } = &rt_state
                                {
                                    st_lbl.on_hover_text(sanitize_ui_diagnostic_text(reason));
                                }

                                if !rt_params.is_empty() {
                                    let expanded = self.vst3_expanded_slot == Some(idx);
                                    if sharp_button(
                                        ui,
                                        &format!("PARAMS ({})", rt_params.len()),
                                        expanded,
                                        vec2(82.0, 20.0),
                                    )
                                    .clicked()
                                    {
                                        self.vst3_expanded_slot =
                                            if expanded { None } else { Some(idx) };
                                    }
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if sharp_button(ui, "✕", false, vec2(22.0, 20.0))
                                        .on_hover_text("Remove VST3 slot")
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                });
                            });

                            if self.vst3_expanded_slot == Some(idx) && !rt_params.is_empty() {
                                ui.add_space(6.0);
                                for desc in rt_params.iter().take(16) {
                                    let mut cur_val = slot
                                        .params
                                        .iter()
                                        .find(|p| p.id == desc.id)
                                        .map_or(desc.current_normalized, |p| p.normalized());
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(desc.title.as_str())
                                                .font(FontId::monospace(9.5))
                                                .color(TEXT_SECONDARY),
                                        );
                                        let sl = ui.add(
                                            egui::Slider::new(&mut cur_val, 0.0..=1.0)
                                                .fixed_decimals(2),
                                        );
                                        if sl.changed() {
                                            slot.set_param(desc.id, cur_val);
                                        }
                                        if sl.drag_stopped() || sl.lost_focus() {
                                            commit_needed = true;
                                        }
                                    });
                                }
                            }
                        });
                    ui.add_space(4.0);
                }
                if let Some(rm) = remove_idx {
                    self.draft.vst3_rack.slots.remove(rm);
                    if self.vst3_expanded_slot == Some(rm) {
                        self.vst3_expanded_slot = None;
                    }
                    commit_needed = true;
                }
            }

            if commit_needed {
                self.commit_config_now(None);
            }
        });
    }

    pub(crate) fn render_remote_control_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        // Sync auto-generated token back from daemon snapshot if blank locally.
        if self.draft.remote_control.enabled && self.draft.remote_control.auth_token.is_empty() {
            let live_tok = self.handle.config().remote_control.auth_token;
            if !live_tok.is_empty() {
                self.draft.remote_control.auth_token = live_tok;
            }
        }

        let audio_theme = active_theme(ui.ctx());
        let mut commit_needed = false;

        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                let is_actually_listening = matches!(
                    status.remote_control_status,
                    RemoteControlStatus::Listening { .. }
                );
                icon_widget(
                    ui,
                    WispIcon::Zap,
                    14.0,
                    if is_actually_listening {
                        audio_theme.icon_accent
                    } else if self.draft.remote_control.enabled
                        && matches!(
                            status.remote_control_status,
                            RemoteControlStatus::PortInUse { .. }
                                | RemoteControlStatus::Error { .. }
                        )
                    {
                        audio_theme.icon_danger
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "STREAM DECK & MACRO CONTROL",
                    "Let local apps trigger mute, profiles, volumes, or clip saves.",
                );
                ui.add_space(6.0);
                let (st_lbl, st_col) = match &status.remote_control_status {
                    RemoteControlStatus::Disabled => ("OFF".to_string(), TEXT_LABEL),
                    RemoteControlStatus::Listening { .. } => {
                        (status.remote_control_status.short_label(), EMERALD)
                    }
                    RemoteControlStatus::PortInUse { .. } | RemoteControlStatus::Error { .. } => (
                        format!(
                            "NOT ACTIVE · {}",
                            status.remote_control_status.short_label()
                        ),
                        CRIMSON,
                    ),
                };
                ui.label(
                    RichText::new(st_lbl)
                        .font(FontId::monospace(9.5))
                        .strong()
                        .color(st_col),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.remote_control.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        let want_on = idx == 0;
                        if want_on && self.draft.remote_control.auth_token.trim().is_empty() {
                            match (self.callbacks.on_generate_control_token)() {
                                Ok(tok) => {
                                    self.draft.remote_control.auth_token = tok;
                                    self.draft.remote_control.enabled = true;
                                    commit_needed = true;
                                }
                                Err(err) => {
                                    self.draft.remote_control.enabled = false;
                                    self.show_error_toast("Token Generation Failed", &err);
                                }
                            }
                        } else {
                            self.draft.remote_control.enabled = want_on;
                            commit_needed = true;
                        }
                    }
                });
            });

            if self.draft.remote_control.enabled {
                match &status.remote_control_status {
                    RemoteControlStatus::PortInUse { port } => {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "Control API is NOT running: 127.0.0.1:{port} is already in use. Choose another port and click APPLY."
                            ))
                            .font(FontId::monospace(10.0))
                            .color(CRIMSON),
                        );
                    }
                    RemoteControlStatus::Error { detail } => {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!("Control API is NOT running: {detail}"))
                                .font(FontId::monospace(10.0))
                                .color(CRIMSON),
                        );
                    }
                    _ => {}
                }
            }

            if !self.draft.remote_control.enabled {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Control mute, audio profiles, volumes, and clip saves from Stream Deck, Touch Portal, or macro apps on this PC.",
                    )
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
                );
                if commit_needed {
                    self.commit_config_now(None);
                }
                return;
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                field_label(ui, "LOCAL PORT");
                let port_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.control_api_port_text).desired_width(64.0),
                );
                let apply_port = sharp_button(ui, "APPLY", false, vec2(56.0, 22.0)).clicked()
                    || (port_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
                if apply_port {
                    if let Ok(p) = self.control_api_port_text.trim().parse::<u16>()
                        && p >= MIN_CONTROL_API_PORT
                    {
                        self.draft.remote_control.port = p;
                        commit_needed = true;
                    } else {
                        self.show_error_toast(
                            "Invalid Port",
                            &format!("Enter a port between {MIN_CONTROL_API_PORT} and 65535."),
                        );
                    }
                }

                if ui
                    .checkbox(
                        &mut self.draft.remote_control.allow_clip_save,
                        RichText::new("Allow remote clip save / screenshot / bookmark triggers")
                            .font(FontId::monospace(10.0))
                            .color(TEXT_SECONDARY),
                    )
                    .changed()
                {
                    commit_needed = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                field_label(ui, "ACCESS TOKEN");
                let tok_display = if self.control_api_show_token {
                    self.draft.remote_control.auth_token.clone()
                } else if self.draft.remote_control.auth_token.len() > 8 {
                    format!("{}••••••••••••••••", &self.draft.remote_control.auth_token[..6])
                } else {
                    "••••••••".to_string()
                };
                if ui
                    .add(
                        egui::Label::new(
                            RichText::new(tok_display)
                                .font(FontId::monospace(10.0))
                                .color(CYAN),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to show or hide token.")
                    .clicked()
                {
                    self.control_api_show_token = !self.control_api_show_token;
                }
                if sharp_button(
                    ui,
                    if self.control_api_show_token {
                        "HIDE"
                    } else {
                        "SHOW"
                    },
                    false,
                    vec2(48.0, 22.0),
                )
                .clicked()
                {
                    self.control_api_show_token = !self.control_api_show_token;
                }
                if sharp_button(ui, "COPY TOKEN", false, vec2(82.0, 22.0)).clicked() {
                    ui.ctx().copy_text(self.draft.remote_control.auth_token.clone());
                    self.show_info_toast("Copied", "Control API bearer token copied to clipboard.");
                }
                if sharp_button(ui, "COPY EXAMPLE", false, vec2(92.0, 22.0)).clicked() {
                    let port = self.draft.remote_control.port;
                    let example = format!(
                        "curl -H \"Authorization: Bearer <YOUR_WISP_TOKEN>\" -H \"Content-Type: application/json\" -d '{{\"cmd\":\"toggle_mic_mute\"}}' http://127.0.0.1:{port}/api/v1/action"
                    );
                    ui.ctx().copy_text(example);
                    self.show_info_toast(
                        "Copied Command Template",
                        "Replace <YOUR_WISP_TOKEN> using COPY TOKEN (header-only auth keeps secrets out of URLs).",
                    );
                }
                if sharp_button(ui, "NEW TOKEN", false, vec2(80.0, 22.0)).clicked() {
                    match (self.callbacks.on_generate_control_token)() {
                        Ok(tok) => {
                            self.draft.remote_control.auth_token = tok;
                            commit_needed = true;
                        }
                        Err(err) => {
                            self.show_error_toast("Token Generation Failed", &err);
                        }
                    }
                }
            });

            ui.add_space(6.0);
            let port = self.draft.remote_control.port;
            ui.label(
                RichText::new(format!(
                    "Endpoints (header auth only: Authorization: Bearer or X-Wisp-Token): GET http://127.0.0.1:{port}/api/v1/status · POST /api/v1/action · WS ws://127.0.0.1:{port}/api/v1/ws"
                ))
                .font(FontId::monospace(9.5))
                .color(TEXT_LABEL),
            );

            if commit_needed {
                self.commit_config_now(None);
            }
        });
    }

    pub(crate) fn render_routing_matrix_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let audio_theme = active_theme(ui.ctx());

        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::Sliders,
                    14.0,
                    if self.draft.routing_matrix.enabled {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "SEPARATE CLIP & STREAM MIXES",
                    "Hear music live while keeping it out of saved clips or VODs.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.routing_matrix.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.routing_matrix.enabled = idx == 0;
                        self.push_live_audio_mix();
                        self.commit_config_now(None);
                    }
                });
            });

            if !self.draft.routing_matrix.enabled {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Hear music or voice chat in your headphones while keeping them out of your clips or stream VODs.",
                    )
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
                );
                return;
            }

            if self.draft.audio_track_mode != AudioTrackMode::SevenTrackPerApp {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(
                            "Turn on 7-TRACK audio above to route Game, Voice Chat, Browser & Music separately (Desktop + Mic work now).",
                        )
                        .font(FontId::monospace(10.0))
                        .color(AMBER),
                    );
                    if sharp_button(ui, "ENABLE 7-TRACK", true, vec2(118.0, 22.0)).clicked() {
                        self.draft.audio_track_mode = AudioTrackMode::SevenTrackPerApp;
                        self.commit_config_now(Some(
                            "Switched to 7-TRACK per-app audio for full matrix routing.",
                        ));
                    }
                });
            }

            // ── 1-Click Audio Profiles ──────────────────────────────────────────────
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "PROFILE");
                ui.add_space(6.0);
                for profile in AudioProfilePreset::SELECTABLE {
                    let selected = self.draft.routing_matrix.active_profile == profile;
                    if sharp_button(ui, profile.label(), selected, vec2(0.0, 24.0)).clicked() {
                        self.draft.routing_matrix.apply_profile(profile);
                        self.push_live_audio_mix();
                        self.commit_config_now(None);
                    }
                }
                if self.draft.routing_matrix.active_profile == AudioProfilePreset::Custom {
                    ui.label(
                        RichText::new("● CUSTOM")
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(INDIGO_BORDER),
                    );
                }
            });

            let mut live_changed = false;
            let mut commit_needed = false;
            let mut mark_custom = false;

            // ── Horizontal 6x5 Routing Matrix Grid ─────────────────────────────────
            obs_divider(ui);
            egui::ScrollArea::horizontal()
                .id_salt("wisp_routing_matrix_scroll")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new("wisp_routing_matrix_grid")
                        .num_columns(6)
                        .spacing(vec2(8.0, 6.0))
                        .striped(false)
                        .show(ui, |ui| {
                            // Top Axis Header Row
                            ui.vertical(|ui| {
                                ui.set_min_width(148.0);
                                ui.label(
                                    RichText::new("INPUT CHANNEL")
                                        .font(FontId::monospace(9.5))
                                        .strong()
                                        .color(TEXT_LABEL),
                                );
                                ui.label(
                                    RichText::new("MUTE · LEVEL · METER")
                                        .font(FontId::monospace(8.5))
                                        .color(TEXT_LABEL),
                                );
                            });

                            for bus in SubmixBus::ALL {
                                let bi = bus.index();
                                let bus_active = bus == SubmixBus::ClipMix
                                    || self.draft.routing_matrix.buses[bi].enabled;
                                let bus_muted = self.draft.routing_matrix.buses[bi].muted;
                                let bus_db = status.mixer_submix_db[bi];

                                ui.vertical(|ui| {
                                    ui.set_min_width(86.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(bus.label())
                                                .font(FontId::monospace(9.5))
                                                .strong()
                                                .color(if !bus_active {
                                                    TEXT_LABEL
                                                } else if bus_muted {
                                                    CRIMSON
                                                } else if bus == SubmixBus::ClipMix {
                                                    EMERALD
                                                } else {
                                                    TEXT_WHITE
                                                }),
                                        );
                                    });
                                    let frac = ((bus_db + 60.0) / 60.0).clamp(0.0, 1.0);
                                    mini_segmented_bar(
                                        ui,
                                        if bus_active && !bus_muted { frac } else { 0.0 },
                                        10,
                                        80.0,
                                        4.0,
                                    );
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        if mute_toggle_button(
                                            ui,
                                            bus_muted,
                                            18.0,
                                            &format!("Mute {}", bus.label()),
                                        ) {
                                            self.draft.routing_matrix.buses[bi].muted = !bus_muted;
                                            live_changed = true;
                                            commit_needed = true;
                                        }
                                        let mut mvol =
                                            self.draft.routing_matrix.buses[bi].master_volume_pct;
                                        let dv = ui.add(
                                            egui::DragValue::new(&mut mvol)
                                                .range(0..=150)
                                                .suffix("%")
                                                .speed(1.0),
                                        );
                                        if dv.changed() {
                                            self.draft.routing_matrix.buses[bi].master_volume_pct =
                                                mvol;
                                            live_changed = true;
                                        }
                                        if dv.drag_stopped() || dv.lost_focus() {
                                            commit_needed = true;
                                        }
                                    });
                                });
                            }
                            ui.end_row();

                            // Input Channel Rows
                            for ch in MixerChannelId::ALL {
                                let ci = ch.index();
                                let ch_muted = self.draft.routing_matrix.channel_muted[ci];
                                let ch_db = status.mixer_channel_db[ci];

                                ui.vertical(|ui| {
                                    ui.set_min_width(148.0);
                                    ui.horizontal(|ui| {
                                        if mute_toggle_button(
                                            ui,
                                            ch_muted,
                                            20.0,
                                            &format!("Global mute {}", ch.label()),
                                        ) {
                                            self.draft.routing_matrix.channel_muted[ci] = !ch_muted;
                                            mark_custom = true;
                                            live_changed = true;
                                            commit_needed = true;
                                        }
                                        ui.label(
                                            RichText::new(ch.short_label())
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(if ch_muted {
                                                    TEXT_LABEL
                                                } else {
                                                    TEXT_WHITE
                                                }),
                                        );
                                        let mut ch_gain =
                                            self.draft.routing_matrix.channel_gain_pct[ci];
                                        let g_resp = ui.add(
                                            egui::DragValue::new(&mut ch_gain)
                                                .range(0..=200)
                                                .suffix("%")
                                                .speed(1.0),
                                        );
                                        if g_resp.changed() {
                                            self.draft.routing_matrix.channel_gain_pct[ci] =
                                                ch_gain;
                                            mark_custom = true;
                                            live_changed = true;
                                        }
                                        if g_resp.drag_stopped() || g_resp.lost_focus() {
                                            commit_needed = true;
                                        }
                                    });
                                    let ch_frac = ((ch_db + 60.0) / 60.0).clamp(0.0, 1.0);
                                    mini_segmented_bar(
                                        ui,
                                        if !ch_muted { ch_frac } else { 0.0 },
                                        16,
                                        140.0,
                                        3.5,
                                    );
                                });

                                // 5 Submix Routing Cells for this Channel
                                for bus in SubmixBus::ALL {
                                    let bi = bus.index();
                                    let cell = self.draft.routing_matrix.cells[ci][bi];
                                    let bus_on = bus == SubmixBus::ClipMix
                                        || self.draft.routing_matrix.buses[bi].enabled;
                                    let active_cell = cell.routed && bus_on && !ch_muted;

                                    ui.horizontal(|ui| {
                                        ui.set_min_width(86.0);
                                        let (btn_txt, fill, bd, fg) = if cell.routed {
                                            if active_cell {
                                                if bus == SubmixBus::ClipMix {
                                                    ("●", EMERALD_BG, EMERALD_BORDER, EMERALD)
                                                } else {
                                                    ("●", INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
                                                }
                                            } else {
                                                ("●", BG_CELL, BORDER_GRID, TEXT_SECONDARY)
                                            }
                                        } else {
                                            ("○", BG_SURFACE, BORDER_GRID, TEXT_LABEL)
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(btn_txt)
                                                        .font(FontId::monospace(10.5))
                                                        .strong()
                                                        .color(fg),
                                                )
                                                .fill(fill)
                                                .stroke(Stroke::new(1.0_f32, bd))
                                                .corner_radius(CornerRadius::same(2))
                                                .min_size(vec2(24.0, 22.0)),
                                            )
                                            .on_hover_text(format!(
                                                "Route {} -> {}",
                                                ch.label(),
                                                bus.label()
                                            ))
                                            .clicked()
                                        {
                                            self.draft.routing_matrix.cells[ci][bi].routed =
                                                !cell.routed;
                                            mark_custom = true;
                                            live_changed = true;
                                            commit_needed = true;
                                        }

                                        if cell.routed {
                                            let mut g = cell.gain_pct;
                                            let dv = ui.add(
                                                egui::DragValue::new(&mut g)
                                                    .range(0..=200)
                                                    .suffix("%")
                                                    .speed(1.0),
                                            );
                                            if dv.changed() {
                                                self.draft.routing_matrix.cells[ci][bi].gain_pct =
                                                    g;
                                                mark_custom = true;
                                                live_changed = true;
                                            }
                                            if dv.drag_stopped() || dv.lost_focus() {
                                                commit_needed = true;
                                            }
                                        } else {
                                            ui.label(
                                                RichText::new("OFF")
                                                    .font(FontId::monospace(9.5))
                                                    .color(TEXT_LABEL),
                                            );
                                        }
                                    });
                                }
                                ui.end_row();
                            }
                        });
                });

            // ── Live Submix Output Endpoints (Optional Virtual Cables / Secondary Devices) ──
            obs_divider(ui);
            field_label(ui, "LIVE AUDIO OUTPUTS (OPTIONAL)");
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "CLIP MIX always controls what gets saved in your clips. Turn on MONITOR, STREAM, VOD, or VOICE BUS and pick a playback device or virtual cable (like VB-Cable) to send separate live mixes to OBS or Discord.",
                )
                .font(FontId::monospace(9.5))
                .color(TEXT_LABEL),
            );
            ui.add_space(8.0);

            for bus in SubmixBus::LIVE_OUTPUT_BUSES {
                let bi = bus.index();
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        vec2(84.0, 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.label(
                                RichText::new(bus.label())
                                    .font(FontId::monospace(10.0))
                                    .strong()
                                    .color(if self.draft.routing_matrix.buses[bi].enabled {
                                        TEXT_WHITE
                                    } else {
                                        TEXT_LABEL
                                    }),
                            );
                        },
                    );
                    let mut on_idx = usize::from(!self.draft.routing_matrix.buses[bi].enabled);
                    if segmented_group_toned(
                        ui,
                        &mut on_idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        38.0,
                        22.0,
                    ) {
                        self.draft.routing_matrix.buses[bi].enabled = on_idx == 0;
                        live_changed = true;
                        commit_needed = true;
                    }
                    ui.add_space(6.0);
                    let selected_name = match &self.draft.routing_matrix.buses[bi].output_device_id
                    {
                        None => "No Output Device (Meter Only)".to_string(),
                        Some(id) => self
                            .playback_devices
                            .iter()
                            .find(|d| &d.id == id)
                            .map_or_else(
                                || "Selected Device (offline)".to_string(),
                                |d| d.name.clone(),
                            ),
                    };
                    let prev_id = self.draft.routing_matrix.buses[bi].output_device_id.clone();
                    egui::ComboBox::from_id_salt(("submix_out_dev", bi))
                        .width((ui.available_width() - 8.0).max(160.0))
                        .selected_text(selected_name)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.routing_matrix.buses[bi].output_device_id,
                                None,
                                "No Output Device (Meter Only)",
                            );
                            for dev in &self.playback_devices {
                                ui.selectable_value(
                                    &mut self.draft.routing_matrix.buses[bi].output_device_id,
                                    Some(dev.id.clone()),
                                    &dev.name,
                                );
                            }
                        });
                    if self.draft.routing_matrix.buses[bi].output_device_id != prev_id {
                        live_changed = true;
                        commit_needed = true;
                    }
                });
                ui.add_space(4.0);
            }

            // ── Custom App Assignment (Pick Running App or Enter .exe) ─────────────
            obs_divider(ui);
            if !self.running_audio_apps_loaded {
                self.running_audio_apps = (self.callbacks.on_list_running_audio_apps)();
                self.running_audio_apps_loaded = true;
            }
            field_label_tip(
                ui,
                "CUSTOM APP ASSIGNMENT",
                "Pick any open app and assign it to Game, Voice, Browser, or Music.",
            );
            ui.add_space(6.0);
            let mut add_custom_app = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                let selected_app_label = if self.custom_app_exe_input.trim().is_empty() {
                    "Pick a running app...".to_string()
                } else if let Some(app) = self.running_audio_apps.iter().find(|a| {
                    a.exe_name
                        .eq_ignore_ascii_case(self.custom_app_exe_input.trim())
                }) {
                    format!("{} ({})", app.display_name, app.exe_name)
                } else {
                    self.custom_app_exe_input.trim().to_string()
                };
                egui::ComboBox::from_id_salt("custom_app_running_pick")
                    .width(230.0)
                    .selected_text(selected_app_label)
                    .show_ui(ui, |ui| {
                        if self.running_audio_apps.is_empty() {
                            ui.label(
                                RichText::new("No running apps detected — click Refresh")
                                    .font(FontId::monospace(9.5))
                                    .color(TEXT_LABEL),
                            );
                        } else {
                            for app in &self.running_audio_apps {
                                let badge = if app.playing_audio {
                                    "● PLAYING · "
                                } else if app.has_audio_session {
                                    "♪ AUDIO · "
                                } else {
                                    ""
                                };
                                let item_label =
                                    format!("{badge}{} ({})", app.display_name, app.exe_name);
                                let selected = self
                                    .custom_app_exe_input
                                    .trim()
                                    .eq_ignore_ascii_case(&app.exe_name);
                                if ui.selectable_label(selected, item_label).clicked() {
                                    self.custom_app_exe_input = app.exe_name.clone();
                                }
                            }
                        }
                    });
                if icon_sharp_button(ui, WispIcon::Refresh, "", false, vec2(28.0, 24.0))
                    .on_hover_text("Refresh list of running apps.")
                    .clicked()
                {
                    self.running_audio_apps = (self.callbacks.on_list_running_audio_apps)();
                    self.running_audio_apps_loaded = true;
                }
                egui::ComboBox::from_id_salt("custom_app_channel_pick")
                    .width(120.0)
                    .selected_text(self.custom_app_channel.label())
                    .show_ui(ui, |ui| {
                        for ch in MixerChannelId::GROUPABLE_APP_CHANNELS {
                            ui.selectable_value(&mut self.custom_app_channel, ch, ch.label());
                        }
                    });
                if sharp_button(ui, "ADD APP", true, vec2(84.0, 24.0))
                    .on_hover_text("Assign selected app to this audio channel.")
                    .clicked()
                {
                    add_custom_app = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Not open right now?")
                        .font(FontId::monospace(9.5))
                        .color(TEXT_LABEL),
                );
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.custom_app_exe_input)
                        .hint_text("Type .exe (e.g. soundpad.exe)")
                        .font(FontId::monospace(10.0))
                        .desired_width(210.0),
                );
                if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    add_custom_app = true;
                }
            });
            if add_custom_app && !self.custom_app_exe_input.trim().is_empty() {
                let exe = self.custom_app_exe_input.trim().to_string();
                if self
                    .draft
                    .routing_matrix
                    .upsert_custom_app(&exe, self.custom_app_channel)
                {
                    self.custom_app_exe_input.clear();
                    commit_needed = true;
                }
            }

            if !self.draft.routing_matrix.custom_app_groups.is_empty() {
                ui.add_space(6.0);
                let mut remove_exe: Option<String> = None;
                ui.horizontal_wrapped(|ui| {
                    for route in &self.draft.routing_matrix.custom_app_groups {
                        let lbl =
                            format!("{} → {}  ×", route.exe_name, route.channel.short_label());
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(lbl)
                                        .font(FontId::monospace(9.5))
                                        .color(TEXT_WHITE),
                                )
                                .fill(BG_CELL)
                                .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                                .corner_radius(CornerRadius::same(2)),
                            )
                            .on_hover_text("Click to remove custom app grouping")
                            .clicked()
                        {
                            remove_exe = Some(route.exe_name.clone());
                        }
                    }
                });
                if let Some(exe) = remove_exe {
                    self.draft.routing_matrix.remove_custom_app(&exe);
                    commit_needed = true;
                }
            }

            if mark_custom {
                self.draft.routing_matrix.active_profile = AudioProfilePreset::Custom;
            }
            if live_changed {
                self.push_live_audio_mix();
            }
            if commit_needed {
                self.commit_config_now(None);
            }
        });
    }

    pub(crate) fn render_mic_dsp_rack_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let audio_theme = active_theme(ui.ctx());
        let mic_on = self.draft.mic_mode.is_enabled();

        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::Sliders,
                    14.0,
                    if self.draft.mic_dsp.enabled {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "MIC EFFECTS",
                    "Cleans background noise, evens voice volume, stops shouting distortion.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.mic_dsp.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.mic_dsp.enabled = idx == 0;
                        self.push_live_audio_mix();
                        self.commit_config_now(None);
                    }
                });
            });

            if !self.draft.mic_dsp.enabled {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Clean up background noise, balance your voice volume, and stop shouting from distorting.",
                    )
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
                );
                return;
            }

            if !mic_on {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Microphone is OFF above — turn on ALWAYS ON or PUSH TO TALK to hear changes live.",
                    )
                    .font(FontId::monospace(10.0))
                    .color(AMBER),
                );
            }

            // Preset selector row
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "PRESET");
                ui.add_space(6.0);
                for preset in [
                    MicDspPreset::Flat,
                    MicDspPreset::Broadcast,
                    MicDspPreset::Presence,
                    MicDspPreset::Warmth,
                ] {
                    let selected = self.draft.mic_dsp.preset == preset;
                    if sharp_button(ui, preset.label(), selected, vec2(0.0, 24.0)).clicked() {
                        self.draft.mic_dsp.apply_preset(preset);
                        self.push_live_audio_mix();
                        self.commit_config_now(None);
                    }
                }
                if self.draft.mic_dsp.preset == MicDspPreset::Custom {
                    ui.label(
                        RichText::new("● CUSTOM")
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(INDIGO_BORDER),
                    );
                }
            });

            // Live Compressor + Clipguard Gain Reduction Meter
            ui.add_space(10.0);
            gain_reduction_meter_row(
                ui,
                "VOICE LEVELING",
                status.mic_comp_gr_db,
                18.0,
                mic_on
                    && (self.draft.mic_dsp.compressor_enabled
                        || self.draft.mic_dsp.limiter_enabled),
            );

            let mut live_changed = false;
            let mut commit_needed = false;
            let mut mark_custom = false;

            // Stage 1: Low-Cut High-Pass Filter
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "1. RUMBLE & POP FILTER",
                    "Cuts low desk bumps and breath pops below this Hz.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.hpf_enabled, 42.0, 22.0) {
                        mark_custom = true;
                        live_changed = true;
                        commit_needed = true;
                    }
                });
            });
            if self.draft.mic_dsp.hpf_enabled {
                ui.add_space(6.0);
                let mut hz = f32::from(self.draft.mic_dsp.hpf_cutoff_hz);
                let resp = obs_slider(ui, &mut hz, 60.0..=160.0, |v| {
                    format!("{} Hz", v.round() as u16)
                });
                if resp.changed() {
                    self.draft.mic_dsp.hpf_cutoff_hz = (hz.round() as u16).clamp(60, 160);
                    mark_custom = true;
                    live_changed = true;
                }
                if resp.drag_stopped() {
                    commit_needed = true;
                }
            }

            // Stage 2: Smooth Noise Gate & Expander
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "2. BACKGROUND NOISE GATE",
                    "Mutes your mic when you stop talking.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.gate_enabled, 42.0, 22.0) {
                        live_changed = true;
                        commit_needed = true;
                    }
                });
            });
            if self.draft.mic_dsp.gate_enabled {
                ui.add_space(6.0);
                field_label(ui, "OPEN THRESHOLD");
                let mut thr = f32::from(self.draft.mic_dsp.gate_threshold_db);
                let r1 = obs_slider(ui, &mut thr, -60.0..=-10.0, |v| {
                    format!("{} dB", v.round() as i8)
                });
                if r1.changed() {
                    self.draft.mic_dsp.gate_threshold_db = (thr.round() as i8).clamp(-60, -10);
                    live_changed = true;
                }
                if r1.drag_stopped() {
                    commit_needed = true;
                }

                ui.add_space(4.0);
                field_label(ui, "CLOSED FLOOR");
                let mut flr = f32::from(self.draft.mic_dsp.gate_floor_db);
                let r2 = obs_slider(ui, &mut flr, -60.0..=0.0, |v| {
                    format!("{} dB", v.round() as i8)
                });
                if r2.changed() {
                    self.draft.mic_dsp.gate_floor_db = (flr.round() as i8).clamp(-60, 0);
                    live_changed = true;
                }
                if r2.drag_stopped() {
                    commit_needed = true;
                }

                ui.add_space(4.0);
                field_label(ui, "HOLD / RELEASE");
                let mut hold = f32::from(self.draft.mic_dsp.gate_hold_ms);
                let r3 = obs_slider(ui, &mut hold, 20.0..=500.0, |v| {
                    format!("{} ms", v.round() as u16)
                });
                if r3.changed() {
                    self.draft.mic_dsp.gate_hold_ms = (hold.round() as u16).clamp(20, 500);
                    live_changed = true;
                }
                if r3.drag_stopped() {
                    commit_needed = true;
                }

                let mut rel = f32::from(self.draft.mic_dsp.gate_release_ms);
                let r4 = obs_slider(ui, &mut rel, 20.0..=500.0, |v| {
                    format!("{} ms", v.round() as u16)
                });
                if r4.changed() {
                    self.draft.mic_dsp.gate_release_ms = (rel.round() as u16).clamp(20, 500);
                    live_changed = true;
                }
                if r4.drag_stopped() {
                    commit_needed = true;
                }
            }

            // Stage 3: 5-Band Parametric EQ
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "3. VOICE TONE (EQ)",
                    "Boosts clarity or warmth. Leave at 0 dB for natural voice.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.eq_enabled, 42.0, 22.0) {
                        mark_custom = true;
                        live_changed = true;
                        commit_needed = true;
                    }
                    if self.draft.mic_dsp.eq_enabled {
                        ui.add_space(6.0);
                        if sharp_button(ui, "RESET EQ", false, vec2(68.0, 22.0)).clicked() {
                            self.draft.mic_dsp.eq_bands = default_flat_eq_bands();
                            mark_custom = true;
                            live_changed = true;
                            commit_needed = true;
                        }
                    }
                });
            });
            if self.draft.mic_dsp.eq_enabled {
                let labels = [
                    "BASS (100 HZ)",
                    "WARMTH (250 HZ)",
                    "BODY (1.0 KHZ)",
                    "CLARITY (3.5 KHZ)",
                    "AIR (10 KHZ)",
                ];
                ui.add_space(6.0);
                for (band_idx, label) in labels.iter().enumerate() {
                    if band_idx > 0 {
                        ui.add_space(4.0);
                    }
                    field_label(ui, label);
                    let mut db =
                        f32::from(self.draft.mic_dsp.eq_bands[band_idx].gain_db_tenths) / 10.0;
                    let resp = obs_slider(ui, &mut db, -12.0..=12.0, |v| {
                        let rounded = (v * 2.0).round() / 2.0;
                        format!("{rounded:+.1} dB")
                    });
                    if resp.changed() {
                        let snapped_tenths = ((db * 2.0).round() as i16 * 5).clamp(-120, 120);
                        self.draft.mic_dsp.eq_bands[band_idx].gain_db_tenths = snapped_tenths;
                        mark_custom = true;
                        live_changed = true;
                    }
                    if resp.drag_stopped() {
                        commit_needed = true;
                    }
                }
            }

            // Stage 4: Split-Band De-Esser
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "4. HARSH \"S\" REDUCER (DE-ESSER)",
                    "Softens sharp S and T sounds.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.deesser_enabled, 42.0, 22.0) {
                        mark_custom = true;
                        live_changed = true;
                        commit_needed = true;
                    }
                });
            });
            if self.draft.mic_dsp.deesser_enabled {
                ui.add_space(6.0);
                field_label(ui, "TARGET FREQUENCY");
                let mut freq = f32::from(self.draft.mic_dsp.deesser_freq_hz);
                let r1 = obs_slider(ui, &mut freq, 4500.0..=10000.0, |v| {
                    format!("{:.1} kHz", (v / 100.0).round() / 10.0)
                });
                if r1.changed() {
                    self.draft.mic_dsp.deesser_freq_hz =
                        (((freq / 100.0).round() as u16) * 100).clamp(4500, 10000);
                    mark_custom = true;
                    live_changed = true;
                }
                if r1.drag_stopped() {
                    commit_needed = true;
                }

                ui.add_space(4.0);
                field_label(ui, "THRESHOLD / MAX REDUCTION");
                let mut thr = f32::from(self.draft.mic_dsp.deesser_threshold_db);
                let r2 = obs_slider(ui, &mut thr, -45.0..=-5.0, |v| {
                    format!("{} dB", v.round() as i8)
                });
                if r2.changed() {
                    self.draft.mic_dsp.deesser_threshold_db = (thr.round() as i8).clamp(-45, -5);
                    mark_custom = true;
                    live_changed = true;
                }
                if r2.drag_stopped() {
                    commit_needed = true;
                }

                let mut max_red = f32::from(self.draft.mic_dsp.deesser_max_reduction_db);
                let r3 = obs_slider(ui, &mut max_red, 0.0..=18.0, |v| {
                    format!("-{} dB", v.round() as u8)
                });
                if r3.changed() {
                    self.draft.mic_dsp.deesser_max_reduction_db = (max_red.round() as u8).min(18);
                    mark_custom = true;
                    live_changed = true;
                }
                if r3.drag_stopped() {
                    commit_needed = true;
                }
            }

            // Stage 5: Broadcast Soft-Knee Compressor
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "5. VOICE LEVELER (COMPRESSOR)",
                    "Raises quiet talk and tames loud hype to one steady level.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.compressor_enabled, 42.0, 22.0) {
                        mark_custom = true;
                        live_changed = true;
                        commit_needed = true;
                    }
                });
            });
            if self.draft.mic_dsp.compressor_enabled {
                ui.add_space(6.0);
                field_label(ui, "THRESHOLD");
                let mut thr = f32::from(self.draft.mic_dsp.comp_threshold_db);
                let r1 = obs_slider(ui, &mut thr, -40.0..=0.0, |v| {
                    format!("{} dB", v.round() as i8)
                });
                if r1.changed() {
                    self.draft.mic_dsp.comp_threshold_db = (thr.round() as i8).clamp(-40, 0);
                    mark_custom = true;
                    live_changed = true;
                }
                if r1.drag_stopped() {
                    commit_needed = true;
                }

                ui.add_space(4.0);
                field_label(ui, "RATIO");
                let mut ratio = f32::from(self.draft.mic_dsp.comp_ratio_tenths) / 10.0;
                let r2 = obs_slider(ui, &mut ratio, 1.0..=10.0, |v| {
                    format!("{:.1}:1", (v * 10.0).round() / 10.0)
                });
                if r2.changed() {
                    self.draft.mic_dsp.comp_ratio_tenths =
                        ((ratio * 10.0).round() as u8).clamp(10, 100);
                    mark_custom = true;
                    live_changed = true;
                }
                if r2.drag_stopped() {
                    commit_needed = true;
                }

                ui.add_space(4.0);
                field_label(ui, "VOLUME BOOST");
                let mut mk = f32::from(self.draft.mic_dsp.comp_makeup_db_tenths) / 10.0;
                let r3 = obs_slider(ui, &mut mk, 0.0..=18.0, |v| {
                    let rounded = (v * 2.0).round() / 2.0;
                    format!("+{rounded:.1} dB")
                });
                if r3.changed() {
                    self.draft.mic_dsp.comp_makeup_db_tenths =
                        ((mk * 2.0).round() as i16 * 5).clamp(0, 180);
                    mark_custom = true;
                    live_changed = true;
                }
                if r3.drag_stopped() {
                    commit_needed = true;
                }
            }

            // Stage 6: Clipguard-Style 2 ms Lookahead Anti-Clip Limiter
            obs_divider(ui);
            ui.horizontal(|ui| {
                field_label_tip(
                    ui,
                    "6. ANTI-DISTORTION LIMITER",
                    "Hard volume ceiling so screaming never clips or crackles.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if on_off_toggle(ui, &mut self.draft.mic_dsp.limiter_enabled, 42.0, 22.0) {
                        mark_custom = true;
                        live_changed = true;
                        commit_needed = true;
                    }
                });
            });
            if self.draft.mic_dsp.limiter_enabled {
                ui.add_space(6.0);
                field_label(ui, "MAX VOLUME CEILING");
                let mut ceil = f32::from(self.draft.mic_dsp.limiter_ceiling_db_tenths) / 10.0;
                let resp = obs_slider(ui, &mut ceil, -6.0..=-0.1, |v| {
                    format!("{:.1} dB", (v * 10.0).round() / 10.0)
                });
                if resp.changed() {
                    self.draft.mic_dsp.limiter_ceiling_db_tenths =
                        ((ceil * 10.0).round() as i16).clamp(-60, -1);
                    mark_custom = true;
                    live_changed = true;
                }
                if resp.drag_stopped() {
                    commit_needed = true;
                }
            }

            if mark_custom {
                self.draft.mic_dsp.preset = MicDspPreset::Custom;
            }
            if live_changed {
                self.push_live_audio_mix();
            }
            if commit_needed {
                self.commit_config_now(None);
            }
        });
    }

    pub(crate) fn render_auto_duck_panel(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        let audio_theme = active_theme(ui.ctx());
        let can_duck = self.draft.capture_desktop_audio && self.draft.mic_mode.is_enabled();

        grid_panel(ui, |ui| {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::VolumeHigh,
                    14.0,
                    if self.draft.auto_duck.enabled {
                        audio_theme.icon_accent
                    } else {
                        audio_theme.icon_muted
                    },
                );
                mono_label_tip(
                    ui,
                    "LOWER GAME AUDIO WHEN TALKING",
                    "Dips game sound in saved clips while you speak. Live headphones stay full volume.",
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut idx = usize::from(!self.draft.auto_duck.enabled);
                    if segmented_group_toned(
                        ui,
                        &mut idx,
                        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
                        44.0,
                        24.0,
                    ) {
                        self.draft.auto_duck.enabled = idx == 0;
                        self.push_live_audio_mix();
                        self.commit_config_now(None);
                    }
                });
            });

            if !self.draft.auto_duck.enabled {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Lowers game volume in saved clips while you talk (your live headphone audio stays untouched).",
                    )
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
                );
                return;
            }

            if !can_duck {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Turn on both System Sounds and Microphone above to use this.")
                        .font(FontId::monospace(10.0))
                        .color(AMBER),
                );
            }

            ui.add_space(10.0);
            gain_reduction_meter_row(
                ui,
                "VOLUME REDUCTION",
                status.system_duck_db,
                24.0,
                can_duck,
            );

            let mut live_changed = false;
            let mut commit_needed = false;

            ui.add_space(10.0);
            field_label_tip(
                ui,
                "VOLUME DROP",
                "How much quieter game sound gets when you talk.",
            );
            let mut depth = f32::from(self.draft.auto_duck.duck_amount_db);
            let r1 = obs_slider(ui, &mut depth, 3.0..=24.0, |v| {
                format!("-{} dB", v.round() as u8)
            });
            if r1.changed() {
                self.draft.auto_duck.duck_amount_db = (depth.round() as u8).clamp(3, 24);
                live_changed = true;
            }
            if r1.drag_stopped() {
                commit_needed = true;
            }

            ui.add_space(6.0);
            field_label_tip(
                ui,
                "VOICE TRIGGER LEVEL",
                "How loud you must speak before game sound lowers.",
            );
            let mut thr = f32::from(self.draft.auto_duck.threshold_db);
            let r2 = obs_slider(ui, &mut thr, -50.0..=-10.0, |v| {
                format!("{} dB", v.round() as i8)
            });
            if r2.changed() {
                self.draft.auto_duck.threshold_db = (thr.round() as i8).clamp(-50, -10);
                live_changed = true;
            }
            if r2.drag_stopped() {
                commit_needed = true;
            }

            ui.add_space(6.0);
            field_label(ui, "FADE DOWN / FADE BACK UP");
            let mut atk = f32::from(self.draft.auto_duck.attack_ms);
            let r3 = obs_slider(ui, &mut atk, 5.0..=200.0, |v| {
                format!("{} ms", v.round() as u16)
            });
            if r3.changed() {
                self.draft.auto_duck.attack_ms = (atk.round() as u16).clamp(5, 200);
                live_changed = true;
            }
            if r3.drag_stopped() {
                commit_needed = true;
            }

            let mut rel = f32::from(self.draft.auto_duck.release_ms);
            let r4 = obs_slider(ui, &mut rel, 50.0..=1500.0, |v| {
                format!("{} ms", v.round() as u16)
            });
            if r4.changed() {
                self.draft.auto_duck.release_ms = (rel.round() as u16).clamp(50, 1500);
                live_changed = true;
            }
            if r4.drag_stopped() {
                commit_needed = true;
            }

            if self.draft.audio_track_mode == AudioTrackMode::SevenTrackPerApp {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "7-Track mode: only lowers game volume in the main mix — separate app tracks stay untouched for post-save remixing.",
                    )
                    .font(FontId::monospace(10.0))
                    .color(EMERALD),
                );
            }

            if live_changed {
                self.push_live_audio_mix();
            }
            if commit_needed {
                self.commit_config_now(None);
            }
        });
    }
}
