use crate::text::{comparison_rhs, is_decimal, split_bool_expression, strip_outer_group, words};

use super::super::compiled::{ComparisonOp, CompiledCondition, CompiledValue, TrackTarget};
use super::super::track_filter::parse_optional_filter;

pub(super) fn condition_from_text(text: &str) -> CompiledCondition {
    let text = strip_outer_group(text.trim());
    if let Some(parts) = split_bool_condition(text, " or ") {
        return CompiledCondition::Or(crate::compiled::CompiledOrCondition {
            conditions: parts.into_iter().map(condition_from_text).collect(),
        });
    }
    if let Some(parts) = split_bool_condition(text, " and ") {
        return CompiledCondition::And(crate::compiled::CompiledAndCondition {
            conditions: parts.into_iter().map(condition_from_text).collect(),
        });
    }
    let tokens = words(text);
    if tokens.first() == Some(&"not") {
        return CompiledCondition::Not(crate::compiled::CompiledNotCondition {
            inner: Box::new(condition_from_text(text.trim_start_matches("not").trim())),
        });
    }
    if tokens.first() == Some(&"exists")
        && let Ok(filter) = parse_optional_filter(text)
    {
        return CompiledCondition::Exists(crate::compiled::CompiledExistsCondition {
            target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
            filter,
        });
    }
    if tokens.first() == Some(&"count") {
        return CompiledCondition::Count(crate::compiled::CompiledCountCondition {
            target: track_target(tokens.get(1).copied()).unwrap_or(TrackTarget::Audio),
            op: comparison_op(tokens.get(2).copied()).unwrap_or(ComparisonOp::Eq),
            value: tokens
                .get(3)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or_default(),
        });
    }
    if let Some(index) = tokens
        .iter()
        .position(|token| comparison_op(Some(token)).is_some())
    {
        let path = tokens
            .first()
            .map_or_else(Vec::new, |path| field_path_segments(path));
        let op = comparison_op(tokens.get(index).copied()).unwrap_or(ComparisonOp::Eq);
        let value = comparison_rhs(text, tokens[index]).map_or_else(
            || compiled_value(tokens.get(index + 1).copied().unwrap_or_default()),
            compiled_value,
        );
        return CompiledCondition::FieldComparison(
            crate::compiled::CompiledFieldComparisonCondition { path, op, value },
        );
    }
    if let Some(path) = tokens.first().filter(|token| token.contains('.')) {
        return CompiledCondition::FieldExists(crate::compiled::CompiledFieldExistsCondition {
            path: field_path_segments(path),
        });
    }
    CompiledCondition::Predicate(crate::compiled::CompiledPredicateCondition {
        name: text.to_owned(),
    })
}

pub(super) fn compiled_value(text: &str) -> CompiledValue {
    let text = text.trim();
    if text.starts_with('"') && text.ends_with('"') {
        return CompiledValue::String(crate::compiled::CompiledStringValue {
            value: strip_quotes(text),
        });
    }
    if text == "true" {
        return CompiledValue::Boolean(crate::compiled::CompiledBooleanValue { value: true });
    }
    if text == "false" {
        return CompiledValue::Boolean(crate::compiled::CompiledBooleanValue { value: false });
    }
    if is_decimal(text) {
        return CompiledValue::Number(crate::compiled::CompiledNumberValue {
            value: text.to_owned(),
        });
    }
    if text.contains('.') {
        return CompiledValue::FieldPath(crate::compiled::CompiledFieldPathValue {
            path: field_path_segments(text),
        });
    }
    if text.bytes().all(|byte| byte.is_ascii_digit()) && !text.is_empty() {
        return CompiledValue::Number(crate::compiled::CompiledNumberValue {
            value: text.to_owned(),
        });
    }
    CompiledValue::String(crate::compiled::CompiledStringValue {
        value: strip_quotes(text),
    })
}

pub(super) fn track_target(token: Option<&str>) -> Option<TrackTarget> {
    match token {
        Some("video") => Some(TrackTarget::Video),
        Some("audio") => Some(TrackTarget::Audio),
        Some("subtitle" | "subtitles") => Some(TrackTarget::Subtitle),
        Some("attachment" | "attachments") => Some(TrackTarget::Attachment),
        _ => None,
    }
}

pub(super) fn strip_quotes(value: &str) -> String {
    value.trim_matches('"').to_owned()
}

fn split_bool_condition<'a>(text: &'a str, delimiter: &str) -> Option<Vec<&'a str>> {
    if text.contains(" where ") {
        return None;
    }
    split_bool_expression(text, delimiter)
}

fn comparison_op(token: Option<&str>) -> Option<ComparisonOp> {
    match token {
        Some("==" | "=") => Some(ComparisonOp::Eq),
        Some("!=") => Some(ComparisonOp::Ne),
        Some("<") => Some(ComparisonOp::Lt),
        Some("<=") => Some(ComparisonOp::Lte),
        Some(">") => Some(ComparisonOp::Gt),
        Some(">=") => Some(ComparisonOp::Gte),
        Some("contains") => Some(ComparisonOp::Contains),
        Some("matches") => Some(ComparisonOp::Matches),
        _ => None,
    }
}

fn field_path_segments(path: &str) -> Vec<String> {
    path.split('.')
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect()
}
