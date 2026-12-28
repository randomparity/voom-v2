use std::collections::BTreeMap;

use crate::text::{
    list_values, quoted_value, rule_header, statement_text, text_after_quoted_value, words,
};
use crate::{
    DiagnosticCode, DiagnosticStage, ExprAst, PolicyDiagnostic, SourceSpan, StatementAst,
    line_column,
};

use super::super::compiled::{
    CompiledOperation, CompiledRule, DefaultStrategy, RuleMatchMode, TrackFilter, TrackTarget,
};
use super::super::goal;
use super::super::track_filter::{parse_optional_filter, parse_required_filter};
use super::conditions::{compiled_value, condition_from_text, strip_quotes, track_target};

pub(super) fn lower_operations(
    source: &str,
    statements: &[StatementAst],
) -> Result<Vec<CompiledOperation>, Vec<PolicyDiagnostic>> {
    let mut operations = Vec::with_capacity(statements.len());
    for statement in statements {
        operations.push(lower_operation(source, statement)?);
    }
    Ok(operations)
}

fn lower_operation(
    source: &str,
    statement: &StatementAst,
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    if let StatementAst::TranscodeInline {
        header, settings, ..
    } = statement
    {
        return Ok(lower_transcode_inline(header, settings));
    }
    if let StatementAst::SynthesizeInline {
        header, settings, ..
    } = statement
    {
        return lower_synthesize(source, statement, header, settings);
    }
    let text = statement_text(statement);
    let tokens = words(text.as_ref());
    lower_text_operation(source, statement, text.as_ref(), &tokens)
}

fn lower_text_operation(
    source: &str,
    statement: &StatementAst,
    text: &str,
    tokens: &[&str],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    let Some(keyword) = tokens.first().copied() else {
        return Err(vec![unknown_operation(source, statement.span())]);
    };
    match keyword {
        "container" => Ok(CompiledOperation::SetContainer(
            crate::compiled::CompiledSetContainerOperation {
                container: token_string(tokens, 1, "mkv"),
            },
        )),
        "keep" | "remove" | "order" | "defaults" => {
            lower_track_operation(source, statement, text, tokens)
        }
        "actions" | "clear_tags" | "set_tag" | "delete_tag" => {
            lower_tag_operation(source, statement, text, tokens)
        }
        "transcode" | "extract" | "verify" => {
            lower_media_operation(source, statement, text, tokens)
        }
        "score" => crate::compile::score::score_video(statement)
            .map(CompiledOperation::ScoreVideo)
            .map_err(|_| vec![unknown_operation(source, statement.span())]),
        "ensure" if tokens == ["ensure", "audio", "compatibility"] => {
            Ok(CompiledOperation::EnsureAudioCompatibility(
                crate::compiled::CompiledEnsureAudioCompatibilityOperation {},
            ))
        }
        "place" if tokens == ["place", "audio", "compatibility"] => {
            Ok(CompiledOperation::PlaceAudioCompatibility(
                crate::compiled::CompiledPlaceAudioCompatibilityOperation {},
            ))
        }
        "when" | "rules" => lower_control_operation(source, statement, text, tokens),
        _ => Err(vec![unknown_operation(source, statement.span())]),
    }
}

fn lower_track_operation(
    source: &str,
    statement: &StatementAst,
    text: &str,
    tokens: &[&str],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    match tokens.first().copied().unwrap_or_default() {
        "keep" => Ok(CompiledOperation::KeepTracks(
            crate::compiled::CompiledKeepTracksOperation {
                target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
                filter: lower_optional_filter(source, statement, text)?,
            },
        )),
        "remove" => Ok(CompiledOperation::RemoveTracks(
            crate::compiled::CompiledRemoveTracksOperation {
                target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
                filter: lower_optional_filter(source, statement, text)?,
            },
        )),
        "order" if tokens.get(1).copied() == Some("tracks") => {
            let list_text = text
                .split_once(" where ")
                .map_or(text, |(before, _)| before);
            Ok(CompiledOperation::ReorderTracks(
                crate::compiled::CompiledReorderTracksOperation {
                    targets: list_values(list_text)
                        .into_iter()
                        .filter_map(|target| track_target(Some(target)))
                        .collect(),
                    head_filter: lower_optional_filter(source, statement, text)?,
                },
            ))
        }
        "defaults" => {
            let filter = lower_optional_filter(source, statement, text)?;
            Ok(CompiledOperation::SetDefaults(
                crate::compiled::CompiledSetDefaultsOperation {
                    target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
                    strategy: if filter.is_some() {
                        DefaultStrategy::Preserve
                    } else {
                        default_strategy(tokens.get(2).copied()).unwrap_or(DefaultStrategy::First)
                    },
                    filter,
                },
            ))
        }
        _ => Err(vec![unknown_operation(source, statement.span())]),
    }
}

fn lower_tag_operation(
    source: &str,
    statement: &StatementAst,
    text: &str,
    tokens: &[&str],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    match tokens.first().copied().unwrap_or_default() {
        "actions" if tokens.get(2).copied() == Some("clear") => {
            Ok(CompiledOperation::ClearTrackActions(
                crate::compiled::CompiledClearTrackActionsOperation {
                    target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
                },
            ))
        }
        "clear_tags" => Ok(CompiledOperation::ClearTags(
            crate::compiled::CompiledClearTagsOperation {},
        )),
        "set_tag" => Ok(CompiledOperation::SetTag(
            crate::compiled::CompiledSetTagOperation {
                key: quoted_value(text).unwrap_or_default(),
                value: compiled_value(text_after_quoted_value(text).unwrap_or_default()),
            },
        )),
        "delete_tag" => Ok(CompiledOperation::DeleteTag(
            crate::compiled::CompiledDeleteTagOperation {
                key: quoted_value(text).unwrap_or_default(),
            },
        )),
        _ => Err(vec![unknown_operation(source, statement.span())]),
    }
}

fn lower_media_operation(
    source: &str,
    statement: &StatementAst,
    text: &str,
    tokens: &[&str],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    match tokens.first().copied().unwrap_or_default() {
        "transcode" if tokens.get(1).copied() == Some("audio") => Ok(
            CompiledOperation::TranscodeAudio(crate::compiled::CompiledTranscodeAudioOperation {
                target_codec: token_string(tokens, 3, "opus"),
                container: "mkv".to_owned(),
                filter: lower_optional_filter(source, statement, text)?,
            }),
        ),
        "transcode" => Ok(lower_transcode_raw(tokens)),
        "extract" if tokens.get(1).copied() == Some("audio") => Ok(
            CompiledOperation::ExtractAudio(crate::compiled::CompiledExtractAudioOperation {
                target_codec: "opus".to_owned(),
                container: "ogg".to_owned(),
                filter: lower_optional_filter(source, statement, text)?,
            }),
        ),
        "verify" if tokens.get(1).copied() == Some("artifact") => Ok(
            CompiledOperation::VerifyArtifact(crate::compiled::CompiledVerifyArtifactOperation {}),
        ),
        _ => Err(vec![unknown_operation(source, statement.span())]),
    }
}

fn lower_control_operation(
    source: &str,
    statement: &StatementAst,
    text: &str,
    tokens: &[&str],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    match tokens.first().copied().unwrap_or_default() {
        "when" => Ok(CompiledOperation::Conditional(
            crate::compiled::CompiledConditionalOperation {
                condition: condition_from_text(text.trim_start_matches("when").trim()),
                operations: match statement {
                    StatementAst::Block { statements, .. } => lower_operations(source, statements)?,
                    StatementAst::Raw { .. }
                    | StatementAst::TranscodeInline { .. }
                    | StatementAst::SynthesizeInline { .. } => Vec::new(),
                },
            },
        )),
        "rules" => Ok(CompiledOperation::Rules(
            crate::compiled::CompiledRulesOperation {
                mode: rule_match_mode(tokens.get(1).copied()).unwrap_or(RuleMatchMode::First),
                rules: lower_rules(source, statement)?,
            },
        )),
        _ => Err(vec![unknown_operation(source, statement.span())]),
    }
}

fn lower_transcode_raw(tokens: &[&str]) -> CompiledOperation {
    let codec = tokens.get(3).copied().unwrap_or("hevc").to_owned();
    let profile = match tokens.get(4..) {
        Some(["using", "profile", name]) => crate::VideoProfileRef::Named(strip_quotes(name)),
        _ => crate::VideoProfileRef::Named(format!("default-{codec}")),
    };
    CompiledOperation::TranscodeVideo(crate::compiled::CompiledTranscodeVideoOperation {
        target_codec: codec,
        container: "mkv".to_owned(),
        profile,
        resolved_profile: None,
    })
}

fn lower_transcode_inline(header: &str, settings: &[crate::SettingAst]) -> CompiledOperation {
    let tokens = words(header);
    let codec = tokens.get(3).copied().unwrap_or("hevc").to_owned();
    let inline = inline_settings_from(settings);
    let container = inline
        .output_container
        .clone()
        .unwrap_or_else(|| "mkv".to_owned());
    CompiledOperation::TranscodeVideo(crate::compiled::CompiledTranscodeVideoOperation {
        target_codec: codec,
        container,
        profile: crate::VideoProfileRef::Inline(Box::new(inline)),
        resolved_profile: None,
    })
}

/// Lower `synthesize audio from <filter> { codec … channels … }` (ADR 0026).
/// The validator has already checked the shape, so defaults here only guard a
/// diagnostics-bearing compile: `codec` and `channels` are always present in a
/// clean policy.
fn lower_synthesize(
    source: &str,
    statement: &StatementAst,
    header: &str,
    settings: &[crate::SettingAst],
) -> Result<CompiledOperation, Vec<PolicyDiagnostic>> {
    let mut target_codec = "aac".to_owned();
    let mut target_channels = 2u64;
    for setting in settings {
        match setting.key.value.as_str() {
            "codec" => target_codec = expr_scalar_string(&setting.value),
            "channels" => {
                if let Ok(value) = expr_scalar_string(&setting.value).parse::<u64>() {
                    target_channels = value;
                }
            }
            _ => {}
        }
    }
    let filter = header
        .split_once(" from ")
        .ok_or_else(|| validated_filter_error(source, statement.span()))
        .and_then(|(_, filter)| {
            parse_required_filter(filter)
                .map(Some)
                .map_err(|_| validated_filter_error(source, statement.span()))
        })?;
    Ok(CompiledOperation::SynthesizeAudio(
        crate::compiled::CompiledSynthesizeAudioOperation {
            target_codec,
            container: "mkv".to_owned(),
            target_channels,
            filter,
        },
    ))
}

fn lower_optional_filter(
    source: &str,
    statement: &StatementAst,
    text: &str,
) -> Result<Option<TrackFilter>, Vec<PolicyDiagnostic>> {
    parse_optional_filter(text).map_err(|_| validated_filter_error(source, statement.span()))
}

fn validated_filter_error(source: &str, span: SourceSpan) -> Vec<PolicyDiagnostic> {
    vec![PolicyDiagnostic::error(
        DiagnosticCode::UnknownPhaseStatementOrOperation,
        DiagnosticStage::Compile,
        span,
        line_column(source, span.start),
        "validated track filter could not be lowered",
    )]
}

fn inline_settings_from(settings: &[crate::SettingAst]) -> crate::VideoProfileSettings {
    let gpu_first = goal::leaves_encoder_open(settings);
    let mut by_key = BTreeMap::new();
    let settings = goal::expand(settings, goal::SOFTWARE_ENCODER);
    for setting in settings.iter() {
        by_key.insert(setting.key.value.as_str(), &setting.value);
    }
    let str_at = |key: &str| by_key.get(key).map(|expr| expr_scalar_string(expr));
    let u32_at = |key: &str| str_at(key).and_then(|value| value.parse::<u32>().ok());
    // Validation has already refused a target or a choice that cannot be read.
    let on_conflict = str_at("on_conflict")
        .and_then(|value| voom_core::OnConflict::parse(&value).ok())
        .unwrap_or_default();
    let quality_target = by_key
        .get(crate::syntax::ast::QUALITY_TARGET)
        .and_then(|expr| expr.quality_target(on_conflict).ok());
    crate::VideoProfileSettings {
        encoder: str_at("encoder").unwrap_or_default(),
        crf: str_at("crf").and_then(|value| value.parse::<u8>().ok()),
        cq: str_at("cq").and_then(|value| value.parse::<u8>().ok()),
        qp: str_at("qp").and_then(|value| value.parse::<u8>().ok()),
        bitrate_kbps: u32_at("bitrate_kbps"),
        preset: str_at("preset"),
        tune: str_at("tune"),
        codec_profile: str_at("codec_profile"),
        codec_level: str_at("codec_level"),
        pixel_format: str_at("pixel_format"),
        max_width: u32_at("max_width"),
        max_height: u32_at("max_height"),
        output_container: str_at("output_container"),
        copy_compatible: by_key.get("copy_compatible").and_then(|expr| match expr {
            ExprAst::Boolean(value) => Some(value.value),
            _ => None,
        }),
        // Validation has already rejected a value outside the closed vocabulary, so
        // an unparseable one lowers to the omitted default rather than being invented.
        // Parsing beats a per-backend match here: a match arm omitted for a new backend
        // would silently lower that backend's decode mode to software.
        decode: str_at("decode")
            .and_then(|value| voom_core::VideoDecodeMode::parse(&value).ok())
            .unwrap_or_default(),
        deinterlace: str_at("deinterlace")
            .and_then(|value| voom_core::DeinterlaceMode::parse(&value).ok())
            .unwrap_or_default(),
        tuning: voom_core::EncoderTuning::from_text(str_at).unwrap_or_default(),
        encoder_options: by_key
            .get(crate::syntax::ast::ENCODER_OPTIONS)
            .and_then(|expr| expr.encoder_options().ok())
            .unwrap_or_default(),
        max_size_percent: match str_at("max_size_percent") {
            Some(value) => voom_core::parse_max_size_percent(&value).ok().flatten(),
            None => quality_target.map(|_| voom_core::DEFAULT_TARGET_MAX_SIZE_PERCENT),
        },
        quality_target,
        gpu_first,
    }
}

fn expr_scalar_string(expr: &ExprAst) -> String {
    match expr {
        ExprAst::String(value)
        | ExprAst::Identifier(value)
        | ExprAst::Number(value)
        | ExprAst::FieldPath(value) => value.value.clone(),
        ExprAst::Boolean(value) => value.value.to_string(),
        ExprAst::List { .. } | ExprAst::Map { .. } => String::new(),
    }
}

fn lower_rules(
    source: &str,
    statement: &StatementAst,
) -> Result<Vec<CompiledRule>, Vec<PolicyDiagnostic>> {
    let StatementAst::Block { statements, .. } = statement else {
        return Ok(Vec::new());
    };
    let mut rules = Vec::with_capacity(statements.len());
    for rule in statements {
        let StatementAst::Block {
            name: Some(header),
            statements,
            ..
        } = rule
        else {
            return Err(vec![unknown_operation(source, rule.span())]);
        };
        let Some((name, condition)) = rule_header(&header.value) else {
            return Err(vec![unknown_operation(source, rule.span())]);
        };
        rules.push(CompiledRule {
            name: name.to_owned(),
            condition: Some(condition_from_text(condition)),
            operations: lower_operations(source, statements)?,
        });
    }
    Ok(rules)
}

fn default_strategy(token: Option<&str>) -> Option<DefaultStrategy> {
    match token {
        Some("first") => Some(DefaultStrategy::First),
        Some("best") => Some(DefaultStrategy::Best),
        Some("none") => Some(DefaultStrategy::None),
        Some("preserve") => Some(DefaultStrategy::Preserve),
        _ => None,
    }
}

fn rule_match_mode(token: Option<&str>) -> Option<RuleMatchMode> {
    match token {
        Some("first") => Some(RuleMatchMode::First),
        Some("all") => Some(RuleMatchMode::All),
        _ => None,
    }
}

fn token_string(tokens: &[&str], index: usize, fallback: &str) -> String {
    tokens
        .get(index)
        .map_or(fallback, |value| *value)
        .to_owned()
}

fn unknown_operation(source: &str, span: SourceSpan) -> PolicyDiagnostic {
    PolicyDiagnostic::error(
        DiagnosticCode::UnknownPhaseStatementOrOperation,
        DiagnosticStage::Compile,
        span,
        line_column(source, span.start),
        "unknown phase statement or operation",
    )
}
