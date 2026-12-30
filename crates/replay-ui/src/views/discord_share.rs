//! Discord size-cap & codec share modal.

use crate::*;

impl ControlApp {
    /// Centered Obsidian Grid modal allowing the user to pick the Discord size cap (`<10 / 25 /
    /// 50 / 100 MB`) and codec compatibility per clip before copying/shrinking to `CF_HDROP`.
    pub(crate) fn render_discord_share_modal(&mut self, ctx: &egui::Context) {
        let Some(ref mut modal) = self.discord_share_modal else {
            return;
        };

        let mut close_modal = false;
        let mut confirm_share = false;
        let sr = ctx.screen_rect();

        // 1. Dimmed click-catching backdrop on `Order::Middle` (strictly above background panels
        //    and strictly BELOW the `Order::Foreground` modal dialog so the modal stays crisp and
        //    fully clickable).
        egui::Area::new(egui::Id::new("discord_share_modal_scrim"))
            .order(egui::Order::Middle)
            .movable(false)
            .fixed_pos(sr.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(sr.size(), Sense::click());
                ui.painter()
                    .rect_filled(sr, CornerRadius::ZERO, Color32::from_black_alpha(120));
                if resp.clicked() {
                    close_modal = true;
                }
            });

        // Pressing Enter confirms the modal cleanly.
        if !ctx.wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter))
        {
            confirm_share = true;
        }

        // 2. Centered modal card on `Order::Foreground` (always painted & hit-tested above scrim).
        let modal_w = (sr.width() - 48.0).clamp(320.0, 460.0);
        egui::Area::new(egui::Id::new("discord_share_modal_dialog"))
            .order(egui::Order::Foreground)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .interactable(true)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.2_f32, BLURPLE_BORDER))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_width(modal_w - 32.0);
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);

                        // Header bar
                        ui.horizontal(|ui| {
                            icon_widget(ui, WispIcon::Zap, 16.0, BLURPLE);
                            ui.label(
                                RichText::new("COPY FOR DISCORD")
                                    .font(FontId::monospace(12.5))
                                    .strong()
                                    .color(TEXT_WHITE),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if close_x_button(ui).clicked() {
                                    close_modal = true;
                                }
                            });
                        });

                        // Clip / Cut context pill
                        let DiscordShareModalTarget::Clip {
                            clip_name,
                            file_size_bytes,
                            range_secs,
                            remix_config,
                            ..
                        } = &modal.target;
                        let clip_name = clip_name.as_str();
                        let file_size_bytes = *file_size_bytes;
                        let range_secs = *range_secs;
                        let has_custom_remix = remix_config.is_some();

                        Frame::NONE
                            .fill(BG_CELL)
                            .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                            .corner_radius(CornerRadius::same(3))
                            .inner_margin(Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(friendly_clip_title(clip_name))
                                            .font(FontId::proportional(12.0))
                                            .strong()
                                            .color(TEXT_WHITE),
                                    );
                                    if let Some(bytes) = file_size_bytes {
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                let mb = bytes as f64 / 1_000_000.0;
                                                ui.label(
                                                    RichText::new(format!("{mb:.1} MB"))
                                                        .font(FontId::monospace(10.0))
                                                        .strong()
                                                        .color(TEXT_SECONDARY),
                                                );
                                            },
                                        );
                                    }
                                });
                                if let Some((s, e)) = range_secs {
                                    let dur = (e - s).max(0.0);
                                    let tag = format!(
                                        "Trimmed cut {} to {} ({:.1}s)",
                                        format_mm_ss_tenths(s as f32),
                                        format_mm_ss_tenths(e as f32),
                                        dur
                                    );
                                    ui.label(
                                        RichText::new(tag)
                                            .font(FontId::monospace(9.5))
                                            .color(CYAN),
                                    );
                                }
                                if has_custom_remix {
                                    ui.label(
                                        RichText::new("Custom multi-track audio mix applied")
                                            .font(FontId::monospace(9.5))
                                            .color(EMERALD),
                                    );
                                }
                            });

                        // Target Discord Size Cap selector
                        ui.label(
                            RichText::new("DISCORD CAP:")
                                .font(FontId::monospace(10.0))
                                .strong()
                                .color(BLURPLE),
                        );

                        let btn_gap = 6.0_f32;
                        let count = DISCORD_SHARE_PRESETS_MB.len() as f32;
                        let tile_w = ((ui.available_width() - btn_gap * (count - 1.0)) / count)
                            .max(70.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = btn_gap;
                            for &mb in &DISCORD_SHARE_PRESETS_MB {
                                let active = modal.max_mb == mb;
                                let (tier_sub, tier_tip) = match mb {
                                    10 => (
                                        "Free",
                                        "Free Discord upload limit (10 MB) — works in any DM or server",
                                    ),
                                    25 => (
                                        "Medium",
                                        "Medium size target (25 MB) — sharper quality & fast uploads",
                                    ),
                                    50 => (
                                        "Nitro Basic",
                                        "Discord Nitro Basic or Level 2 Boosted server (50 MB) — higher resolution & 60 FPS",
                                    ),
                                    100 => (
                                        "Nitro / L3",
                                        "Discord Nitro or Level 3 Boosted server (100 MB) — highest quality, keeps 1080p60 on longer clips",
                                    ),
                                    _ => ("Custom", "Target Discord file-size ceiling"),
                                };
                                let (rect, resp) = ui.allocate_exact_size(
                                    vec2(tile_w, 46.0),
                                    Sense::click(),
                                );
                                let resp = resp.on_hover_text(tier_tip);
                                let fill = if active {
                                    BLURPLE_BG
                                } else if resp.hovered() {
                                    BG_CELL_HOVER
                                } else {
                                    BG_CELL
                                };
                                let stroke = if active {
                                    Stroke::new(1.4_f32, BLURPLE_BORDER)
                                } else if resp.hovered() {
                                    Stroke::new(1.0_f32, INDIGO_BORDER)
                                } else {
                                    Stroke::new(1.0_f32, BORDER_GRID)
                                };
                                let p = ui.painter();
                                p.rect_filled(rect, CornerRadius::same(3), fill);
                                p.rect_stroke(
                                    rect,
                                    CornerRadius::same(3),
                                    stroke,
                                    egui::StrokeKind::Inside,
                                );
                                p.text(
                                    pos2(rect.center().x, rect.top() + 16.0),
                                    egui::Align2::CENTER_CENTER,
                                    format!("< {mb} MB"),
                                    FontId::monospace(11.0),
                                    if active { TEXT_WHITE } else { TEXT_SECONDARY },
                                );
                                p.text(
                                    pos2(rect.center().x, rect.top() + 33.0),
                                    egui::Align2::CENTER_CENTER,
                                    tier_sub,
                                    FontId::proportional(9.5),
                                    if active { BLURPLE } else { TEXT_LABEL },
                                );
                                if resp.clicked() {
                                    modal.max_mb = mb;
                                }
                            }
                        });

                        // Live size-aware action preview
                        let cap_bytes = discord_hard_cap_bytes(modal.max_mb);
                        let (hint_text, hint_color, hint_bg, hint_border) = if range_secs.is_some() {
                            (
                                format!(
                                    "Exports exact cut under {} MB and copies to clipboard for Ctrl+V in Discord",
                                    modal.max_mb
                                ),
                                BLURPLE,
                                BLURPLE_BG,
                                BLURPLE_BORDER,
                            )
                        } else if let Some(bytes) = file_size_bytes {
                            let mb_now = bytes as f64 / 1_000_000.0;
                            if bytes <= cap_bytes {
                                (
                                    format!(
                                        "{mb_now:.1} MB is under {} MB — fast copy (or quick audio/codec prep) for Ctrl+V in Discord",
                                        modal.max_mb
                                    ),
                                    EMERALD,
                                    EMERALD_BG,
                                    EMERALD_BORDER,
                                )
                            } else {
                                (
                                    format!(
                                        "Compresses {mb_now:.1} MB → under {} MB and copies to clipboard for Ctrl+V",
                                        modal.max_mb
                                    ),
                                    BLURPLE,
                                    BLURPLE_BG,
                                    BLURPLE_BORDER,
                                )
                            }
                        } else {
                            (
                                format!(
                                    "Copies directly if under {} MB, otherwise compresses for Ctrl+V in Discord",
                                    modal.max_mb
                                ),
                                BLURPLE,
                                BLURPLE_BG,
                                BLURPLE_BORDER,
                            )
                        };

                        Frame::NONE
                            .fill(hint_bg)
                            .stroke(Stroke::new(1.0_f32, hint_border))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(hint_text)
                                        .font(FontId::monospace(9.5))
                                        .color(hint_color),
                                );
                            });

                        // Codec compatibility option (clip / cut mode)
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("CODEC:")
                                    .font(FontId::monospace(9.5))
                                    .strong()
                                    .color(TEXT_LABEL),
                            );
                            if sharp_button(
                                ui,
                                "H.264 COMPAT",
                                !modal.keep_original_codec,
                                vec2(106.0, 22.0),
                            )
                            .on_hover_text(
                                "Best compatibility — converts HEVC/AV1 to H.264 so videos play inline on all Discord clients",
                            )
                            .clicked()
                            {
                                modal.keep_original_codec = false;
                            }
                            if sharp_button(
                                ui,
                                "KEEP HEVC / AV1",
                                modal.keep_original_codec,
                                vec2(114.0, 22.0),
                            )
                            .on_hover_text(
                                "Keeps original HEVC/AV1 when under cap (may not play inline on older web/mobile Discord clients)",
                            )
                            .clicked()
                            {
                                modal.keep_original_codec = true;
                            }
                        });

                        ui.add_space(2.0);
                        // Footer actions
                        ui.horizontal(|ui| {
                            if sharp_button(ui, "CANCEL", false, vec2(84.0, 28.0)).clicked() {
                                close_modal = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let cta_lbl = format!("COPY FOR DISCORD (<{} MB)", modal.max_mb);
                                if icon_tinted_button(
                                    ui,
                                    WispIcon::Zap,
                                    &cta_lbl,
                                    BLURPLE,
                                    TEXT_WHITE,
                                    BLURPLE_BG,
                                    BLURPLE_BORDER,
                                    vec2(216.0, 28.0),
                                )
                                .clicked()
                                {
                                    confirm_share = true;
                                }
                            });
                        });
                    });
            });

        if close_modal {
            self.discord_share_modal = None;
        } else if confirm_share && let Some(confirmed) = self.discord_share_modal.take() {
            let active = self.handle.config();
            let changed = active.discord_share_max_mb != confirmed.max_mb
                || active.discord_keep_original_codec != confirmed.keep_original_codec
                || self.draft.discord_share_max_mb != confirmed.max_mb
                || self.draft.discord_keep_original_codec != confirmed.keep_original_codec;
            if changed {
                self.commit_discord_prefs_live(confirmed.max_mb, confirmed.keep_original_codec);
            }
            let DiscordShareModalTarget::Clip {
                clip_path,
                range_secs,
                remix_config,
                remix_uncategorized_ack,
                ..
            } = confirmed.target;
            self.start_discord_share(DiscordShareRequest {
                clip_path,
                range_secs,
                max_mb: confirmed.max_mb,
                keep_original_codec: confirmed.keep_original_codec,
                remix_config,
                remix_uncategorized_ack,
            });
        }
    }
}
