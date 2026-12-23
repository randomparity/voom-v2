use crate::compile::track_filter::parse_track_filter;
use crate::text::{
    comparison_rhs, is_decimal, is_single_value, split_bool_expression, strip_outer_group, words,
};
use crate::{DiagnosticCode, SourceSpan, StatementAst};

use super::Validator;

impl Validator<'_> {
    pub(super) fn validate_condition(
        &mut self,
        statement: &StatementAst,
        text: &str,
        tag_effects: &mut super::TagEffects,
    ) {
        let condition = text.trim_start_matches("when").trim();
        self.validate_condition_expression(statement, condition);
        if let StatementAst::Block { statements, .. } = statement {
            for nested in statements {
                self.validate_nested_operation(nested, tag_effects);
            }
        }
    }

    pub(super) fn validate_skip_condition(&mut self, statement: &StatementAst, text: &str) {
        let condition = text
            .trim_start_matches("skip")
            .trim()
            .trim_start_matches("when")
            .trim();
        self.validate_condition_expression(statement, condition);
    }

    pub(super) fn validate_condition_expression(&mut self, statement: &StatementAst, text: &str) {
        self.validate_field_paths(statement, text);
        if !self.is_valid_condition_expression(statement, text) {
            self.error(
                DiagnosticCode::UnknownPhaseStatementOrOperation,
                statement.span(),
                if text.contains(" where ") {
                    "invalid condition expression; a `where` filter runs to the end of the \
                     condition, so nest `when` blocks to combine it with other conditions"
                } else {
                    "invalid condition expression"
                },
            );
        }
    }

    fn is_valid_condition_expression(&mut self, statement: &StatementAst, text: &str) -> bool {
        let text = strip_outer_group(text.trim());
        if text.trim().is_empty() {
            return false;
        }
        if let Some(parts) = split_bool_condition(text, " or ") {
            return parts
                .into_iter()
                .all(|part| self.is_valid_condition_expression(statement, part));
        }
        if let Some(parts) = split_bool_condition(text, " and ") {
            return parts
                .into_iter()
                .all(|part| self.is_valid_condition_expression(statement, part));
        }
        if let Some(inner) = text.trim().strip_prefix("not ") {
            return self.is_valid_condition_expression(statement, inner.trim());
        }

        let tokens = words(text);
        match tokens.as_slice() {
            ["exists", target] => {
                self.validate_track_target(statement.span(), target);
                is_published_stream_target(target)
            }
            ["exists", target, "where", ..] => {
                self.validate_track_target(statement.span(), target);
                let Some(Ok(filter)) = text
                    .split_once(" where ")
                    .map(|(_, filter)| parse_track_filter(filter))
                else {
                    return false;
                };
                self.validate_filter_languages(statement, &filter);
                is_published_stream_target(target)
            }
            ["exists", target, ..] => {
                self.validate_track_target(statement.span(), target);
                false
            }
            ["count", target, op, value] => {
                self.validate_track_target(statement.span(), target);
                is_published_stream_target(target)
                    && is_numeric_comparison_op(op)
                    && is_ascii_u64(value)
            }
            _ => {
                if let Some(index) = tokens.iter().position(|token| is_comparison_op(token)) {
                    return index > 0
                        && tokens.get(index + 1).is_some_and(|value| !value.is_empty())
                        && tokens.first().is_some_and(|path| path.contains('.'))
                        && comparison_rhs(text, tokens[index]).is_some_and(is_single_value);
                }
                tokens.len() == 1
                    && tokens
                        .first()
                        .is_some_and(|token| token.contains('.') || is_reference_token(token))
            }
        }
    }

    pub(super) fn validate_track_target(&mut self, span: SourceSpan, target: &str) {
        if !is_track_target_name(target) {
            self.error(
                DiagnosticCode::InvalidTrackTarget,
                span,
                "invalid track target",
            );
        }
    }

    pub(super) fn validate_field_paths(&mut self, statement: &StatementAst, text: &str) {
        for token in field_path_tokens(text) {
            let Some((root, rest)) = token.split_once('.') else {
                continue;
            };
            if matches!(root, "plugin" | "external") {
                if !rest.is_empty() {
                    self.warning(
                        DiagnosticCode::UnknownExtensionNamespace,
                        statement.span(),
                        "extension namespace is not registered in Sprint 4",
                    );
                }
            } else if !is_core_field_root(root) {
                self.error(
                    DiagnosticCode::InvalidCoreFieldPath,
                    statement.span(),
                    "unknown core field path root",
                );
            } else if !is_valid_core_field_path(root, rest) {
                self.error(
                    DiagnosticCode::InvalidCoreFieldPath,
                    statement.span(),
                    "unknown core field path",
                );
            }
        }
    }
}

#[must_use]
pub(super) fn is_reference_token(token: &str) -> bool {
    token
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic())
}

/// Removes the decimals that directly follow a comparison operator. Anywhere else a token
/// with a dot is a field path.
#[must_use]
fn without_compared_decimals(text: &str) -> String {
    let mut after_operator = false;
    text.split_ascii_whitespace()
        .filter(|word| {
            let compared = after_operator && is_decimal(word.trim_end_matches(')'));
            after_operator = is_comparison_op(word);
            !compared
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[must_use]
fn field_path_tokens(text: &str) -> Vec<String> {
    let text = without_compared_decimals(&without_quoted_text(text));
    text.split(|ch: char| {
        ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | '[' | ']' | '(' | ')' | '{' | '}')
    })
    .map(|token| token.trim_matches(|ch: char| matches!(ch, ',' | ':')))
    .filter(|token| token.contains('.'))
    .map(str::to_owned)
    .collect()
}

#[must_use]
fn without_quoted_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;

    for ch in text.chars() {
        if escaped {
            out.push(' ');
            escaped = false;
            continue;
        }
        if in_string && ch == '\\' {
            out.push(' ');
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_string = !in_string;
            out.push(' ');
            continue;
        }
        out.push(if in_string { ' ' } else { ch });
    }

    out
}

#[must_use]
fn is_core_field_root(root: &str) -> bool {
    matches!(
        root,
        "video"
            | "audio"
            | "subtitle"
            | "subtitles"
            | "attachment"
            | "attachments"
            | "container"
            | "media"
            | "identity"
            | "quality"
            | "issue"
            | "bundle"
    )
}

#[must_use]
fn is_valid_core_field_path(root: &str, rest: &str) -> bool {
    let parts = rest.split('.').collect::<Vec<_>>();
    if parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    match root {
        "video" => matches!(
            parts.as_slice(),
            ["codec"
                | "title"
                | "width"
                | "height"
                | "hdr"
                | "bitrate"
                | "bit_depth"
                | "interlaced"
                | "frame_rate"
                | "stream_bitrate"
                | "bits_per_pixel"
                | "duration"
                | "duration_millis"
                | "health_flags"]
        ),
        "audio" => matches!(
            parts.as_slice(),
            ["codec"
                | "lang"
                | "language"
                | "languages"
                | "channels"
                | "commentary"
                | "forced"
                | "default"
                | "title"]
        ),
        "subtitle" | "subtitles" => {
            matches!(
                parts.as_slice(),
                ["lang"
                    | "language"
                    | "languages"
                    | "forced"
                    | "default"
                    | "title"
                    | "disposition"]
            )
        }
        "attachment" | "attachments" => {
            matches!(parts.as_slice(), ["font" | "title" | "disposition"])
        }
        "container" => matches!(parts.as_slice(), ["name" | "value"]),
        "media" => matches!(parts.as_slice(), ["container" | "duration_millis"]),
        "identity" => matches!(
            parts.as_slice(),
            ["title"
                | "assertion_type"
                | "provider"
                | "provider_version"
                | "confidence"
                | "provenance"
                | "observed_at"]
        ),
        "quality" => matches!(
            parts.as_slice(),
            ["profile_name" | "profile_version" | "dimension_weights"]
        ),
        "issue" => matches!(
            parts.as_slice(),
            ["kind" | "severity" | "priority" | "state" | "reason"]
        ),
        "bundle" => matches!(
            parts.as_slice(),
            ["role"
                | "desired_state"
                | "language"
                | "label"
                | "disposition"
                | "artifact_expectation"]
        ),
        _ => false,
    }
}

#[must_use]
fn is_track_target_name(target: &str) -> bool {
    matches!(
        target,
        "video" | "audio" | "subtitle" | "subtitles" | "attachment" | "attachments"
    )
}

#[must_use]
fn is_published_stream_target(target: &str) -> bool {
    target == "audio" || target == "subtitle"
}

#[must_use]
fn is_numeric_comparison_op(token: &str) -> bool {
    token == "==" || token == "!=" || token == "<" || token == "<=" || token == ">" || token == ">="
}

#[must_use]
fn is_ascii_u64(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

#[must_use]
fn is_comparison_op(token: &str) -> bool {
    matches!(
        token,
        "==" | "=" | "!=" | "<" | "<=" | ">" | ">=" | "contains" | "matches"
    )
}

#[must_use]
fn split_bool_condition<'a>(text: &'a str, delimiter: &str) -> Option<Vec<&'a str>> {
    if text.contains(" where ") {
        return None;
    }
    split_bool_expression(text, delimiter)
}
