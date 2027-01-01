//! Pinned in-app clip player, lossless trimmer, and video preview canvas.

use crate::views::clips_library::*;
use crate::*;

impl ControlApp {
    pub(crate) fn render_pinned_clip_player(
        &mut self,
        ui: &mut egui::Ui,
        cached_view: &CachedClipLibraryView,
        total_avail_h: f32,
        full_height_pane: bool,
    ) {
        // ── Unified Pinned In-App Clip Player & Lossless Trimmer (1 single timeline!) ──
        if self.active_preview.is_some() {
            #[derive(Default)]
            struct PinnedHeaderActions {
                close_preview: bool,
                toggle_theater: bool,
                open_ext: Option<PathBuf>,
                toggle_trim: Option<PathBuf>,
                toggle_remix: Option<PathBuf>,
                open_discord_modal: Option<(PathBuf, Option<(f64, f64)>)>,
                cancel_discord: bool,
                open_companion_clip: Option<(String, PathBuf, u64)>,
                toggle_fav: Option<String>,
            }
            let mut hdr = PinnedHeaderActions::default();
            let mut cancel_trim = false;
            let mut execute_trim = false;
            let mut remix_start_export_mp4 = false;
            let mut remix_start_export_wav = false;
            let mut remix_share_discord = false;
            let mut remix_close_panel = false;
            let mut remix_dismiss_banner = false;
            let mut remix_reveal_path: Option<PathBuf> = None;
            let mut remix_open_path: Option<PathBuf> = None;
            let mut remix_request_repaint = false;
            let mut step_clip_target: Option<(PathBuf, String, Vec<ClipBookmark>)> = None;
            let discord_busy_for_preview: Option<(u32, bool)> =
                self.discord_share_job.as_ref().map(|j| {
                    (
                        j.progress_pct.load(Ordering::Relaxed).min(100),
                        j.cancel_flag.load(Ordering::Relaxed),
                    )
                });
            let visible_clips = cached_view.visible_clips.as_slice();
            let preview_clip_meta = self
                .active_preview
                .as_ref()
                .and_then(|p| self.library_meta.clip_meta(&p.name).cloned());
            let cur_vis_idx = self
                .active_preview
                .as_ref()
                .and_then(|p| cached_view.visible_index_by_path.get(&p.path).copied());
            let prev_vis_idx = cur_vis_idx.and_then(|i| i.checked_sub(1));
            let next_vis_idx =
                cur_vis_idx.and_then(|i| (i + 1 < visible_clips.len()).then_some(i + 1));

            let mut active_trim = self.active_preview.as_ref().and_then(|p| {
                self.trim_modal
                    .as_ref()
                    .filter(|t| t.path == p.path)
                    .cloned()
            });
            let is_trimming_here = active_trim.is_some();
            let preview_audio_probe = self
                .active_preview
                .as_ref()
                .and_then(|p| self.clip_audio_probe_cache.get(&p.path).cloned());
            let supports_audio_remix = preview_audio_probe
                .as_ref()
                .is_some_and(ClipRemixProbe::supports_remix);
            let audio_track_count = preview_audio_probe.as_ref().map_or(0, |p| p.tracks.len());
            let is_remixing_here = self
                .active_preview
                .as_ref()
                .is_some_and(|p| self.remix_panel.as_ref().is_some_and(|r| r.path == p.path));
            let remix_inspector_open = is_remixing_here
                && self
                    .remix_panel
                    .as_ref()
                    .is_some_and(RemixPanelState::is_inspector_open);
            let remix_export_busy_name =
                self.remix_export_job.as_ref().map(|j| j.clip_name.clone());
            let last_remix_banner = self.last_remix_export.clone();

            let clip_review_ext = self
                .find_compatible_extension_with_capability("clip-review")
                .map(|e| (e.manifest.id.clone(), e.manifest.display_name.clone()));
            let is_theater = self.player_theater_mode;
            let player_shortcuts_allowed = !self.has_blocking_modal();
            if let Some(ref mut preview) = self.active_preview {
                let snap = preview.session.snapshot();
                let is_fav = self.library_meta.is_favourite(&preview.name);
                let dur = active_trim
                    .as_ref()
                    .map_or(snap.duration_secs as f32, |t| t.duration_secs)
                    .max(0.1);
                let live_pts = preview
                    .scrub_pts_secs
                    .unwrap_or(if preview.last_frame_seq > 0 {
                        preview.displayed_pts_secs
                    } else {
                        snap.position_secs
                    });
                let pos = live_pts.clamp(0.0, f64::from(dur)) as f32;
                let min_span = 0.5_f32.min(dur * 0.5).max(0.1);

                // Compute generous video height so the clip fills the player instead of shrinking tiny!
                let avail_pane_w = ui.available_width();
                let est_compact_hdr = avail_pane_w < 1100.0;
                let video_max_h = if full_height_pane {
                    let mut chrome = 34.0_f32; // frame margins + gaps
                    chrome += if est_compact_hdr { 56.0 } else { 28.0 };
                    chrome += if !preview.bookmarks().is_empty() {
                        if is_trimming_here { 46.0 } else { 38.0 }
                    } else if is_trimming_here {
                        28.0
                    } else {
                        18.0
                    };
                    chrome += 30.0; // transport bar
                    if is_trimming_here {
                        chrome += 40.0;
                    }
                    if is_remixing_here {
                        chrome += if remix_inspector_open { 340.0 } else { 268.0 };
                    }
                    if !preview.bookmarks().is_empty() {
                        chrome += 30.0;
                    }
                    (total_avail_h - chrome).clamp(200.0, 680.0)
                } else {
                    (total_avail_h * 0.52).clamp(240.0, 480.0)
                };

                // Player keyboard shortcuts when no text input is focused and no modal is open:
                // Left/Comma & Right/Period = ±1 frame (Shift = ±0.25s), F = Theater.
                // (Space play/pause is consumed once at the top of `update()`.)
                let mut kb_step_delta: Option<f64> = None;
                if !ui.ctx().wants_keyboard_input() && player_shortcuts_allowed {
                    ui.input(|i| {
                        if i.key_pressed(Key::F) && !i.modifiers.ctrl && !i.modifiers.alt {
                            hdr.toggle_theater = true;
                        }
                        let step = if i.modifiers.shift { 0.25 } else { 1.0 / 60.0 };
                        if i.key_pressed(Key::ArrowLeft) || i.key_pressed(Key::Comma) {
                            kb_step_delta = Some(-step);
                        } else if i.key_pressed(Key::ArrowRight) || i.key_pressed(Key::Period) {
                            kb_step_delta = Some(step);
                        }
                    });
                }
                if let Some(delta) = kb_step_delta {
                    if snap.is_playing {
                        preview.session.set_playing(false);
                    }
                    preview
                        .session
                        .seek((live_pts + delta).clamp(0.0, f64::from(dur)));
                }

                Frame::NONE
                        .fill(BG_CELL)
                        .stroke(Stroke::new(
                            1.2_f32,
                            if is_trimming_here {
                                EMERALD_BORDER
                            } else {
                                INDIGO_BORDER
                            },
                        ))
                        .corner_radius(CornerRadius::same(3))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            let header_w = ui.available_width();
                            let compact_header = header_w < 1210.0;
                            let ui_theme = active_theme(ui.ctx());

                            let active_trim_span = active_trim
                                .as_ref()
                                .map(|t| (f64::from(t.start_secs), f64::from(t.end_secs)));
                            // Helper closure for non-wrapping header action buttons (fixes F/A/V wrap!).
                            let render_header_actions =
                                |ui: &mut egui::Ui,
                                 rtl: bool,
                                 include_close: bool,
                                 actions: &mut PinnedHeaderActions| {
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                    let draw_fav = |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                        let clicked = if is_fav {
                                            icon_tinted_button(
                                                ui,
                                                WispIcon::StarFilled,
                                                "FAV",
                                                ui_theme.icon_warning,
                                                AMBER,
                                                AMBER_BG,
                                                AMBER_BORDER,
                                                vec2(58.0, 22.0),
                                            )
                                            .clicked()
                                        } else {
                                            icon_sharp_button(
                                                ui,
                                                WispIcon::Star,
                                                "FAV",
                                                false,
                                                vec2(58.0, 22.0),
                                            )
                                            .clicked()
                                        };
                                        if clicked {
                                            actions.toggle_fav = Some(preview.name.clone());
                                        }
                                    };
                                    let draw_trim = |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                        let resp = if is_trimming_here {
                                            icon_tinted_button(
                                                ui,
                                                WispIcon::Scissors,
                                                "TRIMMING",
                                                ui_theme.icon_success,
                                                EMERALD,
                                                EMERALD_BG,
                                                EMERALD_BORDER,
                                                vec2(88.0, 22.0),
                                            )
                                        } else {
                                            icon_sharp_button(
                                                ui,
                                                WispIcon::Scissors,
                                                "TRIM",
                                                false,
                                                vec2(66.0, 22.0),
                                            )
                                        };
                                        if resp
                                            .on_hover_text(if is_trimming_here {
                                                "Exit lossless trim mode (Esc)"
                                            } else {
                                                "Drag start/end handles right on this playback timeline to lossless-trim"
                                            })
                                            .clicked()
                                        {
                                            actions.toggle_trim = Some(preview.path.clone());
                                        }
                                    };
                                    let draw_audio_mix =
                                        |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                            if !supports_audio_remix {
                                                let lbl = if audio_track_count == 1 {
                                                    "MIX 1T"
                                                } else {
                                                    "NO MIX"
                                                };
                                                let tip = if audio_track_count == 1 {
                                                    "Recorded as 1 track. Set Settings → Audio → 7-TRACK for future clips."
                                                } else {
                                                    "Clip has no remixable audio tracks."
                                                };
                                                ui.add_enabled(
                                                    false,
                                                    egui::Button::new(
                                                        RichText::new(lbl)
                                                            .font(FontId::monospace(10.0))
                                                            .color(TEXT_LABEL),
                                                    )
                                                    .fill(BG_SURFACE)
                                                    .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                                                    .corner_radius(CornerRadius::same(2))
                                                    .min_size(vec2(66.0, 22.0)),
                                                )
                                                .on_disabled_hover_text(tip);
                                                return;
                                            }
                                            let lbl = if is_remixing_here {
                                                "MIXING".to_string()
                                            } else {
                                                format!("MIX {audio_track_count}T")
                                            };
                                            let resp = if is_remixing_here {
                                                icon_tinted_button(
                                                    ui,
                                                    WispIcon::Sliders,
                                                    &lbl,
                                                    CYAN,
                                                    CYAN,
                                                    CYAN_BG,
                                                    CYAN_BORDER,
                                                    vec2(80.0, 22.0),
                                                )
                                            } else {
                                                icon_sharp_button(
                                                    ui,
                                                    WispIcon::Sliders,
                                                    &lbl,
                                                    false,
                                                    vec2(78.0, 22.0),
                                                )
                                            };
                                            if resp
                                                .on_hover_text(format!(
                                                    "Mute, solo, or adjust {audio_track_count} audio tracks live, then export."
                                                ))
                                                .clicked()
                                            {
                                                actions.toggle_remix = Some(preview.path.clone());
                                            }
                                        };
                                    let draw_ext = |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                        if icon_sharp_button(
                                            ui,
                                            WispIcon::ExternalLink,
                                            "EXTERNAL",
                                            false,
                                            vec2(86.0, 22.0),
                                        )
                                        .on_hover_text("Open in default Windows player")
                                        .clicked()
                                        {
                                            actions.open_ext = Some(preview.path.clone());
                                        }
                                    };

                                    let draw_theater = |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                        let (ic, lbl, w) = if is_theater {
                                            (WispIcon::Minimize, "CLIPS", 68.0)
                                        } else {
                                            (WispIcon::Maximize, "THEATER", 82.0)
                                        };
                                        if icon_sharp_button(ui, ic, lbl, is_theater, vec2(w, 22.0))
                                            .on_hover_text(if is_theater {
                                                "Show side clip list (F)"
                                            } else {
                                                "Expand video player to full width (F)"
                                            })
                                            .clicked()
                                        {
                                            actions.toggle_theater = true;
                                        }
                                    };

                                    let draw_discord = |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                        if let Some((pct, cancelling)) = discord_busy_for_preview {
                                            let lbl = if cancelling {
                                                "CANCEL...".to_string()
                                            } else {
                                                format!("DISCORD {pct}%")
                                            };
                                            if icon_tinted_button(
                                                ui,
                                                WispIcon::Close,
                                                &lbl,
                                                AMBER,
                                                AMBER,
                                                AMBER_BG,
                                                AMBER_BORDER,
                                                vec2(102.0, 22.0),
                                            )
                                            .on_hover_text("Click to cancel Discord shrink")
                                            .clicked()
                                            {
                                                actions.cancel_discord = true;
                                            }
                                        } else if icon_tinted_button(
                                            ui,
                                            WispIcon::Zap,
                                            "DISCORD",
                                            BLURPLE,
                                            TEXT_WHITE,
                                            BLURPLE_BG,
                                            BLURPLE_BORDER,
                                            vec2(82.0, 22.0),
                                        )
                                        .on_hover_text(
                                            "Copy for Discord — pick size cap (<10/25/50/100 MB) & copy to clipboard for Ctrl+V",
                                        )
                                        .clicked()
                                        {
                                            actions.open_discord_modal =
                                                Some((preview.path.clone(), active_trim_span));
                                        }
                                    };

                                    let cur_pos_ms = (snap.position_secs.max(0.0) * 1000.0) as u64;
                                    let draw_companion_review =
                                        |ui: &mut egui::Ui, actions: &mut PinnedHeaderActions| {
                                            if let Some((ref ext_id, ref display_name)) =
                                                clip_review_ext
                                                && icon_tinted_button(
                                                    ui,
                                                    WispIcon::Sparkles,
                                                    "REVIEW",
                                                    INDIGO_BORDER,
                                                    TEXT_WHITE,
                                                    INDIGO_TINT,
                                                    INDIGO_BORDER,
                                                    vec2(78.0, 22.0),
                                                )
                                                .on_hover_text(format!(
                                                    "Open this clip in {display_name} at current playhead"
                                                ))
                                                .clicked()
                                            {
                                                actions.open_companion_clip = Some((
                                                    ext_id.clone(),
                                                    preview.path.clone(),
                                                    cur_pos_ms,
                                                ));
                                            }
                                        };

                                    if rtl {
                                        if include_close && close_x_button(ui).clicked() {
                                            actions.close_preview = true;
                                        }
                                        draw_theater(ui, actions);
                                        draw_ext(ui, actions);
                                        draw_companion_review(ui, actions);
                                        draw_discord(ui, actions);
                                        draw_audio_mix(ui, actions);
                                        draw_trim(ui, actions);
                                        draw_fav(ui, actions);
                                    } else {
                                        draw_fav(ui, actions);
                                        draw_trim(ui, actions);
                                        draw_audio_mix(ui, actions);
                                        draw_discord(ui, actions);
                                        draw_companion_review(ui, actions);
                                        draw_ext(ui, actions);
                                        draw_theater(ui, actions);
                                    }
                                };

                            // Row 1: Title + Tags (truncated cleanly to left slot) + Close/Actions
                            let right_reserve = if compact_header { 34.0 } else { 900.0 };
                            let left_cap = (header_w - right_reserve).max(160.0);
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    vec2(left_cap, 22.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.style_mut().wrap_mode =
                                            Some(egui::TextWrapMode::Extend);
                                        icon_widget(
                                            ui,
                                            if is_trimming_here {
                                                WispIcon::Scissors
                                            } else {
                                                WispIcon::Film
                                            },
                                            13.0,
                                            if is_trimming_here {
                                                ui_theme.icon_success
                                            } else {
                                                ui_theme.icon_accent
                                            },
                                        );
                                        ui.label(
                                            RichText::new(if is_trimming_here {
                                                "LOSSLESS TRIM"
                                            } else {
                                                "PINNED PLAYER"
                                            })
                                            .font(FontId::monospace(10.0))
                                            .strong()
                                            .color(if is_trimming_here {
                                                EMERALD
                                            } else {
                                                INDIGO_BORDER
                                            }),
                                        );
                                        if let Some(ref meta) = preview_clip_meta {
                                            for tag in meta.tags.iter().take(2) {
                                                let (bg, bd, fg) = clip_event_tag_colors(tag);
                                                Frame::NONE
                                                    .fill(bg)
                                                    .stroke(Stroke::new(1.0_f32, bd))
                                                    .corner_radius(CornerRadius::same(2))
                                                    .inner_margin(Margin::symmetric(5, 1))
                                                    .show(ui, |ui| {
                                                        ui.label(
                                                            RichText::new(tag)
                                                                .font(FontId::monospace(9.0))
                                                                .strong()
                                                                .color(fg),
                                                        );
                                                    });
                                            }
                                            if let Some(rn) = meta.round {
                                                ui.label(
                                                    RichText::new(format!("R{rn:02}"))
                                                        .font(FontId::monospace(9.5))
                                                        .color(TEXT_LABEL),
                                                );
                                            }
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(friendly_clip_title(&preview.name))
                                                    .font(FontId::monospace(10.5))
                                                    .strong()
                                                    .color(TEXT_WHITE),
                                            )
                                            .truncate(),
                                        );
                                        if !compact_header && snap.width > 0 && snap.height > 0 {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}×{}",
                                                    snap.width, snap.height
                                                ))
                                                .font(FontId::monospace(9.5))
                                                .color(TEXT_LABEL),
                                            );
                                        }
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if compact_header {
                                        if close_x_button(ui).clicked() {
                                            hdr.close_preview = true;
                                        }
                                    } else {
                                        render_header_actions(ui, true, true, &mut hdr);
                                    }
                                });
                            });

                            // Compact Row 2 toolbar on default/narrow widths — zero overlap or text wrap!
                            if compact_header {
                                ui.add_space(5.0);
                                ui.horizontal_wrapped(|ui| {
                                    render_header_actions(ui, false, false, &mut hdr);
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if snap.width > 0 && snap.height > 0 {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}×{}",
                                                    snap.width, snap.height
                                                ))
                                                .font(FontId::monospace(9.5))
                                                .color(TEXT_LABEL),
                                            );
                                        }
                                    });
                                });
                            }

                            ui.add_space(6.0);
                            let mut toggle_play_now = false;
                            let video_tex = preview
                                .shared_gpu_frame
                                .map(|f| {
                                    (
                                        SHARED_VIDEO_TEXTURE_ID,
                                        [f.width as usize, f.height as usize],
                                    )
                                })
                                .or_else(|| preview.texture.as_ref().map(|t| (t.id(), t.size())));
                            let _video_frame_rect = render_preview_video_canvas(
                                ui,
                                video_tex,
                                snap.is_playing,
                                snap.error.as_deref(),
                                video_max_h,
                                || {
                                    toggle_play_now = true;
                                },
                            );
                            if toggle_play_now {
                                preview.session.set_playing(!snap.is_playing);
                            }

                            // ONE unified interactive scrubber timeline (with bookmark icons +
                            // directly draggable `[` START and `]` END trim handles).
                            ui.add_space(4.0);
                            let bar_w = ui.available_width();
                            let has_markers = !preview.bookmarks().is_empty();
                            let bar_h = if has_markers {
                                if is_trimming_here { 42.0 } else { 34.0 }
                            } else if is_trimming_here {
                                24.0
                            } else {
                                14.0
                            };
                            let (bar_rect, bar_resp) =
                                ui.allocate_exact_size(vec2(bar_w, bar_h), Sense::click_and_drag());
                            let track_h = if is_trimming_here { 11.0 } else { 7.0 };
                            let track_rect = if has_markers {
                                Rect::from_min_max(
                                    pos2(bar_rect.left(), bar_rect.bottom() - track_h - 5.0),
                                    pos2(bar_rect.right(), bar_rect.bottom() - 5.0),
                                )
                            } else {
                                Rect::from_min_max(
                                    pos2(bar_rect.left(), bar_rect.center().y - track_h * 0.5),
                                    pos2(bar_rect.right(), bar_rect.center().y + track_h * 0.5),
                                )
                            };
                            let frac = (pos / dur).clamp(0.0, 1.0);
                            let head_x = track_rect.left() + frac * bar_w;

                            // Handle interactive trim handle dragging + normal playhead scrubbing.
                            let mut seek_to_secs: Option<f64> = None;
                            if let Some(ref mut tm) = active_trim {
                                let x0 = track_rect.left()
                                    + (tm.start_secs / dur).clamp(0.0, 1.0) * bar_w;
                                let x1 = track_rect.left()
                                    + (tm.end_secs / dur).clamp(0.0, 1.0) * bar_w;
                                let start_hit = Rect::from_center_size(
                                    pos2(x0, track_rect.center().y),
                                    vec2(22.0, track_h + 14.0),
                                );
                                let end_hit = Rect::from_center_size(
                                    pos2(x1, track_rect.center().y),
                                    vec2(22.0, track_h + 14.0),
                                );
                                if let Some(hp) = bar_resp.hover_pos()
                                    && (start_hit.contains(hp) || end_hit.contains(hp))
                                {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                }
                                if (bar_resp.drag_started() || bar_resp.clicked())
                                    && let Some(pt) = bar_resp.interact_pointer_pos() {
                                        let d_start = (pt.x - x0).abs();
                                        let d_end = (pt.x - x1).abs();
                                        if d_start <= 14.0 && d_start <= d_end {
                                            tm.active_drag = Some(TrimDragTarget::Start);
                                        } else if d_end <= 14.0 {
                                            tm.active_drag = Some(TrimDragTarget::End);
                                        } else {
                                            tm.active_drag = Some(TrimDragTarget::Playhead);
                                        }
                                    }
                                if (bar_resp.dragged() || bar_resp.clicked())
                                    && let Some(pt) = bar_resp.interact_pointer_pos()
                                {
                                    let t = ((pt.x - track_rect.left()) / bar_w).clamp(0.0, 1.0)
                                        * dur;
                                    match tm.active_drag.unwrap_or(TrimDragTarget::Playhead) {
                                        TrimDragTarget::Start => {
                                            tm.start_secs = t.clamp(0.0, (tm.end_secs - min_span).max(0.0));
                                            seek_to_secs = Some(f64::from(tm.start_secs));
                                        }
                                        TrimDragTarget::End => {
                                            tm.end_secs = t.clamp((tm.start_secs + min_span).min(dur), dur);
                                            seek_to_secs = Some(f64::from(tm.end_secs));
                                        }
                                        TrimDragTarget::Playhead => {
                                            seek_to_secs = Some(f64::from(t));
                                        }
                                    }
                                }
                                if !bar_resp.dragged() {
                                    tm.active_drag = None;
                                }
                            } else if (bar_resp.clicked() || bar_resp.dragged())
                                && let Some(ptr_pos) = bar_resp.interact_pointer_pos()
                            {
                                let seek_frac =
                                    ((ptr_pos.x - track_rect.left()) / bar_w).clamp(0.0, 1.0);
                                seek_to_secs = Some(f64::from(seek_frac * dur));
                            }

                            // Paint track background, kept trim selection, progress fill, and borders.
                            {
                                let p = ui.painter();
                                p.rect_filled(track_rect, CornerRadius::same(2), BG_OBSIDIAN);
                                if let Some(ref tm) = active_trim {
                                    let x0 = track_rect.left()
                                        + (tm.start_secs / dur).clamp(0.0, 1.0) * bar_w;
                                    let x1 = track_rect.left()
                                        + (tm.end_secs / dur).clamp(0.0, 1.0) * bar_w;
                                    let sel_rect = Rect::from_min_max(
                                        pos2(x0, track_rect.top()),
                                        pos2(x1.max(x0 + 2.0), track_rect.bottom()),
                                    );
                                    p.rect_filled(sel_rect, CornerRadius::same(2), INDIGO_TINT);
                                    let prog_x = head_x.clamp(x0, x1);
                                    if prog_x > x0 + 0.5 {
                                        p.rect_filled(
                                            Rect::from_min_max(
                                                pos2(x0, track_rect.top()),
                                                pos2(prog_x, track_rect.bottom()),
                                            ),
                                            CornerRadius::same(2),
                                            INDIGO_SOLID,
                                        );
                                    }
                                    p.rect_stroke(
                                        sel_rect,
                                        CornerRadius::same(2),
                                        Stroke::new(1.2_f32, EMERALD_BORDER),
                                        egui::StrokeKind::Inside,
                                    );
                                } else {
                                    p.rect_filled(
                                        Rect::from_min_max(
                                            track_rect.min,
                                            pos2(head_x, track_rect.max.y),
                                        ),
                                        CornerRadius::same(2),
                                        INDIGO_SOLID,
                                    );
                                }
                                p.rect_stroke(
                                    track_rect,
                                    CornerRadius::same(2),
                                    Stroke::new(1.0_f32, BORDER_GRID),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let clicked_marker_secs = {
                                let cached_markers = preview.timeline_markers(dur);
                                paint_timeline_event_markers(
                                    ui,
                                    bar_rect,
                                    track_rect,
                                    cached_markers,
                                    "player_tl",
                                )
                            };
                            if let Some(seek_t) = clicked_marker_secs {
                                seek_to_secs = Some(seek_t);
                            }

                            // Paint playhead + draggable emerald `[` START / `]` END trim handles.
                            {
                                let p = ui.painter();
                                if let Some(ref tm) = active_trim {
                                    let x0 = track_rect.left()
                                        + (tm.start_secs / dur).clamp(0.0, 1.0) * bar_w;
                                    let x1 = track_rect.left()
                                        + (tm.end_secs / dur).clamp(0.0, 1.0) * bar_w;
                                    // Vertical playhead needle
                                    p.line_segment(
                                        [
                                            pos2(head_x, track_rect.top() - 3.0),
                                            pos2(head_x, track_rect.bottom() + 3.0),
                                        ],
                                        Stroke::new(2.0_f32, TEXT_WHITE),
                                    );
                                    for (hx, dragging) in [
                                        (x0, tm.active_drag == Some(TrimDragTarget::Start)),
                                        (x1, tm.active_drag == Some(TrimDragTarget::End)),
                                    ] {
                                        let h_rect = Rect::from_center_size(
                                            pos2(hx, track_rect.center().y),
                                            vec2(10.0, track_h + 10.0),
                                        );
                                        p.rect_filled(
                                            h_rect,
                                            CornerRadius::same(2),
                                            if dragging { TEXT_WHITE } else { EMERALD },
                                        );
                                        p.rect_stroke(
                                            h_rect,
                                            CornerRadius::same(2),
                                            Stroke::new(1.0_f32, BG_OBSIDIAN),
                                            egui::StrokeKind::Inside,
                                        );
                                        p.line_segment(
                                            [
                                                pos2(hx, h_rect.top() + 4.0),
                                                pos2(hx, h_rect.bottom() - 4.0),
                                            ],
                                            Stroke::new(1.5_f32, BG_OBSIDIAN),
                                        );
                                    }
                                } else {
                                    p.circle_filled(
                                        pos2(head_x, track_rect.center().y),
                                        5.5,
                                        TEXT_WHITE,
                                    );
                                }
                            }

                            if let Some(seek_t) = seek_to_secs {
                                preview.session.seek(seek_t);
                            }

                            // Unified playback transport + Prev/Next clip + audio volume bar
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                let (play_icon, play_lbl) = if snap.is_playing {
                                    (
                                        WispIcon::Pause,
                                        if is_trimming_here {
                                            "PAUSE CUT"
                                        } else {
                                            "PAUSE"
                                        },
                                    )
                                } else if is_trimming_here {
                                    (WispIcon::PlayFilled, "PREVIEW CUT")
                                } else {
                                    (WispIcon::PlayFilled, "PLAY")
                                };
                                let play_w = if is_trimming_here { 116.0 } else { 82.0 };
                                if icon_primary_button(ui, play_icon, play_lbl, vec2(play_w, 24.0))
                                    .on_hover_text(if is_trimming_here {
                                        "Loop playback over the green [Start .. End] range (Space)"
                                    } else {
                                        "Play / Pause (Space)"
                                    })
                                    .clicked()
                                {
                                    toggle_play_now = true;
                                }
                                if sharp_button(ui, "-5s", false, vec2(34.0, 24.0)).clicked() {
                                    preview.session.seek((live_pts - 5.0).max(0.0));
                                }
                                if sharp_button(ui, "-1F", false, vec2(34.0, 24.0))
                                    .on_hover_text("Step back 1 frame (← or , · Shift = -0.25s)")
                                    .clicked()
                                {
                                    if snap.is_playing {
                                        preview.session.set_playing(false);
                                    }
                                    preview.session.seek((live_pts - (1.0 / 60.0)).max(0.0));
                                }
                                if sharp_button(ui, "+1F", false, vec2(34.0, 24.0))
                                    .on_hover_text("Step forward 1 frame (→ or . · Shift = +0.25s)")
                                    .clicked()
                                {
                                    if snap.is_playing {
                                        preview.session.set_playing(false);
                                    }
                                    preview
                                        .session
                                        .seek((live_pts + (1.0 / 60.0)).min(f64::from(dur)));
                                }
                                if sharp_button(ui, "+5s", false, vec2(34.0, 24.0)).clicked() {
                                    preview
                                        .session
                                        .seek((live_pts + 5.0).min(f64::from(dur)));
                                }
                                if !is_trimming_here {
                                    for (entry_idx, icon, tip) in [
                                        (prev_vis_idx, WispIcon::StepBack, "Previous clip"),
                                        (next_vis_idx, WispIcon::StepForward, "Next clip"),
                                    ] {
                                        if ui
                                            .add_enabled_ui(entry_idx.is_some(), |ui| {
                                                icon_only_button(
                                                    ui,
                                                    icon,
                                                    13.0,
                                                    ui_theme.icon_default,
                                                    false,
                                                    vec2(26.0, 24.0),
                                                )
                                            })
                                            .inner
                                            .on_hover_text(tip)
                                            .clicked()
                                            && let Some(idx) = entry_idx
                                            && let Some(c) = visible_clips.get(idx)
                                        {
                                            step_clip_target = Some((
                                                c.path.clone(),
                                                c.name.clone(),
                                                c.bookmarks.clone(),
                                            ));
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                let cur_time_lbl = if !snap.is_playing {
                                    format_mm_ss_hundredths(pos)
                                } else {
                                    format_mm_ss_tenths(pos)
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{} / {}",
                                        cur_time_lbl,
                                        format_mm_ss_tenths(dur)
                                    ))
                                    .font(FontId::monospace(10.0))
                                    .strong()
                                    .color(TEXT_WHITE),
                                );
                                if (snap.playback_speed - 1.0).abs() > 0.02
                                    && sharp_button(
                                        ui,
                                        &format!("{:.2}x", snap.playback_speed),
                                        true,
                                        vec2(44.0, 22.0),
                                    )
                                    .on_hover_text("Active playback speed (click to reset to 1.0x)")
                                    .clicked()
                                {
                                    preview.session.set_playback_speed(1.0);
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if snap.has_audio {
                                        let muted_visual = snap.muted || snap.volume <= 0.01;
                                        let display_vol = if snap.muted {
                                            0.0_f32
                                        } else {
                                            snap.volume.clamp(0.0, 1.0)
                                        };
                                        ui.label(
                                            RichText::new(format!(
                                                "{:3.0}%",
                                                (display_vol * 100.0).round()
                                            ))
                                            .font(FontId::monospace(9.5))
                                            .color(if muted_visual {
                                                TEXT_LABEL
                                            } else {
                                                TEXT_SECONDARY
                                            }),
                                        );
                                        // High-contrast Obsidian Grid custom volume rail (always visible!)
                                        let (vol_rect, vol_resp) = ui.allocate_exact_size(
                                            vec2(88.0, 20.0),
                                            Sense::click_and_drag(),
                                        );
                                        let vol_resp = vol_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("Drag or click to adjust playback volume");
                                        let rail_h = 5.0_f32;
                                        let rail = Rect::from_min_max(
                                            pos2(
                                                vol_rect.left() + 4.0,
                                                vol_rect.center().y - rail_h * 0.5,
                                            ),
                                            pos2(
                                                vol_rect.right() - 4.0,
                                                vol_rect.center().y + rail_h * 0.5,
                                            ),
                                        );
                                        if (vol_resp.clicked() || vol_resp.dragged())
                                            && let Some(ptr) = vol_resp.interact_pointer_pos()
                                        {
                                            let next_v = ((ptr.x - rail.left())
                                                / rail.width().max(1.0))
                                            .clamp(0.0, 1.0);
                                            preview.session.set_volume(next_v);
                                            if snap.muted && next_v > 0.01 {
                                                preview.session.set_muted(false);
                                            }
                                        }
                                        let p = ui.painter();
                                        p.rect(
                                            rail,
                                            CornerRadius::same(2),
                                            BG_OBSIDIAN,
                                            Stroke::new(1.0_f32, BORDER_GRID),
                                            egui::StrokeKind::Inside,
                                        );
                                        let fill_x = rail.left() + display_vol * rail.width();
                                        if display_vol > 0.01 {
                                            p.rect_filled(
                                                Rect::from_min_max(
                                                    rail.min,
                                                    pos2(fill_x, rail.max.y),
                                                ),
                                                CornerRadius::same(2),
                                                INDIGO_SOLID_HOVER,
                                            );
                                        }
                                        p.circle(
                                            pos2(fill_x, rail.center().y),
                                            if vol_resp.hovered() || vol_resp.dragged() {
                                                5.5
                                            } else {
                                                4.5
                                            },
                                            TEXT_WHITE,
                                            Stroke::new(1.2_f32, INDIGO_BORDER),
                                        );

                                        let mute_icon = if muted_visual {
                                            WispIcon::VolumeOff
                                        } else {
                                            WispIcon::VolumeHigh
                                        };
                                        let mute_tint = if muted_visual {
                                            ui_theme.icon_danger
                                        } else {
                                            ui_theme.icon_default
                                        };
                                        if icon_only_button(
                                            ui,
                                            mute_icon,
                                            14.0,
                                            mute_tint,
                                            snap.muted,
                                            vec2(28.0, 24.0),
                                        )
                                        .on_hover_text("Mute / Unmute audio")
                                        .clicked()
                                        {
                                            preview.session.set_muted(!snap.muted);
                                        }
                                    } else {
                                        ui.label(
                                            RichText::new("VIDEO ONLY")
                                                .font(FontId::monospace(9.5))
                                                .color(TEXT_LABEL),
                                        );
                                    }
                                });
                            });

                            // Compact Inline Trim Footer Bar
                            if let Some(ref mut tm) = active_trim {
                                ui.add_space(6.0);
                                Frame::NONE
                                    .fill(BG_SURFACE)
                                    .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                                    .corner_radius(CornerRadius::same(2))
                                    .inner_margin(Margin::symmetric(8, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.style_mut().wrap_mode =
                                                Some(egui::TextWrapMode::Extend);
                                            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                            ui.label(
                                                RichText::new(format!(
                                                    "IN {}",
                                                    format_mm_ss_tenths(tm.start_secs)
                                                ))
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(EMERALD),
                                            );
                                            if sharp_button(ui, "SET IN", false, vec2(52.0, 22.0))
                                                .on_hover_text(
                                                    "Snap trim start handle to current playhead",
                                                )
                                                .clicked()
                                            {
                                                tm.start_secs =
                                                    pos.clamp(0.0, (tm.end_secs - min_span).max(0.0));
                                            }
                                            ui.label(
                                                RichText::new(format!(
                                                    "OUT {}",
                                                    format_mm_ss_tenths(tm.end_secs)
                                                ))
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(EMERALD),
                                            );
                                            if sharp_button(ui, "SET OUT", false, vec2(58.0, 22.0))
                                                .on_hover_text(
                                                    "Snap trim end handle to current playhead",
                                                )
                                                .clicked()
                                            {
                                                tm.end_secs =
                                                    pos.clamp((tm.start_secs + min_span).min(dur), dur);
                                            }
                                            let sel_len = (tm.end_secs - tm.start_secs).max(0.0);
                                            ui.label(
                                                RichText::new(format!(
                                                    "KEEP {}",
                                                    format_mm_ss_tenths(sel_len)
                                                ))
                                                .font(FontId::monospace(10.0))
                                                .strong()
                                                .color(TEXT_WHITE),
                                            );
                                            if icon_primary_button(
                                                ui,
                                                WispIcon::Save,
                                                "SAVE TRIMMED COPY",
                                                vec2(150.0, 22.0),
                                            )
                                            .on_hover_text(
                                                "Zero re-encoding lossless GOP-aligned cut",
                                            )
                                            .clicked()
                                            {
                                                execute_trim = true;
                                            }
                                            if icon_tinted_button(
                                                ui,
                                                WispIcon::Zap,
                                                "COPY CUT",
                                                BLURPLE,
                                                TEXT_WHITE,
                                                BLURPLE_BG,
                                                BLURPLE_BORDER,
                                                vec2(96.0, 22.0),
                                            )
                                            .on_hover_text(
                                                "Choose Discord size cap (<10/25/50/100 MB) and copy ONLY this [IN..OUT] cut to clipboard",
                                            )
                                            .clicked()
                                            {
                                                hdr.open_discord_modal = Some((
                                                    tm.path.clone(),
                                                    Some((
                                                        f64::from(tm.start_secs),
                                                        f64::from(tm.end_secs),
                                                    )),
                                                ));
                                            }
                                            if sharp_button(ui, "CANCEL", false, vec2(60.0, 22.0))
                                                .clicked()
                                            {
                                                cancel_trim = true;
                                            }
                                        });
                                    });
                            }

                            if let Some(ref busy_name) = remix_export_busy_name {
                                ui.add_space(5.0);
                                Frame::NONE
                                    .fill(AMBER_BG)
                                    .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
                                    .corner_radius(CornerRadius::ZERO)
                                    .inner_margin(Margin::symmetric(10, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spinner();
                                            ui.label(
                                                RichText::new(format!(
                                                    "Exporting audio remix for {busy_name}..."
                                                ))
                                                .font(FontId::proportional(11.0))
                                                .strong()
                                                .color(AMBER),
                                            );
                                        });
                                    });
                            } else if let Some((ref out_path, ref summary)) = last_remix_banner {
                                let is_wav = out_path
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
                                ui.add_space(5.0);
                                Frame::NONE
                                    .fill(EMERALD_BG)
                                    .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                                    .corner_radius(CornerRadius::ZERO)
                                    .inner_margin(Margin::symmetric(10, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.style_mut().wrap_mode =
                                                Some(egui::TextWrapMode::Extend);
                                            icon_widget(
                                                ui,
                                                WispIcon::Check,
                                                12.0,
                                                IconFill::Solid(EMERALD),
                                            );
                                            ui.label(
                                                RichText::new(format!("Remix ready: {summary}"))
                                                    .font(FontId::proportional(11.0))
                                                    .strong()
                                                    .color(EMERALD),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if close_x_button(ui).clicked() {
                                                        remix_dismiss_banner = true;
                                                    }
                                                    let open_lbl = if is_wav {
                                                        "Open audio"
                                                    } else {
                                                        "Open video"
                                                    };
                                                    if icon_sharp_button(
                                                        ui,
                                                        WispIcon::ExternalLink,
                                                        open_lbl,
                                                        false,
                                                        vec2(92.0, 20.0),
                                                    )
                                                    .clicked()
                                                    {
                                                        remix_open_path = Some(out_path.clone());
                                                    }
                                                    if icon_tinted_button(
                                                        ui,
                                                        WispIcon::FolderOpen,
                                                        "Reveal",
                                                        EMERALD,
                                                        EMERALD,
                                                        BG_OBSIDIAN,
                                                        EMERALD_BORDER,
                                                        vec2(74.0, 20.0),
                                                    )
                                                    .clicked()
                                                    {
                                                        remix_reveal_path = Some(out_path.clone());
                                                    }
                                                },
                                            );
                                        });
                                    });
                            }

                            if let Some(ref mut panel) = self.remix_panel
                                && panel.path == preview.path
                            {
                                ui.add_space(6.0);
                                let live_meters = preview.session.live_mix_meters();
                                let trim_span_f32 = active_trim
                                    .as_ref()
                                    .map(|t| (t.start_secs, t.end_secs));
                                let mix_act = render_audio_remix_editor(
                                    ui,
                                    panel,
                                    pos,
                                    dur,
                                    preview.bookmarks(),
                                    trim_span_f32,
                                    snap.is_playing,
                                    remix_export_busy_name.is_some(),
                                    player_shortcuts_allowed,
                                    &live_meters,
                                );
                                if mix_act.config_changed {
                                    preview
                                        .session
                                        .set_live_mix_config(Some(panel.config.clone()));
                                }
                                if let Some(seek_t) = mix_act.seek_to_secs {
                                    preview.session.seek(seek_t);
                                }
                                if let Some(loop_opt) = mix_act.loop_range
                                    && active_trim.is_none()
                                {
                                    preview.session.set_loop_range(loop_opt);
                                }
                                if mix_act.start_playing && !snap.is_playing {
                                    preview.session.set_playing(true);
                                }
                                if mix_act.export_mp4 {
                                    remix_start_export_mp4 = true;
                                }
                                if mix_act.export_wav {
                                    remix_start_export_wav = true;
                                }
                                if mix_act.share_discord {
                                    remix_share_discord = true;
                                }
                                if mix_act.close_panel {
                                    remix_close_panel = true;
                                }
                                if mix_act.request_repaint {
                                    remix_request_repaint = true;
                                }
                            }

                            if toggle_play_now {
                                if snap.is_playing {
                                    preview.session.set_playing(false);
                                } else {
                                    if let Some(ref tm) = active_trim
                                        && (snap.position_secs < f64::from(tm.start_secs)
                                            || snap.position_secs >= f64::from(tm.end_secs) - 0.1)
                                    {
                                        preview.session.seek(f64::from(tm.start_secs));
                                    }
                                    preview.session.set_playing(true);
                                }
                            }

                            if !preview.bookmarks().is_empty() {
                                ui.add_space(5.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("player_bookmarks_scroll")
                                    .max_height(52.0)
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                                            ui.label(
                                                RichText::new("EVENTS:")
                                                    .font(FontId::monospace(9.5))
                                                    .strong()
                                                    .color(TEXT_SECONDARY),
                                            );
                                            for bm in preview.bookmarks() {
                                                let kind = classify_timeline_marker(&bm.label);
                                                let (icon, icon_fill, fg, bg, bd) =
                                                    timeline_marker_chip_style(kind, &ui_theme);
                                                let chip = format!(
                                                    "{} · {}",
                                                    format_mm_ss_tenths(bm.offset_secs as f32),
                                                    bm.label
                                                );
                                                if icon_button_styled(
                                                    ui,
                                                    icon,
                                                    11.5,
                                                    &chip,
                                                    9.5,
                                                    icon_fill,
                                                    fg,
                                                    bg,
                                                    Color32::from_rgb(
                                                        bg.r().saturating_add(14),
                                                        bg.g().saturating_add(14),
                                                        bg.b().saturating_add(18),
                                                    ),
                                                    bd,
                                                    fg,
                                                    vec2(0.0, 20.0),
                                                )
                                                .on_hover_text(if is_trimming_here {
                                                    "Jump here & snap trim handles (-10s / +5s)"
                                                } else {
                                                    "Click to jump directly to this event"
                                                })
                                                .clicked()
                                                {
                                                    if let Some(ref mut tm) = active_trim {
                                                        let t = bm.offset_secs as f32;
                                                        tm.start_secs = (t - 10.0)
                                                            .clamp(0.0, (dur - min_span).max(0.0));
                                                        tm.end_secs = (t + 5.0)
                                                            .clamp(tm.start_secs + min_span, dur);
                                                    }
                                                    preview.session.seek(bm.offset_secs);
                                                }
                                            }
                                        });
                                    });
                            }

                        });
            }

            if let Some((path, name, bookmarks)) = step_clip_target {
                self.trim_modal = None;
                self.open_clip_preview(path, name, bookmarks, true);
            } else {
                // Persist updated inline trim handles & sync loop range on the active session.
                if let Some(tm) = active_trim {
                    if let Some(ref preview) = self.active_preview
                        && preview.path == tm.path
                    {
                        preview.session.set_loop_range(Some((
                            f64::from(tm.start_secs),
                            f64::from(tm.end_secs),
                        )));
                    }
                    if execute_trim {
                        let dst = unique_derived_clip_path(&tm.path, "trim", "");
                        match (self.callbacks.on_trim_clip)(
                            &tm.path,
                            &dst,
                            f64::from(tm.start_secs),
                            f64::from(tm.end_secs),
                        ) {
                            Ok((actual_start, out_dur, bytes)) => {
                                let fname = dst.file_name().map_or_else(
                                    || "trimmed.mp4".into(),
                                    |n| n.to_string_lossy().into_owned(),
                                );
                                // Preserve `.vrf` COPE sync metadata on the trimmed copy by
                                // advancing `clip_start_unix_ms` by `actual_start` seconds!
                                if let Some(src_name) = tm.path.file_name().and_then(|n| n.to_str())
                                    && let Some(orig_meta) =
                                        self.library_meta.clip_meta(src_name).cloned()
                                {
                                    let mut trimmed_meta = orig_meta;
                                    let base_start_ms =
                                        trimmed_meta.clip_start_unix_ms.or_else(|| {
                                            let mtime_ms = fs::metadata(&tm.path)
                                                .ok()?
                                                .modified()
                                                .ok()?
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .ok()?
                                                .as_millis()
                                                as i64;
                                            Some(mtime_ms.saturating_sub(
                                                (f64::from(tm.duration_secs) * 1000.0).round()
                                                    as i64,
                                            ))
                                        });
                                    trimmed_meta.clip_start_unix_ms = base_start_ms.map(|s| {
                                        s.saturating_add((actual_start * 1000.0).round() as i64)
                                    });
                                    self.mutate_and_save_library_meta(|m| {
                                        m.set_clip_meta(&fname, trimmed_meta);
                                    });
                                }
                                let folder = dst.parent().map(Path::to_path_buf);
                                (self.callbacks.on_show_toast)(ToastMessage {
                                    tone: ToastTone::Success,
                                    badge: "TRIMMED".to_string(),
                                    title: format!(
                                        "{out_dur:.1}s from {actual_start:.1}s · {:.1} MB",
                                        bytes as f64 / (1024.0 * 1024.0)
                                    ),
                                    subtitle: fname,
                                    primary_action: Some(ToastAction {
                                        label: "PLAY".to_string(),
                                        path: dst,
                                    }),
                                    folder_path: folder,
                                    force_show: false,
                                    duration_ms: DEFAULT_TOAST_DURATION_MS,
                                });
                                self.trim_modal = None;
                                if let Some(ref mut panel) = self.remix_panel {
                                    panel.selection_loop_active = false;
                                }
                                if let Some(ref p) = self.active_preview {
                                    p.session.set_loop_range(None);
                                }
                                self.refresh_clips();
                            }
                            Err(err) => {
                                self.show_error_toast("Trim Failed", &err);
                                self.trim_modal = Some(tm);
                            }
                        }
                    } else if cancel_trim {
                        self.trim_modal = None;
                        if let Some(ref mut panel) = self.remix_panel {
                            panel.selection_loop_active = false;
                        }
                        if let Some(ref p) = self.active_preview {
                            p.session.set_loop_range(None);
                        }
                    } else {
                        self.trim_modal = Some(tm);
                    }
                }

                let mut any_ui_toggle = false;
                if hdr.toggle_theater {
                    self.player_theater_mode = !self.player_theater_mode;
                    any_ui_toggle = true;
                }
                if hdr.cancel_discord
                    && let Some(ref job) = self.discord_share_job
                {
                    job.cancel_flag.store(true, Ordering::Relaxed);
                    any_ui_toggle = true;
                }
                if let Some((path, range_secs)) = hdr.open_discord_modal {
                    self.open_discord_share_modal_for_clip(path, range_secs);
                    any_ui_toggle = true;
                }
                if let Some((ext_id, path, time_ms)) = hdr.open_companion_clip {
                    (self.callbacks.on_launch_companion)(
                        ext_id,
                        wisp_ipc::CompanionAction::InspectClip,
                        Some(path),
                        Some(time_ms),
                    );
                }
                if hdr.close_preview {
                    self.trim_modal = None;
                    self.player_theater_mode = false;
                    self.close_clip_preview();
                    any_ui_toggle = true;
                }
                if let Some(p) = hdr.open_ext {
                    (self.callbacks.on_shell_open)(&p);
                }
                if let Some(fname) = hdr.toggle_fav {
                    self.mutate_and_save_library_meta(|m| {
                        m.toggle_favourite(&fname);
                    });
                    any_ui_toggle = true;
                }
                if remix_dismiss_banner {
                    self.last_remix_export = None;
                }
                if let Some(p) = remix_reveal_path {
                    (self.callbacks.on_reveal_in_explorer)(&p);
                }
                if let Some(p) = remix_open_path {
                    (self.callbacks.on_shell_open)(&p);
                }
                if remix_close_panel {
                    self.close_remix_panel();
                }
                if remix_share_discord && let Some(ref panel) = self.remix_panel {
                    let trim_range = self
                        .trim_modal
                        .as_ref()
                        .filter(|t| t.path == panel.path)
                        .map(|t| (f64::from(t.start_secs), f64::from(t.end_secs)));
                    let mut cfg = panel.config.clone();
                    cfg.master.bypass_original = false;
                    self.open_discord_share_modal_for_clip_with_remix(
                        panel.path.clone(),
                        trim_range,
                        Some(cfg),
                        panel.uncategorized_ack,
                    );
                    any_ui_toggle = true;
                }
                if (remix_start_export_mp4 || remix_start_export_wav)
                    && self.remix_export_job.is_none()
                    && let Some(ref panel) = self.remix_panel
                {
                    let is_wav = remix_start_export_wav;
                    let output_path = if is_wav {
                        unique_derived_path_with_ext(&panel.path, "remix", "_", "wav")
                    } else {
                        unique_derived_clip_path(&panel.path, "remix", "_")
                    };
                    let clip_name = panel
                        .path
                        .file_name()
                        .map_or_else(|| "clip.mp4".into(), |n| n.to_string_lossy().into_owned());
                    let trim_range = self
                        .trim_modal
                        .as_ref()
                        .filter(|t| t.path == panel.path)
                        .map(|t| (f64::from(t.start_secs), f64::from(t.end_secs)));
                    let mut master = panel.config.master.clone();
                    master.bypass_original = false;
                    let req = ClipRemixRequest {
                        input_path: panel.path.clone(),
                        output_path,
                        tracks: panel.config.tracks.clone(),
                        uncategorized_loss_acknowledged: panel.uncategorized_ack,
                        bitrate_kbps: self.draft.audio_bitrate_kbps,
                        master,
                        range_secs: trim_range,
                    };
                    let (tx, rx) = mpsc::channel();
                    let export_fn = if is_wav {
                        Arc::clone(&self.callbacks.on_export_clip_wav)
                    } else {
                        Arc::clone(&self.callbacks.on_export_clip_remix)
                    };
                    let wake = Arc::clone(&self.ui_wake);
                    self.last_remix_export = None;
                    match thread::Builder::new()
                        .name(
                            if is_wav {
                                "audio-remix-wav"
                            } else {
                                "audio-remix"
                            }
                            .into(),
                        )
                        .spawn(move || {
                            let res = export_fn(req);
                            let _ = tx.send(res);
                            (wake)();
                        }) {
                        Ok(_) => {
                            self.remix_export_job = Some(ActiveRemixExport { clip_name, rx });
                        }
                        Err(err) => {
                            self.show_error_toast(
                                "Audio Remix Failed",
                                &format!("Failed to start remix worker thread: {err}"),
                            );
                        }
                    }
                }
                if let Some(path) = hdr.toggle_remix {
                    if self.remix_panel.as_ref().is_some_and(|r| r.path == path) {
                        self.close_remix_panel();
                    } else if let Some(probe) = self.probe_clip_audio_cached(&path)
                        && probe.supports_remix()
                    {
                        self.close_remix_panel();
                        let cached_wf = self.clip_waveform_cache.get(&path).cloned();
                        let mut panel = RemixPanelState::from_probe(path.clone(), probe, cached_wf);
                        if panel.waveforms.is_none() {
                            let (tx, rx) = mpsc::channel();
                            let scan_fn = Arc::clone(&self.callbacks.on_scan_clip_waveforms);
                            let wake = Arc::clone(&self.ui_wake);
                            let scan_path = path.clone();
                            if thread::Builder::new()
                                .name("clip-waveform-scan".into())
                                .spawn(move || {
                                    let res = scan_fn(&scan_path, 220);
                                    let _ = tx.send(res);
                                    (wake)();
                                })
                                .is_ok()
                            {
                                panel.waveform_rx = Some(rx);
                                panel.waveform_loading = true;
                            } else {
                                panel.waveform_loading = false;
                            }
                        }
                        if let Some(ref preview) = self.active_preview
                            && preview.path == panel.path
                        {
                            preview
                                .session
                                .set_live_mix_config(Some(panel.config.clone()));
                        }
                        self.remix_panel = Some(panel);
                    } else {
                        self.show_info_toast(
                            "Single-Track Clip",
                            "This clip has only 1 audio track. Switch Audio -> MP4 Audio Tracks to 7-TRACK for per-app post-save remixing.",
                        );
                    }
                }
                if remix_request_repaint {
                    ui.ctx().request_repaint_after(Duration::from_millis(33));
                }
                if let Some(path) = hdr.toggle_trim {
                    if let Some(ref mut panel) = self.remix_panel {
                        panel.selection_loop_active = false;
                    }
                    if self.trim_modal.as_ref().is_some_and(|t| t.path == path) {
                        self.trim_modal = None;
                        if let Some(ref p) = self.active_preview {
                            p.session.set_loop_range(None);
                        }
                    } else if let Ok(dur) = (self.callbacks.on_probe_duration)(&path)
                        && dur >= 0.6
                    {
                        let dur_f32 = dur as f32;
                        self.trim_modal = Some(TrimModalState {
                            path,
                            duration_secs: dur_f32,
                            start_secs: 0.0,
                            end_secs: dur_f32,
                            active_drag: None,
                        });
                    } else {
                        self.show_error_toast(
                            "Clip Too Short",
                            "Clip is too short or unreadable for lossless trimming.",
                        );
                    }
                    any_ui_toggle = true;
                }
                if any_ui_toggle {
                    ui.ctx().request_repaint();
                }
            }
        }
    }
}

pub(crate) fn render_preview_video_canvas(
    ui: &mut egui::Ui,
    texture: Option<(TextureId, [usize; 2])>,
    is_playing: bool,
    error: Option<&str>,
    max_height: f32,
    on_toggle_play: impl FnOnce(),
) -> Rect {
    let avail_w = ui.available_width().max(240.0);
    let ideal_h = (avail_w * 9.0 / 16.0).min(max_height).max(130.0);
    let canvas_w = (ideal_h * 16.0 / 9.0).min(avail_w);
    let mut painted_video_rect = Rect::NOTHING;
    ui.horizontal(|ui| {
        let side_pad = ((avail_w - canvas_w) * 0.5).max(0.0);
        if side_pad > 0.5 {
            ui.add_space(side_pad);
        }
        let (rect, resp) = ui.allocate_exact_size(vec2(canvas_w, ideal_h), Sense::click());
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        painted_video_rect = rect;
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(2), BG_OBSIDIAN);
        if let Some((tex_id, [tw, th])) = texture {
            let aspect = (tw as f32 / (th.max(1) as f32)).max(0.1);
            let fit_w = (ideal_h * aspect).min(canvas_w);
            let fit_h = (fit_w / aspect).min(ideal_h);
            let img_rect = Rect::from_center_size(rect.center(), vec2(fit_w, fit_h));
            painted_video_rect = img_rect;
            p.image(
                tex_id,
                img_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else if let Some(err) = error {
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                err,
                FontId::monospace(10.5),
                RED,
            );
        } else {
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "DECODING VIDEO PREVIEW...",
                FontId::monospace(10.5),
                TEXT_LABEL,
            );
        }

        if !is_playing && texture.is_some() {
            // Compact top-left corner indicator so the center crosshair & target stay 100% clear!
            let badge_pos = rect.left_top() + vec2(10.0, 10.0);
            let pill = Rect::from_min_size(badge_pos, vec2(74.0, 24.0));
            p.rect_filled(
                pill,
                CornerRadius::same(3),
                Color32::from_rgba_unmultiplied(9, 9, 14, 195),
            );
            p.rect_stroke(
                pill,
                CornerRadius::same(3),
                Stroke::new(1.0_f32, INDIGO_BORDER),
                egui::StrokeKind::Inside,
            );
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(pill.left() + 14.0, pill.center().y),
                12.0,
                WispIcon::PlayFilled,
                active_theme(ui.ctx()).icon_accent,
            );
            p.text(
                pos2(pill.left() + 25.0, pill.center().y),
                egui::Align2::LEFT_CENTER,
                "PAUSED",
                FontId::monospace(9.5),
                TEXT_WHITE,
            );
        }

        p.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
        if resp.clicked() {
            on_toggle_play();
        }
    });
    painted_video_rect
}

pub(crate) fn is_subsecond_clip_token(token: &str) -> bool {
    if token.len() == 3 && token.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some((ms, seq)) = token.split_once('-') {
        return ms.len() == 3
            && ms.bytes().all(|b| b.is_ascii_digit())
            && !seq.is_empty()
            && seq.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

pub(crate) fn friendly_clip_title(filename: &str) -> String {
    // Turn `wisp_20261208_133508_manual.mp4` or `wisp_20261208_133508_456-0001_rec.mp4`
    // (or legacy `replay_*`) into `2026-12-08 13:35:08 · manual`.
    let stem = filename.strip_suffix(".mp4").unwrap_or(filename);
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() >= 4
        && (parts[0] == "wisp" || parts[0] == "replay")
        && parts[1].len() == 8
        && parts[1].is_ascii()
        && parts[2].len() == 6
        && parts[2].is_ascii()
    {
        let d = parts[1];
        let t = parts[2];
        let tag_start = if parts.len() >= 5 && is_subsecond_clip_token(parts[3]) {
            4
        } else {
            3
        };
        let tag = parts[tag_start..].join("_");
        return format!(
            "{}-{}-{} {}:{}:{} · {}",
            &d[0..4],
            &d[4..6],
            &d[6..8],
            &t[0..2],
            &t[2..4],
            &t[4..6],
            tag
        );
    }
    stem.to_string()
}

pub(crate) struct ClipGroup {
    pub(crate) key: String,
    pub(crate) game_badge: String,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) top_tags: Vec<(String, usize)>,
    pub(crate) clips: Vec<ClipEntry>,
}

/// Zero-allocation slice extractor returning `(date_yyyymmdd, time_hhmmss)` for standard
/// `wisp_YYYYMMDD_HHMMSS...` / `replay_YYYYMMDD_HHMMSS...` clip filenames.
pub(crate) fn parse_clip_date_time_slices(filename: &str) -> Option<(&str, &str)> {
    let stem = filename.strip_suffix(".mp4").unwrap_or(filename);
    let mut parts = stem.split('_');
    let prefix = parts.next()?;
    if prefix != "wisp" && prefix != "replay" {
        return None;
    }
    let d = parts.next()?;
    let t = parts.next()?;
    if d.len() == 8 && d.is_ascii() && t.len() == 6 && t.is_ascii() {
        Some((d, t))
    } else {
        None
    }
}

/// Zero-allocation parser returning `(year, month, day, hour)` for standard clip filenames.
pub(crate) fn parse_clip_ymd_hour(filename: &str) -> Option<(i32, u32, u32, usize)> {
    let (d, t) = parse_clip_date_time_slices(filename)?;
    let y = d[0..4].parse::<i32>().ok()?;
    let m = d[4..6].parse::<u32>().ok()?;
    let day = d[6..8].parse::<u32>().ok()?;
    let hour = t[0..2].parse::<usize>().ok()?;
    (hour < 24).then_some((y, m, day, hour))
}

pub(crate) fn parse_clip_date_time(filename: &str) -> Option<(String, String)> {
    let (d, t) = parse_clip_date_time_slices(filename)?;
    Some((
        format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]),
        format!("{}:{}", &t[0..2], &t[2..4]),
    ))
}

pub(crate) fn highlight_tag_priority(tag: &str) -> u8 {
    let up = tag.to_ascii_uppercase();
    if up == "ACE" {
        return 100;
    }
    if let Some(num) = up.strip_suffix('K')
        && let Ok(n) = num.parse::<u8>()
        && n >= 2
    {
        return 50_u8.saturating_add(n.min(40));
    }
    match up.as_str() {
        "KNIFE" => 48,
        "UTILITY" => 44,
        "KILL" => 20,
        "ASSIST" => 15,
        "DEATH" => 10,
        _ => 5,
    }
}

pub(crate) fn build_clip_groups(clips: &[ClipEntry], lib_meta: &LibraryMetadata) -> Vec<ClipGroup> {
    // Build a one-shot lowercase lookup index so grouping N clips is O(N) instead of O(N^2)
    // when looking up case-insensitive clip metadata.
    let meta_by_lower: HashMap<String, &ClipEventMeta> = if lib_meta.clips.is_empty() {
        HashMap::new()
    } else {
        lib_meta
            .clips
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect()
    };
    let lookup_meta = |name: &str| -> Option<&ClipEventMeta> {
        if lib_meta.clips.is_empty() {
            return None;
        }
        lib_meta
            .clips
            .get(name)
            .or_else(|| meta_by_lower.get(&name.to_ascii_lowercase()).copied())
    };

    let mut order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<ClipEntry>> = HashMap::new();

    for clip in clips {
        let meta = lookup_meta(&clip.name);
        let date_str =
            parse_clip_date_time(&clip.name).map_or_else(|| "Recent".to_string(), |(d, _)| d);
        let key = if let Some(mid) = meta.and_then(|m| m.match_id.as_deref()) {
            format!("match:{}", mid.to_ascii_lowercase())
        } else if let Some(game) = meta.and_then(|m| m.game.as_deref()) {
            format!("game:{}:{date_str}", game.to_ascii_lowercase())
        } else {
            format!("manual:{date_str}")
        };
        if !buckets.contains_key(&key) {
            order.push(key.clone());
        }
        buckets.entry(key).or_default().push(clip.clone());
    }

    let mut groups = Vec::with_capacity(order.len());
    for key in order {
        let Some(items) = buckets.remove(&key) else {
            continue;
        };
        let mut game_name: Option<String> = None;
        let mut game_mode: Option<String> = None;
        let mut map_name: Option<String> = None;
        let mut match_id: Option<String> = None;
        let mut any_round = false;
        let mut any_dm_bookmark = false;
        let mut tag_counts: HashMap<String, usize> = HashMap::new();

        for c in &items {
            if let Some(m) = lookup_meta(&c.name) {
                if game_name.is_none() && m.game.is_some() {
                    game_name = m.game.clone();
                }
                if game_mode.is_none() && m.game_mode.is_some() {
                    game_mode = m.game_mode.clone();
                }
                if map_name.is_none() && m.map_name.is_some() {
                    map_name = m.map_name.clone();
                }
                if match_id.is_none() && m.match_id.is_some() {
                    match_id = m.match_id.clone();
                }
                if m.round.is_some() {
                    any_round = true;
                }
                for t in &m.tags {
                    *tag_counts.entry(t.to_ascii_uppercase()).or_insert(0) += 1;
                }
            }
            if c.bookmarks.iter().any(|b| b.label.starts_with("DM ")) {
                any_dm_bookmark = true;
            }
        }

        let mut top_tags: Vec<(String, usize)> = tag_counts
            .into_iter()
            .filter(|(t, _)| t != "KILL")
            .collect();
        top_tags.sort_by(|a, b| {
            highlight_tag_priority(&b.0)
                .cmp(&highlight_tag_priority(&a.0))
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });

        let newest_dt = items.first().and_then(|c| parse_clip_date_time(&c.name));
        let oldest_dt = items.last().and_then(|c| parse_clip_date_time(&c.name));
        let time_window = match (oldest_dt, newest_dt) {
            (Some((d0, t0)), Some((d1, t1))) if d0 == d1 && t0 == t1 => format!("{d0} · {t0}"),
            (Some((d0, t0)), Some((d1, t1))) if d0 == d1 => format!("{d0} · {t0}–{t1}"),
            (Some((d0, _)), Some((d1, _))) => format!("{d0}..{d1}"),
            _ => String::new(),
        };

        let (game_badge, title, subtitle) = if let Some(ref mid) = match_id {
            let game = game_name.unwrap_or_else(|| "Valorant".into());
            let mode = game_mode.unwrap_or_else(|| {
                if any_round {
                    "Match".into()
                } else if any_dm_bookmark {
                    "Deathmatch".into()
                } else {
                    "Match".into()
                }
            });
            let title = match map_name {
                Some(ref map) => format!(
                    "{} · {}",
                    mode.to_ascii_uppercase(),
                    map.to_ascii_uppercase()
                ),
                None => mode.to_ascii_uppercase(),
            };
            let short_id = &mid[..mid.len().min(8)];
            let sub = if time_window.is_empty() {
                format!("#{short_id}")
            } else {
                format!("{time_window} · #{short_id}")
            };
            (game.to_ascii_uppercase(), title, sub)
        } else if let Some(game) = game_name {
            let mode = game_mode.unwrap_or_else(|| "Session".into());
            (
                game.to_ascii_uppercase(),
                mode.to_ascii_uppercase(),
                time_window,
            )
        } else {
            (
                "MANUAL".into(),
                "MANUAL & DESKTOP CLIPS".into(),
                time_window,
            )
        };

        groups.push(ClipGroup {
            key,
            game_badge,
            title,
            subtitle,
            top_tags,
            clips: items,
        });
    }
    groups
}

// ── Obsidian Grid Custom Widgets ──────────────────────────────────────────────────────────────

const DOT_GRID_STEP_PT: f32 = 20.0;
const DOT_GRID_RADIUS_PT: f32 = 0.9;

#[derive(Clone)]
struct CachedDotGridTexture {
    tile_px: usize,
    handle: egui::TextureHandle,
}

pub(crate) fn dot_grid_tile_px_for_ppp(ppp: f32) -> usize {
    (DOT_GRID_STEP_PT * ppp.max(0.5)).round().clamp(10.0, 128.0) as usize
}

/// Rasterize one DPI-aware `tile_px × tile_px` repeating dot-grid tile in premultiplied white-alpha.
///
/// The single dot sits at `(tile_px / 2, tile_px / 2)` (10 pt offset inside a 20 pt tile) with
/// 1 px anti-aliased edge feathering matching `epaint`'s circle tessellator; vertex tint supplies
/// the exact `DOT_GRID` color at draw time.
pub(crate) fn build_dot_grid_tile_image(tile_px: usize) -> ColorImage {
    let n = tile_px.max(4);
    let scale = n as f32 / DOT_GRID_STEP_PT;
    let center = n as f32 * 0.5;
    let radius = DOT_GRID_RADIUS_PT * scale;
    let mut rgba = vec![0_u8; n * n * 4];
    let span = (radius + 1.5).ceil() as isize;
    let c_idx = (n / 2) as isize;
    let min_i = (c_idx - span).max(0) as usize;
    let max_i = (c_idx + span + 1).min(n as isize) as usize;
    for py in min_i..max_i {
        let dy = (py as f32 + 0.5) - center;
        for px in min_i..max_i {
            let dx = (px as f32 + 0.5) - center;
            let dist = dx.hypot(dy);
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let a = (cov * 255.0).round() as u8;
                let off = (py * n + px) * 4;
                rgba[off] = a;
                rgba[off + 1] = a;
                rgba[off + 2] = a;
                rgba[off + 3] = a;
            }
        }
    }
    ColorImage::from_rgba_premultiplied([n, n], &rgba)
}

fn dot_grid_texture(ctx: &egui::Context, tile_px: usize) -> egui::TextureHandle {
    let id = egui::Id::new("wisp_dot_grid_tile_tex");
    let options = egui::TextureOptions {
        magnification: egui::TextureFilter::Linear,
        minification: egui::TextureFilter::Linear,
        wrap_mode: egui::TextureWrapMode::Repeat,
        mipmap_mode: None,
    };
    if let Some(mut cached) = ctx.data(|d| d.get_temp::<CachedDotGridTexture>(id)) {
        if cached.tile_px == tile_px {
            return cached.handle;
        }
        cached
            .handle
            .set(build_dot_grid_tile_image(tile_px), options);
        cached.tile_px = tile_px;
        ctx.data_mut(|d| d.insert_temp(id, cached.clone()));
        return cached.handle;
    }
    let handle = ctx.load_texture(
        "wisp_dot_grid_tile",
        build_dot_grid_tile_image(tile_px),
        options,
    );
    ctx.data_mut(|d| {
        d.insert_temp(
            id,
            CachedDotGridTexture {
                tile_px,
                handle: handle.clone(),
            },
        );
    });
    handle
}

pub(crate) fn paint_dot_grid(ui: &egui::Ui) {
    let rect = ui.max_rect();
    if !rect.is_positive() || !rect.width().is_finite() || !rect.height().is_finite() {
        return;
    }
    let ppp = ui.ctx().pixels_per_point().max(0.5);
    let tile_px = dot_grid_tile_px_for_ppp(ppp);
    let tex = dot_grid_texture(ui.ctx(), tile_px);
    let step_pt = tile_px as f32 / ppp;
    let uv = Rect::from_min_max(
        pos2(0.0, 0.0),
        pos2(rect.width() / step_pt, rect.height() / step_pt),
    );
    let mut mesh = egui::Mesh::with_texture(tex.id());
    mesh.add_rect_with_uv(rect, uv, DOT_GRID);
    ui.painter().add(egui::Shape::mesh(mesh));
}

pub(crate) fn grid_panel(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let outer_w = ui.available_width().max(200.0);
    let inner_w = (outer_w - 32.0).max(168.0);
    Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            add_contents(ui);
        });
}

/// Strictly bounded two-column setting row so long descriptions wrap cleanly inside the left
/// column without ever pushing right-aligned toggles/dropdowns off the right edge of the panel.
pub(crate) fn split_setting_row(
    ui: &mut egui::Ui,
    right_w: f32,
    left: impl FnOnce(&mut egui::Ui),
    right: impl FnOnce(&mut egui::Ui),
) {
    let avail_w = ui.available_width();
    let gap = 14.0_f32;
    if avail_w >= right_w + 170.0 {
        let left_w = (avail_w - right_w - gap).max(140.0);
        ui.horizontal_top(|ui| {
            ui.set_max_width(avail_w);
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(vec2(left_w, 0.0), Layout::top_down(Align::LEFT), |ui| {
                ui.set_width(left_w);
                ui.set_max_width(left_w);
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                left(ui);
            });
            ui.allocate_ui_with_layout(
                vec2(right_w, 0.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.set_min_width(right_w);
                    right(ui);
                },
            );
        });
    } else {
        ui.vertical(|ui| {
            ui.set_max_width(avail_w);
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            left(ui);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                right(ui);
            });
        });
    }
}

/// Paint the mini 18×18 geometric `"W."` obsidian/indigo icon inside the integrated titlebar.
pub(crate) const WISP_LOGO_PNG_BYTES: &[u8] = include_bytes!("../../assets/wisp_logo.png");

pub(crate) fn load_wisp_logo_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let (rgba, w, h) = decode_png_rgba(WISP_LOGO_PNG_BYTES)?;
    let img = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
    Some(ctx.load_texture("wisp_brand_logo", img, TextureOptions::LINEAR))
}

pub(crate) fn paint_wisp_mini_badge(
    ui: &mut egui::Ui,
    logo_tex: Option<&TextureHandle>,
    is_running: bool,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
    let p = ui.painter();
    if let Some(tex) = logo_tex {
        p.image(
            tex.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if is_running {
            p.circle_filled(pos2(rect.right() - 2.5, rect.bottom() - 2.5), 2.4, EMERALD);
        }
    } else {
        p.rect(
            rect,
            CornerRadius::same(2),
            BG_OBSIDIAN,
            Stroke::new(1.5_f32, INDIGO_BORDER),
            egui::StrokeKind::Inside,
        );
        let pts = [
            pos2(rect.left() + 4.0, rect.top() + 5.5),
            pos2(rect.left() + 6.2, rect.bottom() - 5.5),
            pos2(rect.left() + 8.8, rect.top() + 8.5),
            pos2(rect.left() + 11.4, rect.bottom() - 5.5),
            pos2(rect.left() + 13.6, rect.top() + 5.5),
        ];
        for w in pts.windows(2) {
            p.line_segment([w[0], w[1]], Stroke::new(1.7_f32, TEXT_WHITE));
        }
        let dot_col = if is_running { EMERALD } else { INDIGO_BORDER };
        p.circle_filled(pos2(rect.right() - 4.2, rect.bottom() - 5.2), 2.1, dot_col);
    }
}

pub(crate) fn titlebar_chrome_btn(
    ui: &mut egui::Ui,
    icon: WispIcon,
    is_close: bool,
    tooltip: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(42.0, 44.0), Sense::click());
    let hovered = resp.hovered();
    let fill = if hovered {
        if is_close {
            Color32::from_rgb(200, 38, 52)
        } else {
            Color32::from_rgb(30, 30, 42)
        }
    } else {
        Color32::TRANSPARENT
    };
    if hovered {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    }
    let fg = if hovered { TEXT_WHITE } else { TEXT_SECONDARY };
    let icon_size = if is_close { 14.5 } else { 13.5 };
    paint_icon_centered(ui.painter(), ui.ctx(), rect.center(), icon_size, icon, fg);
    resp.on_hover_text(tooltip)
}

/// Enable smooth 8-direction native Win32 edge/corner resizing on the frameless D3D11 window.
pub(crate) fn handle_frameless_resize_edges(ctx: &egui::Context) {
    let screen = ctx.screen_rect();
    let edge = 6.0_f32;
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let left = pos.x <= screen.left() + edge;
    let right = pos.x >= screen.right() - edge;
    let top = pos.y <= screen.top() + edge;
    let bottom = pos.y >= screen.bottom() - edge;

    let dir = match (left, right, top, bottom) {
        (true, _, true, _) => Some((
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNwSe,
        )),
        (_, true, true, _) => Some((
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        )),
        (true, _, _, true) => Some((
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeNeSw,
        )),
        (_, true, _, true) => Some((
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeNwSe,
        )),
        (true, _, _, _) => Some((
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeHorizontal,
        )),
        (_, true, _, _) => Some((
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeHorizontal,
        )),
        (_, _, true, _) => Some((
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeVertical,
        )),
        (_, _, _, true) => Some((
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeVertical,
        )),
        _ => None,
    };

    if let Some((resize_dir, cursor)) = dir {
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(resize_dir));
        }
    }
}

pub(crate) fn mono_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(FontId::monospace(10.5))
            .strong()
            .color(TEXT_SECONDARY),
    );
}

pub(crate) fn tip_badge(ui: &mut egui::Ui, tip: &str) {
    ui.add(
        egui::Label::new(
            RichText::new("?")
                .font(FontId::monospace(9.0))
                .strong()
                .color(TEXT_LABEL),
        )
        .sense(Sense::hover()),
    )
    .on_hover_text(tip);
}

pub(crate) fn mono_label_tip(ui: &mut egui::Ui, text: &str, tip: &str) {
    ui.label(
        RichText::new(text)
            .font(FontId::monospace(10.5))
            .strong()
            .color(TEXT_SECONDARY),
    )
    .on_hover_text(tip);
    tip_badge(ui, tip);
}

pub(crate) fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(FontId::monospace(10.5))
            .color(TEXT_SECONDARY),
    );
}

pub(crate) fn field_label_tip(ui: &mut egui::Ui, text: &str, tip: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.label(
            RichText::new(text)
                .font(FontId::monospace(10.5))
                .color(TEXT_SECONDARY),
        )
        .on_hover_text(tip);
        tip_badge(ui, tip);
    });
}

pub(crate) fn obs_divider(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0_f32, BORDER_GRID),
    );
    ui.add_space(12.0);
}

pub(crate) fn clip_event_tag_colors(tag: &str) -> (Color32, Color32, Color32) {
    match tag.to_ascii_uppercase().as_str() {
        "ACE" | "5K" | "6K" | "7K" | "8K" | "9K" | "10K" => (EMERALD_BG, EMERALD_BORDER, EMERALD),
        "KNIFE" | "UTILITY" | "UTIL" => (CYAN_BG, CYAN_BORDER, CYAN),
        "ASSIST" => (AMBER_BG, AMBER_BORDER, AMBER),
        "DEATH" => (CRIMSON_BG, CRIMSON_BORDER, CRIMSON),
        _ => (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE),
    }
}

pub(crate) fn sharp_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    min_size: Vec2,
) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::monospace(10.5))
                .strong()
                .color(if active { TEXT_WHITE } else { TEXT_SECONDARY }),
        )
        .fill(if active { INDIGO_TINT } else { BG_CELL })
        .stroke(Stroke::new(
            1.0_f32,
            if active { INDIGO_BORDER } else { BORDER_GRID },
        ))
        .corner_radius(CornerRadius::same(2))
        .min_size(min_size),
    )
}

pub(crate) fn primary_mini_button(
    ui: &mut egui::Ui,
    label: &str,
    min_size: Vec2,
) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::monospace(10.5))
                .strong()
                .color(TEXT_WHITE),
        )
        .fill(INDIGO_SOLID)
        .stroke(Stroke::new(1.0_f32, INDIGO_BORDER))
        .corner_radius(CornerRadius::same(2))
        .min_size(min_size),
    )
}

pub(crate) fn danger_mini_button(ui: &mut egui::Ui, label: &str, min_size: Vec2) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(FontId::monospace(10.5))
                .strong()
                .color(CRIMSON),
        )
        .fill(CRIMSON_BG)
        .stroke(Stroke::new(1.0_f32, CRIMSON_BORDER))
        .corner_radius(CornerRadius::same(2))
        .min_size(min_size),
    )
}

pub(crate) fn close_x_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(2), BG_CELL_HOVER);
        }
        let col = if hovered { TEXT_WHITE } else { TEXT_SECONDARY };
        paint_icon_centered(
            ui.painter(),
            ui.ctx(),
            rect.center(),
            13.5,
            WispIcon::Close,
            col,
        );
    }
    resp.on_hover_text("Dismiss")
}

/// Architectural flat-obsidian toolbar button matching the dark hairline grid aesthetic
/// (matte `#09090B`, crisp 0 px corners, 1 px hairline border, optional Rune Icon).
pub(crate) fn obsidian_toolbar_button(
    ui: &mut egui::Ui,
    icon: Option<WispIcon>,
    label: &str,
    active: bool,
    height: f32,
) -> egui::Response {
    let theme = active_theme(ui.ctx());
    let font = FontId::monospace(10.0);
    let text_col = if active { TEXT_WHITE } else { TEXT_SECONDARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text_col);
    let icon_sz = 11.5_f32;
    let icon_gap = if icon.is_some() && !label.is_empty() {
        5.0
    } else {
        0.0
    };
    let pad_x = if label.is_empty() { 6.0 } else { 10.0 };
    let content_w = if icon.is_some() { icon_sz } else { 0.0 } + icon_gap + galley.size().x;
    let w = (content_w + pad_x * 2.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        let (fill, border, fg) = if active {
            (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
        } else if hovered {
            (
                Color32::from_rgb(18, 18, 26),
                theme.border_active,
                TEXT_WHITE,
            )
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_SECONDARY)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        if let Some(ic) = icon {
            let ic_fill = if active {
                theme.icon_accent
            } else if hovered {
                theme.icon_on_accent
            } else {
                theme.icon_muted
            };
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(start_x + icon_sz * 0.5, cy),
                icon_sz,
                ic,
                ic_fill,
            );
        }
        if !label.is_empty() {
            let text_x = start_x
                + if icon.is_some() {
                    icon_sz + icon_gap
                } else {
                    0.0
                };
            p.text(pos2(text_x, cy), egui::Align2::LEFT_CENTER, label, font, fg);
        }
    }
    resp
}

/// Contiguous sharp-bordered segmented selector with semantic active colors matching
/// the architectural hairline grid (`MINE | SYSTEM`, `1H | 24H | 7D`, `VOLUME | FAILURES`).
/// Automatically compensates when placed inside a `right_to_left` layout so buttons ALWAYS
/// appear in natural left-to-right order!
pub(crate) fn segmented_group_toned(
    ui: &mut egui::Ui,
    selected: &mut usize,
    items: &[(&str, SegmentTone)],
    item_min_w: f32,
    height: f32,
) -> bool {
    let mut changed = false;
    let font = FontId::monospace(10.0);
    let pad_x = 16.0_f32;
    let widths: Vec<f32> = items
        .iter()
        .map(|(label, _)| {
            let text_w = ui.fonts(|f| {
                f.layout_no_wrap((*label).to_string(), font.clone(), TEXT_WHITE)
                    .size()
                    .x
            });
            (text_w + pad_x).ceil().max(item_min_w)
        })
        .collect();
    let total_w: f32 = widths.iter().sum();

    let (group_rect, group_resp) = ui.allocate_exact_size(vec2(total_w, height), Sense::hover());
    let mut seg_rects = Vec::with_capacity(items.len());
    let mut x = group_rect.left();
    for &w in &widths {
        seg_rects.push(Rect::from_min_max(
            pos2(x, group_rect.top()),
            pos2(x + w, group_rect.bottom()),
        ));
        x += w;
    }

    let mut hovered_idx = None;
    for (i, &seg_rect) in seg_rects.iter().enumerate() {
        let resp = ui
            .interact(seg_rect, group_resp.id.with(i), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            hovered_idx = Some(i);
        }
        if resp.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
    }

    if ui.is_rect_visible(group_rect) {
        let p = ui.painter();
        // Single matte obsidian base with crisp 1 px outer architectural border
        p.rect_filled(group_rect, CornerRadius::ZERO, BG_OBSIDIAN);

        // Paint inactive hover tint + internal 1 px vertical hairlines
        for (i, &seg_rect) in seg_rects.iter().enumerate() {
            let active = *selected == i;
            if !active && hovered_idx == Some(i) {
                p.rect_filled(seg_rect, CornerRadius::ZERO, Color32::from_rgb(18, 18, 26));
            }
            if i > 0 {
                p.line_segment(
                    [
                        pos2(seg_rect.left(), group_rect.top()),
                        pos2(seg_rect.left(), group_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            }
        }
        p.rect_stroke(
            group_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );

        // Paint active segment fill + 4-sided highlight stroke cleanly on top of seams
        for (i, &(label, tone)) in items.iter().enumerate() {
            let seg_rect = seg_rects[i];
            let active = *selected == i;
            let text_col = if active {
                let (fill, border, fg) = tone.colors();
                p.rect(
                    seg_rect,
                    CornerRadius::ZERO,
                    fill,
                    Stroke::new(1.0_f32, border),
                    egui::StrokeKind::Inside,
                );
                fg
            } else if hovered_idx == Some(i) {
                TEXT_SECONDARY
            } else {
                TEXT_LABEL
            };
            p.text(
                seg_rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                font.clone(),
                text_col,
            );
        }
    }
    changed
}

pub(crate) fn on_off_toggle(ui: &mut egui::Ui, value: &mut bool, btn_w: f32, height: f32) -> bool {
    let mut idx = usize::from(!*value);
    if segmented_group_toned(
        ui,
        &mut idx,
        &[("ON", SegmentTone::Emerald), ("OFF", SegmentTone::Crimson)],
        btn_w,
        height,
    ) {
        *value = idx == 0;
        true
    } else {
        false
    }
}

pub(crate) fn on_off_setting_row(
    ui: &mut egui::Ui,
    label: &str,
    tip: Option<&str>,
    desc: &str,
    value: &mut bool,
) -> bool {
    let mut changed = false;
    split_setting_row(
        ui,
        96.0,
        |ui| {
            if let Some(tip) = tip {
                field_label_tip(ui, label, tip);
            } else {
                field_label(ui, label);
            }
            ui.label(
                RichText::new(desc)
                    .font(FontId::monospace(10.5))
                    .color(TEXT_LABEL),
            );
        },
        |ui| {
            changed = on_off_toggle(ui, value, 44.0, 24.0);
        },
    );
    changed
}

pub(crate) fn audio_device_selector(
    ui: &mut egui::Ui,
    id_salt: &str,
    devices: &[AudioDeviceInfo],
    active_name: &str,
    default_fallback: &str,
    offline_label: &str,
    selected_id: &mut Option<String>,
) -> bool {
    let default_label = if !active_name.is_empty() && selected_id.is_none() {
        format!("Default ({active_name})")
    } else {
        devices.iter().find(|d| d.is_default).map_or_else(
            || default_fallback.to_string(),
            |d| format!("Default ({})", d.name),
        )
    };
    let selected_text = match selected_id.as_ref() {
        None => default_label.clone(),
        Some(id) => devices
            .iter()
            .find(|d| &d.id == id)
            .map_or_else(|| offline_label.to_string(), |d| d.name.clone()),
    };
    let prev = selected_id.clone();
    egui::ComboBox::from_id_salt(id_salt)
        .width(ui.available_width())
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected_id, None, default_label);
            for dev in devices {
                ui.selectable_value(selected_id, Some(dev.id.clone()), &dev.name);
            }
        });
    *selected_id != prev
}

pub(crate) fn mute_toggle_button(
    ui: &mut egui::Ui,
    muted: bool,
    height: f32,
    tooltip: &str,
) -> bool {
    let m_fill = if muted {
        Color32::from_rgb(56, 18, 26)
    } else {
        BG_CELL
    };
    let m_bd = if muted { CRIMSON } else { BORDER_GRID };
    let m_col = if muted { CRIMSON } else { TEXT_SECONDARY };
    ui.add(
        egui::Button::new(
            RichText::new("M")
                .font(FontId::monospace(9.0))
                .strong()
                .color(m_col),
        )
        .fill(m_fill)
        .stroke(Stroke::new(1.0_f32, m_bd))
        .corner_radius(CornerRadius::same(2))
        .min_size(vec2(20.0, height)),
    )
    .on_hover_text(tooltip)
    .clicked()
}

pub(crate) fn retention_tier_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut u32,
    tiers: &[(u32, &str); 6],
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        field_label(ui, label);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut idx = tiers.iter().position(|&(v, _)| v == *value).unwrap_or(0);
            let items = tiers.map(|(_, lbl)| (lbl, SegmentTone::Indigo));
            if segmented_group_toned(ui, &mut idx, &items, 48.0, 24.0) {
                *value = tiers[idx].0;
                changed = true;
            }
        });
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_dot_grid_emits_single_repeating_quad_and_adapts_to_dpi() {
        let ctx = egui::Context::default();
        let mut last_tex_id = None;

        for &(w, h, ppp, expected_tile) in &[
            (1920.0_f32, 1080.0_f32, 1.0_f32, 20_usize),
            (3840.0, 2160.0, 1.0, 20),
            (1920.0, 1080.0, 1.5, 30),
            (1920.0, 1080.0, 2.0, 40),
        ] {
            assert_eq!(dot_grid_tile_px_for_ppp(ppp), expected_tile);
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h))),
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(ppp);

            let out = ctx.run(raw, |c| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(c, |ui| {
                        paint_dot_grid(ui);
                    });
            });

            // Collect the dot-grid mesh (the only textured quad emitted in a frameless panel).
            let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
            let mut dot_meshes = Vec::new();
            for cp in &prims {
                if let egui::epaint::Primitive::Mesh(mesh) = &cp.primitive {
                    dot_meshes.push(mesh);
                }
            }
            assert_eq!(
                dot_meshes.len(),
                1,
                "expected 1 quad mesh at {w}x{h} @{ppp}x"
            );
            assert_eq!(dot_meshes[0].vertices.len(), 4);
            assert_eq!(dot_meshes[0].indices.len(), 6);
            assert_eq!(dot_meshes[0].vertices[0].color, DOT_GRID);

            let max_u = dot_meshes[0]
                .vertices
                .iter()
                .map(|v| v.uv.x)
                .fold(0.0_f32, f32::max);
            let max_v = dot_meshes[0]
                .vertices
                .iter()
                .map(|v| v.uv.y)
                .fold(0.0_f32, f32::max);
            assert!((max_u - w / 20.0).abs() < 1e-3);
            assert!((max_v - h / 20.0).abs() < 1e-3);

            if let Some(prev_id) = last_tex_id {
                assert_eq!(
                    dot_meshes[0].texture_id, prev_id,
                    "DPI changes must update the cached texture handle in-place"
                );
            }
            last_tex_id = Some(dot_meshes[0].texture_id);

            // On tile creation or DPI resize, verify texture dimensions, Wrap::Repeat, and
            // transparent tile border (prevents wrap seam artifacts).
            if let Some((_, delta)) = out
                .textures_delta
                .set
                .iter()
                .find(|(id, _)| *id == dot_meshes[0].texture_id)
            {
                assert_eq!(delta.options.wrap_mode, egui::TextureWrapMode::Repeat);
                let egui::ImageData::Color(img) = &delta.image;
                assert_eq!(img.size, [expected_tile, expected_tile]);
                let raw_px = img.as_raw();
                assert_eq!(raw_px[3], 0, "corner pixel must be transparent");
                let center_off = ((expected_tile / 2) * expected_tile + (expected_tile / 2)) * 4;
                assert!(
                    raw_px[center_off + 3] > 0,
                    "center dot pixel must be visible"
                );
            }
        }
    }
}
