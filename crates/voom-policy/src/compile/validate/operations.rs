use std::collections::{BTreeMap, BTreeSet};

use crate::compile::compiled::{TrackFilter, is_canonical_language_code};
use crate::compile::goal;
use crate::compile::track_filter::parse_track_filter;
use crate::syntax::ast::{ENCODER_OPTIONS, QUALITY_TARGET};
use crate::text::{
    is_single_value, list_values, quoted_value, rule_header, statement_text, text_after_list,
    text_after_quoted_value, words,
};
use crate::{DiagnosticCode, ExprAst, SourceSpan, StatementAst};

use super::{TagEffects, Validator};

/// An inline quality setting is a scalar token, so it counts only when it parses as a
/// `u8` inside the encoder's declared range.
fn inline_quality_in_range(value: Option<&str>, min: u8, max: u8) -> bool {
    value
        .and_then(|value| value.parse::<u8>().ok())
        .is_some_and(|value| value >= min && value <= max)
}

/// What a goal does not allow beside it, before it is written out as ordinary settings.
fn check_goal(
    goal: &ExprAst,
    codec: &str,
    by_key: &BTreeMap<&str, &ExprAst>,
) -> Result<(), String> {
    let (ExprAst::Identifier(name) | ExprAst::String(name)) = goal else {
        return Err("goal must be archive, balanced or compact".to_owned());
    };
    voom_core::QualityGoal::parse(&name.value)?;
    if codec != "hevc" {
        return Err(format!(
            "a goal works only with `transcode video to hevc`; for {codec} state a quality_target"
        ));
    }
    if let Some(key) = ["crf", "cq", "qp", "bitrate_kbps"]
        .into_iter()
        .find(|key| by_key.contains_key(key))
    {
        return Err(format!("state either `{key}` or `goal`, not both"));
    }
    if !by_key.contains_key("encoder")
        && let Some(key) = [
            "preset",
            "tune",
            "decode",
            "maxrate_kbps",
            "bufsize_kbps",
            ENCODER_OPTIONS,
        ]
        .into_iter()
        .find(|key| by_key.contains_key(key))
    {
        return Err(format!(
            "`{key}` depends on the encoder; state `encoder` too"
        ));
    }
    Ok(())
}

impl Validator<'_> {
    pub(super) fn validate_nested_operation(
        &mut self,
        statement: &StatementAst,
        tag_effects: &mut TagEffects,
    ) {
        match statement.keyword().value.as_str() {
            "container" => {
                let text = statement_text(statement);
                self.validate_container(statement, text.as_ref());
            }
            "keep" | "remove" => {
                let text = statement_text(statement);
                self.validate_track_operation(statement, text.as_ref());
            }
            "order" => {
                let text = statement_text(statement);
                self.validate_order(statement, text.as_ref());
            }
            "defaults" => {
                let text = statement_text(statement);
                self.validate_defaults(statement, text.as_ref());
            }
            "actions" | "clear_tags" | "set_tag" | "delete_tag" => {
                let text = statement_text(statement);
                match statement.keyword().value.as_str() {
                    "actions" => self.validate_actions(statement, text.as_ref()),
                    "set_tag" => {
                        if let Some(key) = self.validate_set_tag(statement, text.as_ref()) {
                            tag_effects.saw_set_tag = true;
                            tag_effects.set_tags.insert(key);
                        }
                    }
                    "delete_tag" => {
                        if let Some(key) = self.validate_delete_tag(statement, text.as_ref()) {
                            tag_effects.delete_tags.insert(key);
                        }
                    }
                    _ => {
                        self.validate_clear_tags(statement, text.as_ref());
                        self.record_clear_tags(tag_effects, statement.span());
                    }
                }
            }
            "when" => {
                let text = statement_text(statement);
                self.validate_condition(statement, text.as_ref(), tag_effects);
            }
            "transcode" => self.validate_transcode_statement(statement),
            "extract" => self.validate_extract_statement(statement),
            "verify" => self.validate_verify_statement(statement),
            "synthesize" => self.validate_synthesize_statement(statement),
            "ensure" | "place" => self.validate_audio_compatibility_statement(statement),
            "score" => self.error(
                DiagnosticCode::ScoreVideoNeedsOwnPhase,
                statement.span(),
                "`score video` cannot be inside another statement; put it in a phase of its own, \
                 which can have `skip when`",
            ),
            _ => self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "unknown nested operation",
            ),
        }
    }

    pub(super) fn validate_audio_compatibility_statement(&mut self, statement: &StatementAst) {
        let text = statement_text(statement);
        let tokens = words(text.as_ref());
        if !matches!(
            tokens.as_slice(),
            ["ensure" | "place", "audio", "compatibility"]
        ) || !matches!(statement, StatementAst::Raw { .. })
        {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "compatibility operation must be exactly `ensure audio compatibility` or `place audio compatibility`",
            );
        }
    }

    pub(super) fn record_clear_tags(&mut self, tag_effects: &mut TagEffects, span: SourceSpan) {
        if tag_effects.saw_set_tag {
            self.error(
                DiagnosticCode::TagOrderingError,
                span,
                "clear_tags must precede set_tag in a phase",
            );
        }
    }

    pub(super) fn validate_container(&mut self, statement: &StatementAst, text: &str) {
        let tokens = words(text);
        if tokens.get(1).is_none_or(|container| *container != "mkv") {
            self.error(
                DiagnosticCode::UnsupportedContainer,
                statement.span(),
                "Sprint 4 only supports mkv containers",
            );
        }
        if tokens.len() > 2 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "container operation does not accept extra arguments",
            );
        }
    }

    pub(super) fn validate_track_operation(&mut self, statement: &StatementAst, text: &str) {
        let tokens = words(text);
        self.validate_track_target(statement.span(), tokens.get(1).copied().unwrap_or_default());
        self.validate_field_paths(statement, text);
        if text.contains(" where ") {
            if tokens.get(2).copied() != Some("where") {
                self.error(
                    DiagnosticCode::UnknownPhaseStatementOrOperation,
                    statement.span(),
                    "track filter must follow the track target",
                );
            }
        } else if tokens.len() > 2 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "track operation does not accept extra arguments without `where`",
            );
        }
        if let Some((_, filter)) = text.split_once(" where ") {
            self.validate_filter(statement, filter.trim());
        }
    }

    pub(super) fn validate_order(&mut self, statement: &StatementAst, text: &str) {
        if words(text).get(1).copied() != Some("tracks") {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "order operation must use `order tracks`",
            );
            return;
        }
        let has_where = text.contains(" where ");
        let list_text = text
            .split_once(" where ")
            .map_or(text, |(before, _)| before);
        let targets = list_values(list_text);
        if targets.is_empty() && !has_where {
            self.error(
                DiagnosticCode::InvalidTrackTarget,
                statement.span(),
                "order tracks requires at least one track target or a `where` filter",
            );
        }
        for target in targets {
            self.validate_track_target(statement.span(), target);
        }
        if text_after_list(list_text).is_some_and(|value| !value.is_empty()) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "order tracks does not accept extra arguments after the target list",
            );
        }
        if has_where {
            self.validate_where_filter(statement, text);
        }
    }

    pub(super) fn validate_defaults(&mut self, statement: &StatementAst, text: &str) {
        let tokens = words(text);
        self.validate_track_target(
            statement.span(),
            tokens
                .get(1)
                .map_or("", |value| value.trim_end_matches(':')),
        );
        if text.contains(" where ") {
            self.validate_where_filter(statement, text);
            return;
        }
        if tokens
            .get(2)
            .is_none_or(|strategy| !matches!(*strategy, "first" | "best" | "none" | "preserve"))
        {
            self.error(
                DiagnosticCode::InvalidDefaultStrategy,
                statement.span(),
                "default strategy must be first, best, none, or preserve",
            );
        }
        if tokens.len() > 3 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "defaults operation does not accept extra arguments",
            );
        }
    }

    /// Validate the `where <track-filter>` clause shared by the filter-addressed
    /// `defaults` and `order tracks` forms (ADR 0023). Rejects an unknown filter
    /// predicate and validates language codes from the parsed filter, so a
    /// preceding target-list bracket is never read as the language list.
    fn validate_where_filter(&mut self, statement: &StatementAst, text: &str) {
        let Some((_, filter)) = text.split_once(" where ") else {
            return;
        };
        self.validate_filter(statement, filter.trim());
    }

    pub(super) fn validate_actions(&mut self, statement: &StatementAst, text: &str) {
        let tokens = words(text);
        self.validate_track_target(statement.span(), tokens.get(1).copied().unwrap_or_default());
        if tokens.get(2).copied() != Some("clear") {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "track actions operation must use `clear`",
            );
        }
        if tokens.len() > 3 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "track actions operation does not accept extra arguments",
            );
        }
    }

    pub(super) fn validate_on_error(&mut self, statement: &StatementAst) {
        let span = statement.span();
        let is_published = self.source.get(span.start..span.end).is_some_and(|text| {
            let Some(text) = text.strip_prefix("on_error") else {
                return false;
            };
            let text = text.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
            let Some(text) = text.strip_prefix(':') else {
                return false;
            };
            matches!(
                text.trim_matches(|ch: char| ch.is_ascii_whitespace()),
                "abort" | "continue"
            )
        });
        if !is_published {
            self.error(
                DiagnosticCode::InvalidOnErrorValue,
                span,
                "on_error must use `on_error: abort` or `on_error: continue`",
            );
        }
    }

    pub(super) fn validate_set_tag(
        &mut self,
        statement: &StatementAst,
        text: &str,
    ) -> Option<String> {
        let Some(key) = quoted_value(text) else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "set_tag requires a quoted tag key",
            );
            return None;
        };
        if text_after_quoted_value(text).is_none_or(str::is_empty) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "set_tag requires a value",
            );
        } else if text_after_quoted_value(text).is_some_and(|value| !is_single_value(value)) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "set_tag accepts exactly one value",
            );
        }
        self.validate_field_paths(statement, text);
        Some(key)
    }

    pub(super) fn validate_delete_tag(
        &mut self,
        statement: &StatementAst,
        text: &str,
    ) -> Option<String> {
        let key = quoted_value(text);
        if key.is_none() {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "delete_tag requires a quoted tag key",
            );
        } else if text_after_quoted_value(text).is_some_and(|value| !value.is_empty()) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "delete_tag does not accept extra arguments",
            );
        }
        key
    }

    pub(super) fn validate_clear_tags(&mut self, statement: &StatementAst, text: &str) {
        if words(text).len() > 1 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "clear_tags does not accept extra arguments",
            );
        }
    }

    pub(super) fn validate_transcode_statement(&mut self, statement: &StatementAst) {
        match statement {
            StatementAst::Raw { text, .. } => {
                let text = text.clone();
                self.validate_transcode_header(statement, &text);
            }
            StatementAst::TranscodeInline {
                header, settings, ..
            } => {
                if header.contains("using profile") {
                    self.error(
                        DiagnosticCode::UnsupportedTranscodeShape,
                        statement.span(),
                        "`using profile` and an inline body are mutually exclusive",
                    );
                    return;
                }
                let tokens = words(header);
                let Some(codec) = self.transcode_target_codec(statement, &tokens) else {
                    return;
                };
                self.validate_inline_video_profile(statement, codec, settings);
            }
            StatementAst::Block { .. } | StatementAst::SynthesizeInline { .. } => self.error(
                DiagnosticCode::UnsupportedTranscodeShape,
                statement.span(),
                "transcode does not take a nested statement block",
            ),
        }
    }

    fn validate_transcode_header(&mut self, statement: &StatementAst, text: &str) {
        let tokens = words(text);
        if tokens.get(0..2) == Some(&["transcode", "video"]) {
            self.validate_transcode_video_header(statement, &tokens);
            return;
        }
        if tokens.get(0..4).is_some_and(|prefix| {
            matches!(
                prefix,
                [
                    "transcode",
                    "audio",
                    "to",
                    "aac" | "opus" | "eac3" | "ac3" | "flac" | "alac" | "pcm_s16le" | "pcm_s24le"
                ]
            )
        }) {
            self.validate_optional_track_filter(statement, text, 4);
            return;
        }
        self.error(
            DiagnosticCode::UnsupportedTranscodeShape,
            statement.span(),
            "unsupported transcode operation shape",
        );
    }

    fn validate_transcode_video_header(&mut self, statement: &StatementAst, tokens: &[&str]) {
        if self.transcode_target_codec(statement, tokens).is_none() {
            return;
        }
        match tokens.get(4..) {
            None | Some([]) => {}
            Some(["using", "profile", _name]) => {}
            Some(_) => self.error(
                DiagnosticCode::UnsupportedTranscodeShape,
                statement.span(),
                "unsupported transcode video header",
            ),
        }
    }

    fn transcode_target_codec(
        &mut self,
        statement: &StatementAst,
        tokens: &[&str],
    ) -> Option<&'static str> {
        let codec = tokens.get(3).copied();
        match codec {
            Some("h264") => Some("h264"),
            Some("hevc") => Some("hevc"),
            Some("av1") => Some("av1"),
            _ => {
                self.error(
                    DiagnosticCode::UnsupportedTranscodeShape,
                    statement.span(),
                    "transcode video target codec must be h264, hevc, or av1",
                );
                None
            }
        }
    }

    fn validate_inline_video_profile(
        &mut self,
        statement: &StatementAst,
        codec: &str,
        settings: &[crate::SettingAst],
    ) {
        let span = statement.span();
        if !self.validate_inline_setting_keys(span, settings) {
            return;
        }
        let by_key: BTreeMap<&str, &ExprAst> = settings
            .iter()
            .map(|setting| (setting.key.value.as_str(), &setting.value))
            .collect();
        if let Some(goal) = by_key.get(goal::GOAL) {
            if let Err(message) = check_goal(goal, codec, &by_key) {
                self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
                return;
            }
            // The same settings must work with each encoder that may be chosen.
            for encoder in [goal::SOFTWARE_ENCODER, goal::GPU_ENCODER] {
                let before = self.diagnostics.len();
                let expanded = goal::expand(settings, encoder);
                self.validate_expanded_video_profile(span, codec, &expanded);
                if self.diagnostics.len() > before || !goal::leaves_encoder_open(settings) {
                    return;
                }
            }
            return;
        }
        self.validate_expanded_video_profile(span, codec, settings);
    }

    fn validate_expanded_video_profile(
        &mut self,
        span: SourceSpan,
        codec: &str,
        settings: &[crate::SettingAst],
    ) {
        let by_key: BTreeMap<&str, &ExprAst> = settings
            .iter()
            .map(|setting| (setting.key.value.as_str(), &setting.value))
            .collect();

        let Some(encoder) = self.inline_required_str(span, &by_key, "encoder") else {
            return;
        };
        let Some(descriptor) = voom_core::encoder_descriptor(&encoder) else {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("unknown encoder `{encoder}`"),
            );
            return;
        };
        if descriptor.target_codec != codec {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "encoder `{encoder}` produces `{}`, not `{codec}`",
                    descriptor.target_codec
                ),
            );
        }
        self.validate_inline_crf_preset(span, descriptor, &by_key);
        self.validate_inline_optionals(span, descriptor, &by_key);
    }

    fn validate_inline_setting_keys(
        &mut self,
        span: SourceSpan,
        settings: &[crate::SettingAst],
    ) -> bool {
        const ALLOWED: &[&str] = &[
            "encoder",
            "crf",
            "cq",
            "qp",
            "bitrate_kbps",
            "preset",
            "tune",
            "codec_profile",
            "codec_level",
            "pixel_format",
            "max_width",
            "max_height",
            "output_container",
            "copy_compatible",
            "decode",
            "deinterlace",
            "max_size_percent",
            "on_conflict",
            goal::GOAL,
            ENCODER_OPTIONS,
            QUALITY_TARGET,
        ];
        let mut seen = BTreeSet::new();
        let mut ok = true;
        for setting in settings {
            let key = setting.key.value.as_str();
            if !ALLOWED.contains(&key) && !voom_core::EncoderTuning::KEYS.contains(&key) {
                self.error(
                    DiagnosticCode::InvalidVideoProfileSetting,
                    span,
                    format!("unknown inline profile setting `{key}`"),
                );
                ok = false;
            } else if !seen.insert(key) {
                self.error(
                    DiagnosticCode::InvalidVideoProfileSetting,
                    span,
                    format!("duplicate inline profile setting `{key}`"),
                );
                ok = false;
            }
        }
        ok
    }

    fn validate_inline_crf_preset(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        if by_key.contains_key(QUALITY_TARGET) {
            self.validate_inline_target(span, descriptor, by_key);
        } else {
            self.validate_inline_quality(span, descriptor, by_key);
        }
        self.validate_inline_preset(span, descriptor, by_key);
    }

    fn validate_inline_target(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        if let Some(key) = ["crf", "cq", "qp", "bitrate_kbps"]
            .into_iter()
            .find(|key| by_key.contains_key(key))
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("state either `{key}` or `quality_target`, not both"),
            );
            return;
        }
        // An unreadable choice, limit or option has its own error.
        let on_conflict = self
            .inline_optional_str(span, by_key, "on_conflict")
            .and_then(|value| voom_core::OnConflict::parse(&value).ok())
            .unwrap_or_default();
        let limit = self
            .inline_optional_str(span, by_key, "max_size_percent")
            .map_or(Some(voom_core::DEFAULT_TARGET_MAX_SIZE_PERCENT), |value| {
                voom_core::parse_max_size_percent(&value).unwrap_or(Some(1))
            });
        let options = by_key
            .get(ENCODER_OPTIONS)
            .and_then(|expr| expr.encoder_options().ok())
            .unwrap_or_default();
        let tune = self.inline_optional_str(span, by_key, "tune");
        let checked = by_key[QUALITY_TARGET]
            .quality_target(on_conflict)
            .and_then(|target| target.validate(descriptor, limit, tune.as_deref(), &options));
        if let Err(message) = checked {
            self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
        }
    }

    fn validate_inline_on_conflict(&mut self, span: SourceSpan, by_key: &BTreeMap<&str, &ExprAst>) {
        let Some(value) = self.inline_optional_str(span, by_key, "on_conflict") else {
            return;
        };
        let checked = voom_core::OnConflict::parse(&value).and_then(|choice| {
            if choice == voom_core::OnConflict::KeepOriginal || by_key.contains_key(QUALITY_TARGET)
            {
                Ok(())
            } else {
                Err(format!("on_conflict {value} needs a quality_target"))
            }
        });
        if let Err(message) = checked {
            self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
        }
    }

    /// Exactly one quality field is legal per encoder — the one its `QualityDomain`
    /// names. The match is exhaustive over the three domains, and each arm requires the
    /// other two fields absent, so an inline body cannot carry a quality parameter its
    /// encoder has no flag for.
    fn validate_inline_quality(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        let crf = self.inline_optional_str(span, by_key, "crf");
        let cq = self.inline_optional_str(span, by_key, "cq");
        let qp = self.inline_optional_str(span, by_key, "qp");
        let bitrate = self.inline_optional_str(span, by_key, "bitrate_kbps");
        let valid = match descriptor.quality_domain {
            voom_core::QualityDomain::Crf { min, max } => {
                cq.is_none()
                    && qp.is_none()
                    && bitrate.is_none()
                    && inline_quality_in_range(crf.as_deref(), min, max)
            }
            voom_core::QualityDomain::Cq { min, max } => {
                crf.is_none()
                    && qp.is_none()
                    && bitrate.is_none()
                    && inline_quality_in_range(cq.as_deref(), min, max)
            }
            voom_core::QualityDomain::Qp { min, max } => {
                crf.is_none()
                    && cq.is_none()
                    && bitrate.is_none()
                    && inline_quality_in_range(qp.as_deref(), min, max)
            }
            voom_core::QualityDomain::BitrateKbps { min, max } => {
                crf.is_none()
                    && cq.is_none()
                    && qp.is_none()
                    && bitrate
                        .as_deref()
                        .and_then(|value| value.parse::<u32>().ok())
                        .is_some_and(|value| value >= min && value <= max)
            }
        };
        if !valid {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "quality fields invalid for `{}` ({:?})",
                    descriptor.encoder, descriptor.quality_domain
                ),
            );
        }
    }

    /// Preset presence is driven by the encoder's `PresetDomain`, mirroring
    /// `voom_core::validate_profile_against_descriptor`. `None` means the encoder has no
    /// speed knob at all, so accepting a preset would put an operator setting in the
    /// vocabulary that maps to no `FFmpeg` flag; every other domain still requires one.
    fn validate_inline_preset(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        let preset = self.inline_optional_str(span, by_key, "preset");
        match (descriptor.preset_domain, preset.as_deref()) {
            (voom_core::PresetDomain::None, None) => {}
            (voom_core::PresetDomain::None, Some(preset)) => self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("`{}` accepts no preset; got `{preset}`", descriptor.encoder),
            ),
            (
                voom_core::PresetDomain::Named(_) | voom_core::PresetDomain::NumericRange { .. },
                None,
            ) => self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                "inline profile is missing mandatory `preset`",
            ),
            (
                voom_core::PresetDomain::Named(_) | voom_core::PresetDomain::NumericRange { .. },
                Some(preset),
            ) => {
                if !descriptor.accepts_preset(preset) {
                    self.error(
                        DiagnosticCode::InvalidVideoProfileSetting,
                        span,
                        format!("preset `{preset}` invalid for `{}`", descriptor.encoder),
                    );
                }
            }
        }
    }

    fn validate_inline_optionals(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        let tune = self.inline_optional_str(span, by_key, "tune");
        if let Some(tune) = &tune
            && !descriptor.accepts_tune(tune)
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("tune `{tune}` invalid for `{}`", descriptor.encoder),
            );
        }
        self.validate_inline_tuning(span, descriptor, by_key, tune.as_deref());
        let codec_profile = self.inline_optional_str(span, by_key, "codec_profile");
        if let Some(codec_profile) = &codec_profile
            && !descriptor.accepts_codec_profile(codec_profile)
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "codec_profile `{codec_profile}` invalid for `{}`",
                    descriptor.encoder
                ),
            );
        }
        let codec_level = self.inline_optional_str(span, by_key, "codec_level");
        if let Some(codec_level) = &codec_level
            && !descriptor.accepts_codec_level(codec_level)
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "codec_level `{codec_level}` invalid for `{}`",
                    descriptor.encoder
                ),
            );
        }
        let pixel_format = self.inline_optional_str(span, by_key, "pixel_format");
        self.validate_inline_pixel_format(
            span,
            descriptor,
            pixel_format.as_deref(),
            codec_profile.as_deref(),
        );
        self.validate_inline_container_and_dimensions(span, by_key);
        self.validate_inline_on_conflict(span, by_key);
        if let Some(limit) = self.inline_optional_str(span, by_key, "max_size_percent")
            && let Err(message) = voom_core::parse_max_size_percent(&limit)
        {
            self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
        }
        let decode = self.inline_optional_str(span, by_key, "decode");
        if let Some(decode) = &decode {
            self.validate_inline_decode(span, descriptor, decode);
        }
        if let Some(deinterlace) = self.inline_optional_str(span, by_key, "deinterlace") {
            // An invalid `decode` has its own error above.
            let decode = decode
                .and_then(|value| voom_core::VideoDecodeMode::parse(&value).ok())
                .unwrap_or_default();
            if let Err(message) = voom_core::DeinterlaceMode::parse(&deinterlace)
                .and_then(|mode| voom_core::validate_deinterlace(mode, decode))
            {
                self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
            }
        }
    }

    fn validate_inline_tuning(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        by_key: &BTreeMap<&str, &ExprAst>,
        tune: Option<&str>,
    ) {
        let preset = self.inline_optional_str(span, by_key, "preset");
        let codec_level = self.inline_optional_str(span, by_key, "codec_level");
        let values: BTreeMap<_, _> = voom_core::EncoderTuning::KEYS
            .into_iter()
            .filter_map(|key| Some((key, self.inline_optional_str(span, by_key, key)?)))
            .collect();
        let tuning = voom_core::EncoderTuning::from_text(|key| values.get(key).cloned());
        let context = voom_core::EncoderOptionContext {
            preset: preset.as_deref(),
            tune,
            // An unreadable setting gets its own error below.
            tuning: tuning.clone().unwrap_or_default(),
        };
        let checked = tuning.and_then(|tuning| {
            tuning.validate(descriptor, preset.as_deref(), tune, codec_level.as_deref())
        });
        if let Err(message) = checked {
            self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
        }
        if let Some(expr) = by_key.get(ENCODER_OPTIONS)
            && let Err(message) = expr
                .encoder_options()
                .and_then(|options| options.validate(descriptor.encoder, context))
        {
            self.error(DiagnosticCode::InvalidVideoProfileSetting, span, message);
        }
    }

    /// The decode vocabulary is closed, and a hardware decode backend must name the
    /// same accelerator as the encoder: hardware frames produced by one backend cannot
    /// enter the other's encoder. Mirrors `voom_core::validate_profile_against_descriptor`
    /// so an inline body and a stored profile are rejected for the same reasons.
    fn validate_inline_decode(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        decode: &str,
    ) {
        let Ok(mode) = voom_core::VideoDecodeMode::parse(decode) else {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                "decode must be `software`, `nvidia`, `vaapi`, or `video_toolbox`",
            );
            return;
        };
        if mode.is_nvidia() && descriptor.backend != voom_core::VideoEncoderBackend::Nvidia {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "NVIDIA decode requires an NVIDIA encoder, not `{}`",
                    descriptor.encoder
                ),
            );
        }
        if mode.is_vaapi() && descriptor.backend != voom_core::VideoEncoderBackend::Vaapi {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "VAAPI decode requires a VAAPI encoder, not `{}`",
                    descriptor.encoder
                ),
            );
        }
        if mode.is_video_toolbox()
            && descriptor.backend != voom_core::VideoEncoderBackend::VideoToolbox
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "VideoToolbox decode requires a VideoToolbox encoder, not `{}`",
                    descriptor.encoder
                ),
            );
        }
    }

    fn validate_inline_pixel_format(
        &mut self,
        span: SourceSpan,
        descriptor: &voom_core::EncoderDescriptor,
        pixel_format: Option<&str>,
        codec_profile: Option<&str>,
    ) {
        let Some(pixel_format) = pixel_format else {
            return;
        };
        if !descriptor.accepts_pixel_format(pixel_format) {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "pixel_format `{pixel_format}` invalid for `{}`",
                    descriptor.encoder
                ),
            );
        } else if !descriptor.pixel_format_compatible_with_profile(pixel_format, codec_profile) {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!(
                    "pixel_format `{pixel_format}` incompatible with codec_profile `{codec_profile:?}`"
                ),
            );
        }
    }

    fn validate_inline_container_and_dimensions(
        &mut self,
        span: SourceSpan,
        by_key: &BTreeMap<&str, &ExprAst>,
    ) {
        if let Some(container) = self.inline_optional_str(span, by_key, "output_container")
            && !matches!(container.as_str(), "mkv" | "mp4")
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("output_container `{container}` must be mkv or mp4"),
            );
        }
        for key in ["max_width", "max_height"] {
            if let Some(expr) = by_key.get(key) {
                match expr {
                    ExprAst::Number(value) if value.value.parse::<u32>().is_ok_and(|n| n > 0) => {}
                    _ => self.error(
                        DiagnosticCode::InvalidVideoProfileSetting,
                        span,
                        format!("{key} must be a positive integer"),
                    ),
                }
            }
        }
        if let Some(expr) = by_key.get("copy_compatible")
            && !matches!(expr, ExprAst::Boolean(_))
        {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                "copy_compatible must be a boolean",
            );
        }
    }

    fn inline_required_str(
        &mut self,
        span: SourceSpan,
        by_key: &BTreeMap<&str, &ExprAst>,
        key: &str,
    ) -> Option<String> {
        let Some(expr) = by_key.get(key) else {
            self.error(
                DiagnosticCode::InvalidVideoProfileSetting,
                span,
                format!("inline profile is missing mandatory `{key}`"),
            );
            return None;
        };
        self.inline_expr_as_string(span, key, expr)
    }

    fn inline_optional_str(
        &mut self,
        span: SourceSpan,
        by_key: &BTreeMap<&str, &ExprAst>,
        key: &str,
    ) -> Option<String> {
        let expr = by_key.get(key)?;
        self.inline_expr_as_string(span, key, expr)
    }

    fn inline_expr_as_string(
        &mut self,
        span: SourceSpan,
        key: &str,
        expr: &ExprAst,
    ) -> Option<String> {
        match expr {
            ExprAst::Identifier(value)
            | ExprAst::String(value)
            | ExprAst::Number(value)
            | ExprAst::FieldPath(value) => Some(value.value.clone()),
            ExprAst::Boolean(_) | ExprAst::List { .. } | ExprAst::Map { .. } => {
                self.error(
                    DiagnosticCode::InvalidVideoProfileSetting,
                    span,
                    format!("`{key}` must be a scalar value"),
                );
                None
            }
        }
    }

    pub(super) fn validate_extract_statement(&mut self, statement: &StatementAst) {
        let text = statement_text(statement);
        let tokens = words(text.as_ref());
        if tokens.get(0..2) == Some(&["extract", "audio"]) {
            self.validate_optional_track_filter(statement, text.as_ref(), 2);
            return;
        }
        self.error(
            DiagnosticCode::UnknownPhaseStatementOrOperation,
            statement.span(),
            "unsupported extract operation",
        );
    }

    /// Validate `verify artifact`. The spec production takes exactly the fixed
    /// `artifact` target and no further arguments; any other shape is an unknown
    /// operation rather than a deferred one.
    pub(super) fn validate_verify_statement(&mut self, statement: &StatementAst) {
        let text = statement_text(statement);
        let tokens = words(text.as_ref());
        if tokens.get(1).copied() != Some("artifact") {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "verify operation must use `verify artifact`",
            );
            return;
        }
        if tokens.len() > 2 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "verify artifact does not accept extra arguments",
            );
        }
    }

    /// Validate `synthesize audio from <track-filter> { codec … channels … }`
    /// (ADR 0026, #276). Only the block form is accepted; the header must be
    /// `synthesize audio from <valid-filter>` and the body must set exactly a
    /// supported `codec` and a positive-integer `channels`. The compiler
    /// validates shape only; downmix direction is a planner concern.
    pub(super) fn validate_synthesize_statement(&mut self, statement: &StatementAst) {
        let StatementAst::SynthesizeInline {
            header, settings, ..
        } = statement
        else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "synthesize operation must use `synthesize audio from <track-filter> { codec … channels … }`",
            );
            return;
        };
        self.validate_synthesize_header(statement, header);
        self.validate_synthesize_body(statement, settings);
    }

    fn validate_synthesize_header(&mut self, statement: &StatementAst, header: &str) {
        let tokens = words(header);
        if tokens.get(0..3) != Some(&["synthesize", "audio", "from"]) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "synthesize operation must use `synthesize audio from <track-filter>`",
            );
            return;
        }
        let Some((_, filter)) = header.split_once(" from ") else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "synthesize requires a source track filter after `from`",
            );
            return;
        };
        let filter = filter.trim();
        if filter.is_empty() {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "synthesize requires a source track filter after `from`",
            );
            return;
        }
        self.validate_filter(statement, filter);
    }

    fn validate_synthesize_body(
        &mut self,
        statement: &StatementAst,
        settings: &[crate::SettingAst],
    ) {
        let span = statement.span();
        let mut codec = None;
        let mut channels = None;
        let mut seen = BTreeSet::new();
        for setting in settings {
            let key = setting.key.value.as_str();
            if !seen.insert(key.to_owned()) {
                self.error(
                    DiagnosticCode::UnknownPhaseStatementOrOperation,
                    span,
                    format!("duplicate synthesize setting `{key}`"),
                );
                continue;
            }
            match key {
                "codec" => codec = Some(&setting.value),
                "channels" => channels = Some(&setting.value),
                _ => self.error(
                    DiagnosticCode::UnknownPhaseStatementOrOperation,
                    span,
                    format!("unknown synthesize setting `{key}` (expected codec or channels)"),
                ),
            }
        }
        self.validate_synthesize_codec(span, codec);
        self.validate_synthesize_channels(span, channels);
    }

    fn validate_synthesize_codec(&mut self, span: SourceSpan, codec: Option<&ExprAst>) {
        let Some(codec) = codec else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                span,
                "synthesize requires a `codec`",
            );
            return;
        };
        let value = match codec {
            ExprAst::Identifier(value) | ExprAst::String(value) => value.value.as_str(),
            _ => "",
        };
        if !matches!(
            value,
            "aac" | "opus" | "eac3" | "ac3" | "flac" | "alac" | "pcm_s16le" | "pcm_s24le"
        ) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                span,
                "synthesize codec must be aac, opus, eac3, ac3, flac, alac, pcm_s16le, or pcm_s24le",
            );
        }
    }

    fn validate_synthesize_channels(&mut self, span: SourceSpan, channels: Option<&ExprAst>) {
        let Some(channels) = channels else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                span,
                "synthesize requires a `channels` count",
            );
            return;
        };
        let valid = matches!(
            channels,
            ExprAst::Number(value) if value.value.parse::<u64>().is_ok_and(|count| count > 0)
        );
        if !valid {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                span,
                "synthesize channels must be a positive integer",
            );
        }
    }

    /// Validate a track filter the spec brackets as optional (`transcode audio`,
    /// `extract audio`). A `where` clause, when present, must sit at
    /// `where_index` and carry a valid filter; when absent, the operation
    /// selects all audio tracks and no trailing tokens are permitted.
    fn validate_optional_track_filter(
        &mut self,
        statement: &StatementAst,
        text: &str,
        where_index: usize,
    ) {
        let tokens = words(text);
        if !text.contains(" where ") {
            if tokens.len() > where_index {
                self.error(
                    DiagnosticCode::UnknownPhaseStatementOrOperation,
                    statement.span(),
                    "operation does not accept extra arguments without `where`",
                );
            }
            return;
        }
        if tokens.get(where_index).copied() != Some("where") {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "track filter must follow the operation header",
            );
            return;
        }
        let Some((_, filter)) = text.split_once(" where ") else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "operation requires a track filter after `where`",
            );
            return;
        };
        self.validate_filter(statement, filter.trim());
    }

    fn validate_filter(&mut self, statement: &StatementAst, text: &str) {
        let Ok(filter) = parse_track_filter(text) else {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "unknown track filter predicate",
            );
            return;
        };
        self.validate_filter_languages(statement, &filter);
    }

    pub(super) fn validate_filter_languages(
        &mut self,
        statement: &StatementAst,
        filter: &TrackFilter,
    ) {
        match filter {
            TrackFilter::LanguageIn(crate::compiled::LanguageInTrackFilter { values }) => {
                for value in values {
                    if !is_canonical_language_code(value) {
                        self.error(
                            DiagnosticCode::InvalidLanguageCode,
                            statement.span(),
                            "language code must be eng, und, or a three-letter \
                             lowercase ASCII code",
                        );
                    }
                }
            }
            TrackFilter::And(crate::compiled::AndTrackFilter { filters })
            | TrackFilter::Or(crate::compiled::OrTrackFilter { filters }) => {
                for filter in filters {
                    self.validate_filter_languages(statement, filter);
                }
            }
            TrackFilter::Not(crate::compiled::NotTrackFilter { inner }) => {
                self.validate_filter_languages(statement, inner);
            }
            TrackFilter::CodecIn(crate::compiled::CodecInTrackFilter { .. })
            | TrackFilter::Channels(crate::compiled::ChannelsTrackFilter { .. })
            | TrackFilter::Commentary(crate::compiled::CommentaryTrackFilter {})
            | TrackFilter::Forced(crate::compiled::ForcedTrackFilter {})
            | TrackFilter::Default(crate::compiled::DefaultTrackFilter {})
            | TrackFilter::Font(crate::compiled::FontTrackFilter {})
            | TrackFilter::TitleContains(crate::compiled::TitleContainsTrackFilter { .. })
            | TrackFilter::TitleMatches(crate::compiled::TitleMatchesTrackFilter { .. }) => {}
        }
    }

    pub(super) fn validate_rules(
        &mut self,
        statement: &StatementAst,
        text: &str,
        tag_effects: &mut TagEffects,
    ) {
        let tokens = words(text);
        let mode = tokens.get(1).copied().unwrap_or_default();
        if !matches!(mode, "first" | "all") {
            self.error(
                DiagnosticCode::InvalidRuleMatchMode,
                statement.span(),
                "rules mode must be first or all",
            );
        }
        if tokens.len() > 2 {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                "rules mode does not accept extra arguments",
            );
        }
        if let StatementAst::Block { statements, .. } = statement {
            for rule in statements {
                if rule.keyword().value != "rule" {
                    self.error(
                        DiagnosticCode::UnknownPhaseStatementOrOperation,
                        rule.span(),
                        "rules block may only contain rule blocks",
                    );
                    continue;
                }
                let StatementAst::Block {
                    name: Some(header),
                    statements,
                    ..
                } = rule
                else {
                    self.error(
                        DiagnosticCode::UnknownPhaseStatementOrOperation,
                        rule.span(),
                        "rule must use `rule <quoted-name> when <condition> { ... }`",
                    );
                    continue;
                };
                let Some((_name, condition)) = rule_header(&header.value) else {
                    self.error(
                        DiagnosticCode::UnknownPhaseStatementOrOperation,
                        rule.span(),
                        "rule must use `rule <quoted-name> when <condition> { ... }`",
                    );
                    continue;
                };
                self.validate_condition_expression(rule, condition);
                for nested in statements {
                    self.validate_nested_operation(nested, tag_effects);
                }
            }
        }
    }
}
