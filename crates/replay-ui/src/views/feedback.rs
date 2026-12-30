//! Privacy-first In-App Bug Report & Feedback dialog + passive error prompt banner.
//!
//! Styled directly after Wisp's Obsidian Grid sharp-cornered aesthetic (`#07070A` / `#0C0C10`
//! obsidian surfaces, 1px hairline borders, indigo tinted callout `#141533` with `#5C62E6` /
//! `#7C7FFF` border, high-contrast white primary action button, tabular monospace metrics, and
//! RuneIcons throughout).
//!
//! Never sends anything in the background: users inspect the exact `wisp-scrub-v1` JSON payload
//! before clicking **Send bug report**.

use crate::*;

/// Local UI state for the In-App Bug Report & Feedback dialog.
pub(crate) struct FeedbackModalState {
    pub(crate) draft: FeedbackDraftInput,
    pub(crate) banner_headline: Option<String>,
    pub(crate) preview: Option<FeedbackPreviewSummary>,
    pub(crate) preview_dirty: bool,
    pub(crate) preview_job: SingleFlightJob<FeedbackPreviewSummary>,
    pub(crate) submit_job: SingleFlightJob<Result<FeedbackReportSubmitResponseV1, String>>,
    pub(crate) submit_error: Option<String>,
    pub(crate) submitted: Option<FeedbackReportSubmitResponseV1>,
}

impl FeedbackModalState {
    pub(crate) fn from_context(ctx: FeedbackDraftContext) -> Self {
        let actual = ctx.actual_hint.clone().unwrap_or_default();
        Self {
            draft: FeedbackDraftInput {
                kind: ctx.kind,
                category: ctx.category,
                trigger_source: ctx.trigger_source,
                actual,
                expected: String::new(),
                workaround: String::new(),
                contact: String::new(),
                error_code: ctx.error_code,
                subsystem: ctx.subsystem,
                attach_logs_and_config: false,
                include_install_hash: false,
            },
            banner_headline: ctx.banner_headline,
            preview: None,
            preview_dirty: true,
            preview_job: SingleFlightJob::new(),
            submit_job: SingleFlightJob::new(),
            submit_error: None,
            submitted: None,
        }
    }
}

/// Passive, dismissible error/crash prompt shown unobtrusively at the top of the workspace.
/// Clicking "Report this issue" opens the prefilled dialog; nothing is ever auto-sent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PassiveFeedbackBanner {
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) is_crash_log: bool,
    pub(crate) context: FeedbackDraftContext,
}

fn kind_icon(kind: FeedbackKind) -> WispIcon {
    match kind {
        FeedbackKind::Bug => WispIcon::CircleAlert,
        FeedbackKind::Performance => WispIcon::Activity,
        FeedbackKind::Audio => WispIcon::VolumeHigh,
        FeedbackKind::Capture => WispIcon::Monitor,
        FeedbackKind::Feature => WispIcon::MessageSquareText,
        FeedbackKind::Other => WispIcon::Flag,
    }
}

fn category_icon(category: FeedbackCategory) -> WispIcon {
    match category {
        FeedbackCategory::Capture => WispIcon::Video,
        FeedbackCategory::Encoder => WispIcon::ServerCog,
        FeedbackCategory::AudioMixer => WispIcon::Sliders,
        FeedbackCategory::Triggers => WispIcon::Zap,
        FeedbackCategory::ClipExport => WispIcon::Clapperboard,
        FeedbackCategory::Updater => WispIcon::Cloud,
        FeedbackCategory::Ui => WispIcon::Monitor,
        FeedbackCategory::Other => WispIcon::Terminal,
    }
}

fn format_bytes_compact(bytes: usize) -> String {
    if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Sharp rectangular toggle switch matching Settings screenshot inspiration (`#141533` / `#5C62E6`).
fn sharp_indigo_toggle(ui: &mut egui::Ui, value: &mut bool) -> egui::Response {
    let desired = vec2(34.0, 18.0);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (bg, border, knob) = if *value {
            (
                Color32::from_rgb(0x28, 0x2A, 0x7A),
                Color32::from_rgb(0x7C, 0x7F, 0xFF),
                Color32::from_rgb(0xF4, 0xF5, 0xF8),
            )
        } else {
            (
                Color32::from_rgb(0x14, 0x14, 0x1A),
                Color32::from_rgb(0x2A, 0x2B, 0x38),
                Color32::from_rgb(0x64, 0x74, 0x8B),
            )
        };
        p.rect_filled(rect, CornerRadius::same(2), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let knob_x = if *value {
            rect.right() - 14.0
        } else {
            rect.left() + 3.0
        };
        let knob_rect = Rect::from_min_size(pos2(knob_x, rect.top() + 3.0), vec2(11.0, 12.0));
        p.rect_filled(knob_rect, CornerRadius::same(1), knob);
    }
    resp
}

impl ControlApp {
    /// Open the In-App Bug Report & Feedback modal with optional prefill context.
    pub(crate) fn open_feedback_modal(
        &mut self,
        ctx: &egui::Context,
        draft_ctx: FeedbackDraftContext,
    ) {
        self.feedback_modal = Some(FeedbackModalState::from_context(draft_ctx));
        self.trigger_feedback_preview_refresh(ctx);
    }

    /// Record a passive, never-auto-sent error prompt banner for clip save / export / encoder errors.
    pub(crate) fn offer_passive_feedback_banner(
        &mut self,
        key: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
        is_crash_log: bool,
        context: FeedbackDraftContext,
    ) {
        let key = key.into();
        if self.dismissed_feedback_banners.contains(&key) {
            return;
        }
        if self
            .passive_feedback_banner
            .as_ref()
            .is_some_and(|b| b.key == key)
        {
            return;
        }
        self.passive_feedback_banner = Some(PassiveFeedbackBanner {
            key,
            title: title.into(),
            detail: detail.into(),
            is_crash_log,
            context,
        });
    }

    /// Observe live `EngineStatus` transitions for passive encoder/capture error prompts.
    pub(crate) fn sync_passive_feedback_banner(&mut self, status: &EngineStatus) {
        if let EngineState::Error(ref msg) = status.state {
            let lower = msg.to_ascii_lowercase();
            let (category, error_code, subsystem, trigger_source) = if lower.contains("nvenc")
                || lower.contains("encod")
                || lower.contains("amf")
                || lower.contains("mft")
            {
                (
                    FeedbackCategory::Encoder,
                    "ENCODER_INIT_FAILED",
                    (!status.runtime_telemetry.backend.encoder_backend.is_empty())
                        .then(|| status.runtime_telemetry.backend.encoder_backend.clone())
                        .or_else(|| Some("encoder".into())),
                    FeedbackTriggerSource::EncoderErrorBanner,
                )
            } else {
                (
                    FeedbackCategory::Capture,
                    "ENGINE_CAPTURE_ERROR",
                    Some("capture".into()),
                    FeedbackTriggerSource::EncoderErrorBanner,
                )
            };
            let trimmed: String = msg.trim().chars().take(180).collect();
            self.offer_passive_feedback_banner(
                format!("engine_err:{error_code}:{trimmed}"),
                "Recording pipeline reported an error",
                trimmed.clone(),
                false,
                FeedbackDraftContext {
                    kind: FeedbackKind::Bug,
                    category,
                    trigger_source,
                    error_code: Some(error_code.to_string()),
                    subsystem,
                    banner_headline: Some(format!("Detected engine error: {trimmed}")),
                    actual_hint: Some(format!("Wisp hit an error while recording: {trimmed}")),
                },
            );
        }
    }

    /// Render the passive, dismissible error/crash prompt banner above workspace content.
    pub(crate) fn render_passive_feedback_banner(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
    ) {
        let Some(banner) = self.passive_feedback_banner.clone() else {
            return;
        };

        let mut open_report = false;
        let mut dismiss = false;

        Frame::NONE
            .fill(Color32::from_rgb(0x14, 0x15, 0x33))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x5C, 0x62, 0xE6)))
            .corner_radius(CornerRadius::same(2))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    icon_widget(
                        ui,
                        WispIcon::AlertTriangle,
                        16.0,
                        Color32::from_rgb(0x81, 0x8C, 0xF8),
                    );
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new(&banner.title)
                                .font(FontId::proportional(12.5))
                                .strong()
                                .color(TEXT_WHITE),
                        );
                        ui.label(
                            RichText::new(&banner.detail)
                                .font(FontId::monospace(10.0))
                                .color(TEXT_SECONDARY),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if icon_sharp_button(
                            ui,
                            WispIcon::Close,
                            "Dismiss",
                            false,
                            vec2(76.0, 26.0),
                        )
                        .clicked()
                        {
                            dismiss = true;
                        }
                        if icon_white_primary_button(
                            ui,
                            WispIcon::Flag,
                            "Report this issue",
                            vec2(138.0, 26.0),
                        )
                        .clicked()
                        {
                            open_report = true;
                        }
                    });
                });
            });
        ui.add_space(10.0);

        if open_report {
            self.open_feedback_modal(ctx, banner.context);
        }
        if dismiss {
            self.dismissed_feedback_banners.insert(banner.key);
            if banner.is_crash_log {
                (self.callbacks.on_dismiss_crash_prompt)();
            }
            self.passive_feedback_banner = None;
        }
    }

    /// Poll background preview & submit single-flight workers for the feedback dialog.
    pub(crate) fn poll_feedback_jobs(&mut self, ctx: &egui::Context) {
        let mut submitted_ref: Option<String> = None;
        let mut need_refresh = false;

        if let Some(ref mut modal) = self.feedback_modal {
            if let Some(preview_res) = modal.preview_job.poll() {
                if let Ok(preview) = preview_res {
                    modal.preview = Some(preview);
                }
                ctx.request_repaint();
            }

            if let Some(job_res) = modal.submit_job.poll() {
                match job_res {
                    Ok(Ok(resp)) => {
                        modal.submit_error = None;
                        submitted_ref = Some(resp.reference_code.clone());
                        modal.submitted = Some(resp);
                    }
                    Ok(Err(err)) => {
                        modal.submit_error = Some(err);
                    }
                    Err(()) => {
                        modal.submit_error = Some(
                            "Bug report submission worker exited unexpectedly. Please retry."
                                .to_string(),
                        );
                    }
                }
                ctx.request_repaint();
            }

            if modal.preview_dirty && !modal.preview_job.is_busy() {
                modal.preview_dirty = false;
                need_refresh = true;
            }
        }

        if let Some(reference_code) = submitted_ref {
            if let Some(ref banner) = self.passive_feedback_banner {
                if banner.is_crash_log {
                    (self.callbacks.on_dismiss_crash_prompt)();
                }
                self.dismissed_feedback_banners.insert(banner.key.clone());
                self.passive_feedback_banner = None;
            }
            self.show_info_toast(
                "Bug Report Sent",
                &format!("Reference {reference_code} received."),
            );
        }

        if need_refresh {
            self.trigger_feedback_preview_refresh(ctx);
        }
    }

    pub(crate) fn trigger_feedback_preview_refresh(&mut self, ctx: &egui::Context) {
        let Some(ref mut modal) = self.feedback_modal else {
            return;
        };
        let draft = modal.draft.clone();
        let cb = Arc::clone(&self.callbacks.on_build_feedback_preview);
        let ctx_wake = ctx.clone();
        let _ = modal.preview_job.trigger(
            "feedback-preview",
            move || cb(draft),
            move || ctx_wake.request_repaint(),
        );
    }

    fn trigger_feedback_submit(&mut self, ctx: &egui::Context) {
        let Some(ref mut modal) = self.feedback_modal else {
            return;
        };
        if let Err(validation_err) = validate_feedback_draft(&modal.draft) {
            modal.submit_error = Some(validation_err);
            return;
        }
        modal.submit_error = None;
        let draft = modal.draft.clone();
        let cb = Arc::clone(&self.callbacks.on_submit_feedback);
        let ctx_wake = ctx.clone();
        if let Err(err) = modal.submit_job.trigger(
            "feedback-submit",
            move || cb(draft),
            move || ctx_wake.request_repaint(),
        ) {
            modal.submit_error = Some(err);
        }
    }

    /// Render the two-column Obsidian Grid In-App Bug Report & Feedback modal.
    pub(crate) fn render_feedback_modal(&mut self, ctx: &egui::Context) {
        if self.feedback_modal.is_none() {
            return;
        }

        let sr = ctx.screen_rect();
        let mut close_modal = false;
        let mut want_refresh_preview = false;
        let mut want_submit = false;
        let mut copy_text_req: Option<(String, &'static str, &'static str)> = None;

        // Dimmed backdrop strictly below modal (`Order::Middle`).
        egui::Area::new(egui::Id::new("wisp_feedback_modal_scrim"))
            .order(egui::Order::Middle)
            .movable(false)
            .fixed_pos(sr.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(sr.size(), Sense::click());
                ui.painter()
                    .rect_filled(sr, CornerRadius::ZERO, Color32::from_black_alpha(165));
                if resp.clicked() {
                    close_modal = true;
                }
            });

        let modal_w = (sr.width() - 48.0).clamp(640.0, 960.0);
        let modal_h = (sr.height() - 44.0).clamp(480.0, 690.0);
        let modal_pos = pos2(sr.center().x - modal_w * 0.5, sr.center().y - modal_h * 0.5);

        egui::Area::new(egui::Id::new("wisp_feedback_modal_panel"))
            .order(egui::Order::Foreground)
            .movable(false)
            .fixed_pos(modal_pos)
            .show(ctx, |ui| {
                let Some(ref mut modal) = self.feedback_modal else {
                    return;
                };

                Frame::NONE
                    .fill(Color32::from_rgb(0x07, 0x07, 0x0A))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x25, 0x26, 0x32)))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::ZERO)
                    .show(ui, |ui| {
                        ui.set_width(modal_w);
                        ui.set_height(modal_h);

                        // ── Top Title Strip ──────────────────────────────────────────────
                        Frame::NONE
                            .fill(Color32::from_rgb(0x0C, 0x0C, 0x10))
                            .inner_margin(Margin::symmetric(16, 12))
                            .show(ui, |ui| {
                                ui.set_width(modal_w);
                                ui.horizontal(|ui| {
                                    icon_widget(
                                        ui,
                                        WispIcon::Flag,
                                        15.0,
                                        Color32::from_rgb(0x7C, 0x7F, 0xFF),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("Report bug or send feedback")
                                            .font(FontId::proportional(14.5))
                                            .strong()
                                            .color(TEXT_WHITE),
                                    );
                                    ui.add_space(8.0);
                                    Frame::NONE
                                        .fill(Color32::from_rgb(0x14, 0x15, 0x33))
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            Color32::from_rgb(0x5C, 0x62, 0xE6),
                                        ))
                                        .corner_radius(CornerRadius::same(2))
                                        .inner_margin(Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                icon_widget(
                                                    ui,
                                                    WispIcon::ShieldCheck,
                                                    11.0,
                                                    Color32::from_rgb(0x7C, 0x7F, 0xFF),
                                                );
                                                ui.label(
                                                    RichText::new(FEEDBACK_REDACTION_MARKER)
                                                        .font(FontId::monospace(9.5))
                                                        .color(Color32::from_rgb(0xC7, 0xCA, 0xFF)),
                                                );
                                            });
                                        });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if icon_only_button(
                                            ui,
                                            WispIcon::Close,
                                            13.0,
                                            TEXT_SECONDARY,
                                            false,
                                            vec2(26.0, 26.0),
                                        )
                                        .clicked()
                                        {
                                            close_modal = true;
                                        }
                                    });
                                });
                            });

                        // Crisp 1px divider
                        let div_y = ui.cursor().top();
                        ui.painter().line_segment(
                            [pos2(modal_pos.x, div_y), pos2(modal_pos.x + modal_w, div_y)],
                            Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                        );

                        // ── Confirmation View after Successful Submission ────────────────
                        if let Some(ref done) = modal.submitted.clone() {
                            Frame::NONE
                                .inner_margin(Margin::symmetric(24, 24))
                                .show(ui, |ui| {
                                    ui.set_width(modal_w - 48.0);
                                    ui.set_height(modal_h - 60.0);

                                    Frame::NONE
                                        .fill(Color32::from_rgb(0x14, 0x15, 0x33))
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            Color32::from_rgb(0x5C, 0x62, 0xE6),
                                        ))
                                        .corner_radius(CornerRadius::same(2))
                                        .inner_margin(Margin::symmetric(18, 16))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                icon_widget(
                                                    ui,
                                                    WispIcon::Check,
                                                    18.0,
                                                    EMERALD,
                                                );
                                                ui.add_space(6.0);
                                                ui.label(
                                                    RichText::new("Bug report received")
                                                        .font(FontId::proportional(16.0))
                                                        .strong()
                                                        .color(TEXT_WHITE),
                                                );
                                            });
                                            ui.add_space(8.0);
                                            ui.label(
                                                RichText::new(
                                                    "Your scrubbed snapshot has been logged for triage. No background traffic was enabled.",
                                                )
                                                .font(FontId::proportional(12.0))
                                                .color(TEXT_SECONDARY),
                                            );
                                            ui.add_space(14.0);

                                            // KPI hairline strip (Reference, Fingerprint, Logs)
                                            egui::Grid::new("feedback_confirm_kpi_grid")
                                                .num_columns(3)
                                                .spacing(vec2(10.0, 6.0))
                                                .show(ui, |ui| {
                                                    render_kpi_cell(
                                                        ui,
                                                        "Reference",
                                                        &done.reference_code,
                                                        WispIcon::Flag,
                                                    );
                                                    render_kpi_cell(
                                                        ui,
                                                        "Fingerprint",
                                                        &done.error_fingerprint,
                                                        WispIcon::Fingerprint,
                                                    );
                                                    let logs_status = if done.log_bundle_stored {
                                                        "Attached (30d TTL)"
                                                    } else if modal.draft.attach_logs_and_config {
                                                        "Not stored (server storage off)"
                                                    } else {
                                                        "Not attached"
                                                    };
                                                    render_kpi_cell(
                                                        ui,
                                                        "Scrubbed logs",
                                                        logs_status,
                                                        WispIcon::Paperclip,
                                                    );
                                                    ui.end_row();
                                                });

                                            ui.add_space(12.0);
                                            ui.label(
                                                RichText::new(format!(
                                                    "Cluster key: {}",
                                                    done.cluster_key
                                                ))
                                                .font(FontId::monospace(10.5))
                                                .color(Color32::from_rgb(0xC7, 0xCA, 0xFF)),
                                            );
                                            ui.add_space(16.0);
                                            ui.horizontal(|ui| {
                                                if icon_sharp_button(
                                                    ui,
                                                    WispIcon::Copy,
                                                    "Copy reference",
                                                    false,
                                                    vec2(126.0, 30.0),
                                                )
                                                .clicked()
                                                {
                                                    copy_text_req = Some((
                                                        done.reference_code.clone(),
                                                        "Reference Copied",
                                                        "Copied bug report reference code.",
                                                    ));
                                                }
                                                if icon_white_primary_button(
                                                    ui,
                                                    WispIcon::Check,
                                                    "Done",
                                                    vec2(96.0, 30.0),
                                                )
                                                .clicked()
                                                {
                                                    close_modal = true;
                                                }
                                            });
                                        });
                                });
                            return;
                        }

                        // ── Two-Column Main Body (Form Left + Privacy/JSON Inspector Right) ──
                        let footer_h = 54.0;
                        let body_h = (modal_h - 46.0 - footer_h).max(260.0);
                        let left_w = (modal_w * 0.52).floor();
                        let right_w = modal_w - left_w;

                        ui.allocate_ui_with_layout(
                            vec2(modal_w, body_h),
                            Layout::left_to_right(Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                                // LEFT COLUMN: Structured compact form
                                ui.allocate_ui_with_layout(
                                    vec2(left_w, body_h),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt("feedback_form_scroll")
                                            .max_height(body_h)
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                Frame::NONE
                                                    .inner_margin(Margin::symmetric(16, 14))
                                                    .show(ui, |ui| {
                                                        ui.set_width(left_w - 32.0);
                                                        let mut changed = false;

                                                        // Optional prefill context callout
                                                        if let Some(ref headline) = modal.banner_headline {
                                                            Frame::NONE
                                                                .fill(Color32::from_rgb(0x14, 0x15, 0x33))
                                                                .stroke(Stroke::new(
                                                                    1.0_f32,
                                                                    Color32::from_rgb(0x5C, 0x62, 0xE6),
                                                                ))
                                                                .corner_radius(CornerRadius::same(2))
                                                                .inner_margin(Margin::symmetric(10, 8))
                                                                .show(ui, |ui| {
                                                                    ui.set_width(ui.available_width());
                                                                    ui.horizontal(|ui| {
                                                                        icon_widget(
                                                                            ui,
                                                                            WispIcon::AlertTriangle,
                                                                            13.0,
                                                                            Color32::from_rgb(0x7C, 0x7F, 0xFF),
                                                                        );
                                                                        ui.label(
                                                                            RichText::new(headline)
                                                                                .font(FontId::proportional(11.0))
                                                                                .color(TEXT_WHITE),
                                                                        );
                                                                    });
                                                                });
                                                            ui.add_space(10.0);
                                                        }

                                                        // Kind selector (2 rows of 3 sharp tiles with RuneIcons)
                                                        field_label(ui, "Report kind");
                                                        ui.add_space(4.0);
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                                            for kind in FeedbackKind::ALL {
                                                                let active = modal.draft.kind == kind;
                                                                if icon_sharp_button(
                                                                    ui,
                                                                    kind_icon(kind),
                                                                    kind.label(),
                                                                    active,
                                                                    vec2(92.0, 26.0),
                                                                )
                                                                .clicked()
                                                                    && !active
                                                                {
                                                                    modal.draft.kind = kind;
                                                                    changed = true;
                                                                }
                                                            }
                                                        });

                                                        ui.add_space(12.0);

                                                        // Category selector (sharp tiles with RuneIcons)
                                                        field_label(ui, "Subsystem category");
                                                        ui.add_space(4.0);
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                                                            for cat in FeedbackCategory::ALL {
                                                                let active = modal.draft.category == cat;
                                                                if icon_sharp_button(
                                                                    ui,
                                                                    category_icon(cat),
                                                                    cat.label(),
                                                                    active,
                                                                    vec2(104.0, 26.0),
                                                                )
                                                                .clicked()
                                                                    && !active
                                                                {
                                                                    modal.draft.category = cat;
                                                                    changed = true;
                                                                }
                                                            }
                                                        });

                                                        ui.add_space(12.0);

                                                        // Actual ("What happened")
                                                        ui.horizontal(|ui| {
                                                            field_label(ui, "What happened");
                                                            ui.with_layout(
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    let count = modal.draft.actual.trim().chars().count();
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "{count}/{FEEDBACK_ACTUAL_MAX_CHARS}"
                                                                        ))
                                                                        .font(FontId::monospace(9.5))
                                                                        .color(if count < FEEDBACK_ACTUAL_MIN_CHARS {
                                                                            AMBER
                                                                        } else {
                                                                            TEXT_LABEL
                                                                        }),
                                                                    );
                                                                },
                                                            );
                                                        });
                                                        ui.add_space(4.0);
                                                        let actual_resp = ui.add(
                                                            egui::TextEdit::multiline(&mut modal.draft.actual)
                                                                .desired_rows(4)
                                                                .desired_width(ui.available_width())
                                                                .char_limit(FEEDBACK_ACTUAL_MAX_CHARS)
                                                                .hint_text(
                                                                    "Steps, game/window state, or error message you saw...",
                                                                ),
                                                        );
                                                        if actual_resp.changed() {
                                                            changed = true;
                                                        }

                                                        ui.add_space(10.0);

                                                        // Expected ("What should happen")
                                                        ui.horizontal(|ui| {
                                                            field_label(ui, "What should happen");
                                                            ui.with_layout(
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    let count = modal.draft.expected.trim().chars().count();
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "{count}/{FEEDBACK_EXPECTED_MAX_CHARS}"
                                                                        ))
                                                                        .font(FontId::monospace(9.5))
                                                                        .color(TEXT_LABEL),
                                                                    );
                                                                },
                                                            );
                                                        });
                                                        ui.add_space(4.0);
                                                        let expected_resp = ui.add(
                                                            egui::TextEdit::multiline(&mut modal.draft.expected)
                                                                .desired_rows(2)
                                                                .desired_width(ui.available_width())
                                                                .char_limit(FEEDBACK_EXPECTED_MAX_CHARS)
                                                                .hint_text(
                                                                    "Expected recording, audio, or clip behavior...",
                                                                ),
                                                        );
                                                        if expected_resp.changed() {
                                                            changed = true;
                                                        }

                                                        ui.add_space(10.0);

                                                        // Optional workaround
                                                        field_label(ui, "Workaround (optional)");
                                                        ui.add_space(4.0);
                                                        let wa_resp = ui.add(
                                                            egui::TextEdit::singleline(&mut modal.draft.workaround)
                                                                .desired_width(ui.available_width())
                                                                .char_limit(FEEDBACK_WORKAROUND_MAX_CHARS)
                                                                .hint_text(
                                                                    "e.g. switching to H.264 or restarting capture",
                                                                ),
                                                        );
                                                        if wa_resp.changed() {
                                                            changed = true;
                                                        }

                                                        ui.add_space(10.0);

                                                        // Optional contact
                                                        field_label(ui, "Contact (optional)");
                                                        ui.add_space(4.0);
                                                        let contact_resp = ui.add(
                                                            egui::TextEdit::singleline(&mut modal.draft.contact)
                                                                .desired_width(ui.available_width())
                                                                .char_limit(FEEDBACK_CONTACT_MAX_CHARS)
                                                                .hint_text(
                                                                    "Discord handle or email if we may follow up",
                                                                ),
                                                        );
                                                        if contact_resp.changed() {
                                                            changed = true;
                                                        }

                                                        if changed {
                                                            modal.preview_dirty = true;
                                                            modal.submit_error = None;
                                                        }
                                                    });
                                            });
                                    },
                                );

                                // Vertical 1px hairline seam between left form and right inspector rail
                                let seam_x = modal_pos.x + left_w;
                                ui.painter().line_segment(
                                    [
                                        pos2(seam_x, div_y),
                                        pos2(seam_x, div_y + body_h),
                                    ],
                                    Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                                );

                                // RIGHT RAIL: Two-Tier Privacy Consent & Live Scrubbed Payload Inspector
                                ui.allocate_ui_with_layout(
                                    vec2(right_w, body_h),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        Frame::NONE
                                            .fill(Color32::from_rgb(0x0A, 0x0A, 0x0E))
                                            .inner_margin(Margin::symmetric(14, 14))
                                            .show(ui, |ui| {
                                                ui.set_width(right_w - 28.0);
                                                ui.set_height(body_h - 28.0);

                                                // Tier 1 Card (always-included scrubbed <= 64 KiB snapshot)
                                                Frame::NONE
                                                    .fill(Color32::from_rgb(0x14, 0x15, 0x33))
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        Color32::from_rgb(0x5C, 0x62, 0xE6),
                                                    ))
                                                    .corner_radius(CornerRadius::same(2))
                                                    .inner_margin(Margin::symmetric(10, 9))
                                                    .show(ui, |ui| {
                                                        ui.set_width(ui.available_width());
                                                        ui.horizontal(|ui| {
                                                            icon_widget(
                                                                ui,
                                                                WispIcon::ShieldCheck,
                                                                14.0,
                                                                Color32::from_rgb(0x7C, 0x7F, 0xFF),
                                                            );
                                                            ui.label(
                                                                RichText::new("Tier 1: System and error snapshot")
                                                                    .font(FontId::proportional(12.0))
                                                                    .strong()
                                                                    .color(TEXT_WHITE),
                                                            );
                                                            ui.with_layout(
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    let size_txt = modal
                                                                        .preview
                                                                        .as_ref()
                                                                        .map(|p| format_bytes_compact(p.snapshot_bytes))
                                                                        .unwrap_or_else(|| "...".into());
                                                                    ui.label(
                                                                        RichText::new(size_txt)
                                                                            .font(FontId::monospace(10.0))
                                                                            .color(Color32::from_rgb(0xC7, 0xCA, 0xFF)),
                                                                    );
                                                                },
                                                            );
                                                        });
                                                        ui.add_space(4.0);
                                                        ui.label(
                                                            RichText::new(
                                                                "App version, Windows build, GPU/driver, codecs, and error fingerprint (<= 64 KiB). Zero clips, zero usernames, zero device serials, install ID omitted by default.",
                                                            )
                                                            .font(FontId::proportional(10.5))
                                                            .color(TEXT_SECONDARY),
                                                        );
                                                    });

                                                ui.add_space(8.0);

                                                // Tier 2 Opt-In Toggle Matrix (sharp hairline container)
                                                Frame::NONE
                                                    .fill(Color32::from_rgb(0x0C, 0x0C, 0x10))
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        Color32::from_rgb(0x1E, 0x1F, 0x28),
                                                    ))
                                                    .corner_radius(CornerRadius::same(2))
                                                    .inner_margin(Margin::symmetric(10, 8))
                                                    .show(ui, |ui| {
                                                        ui.set_width(ui.available_width());

                                                        // Row 1: Opt-in scrubbed logs + redacted config.toml
                                                        let row_w = ui.available_width();
                                                        let toggle_col_w = 42.0;
                                                        let text_col_w = (row_w - 13.0 - 8.0 - toggle_col_w).max(120.0);
                                                        ui.horizontal(|ui| {
                                                            icon_widget(
                                                                ui,
                                                                WispIcon::Paperclip,
                                                                13.0,
                                                                if modal.draft.attach_logs_and_config {
                                                                    Color32::from_rgb(0x7C, 0x7F, 0xFF)
                                                                } else {
                                                                    TEXT_LABEL
                                                                },
                                                            );
                                                            ui.allocate_ui_with_layout(
                                                                vec2(text_col_w, 0.0),
                                                                Layout::top_down(Align::Min),
                                                                |ui| {
                                                                    ui.set_max_width(text_col_w);
                                                                    ui.spacing_mut().item_spacing.y = 1.0;
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(
                                                                                "Attach scrubbed logs and redacted config",
                                                                            )
                                                                            .font(FontId::proportional(11.5))
                                                                            .strong()
                                                                            .color(TEXT_WHITE),
                                                                        )
                                                                        .wrap(),
                                                                    );
                                                                    let detail = if modal.draft.attach_logs_and_config {
                                                                        let sz = modal
                                                                            .preview
                                                                            .as_ref()
                                                                            .map(|p| format_bytes_compact(p.attachment_bytes))
                                                                            .unwrap_or_else(|| "scanning...".into());
                                                                        format!(
                                                                            "Redacted log tail + config.toml ({sz}, 30d TTL)"
                                                                        )
                                                                    } else {
                                                                        "Opt-in only. Off by default.".to_string()
                                                                    };
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(detail)
                                                                                .font(FontId::monospace(9.5))
                                                                                .color(TEXT_LABEL),
                                                                        )
                                                                        .wrap(),
                                                                    );
                                                                },
                                                            );
                                                            ui.with_layout(
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    if sharp_indigo_toggle(
                                                                        ui,
                                                                        &mut modal.draft.attach_logs_and_config,
                                                                    )
                                                                    .changed()
                                                                    {
                                                                        modal.preview_dirty = true;
                                                                    }
                                                                },
                                                            );
                                                        });

                                                        ui.add_space(7.0);

                                                        // Row 2: Optional anonymized install hash
                                                        ui.horizontal(|ui| {
                                                            icon_widget(
                                                                ui,
                                                                WispIcon::Fingerprint,
                                                                13.0,
                                                                if modal.draft.include_install_hash {
                                                                    Color32::from_rgb(0x7C, 0x7F, 0xFF)
                                                                } else {
                                                                    TEXT_LABEL
                                                                },
                                                            );
                                                            ui.label(
                                                                RichText::new("Include anonymized install hash")
                                                                    .font(FontId::proportional(11.0))
                                                                    .color(TEXT_SECONDARY),
                                                            );
                                                            ui.with_layout(
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    if sharp_indigo_toggle(
                                                                        ui,
                                                                        &mut modal.draft.include_install_hash,
                                                                    )
                                                                    .changed()
                                                                    {
                                                                        modal.preview_dirty = true;
                                                                    }
                                                                },
                                                            );
                                                        });
                                                    });

                                                ui.add_space(8.0);

                                                // Live Payload Inspector Header
                                                ui.horizontal(|ui| {
                                                    icon_widget(
                                                        ui,
                                                        WispIcon::Braces,
                                                        13.0,
                                                        Color32::from_rgb(0x7C, 0x7F, 0xFF),
                                                    );
                                                    ui.label(
                                                        RichText::new("Exact scrubbed payload preview")
                                                            .font(FontId::proportional(11.5))
                                                            .strong()
                                                            .color(TEXT_WHITE),
                                                    );
                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x = 5.0;
                                                            if icon_sharp_button(
                                                                ui,
                                                                WispIcon::Refresh,
                                                                "Refresh",
                                                                false,
                                                                vec2(68.0, 22.0),
                                                            )
                                                            .clicked()
                                                            {
                                                                want_refresh_preview = true;
                                                            }
                                                            if let Some(ref preview) = modal.preview
                                                                && icon_sharp_button(
                                                                    ui,
                                                                    WispIcon::Copy,
                                                                    "Copy JSON",
                                                                    false,
                                                                    vec2(82.0, 22.0),
                                                                )
                                                                .clicked()
                                                            {
                                                                copy_text_req = Some((
                                                                    preview.payload_json.clone(),
                                                                    "Payload Copied",
                                                                    "Copied scrubbed JSON preview to clipboard.",
                                                                ));
                                                            }
                                                        },
                                                    );
                                                });

                                                if let Some(ref preview) = modal.preview {
                                                    ui.add_space(3.0);
                                                    ui.horizontal(|ui| {
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "Cluster: {}",
                                                                preview.cluster_key_preview
                                                            ))
                                                            .font(FontId::monospace(9.5))
                                                            .color(TEXT_LABEL),
                                                        );
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                ui.label(
                                                                    RichText::new(format!(
                                                                        "Total {}",
                                                                        format_bytes_compact(preview.total_bytes)
                                                                    ))
                                                                    .font(FontId::monospace(9.5))
                                                                    .color(TEXT_SECONDARY),
                                                                );
                                                            },
                                                        );
                                                    });
                                                }

                                                ui.add_space(5.0);

                                                // Scrollable exact JSON payload viewer
                                                let json_height = ui.available_height().max(110.0);
                                                Frame::NONE
                                                    .fill(Color32::from_rgb(0x06, 0x06, 0x09))
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        Color32::from_rgb(0x1E, 0x1F, 0x28),
                                                    ))
                                                    .corner_radius(CornerRadius::same(2))
                                                    .inner_margin(Margin::symmetric(8, 6))
                                                    .show(ui, |ui| {
                                                        ui.set_width(ui.available_width());
                                                        ui.set_height(json_height - 14.0);
                                                        egui::ScrollArea::both()
                                                            .id_salt("feedback_json_preview_scroll")
                                                            .auto_shrink([false, false])
                                                            .show(ui, |ui| {
                                                                let text = modal
                                                                    .preview
                                                                    .as_ref()
                                                                    .map(|p| p.payload_json.as_str())
                                                                    .unwrap_or("Building scrubbed snapshot...");
                                                                let mut preview_copy = text;
                                                                ui.add(
                                                                    egui::TextEdit::multiline(&mut preview_copy)
                                                                        .font(FontId::monospace(9.5))
                                                                        .text_color(TEXT_SECONDARY)
                                                                        .frame(false)
                                                                        .desired_width(f32::INFINITY),
                                                                );
                                                            });
                                                    });
                                            });
                                    },
                                );
                            },
                        );

                        // ── Footer Strip ─────────────────────────────────────────────────
                        let foot_y = div_y + body_h;
                        ui.painter().line_segment(
                            [pos2(modal_pos.x, foot_y), pos2(modal_pos.x + modal_w, foot_y)],
                            Stroke::new(1.0_f32, Color32::from_rgb(0x1E, 0x1F, 0x28)),
                        );

                        Frame::NONE
                            .fill(Color32::from_rgb(0x0C, 0x0C, 0x10))
                            .inner_margin(Margin::symmetric(16, 10))
                            .show(ui, |ui| {
                                ui.set_width(modal_w);
                                ui.set_height(footer_h - 20.0);
                                ui.horizontal(|ui| {
                                    if let Some(ref err) = modal.submit_error {
                                        icon_widget(ui, WispIcon::CircleX, 13.0, RED);
                                        ui.label(
                                            RichText::new(err)
                                                .font(FontId::proportional(11.0))
                                                .color(CRIMSON),
                                        );
                                    } else {
                                        icon_widget(ui, WispIcon::Eye, 13.0, TEXT_LABEL);
                                        ui.label(
                                            RichText::new(
                                                "Sent once to api.wispreplay.com/v1/feedback. Works signed-out.",
                                            )
                                            .font(FontId::proportional(11.0))
                                            .color(TEXT_LABEL),
                                        );
                                    }

                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let busy = modal.submit_job.is_busy();
                                        let can_send = !busy
                                            && modal.draft.actual.trim().chars().count()
                                                >= FEEDBACK_ACTUAL_MIN_CHARS;
                                        ui.add_enabled_ui(can_send, |ui| {
                                            let lbl = if busy {
                                                "Sending..."
                                            } else {
                                                "Send bug report"
                                            };
                                            if icon_white_primary_button(
                                                ui,
                                                WispIcon::Send,
                                                lbl,
                                                vec2(138.0, 30.0),
                                            )
                                            .clicked()
                                            {
                                                want_submit = true;
                                            }
                                        });
                                        if icon_sharp_button(
                                            ui,
                                            WispIcon::Close,
                                            "Cancel",
                                            false,
                                            vec2(80.0, 30.0),
                                        )
                                        .clicked()
                                        {
                                            close_modal = true;
                                        }
                                    });
                                });
                            });
                    });
            });

        if let Some((text, title, subtitle)) = copy_text_req {
            ctx.copy_text(text);
            self.show_info_toast(title, subtitle);
        }
        if want_refresh_preview {
            self.trigger_feedback_preview_refresh(ctx);
        }
        if want_submit {
            self.trigger_feedback_submit(ctx);
        }
        if close_modal {
            self.feedback_modal = None;
        }
    }
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(FontId::proportional(11.5))
            .strong()
            .color(TEXT_SECONDARY),
    );
}

fn render_kpi_cell(ui: &mut egui::Ui, label: &str, value: &str, icon: WispIcon) {
    Frame::NONE
        .fill(Color32::from_rgb(0x0A, 0x0A, 0x0E))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x25, 0x26, 0x32)))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(172.0);
            ui.horizontal(|ui| {
                icon_widget(ui, icon, 11.5, Color32::from_rgb(0x7C, 0x7F, 0xFF));
                ui.label(
                    RichText::new(label)
                        .font(FontId::proportional(10.5))
                        .color(TEXT_LABEL),
                );
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(value)
                    .font(FontId::monospace(12.5))
                    .strong()
                    .color(TEXT_WHITE),
            );
        });
}
