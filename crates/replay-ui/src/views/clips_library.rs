//! Clips gallery, screenshots gallery, thumbnail cards, and inline audio remix panel.

use crate::views::clip_player::*;
use crate::*;

impl ControlApp {
    pub(crate) fn render_clips_tab(&mut self, ui: &mut egui::Ui) {
        let dir = self.handle.config().clips_dir;
        if self.last_clips_scan_dir.as_ref() != Some(&dir) {
            self.refresh_clips();
        }

        match self.media_sub_tab {
            MediaSubTab::Screenshots => {
                grid_panel(ui, |ui| {
                    let mut want_refresh = false;
                    let mut want_open_folder = false;
                    ui.horizontal(|ui| {
                        mono_label(ui, &format!("SCREENSHOTS ({})", self.screenshots.len()));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if obsidian_toolbar_button(
                                ui,
                                Some(WispIcon::FolderOpen),
                                "Folder",
                                false,
                                24.0,
                            )
                            .on_hover_text("Open screenshots folder in Explorer")
                            .clicked()
                            {
                                want_open_folder = true;
                            }
                            if obsidian_toolbar_button(
                                ui,
                                Some(WispIcon::Refresh),
                                "Refresh",
                                false,
                                24.0,
                            )
                            .on_hover_text("Refresh screenshots")
                            .clicked()
                            {
                                want_refresh = true;
                            }
                        });
                    });
                    obs_divider(ui);
                    if want_open_folder {
                        let target = dir.join("Screenshots");
                        let _ = fs::create_dir_all(&target);
                        (self.callbacks.on_shell_open)(&target);
                    }
                    if want_refresh {
                        self.clip_textures.clear();
                        self.clip_thumb_last_used.clear();
                        self.clip_thumb_pending.clear();
                        self.refresh_clips();
                    }
                    self.render_screenshots_gallery(ui, &dir.join("Screenshots"));
                });
                return;
            }
            MediaSubTab::CloudTbd => {
                if render_roadmap_card(
                    ui,
                    "WISP CLOUD",
                    "NOT INTEGRATED",
                    "Wisp Cloud is not integrated in Wisp Replay yet. Recording, 7-track audio remixing, lossless trimming, and 1-click Copy for Discord (< 10 / 25 / 50 / 100 MB) all run locally in Library → Clips today with no account required.",
                    &[
                        "Hosted cloud clip uploads and shareable web links",
                        "Optional clip & match history sync across devices",
                        "Team workspaces and coach review dashboards",
                    ],
                    Some("OPEN CLIPS"),
                ) {
                    self.media_sub_tab = MediaSubTab::Clips;
                }
                return;
            }
            MediaSubTab::EditorTbd => {
                if render_roadmap_card(
                    ui,
                    "NON-DESTRUCTIVE CLIP EDITOR",
                    "PLANNED",
                    "Available today in Library → Clips: lossless keyframe trimming and 7-track audio remixing. Full multi-cut timeline editing is planned.",
                    &[
                        "Trim and cut dead sections out of the middle of a clip",
                        "Local on-PC Auto Captions from microphone and voice chat tracks",
                        "Timed text, boxes, blur regions, and image overlays",
                        "Vertical 9:16 crop for TikTok, Shorts, and Reels",
                        "Speed ramps, freeze frames, dynamic zoom, GIF export, and Undo / Redo",
                    ],
                    Some("OPEN CLIPS"),
                ) {
                    self.media_sub_tab = MediaSubTab::Clips;
                }
                return;
            }
            MediaSubTab::MontagesTbd => {
                if render_roadmap_card(
                    ui,
                    "MULTI-CLIP MONTAGES",
                    "PLANNED",
                    "Available today in Library → Clips: multi-select clips, favourites, custom folders, and lossless trimming. Multi-clip highlight stitching is planned.",
                    &[
                        "Combine multiple bookmarked clips onto one sequential montage timeline",
                        "Add background music with automatic ducking around voice and game audio",
                        "Hardware-accelerated H.264 / HEVC / AV1 export",
                    ],
                    Some("OPEN CLIPS"),
                ) {
                    self.media_sub_tab = MediaSubTab::Clips;
                }
                return;
            }
            MediaSubTab::Clips => {}
        }

        grid_panel(ui, |ui| {
            // Live Discord Share Progress / Ready Banner (cap picker opens on-demand in modal).
            let mut cancel_discord_job = false;
            let mut dismiss_discord_banner = false;
            let mut reveal_discord_path: Option<PathBuf> = None;

            if let Some(ref job) = self.discord_share_job {
                let pct = job.progress_pct.load(Ordering::Relaxed).min(100);
                let cancelling = job.cancel_flag.load(Ordering::Relaxed);
                let label = if cancelling {
                    format!("CANCELLING DISCORD SHRINK · {}...", job.clip_name)
                } else {
                    format!(
                        "COPYING FOR DISCORD (<{} MB · {pct}%) · {}",
                        job.max_mb, job.clip_name
                    )
                };
                if render_job_progress_banner(
                    ui,
                    (BLURPLE_BG, BLURPLE_BORDER, BLURPLE, BLURPLE_BORDER),
                    &label,
                    pct,
                    cancelling,
                    72.0,
                    None,
                ) {
                    cancel_discord_job = true;
                }
                ui.add_space(5.0);
            } else if let Some((ref out_path, ref summary)) = self.last_discord_share {
                Frame::NONE
                    .fill(EMERALD_BG)
                    .stroke(Stroke::new(1.0_f32, EMERALD_BORDER))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                            icon_widget(ui, WispIcon::Check, 12.5, EMERALD);
                            ui.label(
                                RichText::new(format!(
                                    "COPIED FOR DISCORD · Hit Ctrl+V in Discord · {summary}"
                                ))
                                .font(FontId::monospace(9.5))
                                .strong()
                                .color(EMERALD),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if sharp_button(ui, "X", false, vec2(22.0, 20.0)).clicked() {
                                    dismiss_discord_banner = true;
                                }
                                if icon_tinted_button(
                                    ui,
                                    WispIcon::FolderOpen,
                                    "REVEAL",
                                    EMERALD,
                                    EMERALD,
                                    BG_SURFACE,
                                    EMERALD_BORDER,
                                    vec2(74.0, 20.0),
                                )
                                .on_hover_text("Reveal Discord-ready MP4 in Windows Explorer")
                                .clicked()
                                {
                                    reveal_discord_path = Some(out_path.clone());
                                }
                            });
                        });
                    });
                ui.add_space(5.0);
            }

            if cancel_discord_job && let Some(ref job) = self.discord_share_job {
                job.cancel_flag.store(true, Ordering::Relaxed);
            }
            if dismiss_discord_banner {
                self.last_discord_share = None;
            }
            if let Some(p) = reveal_discord_path {
                (self.callbacks.on_reveal_in_explorer)(&p);
            }
            // Reuse cached filtered clip list and match groups across playback repaints so
            // 60-144 Hz video frames do not re-clone/re-group the entire clip library.
            let now = SystemTime::now();
            let cached_view = self.clip_library_view(now);

            let total_w = ui.available_width();
            let total_h = ui.available_height().max(360.0);
            let has_preview = self.active_preview.is_some();
            let split_side_by_side = has_preview && !self.player_theater_mode && total_w >= 960.0;

            if split_side_by_side {
                // Wide Split Workspace: huge pinned player + synced COPE on the LEFT,
                // full-height independently scrollable clip rail on the RIGHT!
                let rail_w = 296.0_f32.min((total_w * 0.25).max(256.0));
                let player_w = (total_w - rail_w - 10.0).max(520.0);
                ui.allocate_ui_with_layout(
                    vec2(total_w, total_h),
                    Layout::left_to_right(Align::TOP),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.allocate_ui_with_layout(
                            vec2(player_w, total_h),
                            Layout::top_down(Align::Min),
                            |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("pinned_player_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        self.render_pinned_clip_player(
                                            ui,
                                            &cached_view,
                                            total_h,
                                            true,
                                        );
                                    });
                            },
                        );
                        ui.allocate_ui_with_layout(
                            vec2(rail_w, total_h),
                            Layout::top_down(Align::Min),
                            |ui| {
                                // Re-fetch after pinned player actions (O(1) Arc hit on steady frames,
                                // immediate rebuild if player mutated favourites/trim this frame).
                                let gallery_view = self.clip_library_view(now);
                                self.render_clips_gallery(ui, gallery_view, now, &dir, true);
                            },
                        );
                    },
                );
            } else if has_preview && self.player_theater_mode {
                // Full-width Theater Mode: 100% canvas dedicated to big HD video + synced COPE!
                egui::ScrollArea::vertical()
                    .id_salt("pinned_player_theater_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.render_pinned_clip_player(ui, &cached_view, total_h, true);
                    });
            } else {
                let gallery_view = if has_preview {
                    self.render_pinned_clip_player(ui, &cached_view, total_h, false);
                    ui.add_space(10.0);
                    self.clip_library_view(now)
                } else {
                    cached_view
                };
                self.render_clips_gallery(ui, gallery_view, now, &dir, false);
            }
        });
    }

    pub(crate) fn render_clips_gallery(
        &mut self,
        ui: &mut egui::Ui,
        mut cached_view: Arc<CachedClipLibraryView>,
        now: SystemTime,
        dir: &Path,
        compact_rail: bool,
    ) {
        // ── Scrollable Clip Library Gallery (independent side rail or bottom grid!) ──
        let mut open_play: Option<(PathBuf, String, Vec<ClipBookmark>)> = None;
        let mut open_external_play: Option<PathBuf> = None;
        let mut open_trim: Option<(PathBuf, String, Vec<ClipBookmark>)> = None;
        let mut copy_for_discord: Option<PathBuf> = None;
        let mut cancel_discord_card = false;
        let mut toggle_fav: Option<String> = None;
        let mut toggle_select: Option<PathBuf> = None;
        let mut select_group_toggle: Option<(Vec<PathBuf>, bool)> = None;
        let mut assign_folder: Option<(String, Option<String>)> = None;
        let mut open_folder = false;
        let mut want_refresh_clips = false;
        let mut req_delete: Option<PathBuf> = None;
        let mut do_delete: Option<(PathBuf, String)> = None;
        let mut cancel_delete = false;
        let mut req_bulk_delete: Option<BulkDeleteTarget> = None;
        let mut do_bulk_delete: Option<Vec<(PathBuf, String)>> = None;
        let mut cancel_bulk_delete = false;
        let mut star_selected_all = false;
        let mut clear_selected_all = false;
        let mut toggle_group_collapse: Option<String> = None;

        // Prune selection entries for clips that are no longer visible (O(1) when nothing is selected).
        if !self.selected_clips.is_empty() {
            self.selected_clips
                .retain(|p| cached_view.visible_index_by_path.contains_key(p));
        }

        // Pinned toolbar strip directly above the scrollable clip list: Grouping + Select/Bulk bar
        if compact_rail {
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                let mut g_idx = usize::from(!self.library_group_by_match);
                if segmented_group_toned(
                    ui,
                    &mut g_idx,
                    &[
                        ("Matches", SegmentTone::Indigo),
                        ("All flat", SegmentTone::Indigo),
                    ],
                    64.0,
                    22.0,
                ) {
                    self.library_group_by_match = g_idx == 0;
                    cached_view = self.clip_library_view(now);
                }
                let visible_clips = cached_view.visible_clips.as_slice();
                let clip_groups = cached_view.clip_groups.as_slice();
                if !visible_clips.is_empty() {
                    let all_selected = self.selected_clips.len() == visible_clips.len();
                    let sel_lbl = if all_selected { "Deselect" } else { "Select" };
                    if obsidian_toolbar_button(ui, None, sel_lbl, all_selected, 22.0).clicked() {
                        if all_selected {
                            clear_selected_all = true;
                        } else {
                            select_group_toggle = Some((
                                visible_clips.iter().map(|c| c.path.clone()).collect(),
                                true,
                            ));
                        }
                    }
                }
                if self.library_group_by_match && clip_groups.len() > 1 {
                    let any_expanded = clip_groups
                        .iter()
                        .any(|g| !self.collapsed_clip_groups.contains(&g.key));
                    if obsidian_toolbar_button(
                        ui,
                        None,
                        if any_expanded { "Fold" } else { "Open" },
                        false,
                        22.0,
                    )
                    .clicked()
                    {
                        if any_expanded {
                            for g in clip_groups {
                                self.collapsed_clip_groups.insert(g.key.clone());
                            }
                        } else {
                            self.collapsed_clip_groups.clear();
                        }
                    }
                }
                if obsidian_toolbar_button(ui, Some(WispIcon::Refresh), "", false, 22.0)
                    .on_hover_text("Refresh clips & replays")
                    .clicked()
                {
                    want_refresh_clips = true;
                }
                if obsidian_toolbar_button(ui, Some(WispIcon::FolderOpen), "", false, 22.0)
                    .on_hover_text("Open clips folder in Explorer")
                    .clicked()
                {
                    open_folder = true;
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing.x = 6.0;
                let mut g_idx = usize::from(!self.library_group_by_match);
                if segmented_group_toned(
                    ui,
                    &mut g_idx,
                    &[
                        ("By match", SegmentTone::Indigo),
                        ("All flat", SegmentTone::Indigo),
                    ],
                    84.0,
                    24.0,
                ) {
                    self.library_group_by_match = g_idx == 0;
                    cached_view = self.clip_library_view(now);
                }
                let visible_clips = cached_view.visible_clips.as_slice();
                let clip_groups = cached_view.clip_groups.as_slice();
                ui.add_space(4.0);
                let clip_word = if visible_clips.len() == 1 {
                    "clip"
                } else {
                    "clips"
                };
                let summary_lbl = if self.library_group_by_match {
                    format!(
                        "{} {clip_word}   {} {}",
                        visible_clips.len(),
                        clip_groups.len(),
                        if clip_groups.len() == 1 {
                            "group"
                        } else {
                            "groups"
                        }
                    )
                } else {
                    format!("{} {clip_word}", visible_clips.len())
                };
                ui.label(
                    RichText::new(summary_lbl)
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if obsidian_toolbar_button(
                        ui,
                        Some(WispIcon::FolderOpen),
                        "Folder",
                        false,
                        24.0,
                    )
                    .on_hover_text("Open clips folder in Explorer")
                    .clicked()
                    {
                        open_folder = true;
                    }
                    if obsidian_toolbar_button(ui, Some(WispIcon::Refresh), "Refresh", false, 24.0)
                        .on_hover_text("Refresh clips, thumbnails & replays")
                        .clicked()
                    {
                        want_refresh_clips = true;
                    }
                    if self.library_group_by_match && clip_groups.len() > 1 {
                        let any_expanded = clip_groups
                            .iter()
                            .any(|g| !self.collapsed_clip_groups.contains(&g.key));
                        let (toggle_icon, toggle_lbl) = if any_expanded {
                            (WispIcon::ChevronRight, "Collapse all")
                        } else {
                            (WispIcon::ChevronDown, "Expand all")
                        };
                        if obsidian_toolbar_button(ui, Some(toggle_icon), toggle_lbl, false, 24.0)
                            .clicked()
                        {
                            if any_expanded {
                                for g in clip_groups {
                                    self.collapsed_clip_groups.insert(g.key.clone());
                                }
                            } else {
                                self.collapsed_clip_groups.clear();
                            }
                        }
                    }
                    if !visible_clips.is_empty() {
                        let all_selected = self.selected_clips.len() == visible_clips.len();
                        let sel_lbl = if all_selected {
                            "Deselect all"
                        } else {
                            "Select all"
                        };
                        if obsidian_toolbar_button(
                            ui,
                            Some(WispIcon::Check),
                            sel_lbl,
                            all_selected,
                            24.0,
                        )
                        .clicked()
                        {
                            if all_selected {
                                clear_selected_all = true;
                            } else {
                                select_group_toggle = Some((
                                    visible_clips.iter().map(|c| c.path.clone()).collect(),
                                    true,
                                ));
                            }
                        }
                    }
                });
            });
        }
        let visible_clips = cached_view.visible_clips.as_slice();
        let clip_groups = cached_view.clip_groups.as_slice();
        ui.add_space(6.0);

        // Pinned Multi-Select Bulk Action Bar (appears whenever >= 1 clip is selected).
        if !self.selected_clips.is_empty() {
            let selected_entries: Vec<&ClipEntry> = visible_clips
                .iter()
                .filter(|c| self.selected_clips.contains(&c.path))
                .collect();
            let sel_count = selected_entries.len();
            let sel_mb: f64 = selected_entries.iter().map(|c| c.size_mb).sum();
            let confirming_selected =
                matches!(self.confirm_delete_bulk, Some(BulkDeleteTarget::Selected));

            Frame::NONE
                .fill(if confirming_selected {
                    CRIMSON_BG
                } else {
                    INDIGO_TINT
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if confirming_selected {
                        CRIMSON_BORDER
                    } else {
                        INDIGO_BORDER
                    },
                ))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        ui.label(
                            RichText::new(format!(
                                "SELECTED: {sel_count} {} ({sel_mb:.1} MB)",
                                if sel_count == 1 { "CLIP" } else { "CLIPS" }
                            ))
                            .font(FontId::monospace(10.0))
                            .strong()
                            .color(if confirming_selected {
                                CRIMSON
                            } else {
                                TEXT_WHITE
                            }),
                        );
                        if confirming_selected {
                            let (targets, cancelled) = render_bulk_delete_confirm_buttons(
                                ui,
                                selected_entries.iter().copied(),
                                &self.library_meta,
                                114.0,
                            );
                            if targets.is_some() {
                                do_bulk_delete = targets;
                            }
                            if cancelled {
                                cancel_bulk_delete = true;
                            }
                        } else {
                            let bulk_theme = active_theme(ui.ctx());
                            if icon_tinted_button(
                                ui,
                                WispIcon::Trash,
                                &format!("DELETE SELECTED ({sel_count})"),
                                bulk_theme.icon_danger,
                                CRIMSON,
                                CRIMSON_BG,
                                CRIMSON_BORDER,
                                vec2(148.0, 22.0),
                            )
                            .clicked()
                            {
                                req_bulk_delete = Some(BulkDeleteTarget::Selected);
                            }
                            if icon_tinted_button(
                                ui,
                                WispIcon::StarFilled,
                                "STAR SELECTED",
                                bulk_theme.icon_warning,
                                TEXT_WHITE,
                                BG_SURFACE,
                                BORDER_GRID,
                                vec2(116.0, 22.0),
                            )
                            .clicked()
                            {
                                star_selected_all = true;
                            }
                            if sharp_button(ui, "CLEAR", false, vec2(56.0, 22.0)).clicked() {
                                clear_selected_all = true;
                            }
                        }
                    });
                });
            ui.add_space(6.0);
        }

        // Active filter / custom folder management bar (rename & delete folder without touching MP4s).
        if self.library_filter != LibraryFilter::All {
            let active_folder_id = match &self.library_filter {
                LibraryFilter::Folder(id) => Some(id.clone()),
                _ => None,
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if let LibraryFilter::Game(ref game) = self.library_filter {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    if ui.is_rect_visible(icon_rect) {
                        paint_game_icon(ui.painter(), ui.ctx(), icon_rect, game);
                    }
                }
                ui.label(
                    RichText::new(format!(
                        "{} ({})",
                        self.library_filter.label(&self.library_meta),
                        visible_clips.len()
                    ))
                    .font(FontId::monospace(10.0))
                    .color(
                        if self.library_filter == LibraryFilter::Favourites {
                            AMBER
                        } else {
                            TEXT_WHITE
                        },
                    ),
                );
                if obsidian_toolbar_button(ui, Some(WispIcon::Close), "Show all", false, 22.0)
                    .clicked()
                {
                    self.library_filter = LibraryFilter::All;
                    self.renaming_folder = None;
                }
                if let Some(ref fid) = active_folder_id {
                    let cur_name = self
                        .library_meta
                        .folders
                        .iter()
                        .find(|f| f.id == *fid)
                        .map(|f| f.name.clone())
                        .unwrap_or_default();
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if danger_mini_button(ui, "DELETE FOLDER", vec2(102.0, 22.0))
                            .on_hover_text("Deletes folder tag only (keeps all MP4 files on disk)")
                            .clicked()
                        {
                            self.mutate_and_save_library_meta(|m| {
                                m.delete_folder(fid);
                            });
                            self.library_filter = LibraryFilter::All;
                            self.renaming_folder = None;
                            self.show_info_toast("Folder Deleted", &cur_name);
                        }
                        if sharp_button(ui, "RENAME", false, vec2(62.0, 22.0)).clicked() {
                            self.renaming_folder = Some((fid.clone(), cur_name));
                        }
                    });
                }
            });
            if let Some((fid, mut name_buf)) = self.renaming_folder.take() {
                ui.add_space(6.0);
                let mut save_rename = false;
                let mut cancel_rename = false;
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut name_buf)
                            .font(FontId::monospace(11.0))
                            .desired_width(220.0),
                    );
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        save_rename = true;
                    }
                    if primary_mini_button(ui, "SAVE NAME", vec2(84.0, 22.0)).clicked() {
                        save_rename = true;
                    }
                    if sharp_button(ui, "CANCEL", false, vec2(62.0, 22.0)).clicked() {
                        cancel_rename = true;
                    }
                });
                if save_rename {
                    if self.mutate_library_meta(|m| m.rename_folder(&fid, &name_buf)) {
                        self.save_library_meta();
                        self.show_info_toast("Folder Renamed", name_buf.trim());
                    } else {
                        self.show_error_toast(
                            "Rename Failed",
                            "Folder name cannot be empty or duplicate.",
                        );
                        self.renaming_folder = Some((fid, name_buf));
                    }
                } else if !cancel_rename {
                    self.renaming_folder = Some((fid, name_buf));
                }
            }
            ui.add_space(6.0);
        }

        if visible_clips.is_empty() {
            ui.add_space(18.0);
            let (headline, detail) = match &self.library_filter {
                    LibraryFilter::All => (
                        "No clips saved yet.",
                        {
                            let cfg_now = self.handle.config();
                            let key = cfg_now.save_hotkey.trim();
                            if key.is_empty() {
                                "Click LONG or SHORT in the top bar to flush the replay buffer."
                                    .to_string()
                            } else {
                                format!(
                                    "Press {key} or click LONG/SHORT in the top bar to flush the replay buffer."
                                )
                            }
                        },
                    ),
                    LibraryFilter::Today => (
                        "No clips recorded today.",
                        "Save a new clip or switch to All clips in the Library sidebar.".into(),
                    ),
                    LibraryFilter::ThisWeek => (
                        "No clips from the last 7 days.",
                        "Save a new clip or switch to All clips in the Library sidebar.".into(),
                    ),
                    LibraryFilter::Favourites => (
                        "No favourited clips yet.",
                        "Click ☆ on any clip card to star it and protect it from auto-cleanup retention.".into(),
                    ),
                    LibraryFilter::Edited => (
                        "No edited or trimmed clips yet.",
                        "Click TRIM on any clip card to create a lossless trimmed copy (full multi-cut Clip Editor is planned).".into(),
                    ),
                    LibraryFilter::Game(game) => (
                        "No clips detected for this game.",
                        format!("Save a clip while {game} is the captured foreground game."),
                    ),
                    LibraryFilter::Folder(_) => (
                        "This folder has no clips yet.",
                        "Click the folder tag on any clip card in All clips to assign it here.".into(),
                    ),
                };
            ui.label(
                RichText::new(headline)
                    .font(FontId::proportional(14.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(detail)
                    .font(FontId::monospace(11.0))
                    .color(TEXT_LABEL),
            );
            ui.add_space(18.0);
            return;
        }

        let all_folders = self.library_meta.folders.as_slice();
        let has_folders = !all_folders.is_empty();
        let active_playing_path = self.active_preview.as_ref().map(|p| p.path.as_path());
        let discord_busy_card: Option<(&Path, u32)> = self.discord_share_job.as_ref().map(|j| {
            (
                j.clip_path.as_path(),
                j.progress_pct.load(Ordering::Relaxed).min(100),
            )
        });
        let mut visible_thumb_paths: Vec<PathBuf> = Vec::new();
        let ppp_hundredths = (ui.ctx().pixels_per_point() * 100.0).round().max(50.0) as u32;
        let cached_clip_row_stride = self.measured_clip_row_stride;
        let cached_group_hdr_stride = self.measured_group_header_stride;
        let mut measured_row_update: Option<(u32, bool, u32, f32)> = None;
        let mut measured_hdr_update: Option<(u32, bool, u32, f32)> = None;
        let mut request_row_realign = false;
        let mut request_hdr_realign = false;

        egui::ScrollArea::vertical()
                .id_salt("library_clips_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let avail_w = (ui.available_width() - 8.0).max(200.0);
                    let cols = if compact_rail || avail_w < 460.0 {
                        1
                    } else if avail_w >= 840.0 {
                        3
                    } else {
                        2
                    };
                    let gap = 12.0_f32;
                    let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(170.0);
                    let card_w_tenths = (card_w * 10.0).round() as u32;
                    let avail_w_tenths = (avail_w * 10.0).round() as u32;
                    let item_sp_y = ui.spacing().item_spacing.y;
                    let row_stride = match cached_clip_row_stride {
                        Some((w_t, hf, ppp_h, s))
                            if w_t == card_w_tenths && hf == has_folders && ppp_h == ppp_hundredths =>
                        {
                            s
                        }
                        _ => estimated_clip_row_stride(card_w, has_folders, item_sp_y),
                    };
                    let header_stride = match cached_group_hdr_stride {
                        Some((w_t, cr, ppp_h, s))
                            if w_t == avail_w_tenths && cr == compact_rail && ppp_h == ppp_hundredths =>
                        {
                            s
                        }
                        _ => estimated_group_header_stride(item_sp_y),
                    };
                    let clip_rect = ui.clip_rect();
                    let row_overscan = row_stride.max(140.0);

                    let mut render_card_grid = |ui: &mut egui::Ui,
                                                slice: &[ClipEntry],
                                                grid_salt: &str| {
                        let total_rows = slice.len().div_ceil(cols);
                        if total_rows == 0 {
                            return;
                        }
                        let grid_top_y = ui.cursor().min.y;
                        let vis_rows = virtual_visible_row_range(
                            grid_top_y,
                            total_rows,
                            row_stride,
                            clip_rect,
                            row_overscan,
                        );
                        if vis_rows.is_empty() {
                            allocate_virtual_spacer(ui, avail_w, total_rows as f32 * row_stride);
                            return;
                        }
                        if vis_rows.start > 0 {
                            allocate_virtual_spacer(
                                ui,
                                avail_w,
                                vis_rows.start as f32 * row_stride,
                            );
                        }
                        for row_idx in vis_rows.clone() {
                            let start = row_idx * cols;
                            let row = &slice[start..(start + cols).min(slice.len())];
                            let y_before = ui.cursor().min.y;
                            let row_rect = Rect::from_min_size(
                                pos2(ui.cursor().min.x, y_before),
                                vec2(avail_w, row_stride),
                            );
                            let row_visible = ui.is_rect_visible(row_rect.expand(140.0));
                            ui.push_id(("clip_grid", grid_salt, row_idx), |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    for clip in row {
                                        if row_visible {
                                            visible_thumb_paths.push(clip.path.clone());
                                        }
                                        let tex = self
                                            .clip_textures
                                            .get(&clip.path)
                                            .and_then(|opt| opt.as_ref());
                                        let confirming =
                                            self.confirm_delete_clip.as_ref() == Some(&clip.path);
                                        let is_trimming = self
                                            .trim_modal
                                            .as_ref()
                                            .is_some_and(|t| t.path == clip.path);
                                        let is_playing_clip =
                                            active_playing_path == Some(clip.path.as_path());
                                        let is_selected = self.selected_clips.contains(&clip.path);
                                        let is_fav = self.library_meta.is_favourite(&clip.name);
                                        let clip_meta = self.library_meta.clip_meta(&clip.name);
                                        let current_folder_id =
                                            self.library_meta.folder_id_for_clip(&clip.name);
                                        let card_discord_pct = discord_busy_card
                                            .and_then(|(p, pct)| (p == clip.path.as_path()).then_some(pct));
                                        match render_clip_thumbnail_card(
                                            ui,
                                            clip,
                                            tex,
                                            card_w,
                                            confirming,
                                            is_trimming,
                                            is_playing_clip,
                                            is_selected,
                                            is_fav,
                                            clip_meta,
                                            current_folder_id,
                                            all_folders,
                                            card_discord_pct,
                                        ) {
                                            ClipCardAction::None => {}
                                            ClipCardAction::Play => {
                                                open_play = Some((
                                                    clip.path.clone(),
                                                    clip.name.clone(),
                                                    clip.bookmarks.clone(),
                                                ));
                                            }
                                            ClipCardAction::ExternalPlay => {
                                                open_external_play = Some(clip.path.clone());
                                            }
                                            ClipCardAction::Trim => {
                                                open_trim = Some((
                                                    clip.path.clone(),
                                                    clip.name.clone(),
                                                    clip.bookmarks.clone(),
                                                ));
                                            }
                                            ClipCardAction::CopyForDiscord => {
                                                copy_for_discord = Some(clip.path.clone());
                                            }
                                            ClipCardAction::CancelDiscordShare => {
                                                cancel_discord_card = true;
                                            }
                                            ClipCardAction::ToggleFavourite => {
                                                toggle_fav = Some(clip.name.clone());
                                            }
                                            ClipCardAction::ToggleSelect => {
                                                toggle_select = Some(clip.path.clone());
                                            }
                                            ClipCardAction::AssignFolder(fid) => {
                                                assign_folder = Some((clip.name.clone(), fid));
                                            }
                                            ClipCardAction::Folder => open_folder = true,
                                            ClipCardAction::RequestDelete => {
                                                req_delete = Some(clip.path.clone());
                                            }
                                            ClipCardAction::ConfirmDelete => {
                                                do_delete =
                                                    Some((clip.path.clone(), clip.name.clone()));
                                            }
                                            ClipCardAction::CancelDelete => cancel_delete = true,
                                        }
                                    }
                                });
                            });
                            ui.add_space(10.0);
                            let actual_stride = ui.cursor().min.y - y_before;
                            if actual_stride > 10.0 && measured_row_update.is_none() {
                                measured_row_update =
                                    Some((card_w_tenths, has_folders, ppp_hundredths, actual_stride));
                                if (actual_stride - row_stride).abs() > 0.5 {
                                    request_row_realign = true;
                                }
                            }
                        }
                        if vis_rows.end < total_rows {
                            allocate_virtual_spacer(
                                ui,
                                avail_w,
                                (total_rows - vis_rows.end) as f32 * row_stride,
                            );
                        }
                    };

                    if self.library_group_by_match {
                        let vis_top = clip_rect.min.y - row_overscan;
                        let vis_bot = clip_rect.max.y + row_overscan;
                        let clip_bounds_finite =
                            clip_rect.min.y.is_finite() && clip_rect.max.y.is_finite();
                        let mut pending_skip_h = 0.0_f32;

                        for group in clip_groups {
                            let collapsed = self.collapsed_clip_groups.contains(&group.key);
                            let confirming_this_group = matches!(
                                &self.confirm_delete_bulk,
                                Some(BulkDeleteTarget::Group { key }) if key == &group.key
                            );
                            let group_rows = if collapsed {
                                0
                            } else {
                                group.clips.len().div_ceil(cols)
                            };
                            let group_body_h = if collapsed {
                                0.0
                            } else {
                                group_rows as f32 * row_stride + 6.0
                            };
                            let group_total_h = header_stride + group_body_h;
                            let group_top_y = ui.cursor().min.y + pending_skip_h;
                            let group_bot_y = group_top_y + group_total_h;

                            if clip_bounds_finite
                                && !confirming_this_group
                                && (group_bot_y < vis_top || group_top_y > vis_bot)
                            {
                                pending_skip_h += group_total_h;
                                continue;
                            }

                            if pending_skip_h > 0.0 {
                                allocate_virtual_spacer(ui, avail_w, pending_skip_h);
                                pending_skip_h = 0.0;
                            }

                            let hdr_top_y = ui.cursor().min.y;
                            let hdr_visible = !clip_bounds_finite
                                || confirming_this_group
                                || (hdr_top_y + header_stride >= vis_top && hdr_top_y <= vis_bot);

                            if hdr_visible {
                                let contains_playing = active_playing_path
                                    .is_some_and(|ap| group.clips.iter().any(|c| c.path.as_path() == ap));
                                let all_group_selected = !group.clips.is_empty()
                                    && !self.selected_clips.is_empty()
                                    && group
                                        .clips
                                        .iter()
                                        .all(|c| self.selected_clips.contains(&c.path));
                                ui.push_id(("clip_grp_hdr", &group.key), |ui| {
                                    Frame::NONE
                                        .fill(if confirming_this_group {
                                            CRIMSON_BG
                                        } else if contains_playing {
                                            INDIGO_TINT
                                        } else {
                                            BG_SURFACE
                                        })
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            if confirming_this_group {
                                                CRIMSON_BORDER
                                            } else if contains_playing {
                                                INDIGO_BORDER
                                            } else {
                                                BORDER_GRID
                                            },
                                        ))
                                        .corner_radius(CornerRadius::same(2))
                                        .inner_margin(Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.style_mut().wrap_mode =
                                                    Some(egui::TextWrapMode::Extend);
                                                let grp_theme = active_theme(ui.ctx());
                                                let (fold_rect, fold_resp) =
                                                    ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                                                let fold_resp = fold_resp
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                                if ui.is_rect_visible(fold_rect) {
                                                    paint_icon_centered(
                                                        ui.painter(),
                                                        ui.ctx(),
                                                        fold_rect.center(),
                                                        13.0,
                                                        if collapsed {
                                                            WispIcon::ChevronRight
                                                        } else {
                                                            WispIcon::ChevronDown
                                                        },
                                                        grp_theme.icon_accent,
                                                    );
                                                }
                                                if !group.game_badge.eq_ignore_ascii_case("MANUAL") {
                                                    let (game_rect, _) =
                                                        ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                                                    paint_game_icon(
                                                        ui.painter(),
                                                        ui.ctx(),
                                                        game_rect,
                                                        &group.game_badge,
                                                    );
                                                }
                                                let is_val =
                                                    group.game_badge.eq_ignore_ascii_case("VALORANT");
                                                if !compact_rail {
                                                    Frame::NONE
                                                        .fill(if is_val { EMERALD_BG } else { BG_CELL })
                                                        .stroke(Stroke::new(
                                                            1.0_f32,
                                                            if is_val {
                                                                EMERALD_BORDER
                                                            } else {
                                                                BORDER_GRID
                                                            },
                                                        ))
                                                        .corner_radius(CornerRadius::same(2))
                                                        .inner_margin(Margin::symmetric(5, 1))
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                RichText::new(&group.game_badge)
                                                                    .font(FontId::monospace(9.0))
                                                                    .strong()
                                                                    .color(if is_val {
                                                                        EMERALD
                                                                    } else {
                                                                        TEXT_SECONDARY
                                                                    }),
                                                            );
                                                        });
                                                }
                                                let title_lbl = if compact_rail {
                                                    format!("{} ({})", group.title, group.clips.len())
                                                } else {
                                                    group.title.clone()
                                                };
                                                let title_resp = ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new(title_lbl)
                                                                .font(FontId::monospace(if compact_rail {
                                                                    9.5
                                                                } else {
                                                                    10.5
                                                                }))
                                                                .strong()
                                                                .color(if compact_rail && is_val {
                                                                    EMERALD
                                                                } else {
                                                                    TEXT_WHITE
                                                                }),
                                                        )
                                                        .truncate()
                                                        .frame(false),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                                if fold_resp.clicked() || title_resp.clicked() {
                                                    toggle_group_collapse = Some(group.key.clone());
                                                }
                                                if !compact_rail {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{} {}",
                                                            group.clips.len(),
                                                            if group.clips.len() == 1 {
                                                                "clip"
                                                            } else {
                                                                "clips"
                                                            }
                                                        ))
                                                        .font(FontId::monospace(9.5))
                                                        .color(TEXT_LABEL),
                                                    );
                                                }
                                                if !compact_rail && avail_w >= 460.0 {
                                                    for (tag, count) in group.top_tags.iter().take(2) {
                                                        let (bg, bd, fg) = clip_event_tag_colors(tag);
                                                        let txt = if *count > 1 {
                                                            format!("{tag} ×{count}")
                                                        } else {
                                                            tag.clone()
                                                        };
                                                        Frame::NONE
                                                            .fill(bg)
                                                            .stroke(Stroke::new(1.0_f32, bd))
                                                            .corner_radius(CornerRadius::same(2))
                                                            .inner_margin(Margin::symmetric(5, 1))
                                                            .show(ui, |ui| {
                                                                ui.label(
                                                                    RichText::new(txt)
                                                                        .font(FontId::monospace(8.5))
                                                                        .strong()
                                                                        .color(fg),
                                                                );
                                                            });
                                                    }
                                                }
                                                ui.with_layout(
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        let del_clicked = if compact_rail || avail_w < 460.0 {
                                                            icon_only_button(
                                                                ui,
                                                                WispIcon::Trash,
                                                                12.0,
                                                                grp_theme.icon_danger,
                                                                false,
                                                                vec2(22.0, 20.0),
                                                            )
                                                            .on_hover_text(
                                                                "Delete all (or unstarred) clips in this match/game group",
                                                            )
                                                            .clicked()
                                                        } else {
                                                            icon_tinted_button(
                                                                ui,
                                                                WispIcon::Trash,
                                                                "DELETE GROUP",
                                                                grp_theme.icon_danger,
                                                                CRIMSON,
                                                                CRIMSON_BG,
                                                                CRIMSON_BORDER,
                                                                vec2(102.0, 20.0),
                                                            )
                                                            .on_hover_text(
                                                                "Delete all (or unstarred) clips in this match/game group",
                                                            )
                                                            .clicked()
                                                        };
                                                        if del_clicked {
                                                            req_bulk_delete =
                                                                Some(BulkDeleteTarget::Group {
                                                                    key: group.key.clone(),
                                                                });
                                                        }
                                                        let (sel_grp_lbl, sel_w) = if compact_rail || avail_w < 460.0 {
                                                            (if all_group_selected { "UNSEL" } else { "SEL" }, 40.0)
                                                        } else {
                                                            (if all_group_selected { "DESELECT" } else { "SELECT" }, 62.0)
                                                        };
                                                        if sharp_button(
                                                            ui,
                                                            sel_grp_lbl,
                                                            all_group_selected,
                                                            vec2(sel_w, 20.0),
                                                        )
                                                        .on_hover_text(
                                                            "Select or deselect all clips in this group for multi-delete",
                                                        )
                                                        .clicked()
                                                        {
                                                            select_group_toggle = Some((
                                                                group
                                                                    .clips
                                                                    .iter()
                                                                    .map(|c| c.path.clone())
                                                                    .collect(),
                                                                !all_group_selected,
                                                            ));
                                                        }
                                                        if avail_w >= 640.0 && !group.subtitle.is_empty() {
                                                            ui.label(
                                                                RichText::new(&group.subtitle)
                                                                    .font(FontId::monospace(9.0))
                                                                    .color(TEXT_LABEL),
                                                            );
                                                        }
                                                    },
                                                );
                                            });

                                            // Inline safe 2-step confirmation for per-group deletion.
                                            if confirming_this_group {
                                                let g_count = group.clips.len();
                                                let g_mb: f64 =
                                                    group.clips.iter().map(|c| c.size_mb).sum();
                                                ui.add_space(6.0);
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.style_mut().wrap_mode =
                                                        Some(egui::TextWrapMode::Extend);
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "Delete {g_count} clips ({g_mb:.1} MB) from {} · {}?",
                                                            group.game_badge, group.title
                                                        ))
                                                        .font(FontId::monospace(9.5))
                                                        .strong()
                                                        .color(CRIMSON),
                                                    );
                                                    let (targets, cancelled) =
                                                        render_bulk_delete_confirm_buttons(
                                                            ui,
                                                            group.clips.iter(),
                                                            &self.library_meta,
                                                            110.0,
                                                        );
                                                    if targets.is_some() {
                                                        do_bulk_delete = targets;
                                                    }
                                                    if cancelled {
                                                        cancel_bulk_delete = true;
                                                    }
                                                });
                                            }
                                        });
                                });
                                ui.add_space(6.0);
                                if !confirming_this_group && measured_hdr_update.is_none() {
                                    let actual_hdr_stride = ui.cursor().min.y - hdr_top_y;
                                    if actual_hdr_stride > 10.0 {
                                        measured_hdr_update = Some((
                                            avail_w_tenths,
                                            compact_rail,
                                            ppp_hundredths,
                                            actual_hdr_stride,
                                        ));
                                        if (actual_hdr_stride - header_stride).abs() > 0.5 {
                                            request_hdr_realign = true;
                                        }
                                    }
                                }
                            } else {
                                allocate_virtual_spacer(ui, avail_w, header_stride);
                            }

                            if !collapsed {
                                render_card_grid(ui, &group.clips, &group.key);
                                ui.add_space(6.0);
                            }
                        }
                        if pending_skip_h > 0.0 {
                            allocate_virtual_spacer(ui, avail_w, pending_skip_h);
                        }
                    } else {
                        render_card_grid(ui, visible_clips, "flat");
                    }
                    ui.add_space(10.0);
                });

        if let Some(m) = measured_row_update {
            self.measured_clip_row_stride = Some(m);
        }
        if let Some(m) = measured_hdr_update {
            self.measured_group_header_stride = Some(m);
        }
        if request_row_realign || request_hdr_realign {
            ui.ctx().request_repaint();
        }

        // Lazily decode thumbnails ONLY for visible/near-visible cards and enforce LRU cap.
        let visible_thumb_set: HashSet<PathBuf> = visible_thumb_paths.iter().cloned().collect();
        for p in &visible_thumb_paths {
            self.touch_or_request_thumb(p);
        }
        self.evict_lru_thumbs(&visible_thumb_set);

        if let Some(gk) = toggle_group_collapse
            && !self.collapsed_clip_groups.remove(&gk)
        {
            self.collapsed_clip_groups.insert(gk);
        }
        if let Some(p) = toggle_select {
            if !self.selected_clips.remove(&p) {
                self.selected_clips.insert(p);
            }
            if self.selected_clips.is_empty() {
                self.confirm_delete_bulk = None;
            }
        }
        if let Some((paths, select_on)) = select_group_toggle {
            for p in paths {
                if select_on {
                    self.selected_clips.insert(p);
                } else {
                    self.selected_clips.remove(&p);
                }
            }
            if self.selected_clips.is_empty() {
                self.confirm_delete_bulk = None;
            }
        }
        if clear_selected_all {
            self.selected_clips.clear();
            self.confirm_delete_bulk = None;
        }
        if star_selected_all {
            let mut starred = 0_usize;
            for c in visible_clips {
                if self.selected_clips.contains(&c.path) && !self.library_meta.is_favourite(&c.name)
                {
                    self.mutate_library_meta(|m| {
                        m.toggle_favourite(&c.name);
                    });
                    starred += 1;
                }
            }
            if starred > 0 {
                self.save_library_meta();
                self.show_info_toast(
                    "Favourites Updated",
                    &format!("Starred {starred} selected clip(s)"),
                );
            }
        }
        if let Some(target) = req_bulk_delete {
            self.confirm_delete_clip = None;
            self.confirm_delete_bulk = Some(target);
        }
        if cancel_bulk_delete {
            self.confirm_delete_bulk = None;
        }
        if let Some(targets) = do_bulk_delete {
            self.delete_clips_bulk(targets);
        }

        if let Some((path, name, bookmarks)) = open_play {
            self.trim_modal = None;
            self.open_clip_preview(path, name, bookmarks, true);
        }
        if let Some(path) = open_external_play {
            (self.callbacks.on_shell_open)(&path);
        }
        if cancel_discord_card && let Some(ref job) = self.discord_share_job {
            job.cancel_flag.store(true, Ordering::Relaxed);
        }
        if let Some(path) = copy_for_discord {
            self.open_discord_share_modal_for_clip(path, None);
        }
        if let Some(fname) = toggle_fav {
            let now_fav = self.mutate_and_save_library_meta(|m| m.toggle_favourite(&fname));
            self.show_info_toast(
                if now_fav {
                    "Added to Favourites"
                } else {
                    "Removed from Favourites"
                },
                &friendly_clip_title(&fname),
            );
        }
        if let Some((fname, fid)) = assign_folder {
            self.mutate_and_save_library_meta(|m| {
                m.set_clip_folder(&fname, fid.as_deref());
            });
            let label = fid
                .as_deref()
                .and_then(|id| self.library_meta.folders.iter().find(|f| f.id == id))
                .map_or_else(|| "Unassigned".to_string(), |f| f.name.clone());
            self.show_info_toast("Clip Folder Updated", &label);
        }
        if let Some((path, name, bookmarks)) = open_trim {
            self.confirm_delete_clip = None;
            match (self.callbacks.on_probe_duration)(&path) {
                Ok(dur) if dur >= 0.6 => {
                    let dur_f32 = dur as f32;
                    self.open_clip_preview(path.clone(), name, bookmarks, false);
                    self.trim_modal = Some(TrimModalState {
                        path,
                        duration_secs: dur_f32,
                        start_secs: 0.0,
                        end_secs: dur_f32,
                        active_drag: None,
                    });
                }
                Ok(dur) => {
                    self.show_error_toast(
                        "Clip Too Short",
                        &format!("Clip is too short to trim ({dur:.2}s)."),
                    );
                }
                Err(err) => {
                    self.show_error_toast("Cannot Inspect MP4", &err);
                }
            }
        }
        if want_refresh_clips {
            self.clip_textures.clear();
            self.clip_thumb_last_used.clear();
            self.clip_thumb_pending.clear();
            self.refresh_clips();
        }
        if open_folder {
            (self.callbacks.on_shell_open)(dir);
        }
        if let Some(path) = req_delete {
            self.confirm_delete_clip = Some(path);
        }
        if cancel_delete {
            self.confirm_delete_clip = None;
        }
        if let Some((path, name)) = do_delete {
            self.confirm_delete_clip = None;
            if self.trim_modal.as_ref().is_some_and(|t| t.path == path) {
                self.trim_modal = None;
            }
            if self.active_preview.as_ref().is_some_and(|p| p.path == path) {
                self.close_clip_preview();
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    remove_clip_sidecars(&path);
                    self.mutate_and_save_library_meta(|m| {
                        m.remove_clip(&name);
                    });
                    self.clip_textures.remove(&path);
                    self.clip_thumb_last_used.remove(&path);
                    self.clip_thumb_pending.remove(&path);
                    self.show_info_toast("Clip Deleted", &name);
                    self.refresh_clips();
                }
                Err(err) => {
                    self.show_error_toast("Delete Failed", &format!("{name}: {err}"));
                }
            }
        }
    }

    pub(crate) fn render_screenshots_gallery(&mut self, ui: &mut egui::Ui, shots_dir: &Path) {
        if self.screenshots.is_empty() {
            ui.add_space(18.0);
            ui.label(
                RichText::new("No screenshots saved yet.")
                    .font(FontId::proportional(14.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new({
                    let cfg_now = self.handle.config();
                    let key = cfg_now.screenshot_hotkey.trim();
                    if key.is_empty() {
                        "Click SHOT in the top bar or overlay to capture an instant PNG."
                            .to_string()
                    } else {
                        format!(
                            "Press {key} or click SHOT on the minimal overlay to capture an instant PNG."
                        )
                    }
                })
                .font(FontId::monospace(11.0))
                .color(TEXT_LABEL),
            );
            ui.add_space(18.0);
            return;
        }

        let avail_w = ui.available_width();
        let cols = if avail_w >= 840.0 { 3 } else { 2 };
        let gap = 12.0_f32;
        let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(180.0);
        let card_w_tenths = (card_w * 10.0).round() as u32;
        let ppp_hundredths = (ui.ctx().pixels_per_point() * 100.0).round().max(50.0) as u32;
        let item_sp_y = ui.spacing().item_spacing.y;
        let row_stride = match self.measured_shot_row_stride {
            Some((w_t, ppp_h, s)) if w_t == card_w_tenths && ppp_h == ppp_hundredths => s,
            _ => estimated_screenshot_row_stride(card_w, item_sp_y),
        };

        let mut open_path: Option<PathBuf> = None;
        let mut open_folder = false;
        let mut req_delete: Option<PathBuf> = None;
        let mut do_delete: Option<(PathBuf, String)> = None;
        let mut cancel_delete = false;
        let mut visible_shot_paths: Vec<PathBuf> = Vec::new();
        let mut measured_shot_update: Option<(u32, u32, f32)> = None;
        let mut request_stride_realign = false;

        let total_rows = self.screenshots.len().div_ceil(cols);
        let grid_top_y = ui.cursor().min.y;
        let vis_rows = virtual_visible_row_range(
            grid_top_y,
            total_rows,
            row_stride,
            ui.clip_rect(),
            row_stride.max(140.0),
        );

        if vis_rows.is_empty() {
            allocate_virtual_spacer(ui, avail_w, total_rows as f32 * row_stride);
        } else {
            if vis_rows.start > 0 {
                allocate_virtual_spacer(ui, avail_w, vis_rows.start as f32 * row_stride);
            }
            for row_idx in vis_rows.clone() {
                let start = row_idx * cols;
                let row = &self.screenshots[start..(start + cols).min(self.screenshots.len())];
                let y_before = ui.cursor().min.y;
                let row_rect = Rect::from_min_size(
                    pos2(ui.cursor().min.x, y_before),
                    vec2(avail_w, row_stride),
                );
                let row_visible = ui.is_rect_visible(row_rect.expand(140.0));
                ui.push_id(("shot_row", row_idx), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for shot in row {
                            if row_visible {
                                visible_shot_paths.push(shot.path.clone());
                            }
                            let tex = self
                                .clip_textures
                                .get(&shot.path)
                                .and_then(|opt| opt.as_ref());
                            let confirming = self.confirm_delete_clip.as_ref() == Some(&shot.path);
                            match render_screenshot_card(ui, shot, tex, card_w, confirming) {
                                ClipCardAction::Play => open_path = Some(shot.path.clone()),
                                ClipCardAction::Folder => open_folder = true,
                                ClipCardAction::RequestDelete => {
                                    req_delete = Some(shot.path.clone());
                                }
                                ClipCardAction::ConfirmDelete => {
                                    do_delete = Some((shot.path.clone(), shot.name.clone()));
                                }
                                ClipCardAction::CancelDelete => cancel_delete = true,
                                ClipCardAction::None
                                | ClipCardAction::ExternalPlay
                                | ClipCardAction::Trim
                                | ClipCardAction::CopyForDiscord
                                | ClipCardAction::CancelDiscordShare
                                | ClipCardAction::ToggleFavourite
                                | ClipCardAction::ToggleSelect
                                | ClipCardAction::AssignFolder(_) => {}
                            }
                        }
                    });
                });
                ui.add_space(12.0);
                let actual_stride = ui.cursor().min.y - y_before;
                if actual_stride > 12.0 && measured_shot_update.is_none() {
                    measured_shot_update = Some((card_w_tenths, ppp_hundredths, actual_stride));
                    if (actual_stride - row_stride).abs() > 0.5 {
                        request_stride_realign = true;
                    }
                }
            }
            if vis_rows.end < total_rows {
                allocate_virtual_spacer(
                    ui,
                    avail_w,
                    (total_rows - vis_rows.end) as f32 * row_stride,
                );
            }
        }

        if let Some(m) = measured_shot_update {
            self.measured_shot_row_stride = Some(m);
        }
        if request_stride_realign {
            ui.ctx().request_repaint();
        }

        let visible_shot_set: HashSet<PathBuf> = visible_shot_paths.iter().cloned().collect();
        for p in &visible_shot_paths {
            self.touch_or_request_thumb(p);
        }
        self.evict_lru_thumbs(&visible_shot_set);

        if let Some(p) = open_path {
            (self.callbacks.on_shell_open)(&p);
        }
        if open_folder {
            let _ = fs::create_dir_all(shots_dir);
            (self.callbacks.on_shell_open)(shots_dir);
        }
        if let Some(p) = req_delete {
            self.confirm_delete_clip = Some(p);
        }
        if cancel_delete {
            self.confirm_delete_clip = None;
        }
        if let Some((path, name)) = do_delete {
            self.confirm_delete_clip = None;
            match fs::remove_file(&path) {
                Ok(()) => {
                    self.clip_textures.remove(&path);
                    self.clip_thumb_last_used.remove(&path);
                    self.clip_thumb_pending.remove(&path);
                    self.show_info_toast("Screenshot Deleted", &name);
                    self.refresh_clips();
                }
                Err(err) => {
                    self.show_error_toast("Delete Failed", &format!("{name}: {err}"));
                }
            }
        }
    }
}

/// Compute the half-open row index range `[first..end)` intersecting `clip_rect` expanded
/// vertically by at least `max(overscan, row_stride, 140.0)` logical points so fast scrolling
/// never flashes blank cards or evicts near-visible thumbnails prematurely.
pub(crate) fn virtual_visible_row_range(
    grid_top_y: f32,
    total_rows: usize,
    row_stride: f32,
    clip_rect: Rect,
    overscan: f32,
) -> std::ops::Range<usize> {
    if total_rows == 0 {
        return 0..0;
    }
    if row_stride <= 0.0
        || !row_stride.is_finite()
        || !grid_top_y.is_finite()
        || !clip_rect.min.y.is_finite()
        || !clip_rect.max.y.is_finite()
    {
        return 0..total_rows;
    }
    let margin = overscan.max(row_stride).max(140.0);
    let vis_top = clip_rect.min.y - margin;
    let vis_bot = clip_rect.max.y + margin;
    if vis_bot <= grid_top_y {
        return 0..0;
    }
    let grid_bot_y = grid_top_y + total_rows as f32 * row_stride;
    if vis_top >= grid_bot_y {
        return 0..0;
    }
    let first = if vis_top <= grid_top_y {
        0
    } else {
        ((vis_top - grid_top_y) / row_stride).floor().max(0.0) as usize
    }
    .min(total_rows);
    let end = (((vis_bot - grid_top_y) / row_stride).ceil().max(0.0) as usize)
        .min(total_rows)
        .max(first);
    first..end
}

/// Advance vertical layout by exact `height` logical points while expanding `min_rect` to `width`
/// so `ScrollArea` bounds remain invariant across skipped off-screen rows and groups.
fn allocate_virtual_spacer(ui: &mut egui::Ui, width: f32, height: f32) {
    if height <= 0.0 || !height.is_finite() {
        return;
    }
    let item_sp = ui.spacing().item_spacing.y;
    if height > item_sp {
        let _ = ui.allocate_exact_size(vec2(width.max(1.0), height - item_sp), Sense::hover());
    } else {
        ui.add_space(height);
    }
}

fn estimated_clip_row_stride(card_w: f32, has_folders: bool, item_sp_y: f32) -> f32 {
    let inner_w = (card_w - 18.0).max(140.0);
    let thumb_h = (inner_w * 9.0 / 16.0).round();
    let folder_h = if has_folders {
        4.0 + 20.0 + item_sp_y
    } else {
        0.0
    };
    let card_h = 16.0 + thumb_h + 7.0 + 20.0 + folder_h + 6.0 + 24.0 + item_sp_y * 4.0;
    card_h + item_sp_y + 10.0
}

fn estimated_group_header_stride(item_sp_y: f32) -> f32 {
    // Frame inner_margin (6+6=12) + 20 px row + item_sp_y + trailing add_space(6)
    12.0 + 20.0 + item_sp_y + 6.0
}

fn estimated_screenshot_row_stride(card_w: f32, item_sp_y: f32) -> f32 {
    let inner_w = (card_w - 18.0).max(140.0);
    let thumb_h = (inner_w * 9.0 / 16.0).round();
    let card_h = 16.0 + thumb_h + 7.0 + 15.0 + 6.0 + 24.0 + item_sp_y * 4.0;
    card_h + item_sp_y + 12.0
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_clip_thumbnail_card(
    ui: &mut egui::Ui,
    clip: &ClipEntry,
    texture: Option<&TextureHandle>,
    card_w: f32,
    confirm_delete: bool,
    is_trimming: bool,
    is_playing: bool,
    is_selected: bool,
    is_favourite: bool,
    clip_meta: Option<&ClipEventMeta>,
    current_folder_id: Option<&str>,
    all_folders: &[CustomFolder],
    discord_busy_pct: Option<u32>,
) -> ClipCardAction {
    let mut action = ClipCardAction::None;
    let card_border = if confirm_delete {
        CRIMSON_BORDER
    } else if is_selected {
        AMBER_BORDER
    } else if is_trimming || is_playing {
        INDIGO_BORDER
    } else if is_favourite {
        AMBER_BORDER
    } else {
        BORDER_GRID
    };

    Frame::NONE
        .fill(if is_playing { INDIGO_TINT } else { BG_CELL })
        .stroke(Stroke::new(
            if confirm_delete || is_selected || is_trimming || is_playing || is_favourite {
                1.4_f32
            } else {
                1.0_f32
            },
            card_border,
        ))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            let inner_w = (card_w - 18.0).max(140.0);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                let thumb_h = (inner_w * 9.0 / 16.0).round();
                let (rect, resp) = ui.allocate_exact_size(vec2(inner_w, thumb_h), Sense::click());
                let sel_rect = Rect::from_min_size(
                    pos2(rect.right() - 25.0, rect.top() + 5.0),
                    vec2(19.0, 19.0),
                );
                if resp.clicked() {
                    if resp
                        .interact_pointer_pos()
                        .is_some_and(|pt| sel_rect.expand(5.0).contains(pt))
                    {
                        action = ClipCardAction::ToggleSelect;
                    } else {
                        action = ClipCardAction::Play;
                    }
                }

                let p = ui.painter();
                paint_card_thumbnail(p, rect, texture, "LOADING PREVIEW...");

                // Top-right multi-select checkbox (click to select without opening player).
                let sel_hovered = resp
                    .hover_pos()
                    .is_some_and(|pt| sel_rect.expand(5.0).contains(pt));
                p.rect_filled(
                    sel_rect,
                    CornerRadius::same(2),
                    if is_selected {
                        INDIGO_SOLID
                    } else if sel_hovered {
                        Color32::from_rgba_unmultiplied(28, 27, 68, 225)
                    } else {
                        Color32::from_rgba_unmultiplied(9, 9, 14, 170)
                    },
                );
                p.rect_stroke(
                    sel_rect,
                    CornerRadius::same(2),
                    Stroke::new(
                        1.2_f32,
                        if is_selected || sel_hovered {
                            INDIGO_BORDER
                        } else {
                            BORDER_GRID
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                if is_selected {
                    paint_icon_centered(
                        p,
                        ui.ctx(),
                        sel_rect.center(),
                        12.5,
                        WispIcon::Check,
                        TEXT_WHITE,
                    );
                }

                // Top-left badges: Now Playing, Favourite star & Bookmark count
                let card_theme = active_theme(ui.ctx());
                let mut left_x = rect.left() + 6.0;
                if let Some(game) = clip_meta.and_then(|meta| meta.game.as_deref()) {
                    let game_rect = Rect::from_min_size(
                        pos2(left_x, rect.top() + 6.0),
                        vec2(20.0, 20.0),
                    );
                    paint_game_icon(p, ui.ctx(), game_rect, game);
                    left_x += 25.0;
                }
                if is_playing {
                    let play_rect =
                        Rect::from_min_size(pos2(left_x, rect.top() + 6.0), vec2(66.0, 17.0));
                    p.rect_filled(play_rect, CornerRadius::same(2), INDIGO_SOLID);
                    p.rect_stroke(
                        play_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, INDIGO_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    paint_icon_centered(
                        p,
                        ui.ctx(),
                        pos2(play_rect.left() + 9.0, play_rect.center().y),
                        9.5,
                        WispIcon::PlayFilled,
                        card_theme.icon_on_accent,
                    );
                    p.text(
                        pos2(play_rect.left() + 17.0, play_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "PLAYING",
                        FontId::monospace(8.5),
                        TEXT_WHITE,
                    );
                    left_x += 70.0;
                }
                if is_favourite {
                    let fav_rect =
                        Rect::from_min_size(pos2(left_x, rect.top() + 6.0), vec2(46.0, 17.0));
                    p.rect_filled(fav_rect, CornerRadius::same(2), AMBER_BG);
                    p.rect_stroke(
                        fav_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, AMBER_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    paint_icon_centered(
                        p,
                        ui.ctx(),
                        pos2(fav_rect.left() + 9.0, fav_rect.center().y),
                        10.0,
                        WispIcon::StarFilled,
                        card_theme.icon_warning,
                    );
                    p.text(
                        pos2(fav_rect.left() + 17.0, fav_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "FAV",
                        FontId::monospace(9.0),
                        AMBER,
                    );
                    left_x += 50.0;
                }
                if !clip.bookmarks.is_empty() {
                    let bm_txt = format!("{}", clip.bookmarks.len());
                    let bm_rect =
                        Rect::from_min_size(pos2(left_x, rect.top() + 6.0), vec2(34.0, 17.0));
                    p.rect_filled(bm_rect, CornerRadius::same(2), INDIGO_TINT);
                    p.rect_stroke(
                        bm_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, INDIGO_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    paint_icon_centered(
                        p,
                        ui.ctx(),
                        pos2(bm_rect.left() + 9.5, bm_rect.center().y),
                        10.0,
                        WispIcon::BookmarkFilled,
                        card_theme.icon_accent,
                    );
                    p.text(
                        pos2(bm_rect.left() + 18.0, bm_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        bm_txt,
                        FontId::monospace(9.0),
                        TEXT_WHITE,
                    );
                }

                // Event tags in bottom-left corner of thumbnail (Slice 03 Valorant auto-clipping)
                if let Some(meta) = clip_meta {
                    let mut tag_x = rect.left() + 6.0;
                    let max_tag_x = rect.right() - 68.0;
                    for tag in meta.tags.iter().take(2) {
                        let tag_w = (tag.len() as f32 * 6.0 + 12.0).max(28.0);
                        if tag_x + tag_w > max_tag_x {
                            break;
                        }
                        let (bg, bd, fg) = clip_event_tag_colors(tag);
                        let tr = Rect::from_min_size(
                            pos2(tag_x, rect.bottom() - 22.0),
                            vec2(tag_w, 17.0),
                        );
                        p.rect_filled(tr, CornerRadius::same(2), bg);
                        p.rect_stroke(
                            tr,
                            CornerRadius::same(2),
                            Stroke::new(1.0_f32, bd),
                            egui::StrokeKind::Inside,
                        );
                        p.text(
                            tr.center(),
                            egui::Align2::CENTER_CENTER,
                            tag,
                            FontId::monospace(9.0),
                            fg,
                        );
                        tag_x += tag_w + 4.0;
                    }
                }

                // Size badge in bottom-right corner of thumbnail
                paint_card_size_badge(p, rect, &format!("{:.1} MB", clip.size_mb));

                // Hover PLAY overlay
                if resp.hovered() {
                    p.rect_filled(
                        rect,
                        CornerRadius::same(2),
                        Color32::from_rgba_unmultiplied(9, 9, 14, 110),
                    );
                    let pill = Rect::from_center_size(rect.center(), vec2(88.0, 28.0));
                    p.rect_filled(pill, CornerRadius::same(2), INDIGO_SOLID);
                    paint_icon_centered(
                        p,
                        ui.ctx(),
                        pos2(pill.left() + 14.0, pill.center().y),
                        12.0,
                        WispIcon::PlayFilled,
                        card_theme.icon_on_accent,
                    );
                    p.text(
                        pos2(pill.left() + 24.0, pill.center().y),
                        egui::Align2::LEFT_CENTER,
                        "PREVIEW",
                        FontId::monospace(10.5),
                        TEXT_WHITE,
                    );
                    p.rect_stroke(
                        rect,
                        CornerRadius::same(2),
                        Stroke::new(1.5_f32, INDIGO_BORDER),
                        egui::StrokeKind::Inside,
                    );
                }

                ui.add_space(7.0);
                // Title row + Favourite star toggle
                ui.horizontal(|ui| {
                    let friendly = friendly_clip_title(&clip.name);
                    let max_chars = (((inner_w - 30.0) / 7.2) as usize).max(12);
                    ui.label(
                        RichText::new(truncate_label(&friendly, max_chars))
                            .font(FontId::monospace(10.8))
                            .strong()
                            .color(TEXT_WHITE),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let star_resp = icon_button_styled(
                            ui,
                            if is_favourite {
                                WispIcon::StarFilled
                            } else {
                                WispIcon::Star
                            },
                            12.5,
                            "",
                            10.0,
                            if is_favourite {
                                card_theme.icon_warning
                            } else {
                                card_theme.icon_muted
                            },
                            AMBER,
                            if is_favourite { AMBER_BG } else { BG_SURFACE },
                            if is_favourite {
                                Color32::from_rgb(56, 36, 12)
                            } else {
                                BG_CELL_HOVER
                            },
                            if is_favourite {
                                AMBER_BORDER
                            } else {
                                BORDER_GRID
                            },
                            if is_favourite { AMBER } else { INDIGO_BORDER },
                            vec2(24.0, 20.0),
                        )
                        .on_hover_text(if is_favourite {
                            "Favourited · Protected from auto-cleanup (click to unstar)"
                        } else {
                            "Add to Favourites (protects from auto-cleanup)"
                        });
                        if star_resp.clicked() {
                            action = ClipCardAction::ToggleFavourite;
                        }
                    });
                });

                // Optional custom folder tag selector row (shown when custom folders exist)
                if !all_folders.is_empty() {
                    ui.add_space(4.0);
                    let current_folder_name = current_folder_id
                        .and_then(|id| all_folders.iter().find(|f| f.id == id))
                        .map_or("No folder", |f| f.name.as_str());
                    ui.horizontal(|ui| {
                        icon_widget(
                            ui,
                            WispIcon::Folder,
                            12.5,
                            if current_folder_id.is_some() {
                                card_theme.icon_accent
                            } else {
                                card_theme.icon_muted
                            },
                        );
                        egui::ComboBox::from_id_salt(("clip_folder_cb", &clip.path))
                            .width((inner_w - 18.0).max(80.0))
                            .selected_text(
                                RichText::new(current_folder_name)
                                    .font(FontId::monospace(9.5))
                                    .color(if current_folder_id.is_some() {
                                        INDIGO_BORDER
                                    } else {
                                        TEXT_LABEL
                                    }),
                            )
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(current_folder_id.is_none(), "— No folder —")
                                    .clicked()
                                    && current_folder_id.is_some()
                                {
                                    action = ClipCardAction::AssignFolder(None);
                                }
                                for folder in all_folders {
                                    let selected = current_folder_id == Some(folder.id.as_str());
                                    if ui.selectable_label(selected, &folder.name).clicked()
                                        && !selected
                                    {
                                        action =
                                            ClipCardAction::AssignFolder(Some(folder.id.clone()));
                                    }
                                }
                            });
                    });
                }

                ui.add_space(6.0);
                if confirm_delete {
                    action = render_card_confirm_delete_row(ui, card_theme.icon_danger);
                } else {
                    let compact = inner_w < 228.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let play_resp = if compact {
                            icon_primary_button(ui, WispIcon::PlayFilled, "", vec2(32.0, 24.0))
                        } else {
                            icon_primary_button(ui, WispIcon::PlayFilled, "PLAY", vec2(60.0, 24.0))
                        };
                        if play_resp
                            .on_hover_text("Play clip in built-in preview player")
                            .clicked()
                        {
                            action = ClipCardAction::Play;
                        }
                        let trim_resp = if compact {
                            icon_only_button(
                                ui,
                                WispIcon::Scissors,
                                13.0,
                                if is_trimming {
                                    card_theme.icon_success
                                } else {
                                    card_theme.icon_default
                                },
                                is_trimming,
                                vec2(28.0, 24.0),
                            )
                        } else {
                            icon_sharp_button(
                                ui,
                                WispIcon::Scissors,
                                "TRIM",
                                is_trimming,
                                vec2(58.0, 24.0),
                            )
                        };
                        if trim_resp
                            .on_hover_text("Lossless GOP-aligned trim (zero re-encoding)")
                            .clicked()
                        {
                            action = ClipCardAction::Trim;
                        }
                        if let Some(pct) = discord_busy_pct {
                            let busy_lbl = if compact {
                                format!("{pct}%")
                            } else {
                                format!("SHRINK {pct}%")
                            };
                            if icon_tinted_button(
                                ui,
                                WispIcon::Close,
                                &busy_lbl,
                                AMBER,
                                AMBER,
                                AMBER_BG,
                                AMBER_BORDER,
                                vec2(if compact { 52.0 } else { 88.0 }, 24.0),
                            )
                            .on_hover_text("Shrinking for Discord — click to cancel")
                            .clicked()
                            {
                                action = ClipCardAction::CancelDiscordShare;
                            }
                        } else {
                            let hover_msg = format!(
                                "Copy for Discord · {:.1} MB — pick target cap (<10 / 25 / 50 / 100 MB) & copy to clipboard for Ctrl+V",
                                clip.size_mb
                            );
                            let discord_resp = if inner_w < 292.0 {
                                icon_tinted_button(
                                    ui,
                                    WispIcon::Zap,
                                    "",
                                    BLURPLE,
                                    TEXT_WHITE,
                                    BLURPLE_BG,
                                    BLURPLE_BORDER,
                                    vec2(28.0, 24.0),
                                )
                            } else {
                                icon_tinted_button(
                                    ui,
                                    WispIcon::Zap,
                                    "DISCORD",
                                    BLURPLE,
                                    TEXT_WHITE,
                                    BLURPLE_BG,
                                    BLURPLE_BORDER,
                                    vec2(74.0, 24.0),
                                )
                            };
                            if discord_resp.on_hover_text(hover_msg).clicked() {
                                action = ClipCardAction::CopyForDiscord;
                            }
                        }
                        if icon_only_button(
                            ui,
                            WispIcon::ExternalLink,
                            13.0,
                            card_theme.icon_default,
                            false,
                            vec2(26.0, 24.0),
                        )
                        .on_hover_text("Open in external media player")
                        .clicked()
                        {
                            action = ClipCardAction::ExternalPlay;
                        }
                        if icon_only_button(
                            ui,
                            WispIcon::FolderOpen,
                            13.0,
                            card_theme.icon_default,
                            false,
                            vec2(26.0, 24.0),
                        )
                        .on_hover_text("Open clips folder in Explorer")
                        .clicked()
                        {
                            action = ClipCardAction::Folder;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_tinted_button(
                                ui,
                                WispIcon::Trash,
                                "",
                                card_theme.icon_danger,
                                CRIMSON,
                                CRIMSON_BG,
                                CRIMSON_BORDER,
                                vec2(26.0, 24.0),
                            )
                            .on_hover_text("Delete clip from disk")
                            .clicked()
                            {
                                action = ClipCardAction::RequestDelete;
                            }
                        });
                    });
                }
            });
        });

    action
}

pub(crate) fn render_card_confirm_delete_row(
    ui: &mut egui::Ui,
    danger_fill: IconFill,
) -> ClipCardAction {
    let mut action = ClipCardAction::None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        if icon_tinted_button(
            ui,
            WispIcon::Trash,
            "CONFIRM DEL",
            danger_fill,
            CRIMSON,
            CRIMSON_BG,
            CRIMSON_BORDER,
            vec2(106.0, 24.0),
        )
        .clicked()
        {
            action = ClipCardAction::ConfirmDelete;
        }
        if sharp_button(ui, "CANCEL", false, vec2(64.0, 24.0)).clicked() {
            action = ClipCardAction::CancelDelete;
        }
    });
    action
}

pub(crate) fn render_screenshot_card(
    ui: &mut egui::Ui,
    shot: &ScreenshotEntry,
    texture: Option<&TextureHandle>,
    card_w: f32,
    confirm_delete: bool,
) -> ClipCardAction {
    let mut action = ClipCardAction::None;
    let card_border = if confirm_delete {
        CRIMSON_BORDER
    } else {
        BORDER_GRID
    };

    Frame::NONE
        .fill(BG_CELL)
        .stroke(Stroke::new(1.0_f32, card_border))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            let inner_w = (card_w - 18.0).max(140.0);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                let thumb_h = (inner_w * 9.0 / 16.0).round();
                let (rect, resp) = ui.allocate_exact_size(vec2(inner_w, thumb_h), Sense::click());
                if resp.clicked() {
                    action = ClipCardAction::Play;
                }

                let p = ui.painter();
                paint_card_thumbnail(p, rect, texture, "LOADING PNG...");

                let size_txt = if shot.size_kb >= 1024.0 {
                    format!("{:.1} MB", shot.size_kb / 1024.0)
                } else {
                    format!("{:.0} KB", shot.size_kb)
                };
                paint_card_size_badge(p, rect, &size_txt);

                ui.add_space(7.0);
                let max_chars = ((inner_w / 7.5) as usize).max(16);
                ui.label(
                    RichText::new(truncate_label(&shot.name, max_chars))
                        .font(FontId::monospace(11.0))
                        .strong()
                        .color(TEXT_WHITE),
                );
                ui.add_space(6.0);
                if confirm_delete {
                    action = render_card_confirm_delete_row(ui, active_theme(ui.ctx()).icon_danger);
                } else {
                    let shot_theme = active_theme(ui.ctx());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if icon_primary_button(ui, WispIcon::ExternalLink, "OPEN", vec2(64.0, 24.0))
                            .clicked()
                        {
                            action = ClipCardAction::Play;
                        }
                        if icon_sharp_button(
                            ui,
                            WispIcon::FolderOpen,
                            "FOLDER",
                            false,
                            vec2(72.0, 24.0),
                        )
                        .clicked()
                        {
                            action = ClipCardAction::Folder;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_tinted_button(
                                ui,
                                WispIcon::Trash,
                                "",
                                shot_theme.icon_danger,
                                CRIMSON,
                                CRIMSON_BG,
                                CRIMSON_BORDER,
                                vec2(26.0, 24.0),
                            )
                            .on_hover_text("Delete screenshot from disk")
                            .clicked()
                            {
                                action = ClipCardAction::RequestDelete;
                            }
                        });
                    });
                }
            });
        });

    action
}

/// Semantic type of a timeline event marker (rendered individually with crisp vector icons).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TimelineMarkerKind {
    HeadshotKill,
    Kill,
    OtherKill,
    Death,
    Assist,
    Spike,
    SpikeDefused,
    Ultimate,
    Manual,
}

pub(crate) fn classify_timeline_marker(label: &str) -> TimelineMarkerKind {
    let up = label.to_ascii_uppercase();
    if up.starts_with("OTHER ") || up.starts_with("[ENEMY]") || up.starts_with("[ALLY]") {
        return TimelineMarkerKind::OtherKill;
    }
    if up.contains("[HS]") || up.contains("HEADSHOT") {
        return TimelineMarkerKind::HeadshotKill;
    }
    if up.contains("DEATH") {
        return TimelineMarkerKind::Death;
    }
    if up.contains("SPIKE DEFUSED") || up.contains("BOMB DEFUSED") {
        return TimelineMarkerKind::SpikeDefused;
    }
    if up.contains("SPIKE") || up.contains("BOMB PLANTED") || up.contains("BOMB DETONATED") {
        return TimelineMarkerKind::Spike;
    }
    if up.starts_with("ULT ") || up.contains("[ULT]") {
        return TimelineMarkerKind::Ultimate;
    }
    if up.contains("ASSIST") {
        return TimelineMarkerKind::Assist;
    }
    let is_kill_token = up.split_whitespace().any(|tok| {
        matches!(tok, "KILL" | "ACE" | "(KNIFE)" | "(UTIL)")
            || tok
                .strip_suffix('K')
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    });
    if is_kill_token {
        TimelineMarkerKind::Kill
    } else {
        TimelineMarkerKind::Manual
    }
}

pub(crate) fn timeline_marker_chip_style(
    kind: TimelineMarkerKind,
    theme: &UiTheme,
) -> (WispIcon, IconFill, Color32, Color32, Color32) {
    match kind {
        TimelineMarkerKind::HeadshotKill => (
            WispIcon::Crosshair,
            match theme.icon_headshot {
                IconFill::Gradient(g) => IconFill::Gradient(g),
                IconFill::Solid(_) => IconFill::solid(Color32::from_rgb(251, 146, 60)),
            },
            Color32::from_rgb(251, 146, 60),
            Color32::from_rgb(46, 22, 12),
            Color32::from_rgb(249, 115, 22),
        ),
        TimelineMarkerKind::Kill => (
            WispIcon::Skull,
            match theme.icon_kill {
                IconFill::Gradient(g) => IconFill::Gradient(g),
                IconFill::Solid(_) => IconFill::solid(Color32::from_rgb(236, 244, 248)),
            },
            Color32::from_rgb(236, 244, 248),
            EMERALD_BG,
            EMERALD_BORDER,
        ),
        TimelineMarkerKind::OtherKill => (
            WispIcon::Skull,
            IconFill::solid(Color32::from_rgb(138, 142, 162)),
            Color32::from_rgb(126, 126, 146),
            BG_CELL,
            BORDER_GRID,
        ),
        TimelineMarkerKind::Death => (
            WispIcon::CircleX,
            theme.icon_danger,
            CRIMSON,
            CRIMSON_BG,
            CRIMSON_BORDER,
        ),
        TimelineMarkerKind::Assist => (
            WispIcon::Zap,
            IconFill::solid(Color32::from_rgb(56, 189, 248)),
            Color32::from_rgb(56, 189, 248),
            Color32::from_rgb(12, 34, 48),
            Color32::from_rgb(14, 165, 233),
        ),
        TimelineMarkerKind::Spike => (
            WispIcon::AlertTriangle,
            IconFill::solid(AMBER),
            AMBER,
            AMBER_BG,
            AMBER_BORDER,
        ),
        TimelineMarkerKind::SpikeDefused => (
            WispIcon::ShieldCheck,
            IconFill::solid(EMERALD),
            EMERALD,
            EMERALD_BG,
            EMERALD_BORDER,
        ),
        TimelineMarkerKind::Ultimate => (
            WispIcon::Sparkles,
            IconFill::solid(Color32::from_rgb(192, 132, 252)),
            Color32::from_rgb(192, 132, 252),
            Color32::from_rgb(38, 22, 58),
            Color32::from_rgb(168, 85, 247),
        ),
        TimelineMarkerKind::Manual => (
            WispIcon::BookmarkFilled,
            theme.icon_warning,
            AMBER,
            AMBER_BG,
            AMBER_BORDER,
        ),
    }
}

/// Cache key for normalized, sorted timeline event markers on an active clip preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TimelineMarkerCacheKey {
    pub(crate) clip_path: PathBuf,
    pub(crate) bookmarks_rev: u64,
    pub(crate) bookmarks_fp: BookmarksFingerprint,
    pub(crate) duration_bits: u32,
}

/// Pre-normalized, pre-classified timeline marker entry cached across playback repaints.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CachedTimelineMarker {
    /// Original index inside `ActiveClipPreview::bookmarks`, preserved for stable click IDs.
    pub(crate) orig_idx: usize,
    /// Bookmark timestamp in seconds (passed to `session.seek` when clicked).
    pub(crate) offset_secs: f64,
    /// Clamped normalized horizontal position in `[0.0, 1.0]`.
    pub(crate) norm_x: f32,
    /// Pre-classified semantic marker type (avoids per-frame ASCII uppercasing).
    pub(crate) kind: TimelineMarkerKind,
    /// Pre-formatted tooltip string (`"MM:SS.t · <label> (click to jump)"`).
    pub(crate) hover_text: String,
}

/// Per-preview cache of normalized, sorted timeline markers.
#[derive(Clone, Debug, Default)]
pub(crate) struct CachedTimelineMarkers {
    pub(crate) key: Option<TimelineMarkerCacheKey>,
    pub(crate) markers: Vec<CachedTimelineMarker>,
    pub(crate) rebuilds: u64,
}

impl CachedTimelineMarkers {
    pub(crate) fn get_or_build(
        &mut self,
        clip_path: &Path,
        bookmarks: &[ClipBookmark],
        bookmarks_rev: u64,
        dur: f32,
    ) -> &[CachedTimelineMarker] {
        if bookmarks.is_empty() || !dur.is_finite() || dur <= 0.0 {
            if self.key.is_some() || !self.markers.is_empty() {
                self.key = None;
                self.markers.clear();
            }
            return &[];
        }
        let duration_bits = dur.to_bits();
        let bookmarks_fp = bookmarks_fingerprint(bookmarks);
        let hit = self.key.as_ref().is_some_and(|k| {
            k.bookmarks_rev == bookmarks_rev
                && k.bookmarks_fp == bookmarks_fp
                && k.duration_bits == duration_bits
                && k.clip_path == clip_path
        });
        if !hit {
            self.markers = build_cached_timeline_markers(bookmarks, dur);
            self.key = Some(TimelineMarkerCacheKey {
                clip_path: clip_path.to_path_buf(),
                bookmarks_rev,
                bookmarks_fp,
                duration_bits,
            });
            self.rebuilds = self.rebuilds.wrapping_add(1);
        }
        &self.markers
    }
}

/// Build the normalized, stably sorted timeline marker layout for `bookmarks` over `dur` seconds.
/// Preserves original bookmark indices (`orig_idx`) and deterministic order for duplicate timestamps.
pub(crate) fn build_cached_timeline_markers(
    bookmarks: &[ClipBookmark],
    dur: f32,
) -> Vec<CachedTimelineMarker> {
    if bookmarks.is_empty() || !dur.is_finite() || dur <= 0.0 {
        return Vec::new();
    }
    let mut markers: Vec<CachedTimelineMarker> = bookmarks
        .iter()
        .enumerate()
        .map(|(orig_idx, bm)| {
            let raw_norm = bm.offset_secs as f32 / dur;
            let norm_x = if raw_norm.is_finite() {
                raw_norm.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let kind = classify_timeline_marker(&bm.label);
            let hover_text = format!(
                "{} · {} (click to jump)",
                format_mm_ss_tenths(bm.offset_secs as f32),
                bm.label
            );
            CachedTimelineMarker {
                orig_idx,
                offset_secs: bm.offset_secs,
                norm_x,
                kind,
                hover_text,
            }
        })
        .collect();
    markers.sort_by(|a, b| {
        a.norm_x
            .total_cmp(&b.norm_x)
            .then_with(|| a.orig_idx.cmp(&b.orig_idx))
    });
    markers
}

/// Choose between row 0 (lower) and row 1 (upper) when staggering closely spaced timeline markers.
/// Returns `true` when the marker should be placed on row 1.
pub(crate) fn timeline_marker_row_stagger(
    bx: f32,
    last_row0_x: &mut f32,
    last_row1_x: &mut f32,
) -> bool {
    let use_row1 = (bx - *last_row0_x).abs() < 16.0 && (bx - *last_row1_x).abs() >= 12.0;
    if use_row1 {
        *last_row1_x = bx;
    } else {
        *last_row0_x = bx;
    }
    use_row1
}

/// Paint EVERY individual bookmark on the timeline with exact kill-by-kill stems and
/// stroke-matched Rune Icons / custom icons (Skull for kills, Crosshair for headshot kills,
/// CircleX for deaths, Zap for assists, AlertTriangle/ShieldCheck for Spike, Sparkles for Ult,
/// BookmarkFilled for manual).
/// Never combines close kills into one marker — automatically staggers nearby icons across 2 rows
/// so every individual event stays distinct, hoverable, and clickable to seek.
pub(crate) fn paint_timeline_event_markers(
    ui: &mut egui::Ui,
    bar_rect: Rect,
    track_rect: Rect,
    markers: &[CachedTimelineMarker],
    id_prefix: &str,
) -> Option<f64> {
    if markers.is_empty() {
        return None;
    }
    let ui_theme = active_theme(ui.ctx());
    let bar_w = track_rect.width().max(1.0);
    let row0_y = (track_rect.top() - 9.0).max(bar_rect.top() + 7.0);
    let row1_y = (bar_rect.top() + 6.5).min(row0_y - 1.0);
    let mut last_row0_x = f32::NEG_INFINITY;
    let mut last_row1_x = f32::NEG_INFINITY;
    let mut clicked_secs: Option<f64> = None;

    for marker in markers {
        let bx = track_rect.left() + marker.norm_x * bar_w;
        let (icon, icon_fill, accent, badge_bg, badge_bd) =
            timeline_marker_chip_style(marker.kind, &ui_theme);
        let use_row1 = timeline_marker_row_stagger(bx, &mut last_row0_x, &mut last_row1_x);
        let icon_y = if use_row1 { row1_y } else { row0_y };
        let icon_center = pos2(bx, icon_y);
        let hit_rect = Rect::from_center_size(icon_center, vec2(16.0, 16.0));
        let resp = ui
            .interact(
                hit_rect,
                ui.id().with((id_prefix, marker.orig_idx)),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(marker.hover_text.as_str());
        if resp.clicked() {
            clicked_secs = Some(marker.offset_secs);
        }

        let p = ui.painter();
        let hovered = resp.hovered();
        let stem_col = if hovered {
            TEXT_WHITE
        } else {
            accent.linear_multiply(0.85)
        };
        p.line_segment(
            [pos2(bx, icon_y + 5.5), pos2(bx, track_rect.bottom() + 1.5)],
            Stroke::new(if hovered { 2.0_f32 } else { 1.4_f32 }, stem_col),
        );

        let halo_r = if hovered { 8.4 } else { 7.4 };
        let halo_bg = if hovered {
            badge_bg
        } else {
            Color32::from_rgba_unmultiplied(10, 11, 15, 232)
        };
        p.circle_filled(icon_center, halo_r, halo_bg);
        if hovered {
            p.circle_stroke(icon_center, halo_r + 0.5, Stroke::new(1.2_f32, badge_bd));
        }
        let icon_sz = if hovered { 14.0 } else { 12.0 };
        paint_icon_centered(p, ui.ctx(), icon_center, icon_sz, icon, icon_fill);
    }

    clicked_secs
}

pub(crate) fn format_mm_ss_tenths(secs: f32) -> String {
    let clamped = secs.max(0.0);
    let tenths_total = (clamped * 10.0).round() as u32;
    let mins = tenths_total / 600;
    let rem_secs = (tenths_total % 600) / 10;
    let tenths = tenths_total % 10;
    format!("{mins:02}:{rem_secs:02}.{tenths}")
}

pub(crate) fn format_mm_ss_hundredths(secs: f32) -> String {
    let clamped = secs.max(0.0);
    let cs_total = (clamped * 100.0).round() as u32;
    let mins = cs_total / 6_000;
    let rem_secs = (cs_total % 6_000) / 100;
    let cs = cs_total % 100;
    format!("{mins:02}:{rem_secs:02}.{cs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_visible_row_range_handles_empty_scrolled_and_non_finite_bounds() {
        let vp = Rect::from_min_max(pos2(0.0, 100.0), pos2(1200.0, 900.0));
        assert_eq!(virtual_visible_row_range(100.0, 0, 300.0, vp, 300.0), 0..0);
        assert_eq!(virtual_visible_row_range(100.0, 1, 300.0, vp, 300.0), 0..1);

        // Top of 2,000 rows: viewport [100..900] + 300px overscan -> rows 0..4.
        let top = virtual_visible_row_range(100.0, 2_000, 300.0, vp, 300.0);
        assert_eq!(top, 0..4);

        // Scrolled far into the middle (row 1,000 near top of viewport):
        let mid = virtual_visible_row_range(100.0 - 1_000.0 * 300.0, 2_000, 300.0, vp, 300.0);
        assert_eq!(mid, 999..1004);

        // Scrolled to the very bottom (row 1,999 visible at bottom):
        let bot = virtual_visible_row_range(900.0 - 2_000.0 * 300.0, 2_000, 300.0, vp, 300.0);
        assert_eq!(bot.end, 2_000);
        assert!(bot.start >= 1995 && bot.start < 2_000);

        // Completely below or above viewport returns empty range.
        assert!(virtual_visible_row_range(5_000.0, 20, 300.0, vp, 300.0).is_empty());
        assert!(virtual_visible_row_range(-10_000.0, 20, 300.0, vp, 300.0).is_empty());

        // Non-finite clip rect or invalid stride falls back safely to rendering all rows.
        assert_eq!(virtual_visible_row_range(100.0, 5, 0.0, vp, 140.0), 0..5);
        assert_eq!(
            virtual_visible_row_range(100.0, 5, 300.0, Rect::EVERYTHING, 140.0),
            0..5
        );
    }
}
