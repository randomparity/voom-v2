//! `goal: balanced` stands for a set of ordinary video settings (ADR 0177).

use std::borrow::Cow;

use voom_core::QualityGoal;

use crate::syntax::ast::QUALITY_TARGET;
use crate::{ExprAst, SettingAst, Spanned};

pub(super) const GOAL: &str = "goal";
/// The encoders that a goal chooses from when the policy names none.
pub(super) const SOFTWARE_ENCODER: &str = "libx265";
pub(super) const GPU_ENCODER: &str = "hevc_nvenc";

fn states(settings: &[SettingAst], key: &str) -> bool {
    settings.iter().any(|setting| setting.key.value == key)
}

pub(super) fn leaves_encoder_open(settings: &[SettingAst]) -> bool {
    states(settings, GOAL) && !states(settings, "encoder")
}

/// Writes out what a goal stands for. A setting that the policy states replaces that part of the
/// goal, and `encoder` is used if the policy names none. Settings without a readable goal stay
/// as they are.
pub(super) fn expand<'a>(settings: &'a [SettingAst], encoder: &str) -> Cow<'a, [SettingAst]> {
    let Some((goal, span)) = settings
        .iter()
        .find(|setting| setting.key.value == GOAL)
        .and_then(|setting| match &setting.value {
            ExprAst::Identifier(name) | ExprAst::String(name) => {
                Some((QualityGoal::parse(&name.value).ok()?.values(), name.span))
            }
            _ => None,
        })
    else {
        return Cow::Borrowed(settings);
    };
    let text = |value: &str| Spanned {
        value: value.to_owned(),
        span,
    };
    let word = |value: &str| ExprAst::Identifier(text(value));
    let encoder = settings
        .iter()
        .find_map(|setting| match &setting.value {
            ExprAst::Identifier(name) | ExprAst::String(name) if setting.key.value == "encoder" => {
                Some(name.value.as_str())
            }
            _ => None,
        })
        .unwrap_or(encoder);
    let mut defaults = vec![
        ("encoder", word(encoder)),
        ("deinterlace", word("auto")),
        (
            "max_size_percent",
            ExprAst::Number(text(&goal.max_size_percent.to_string())),
        ),
        (
            QUALITY_TARGET,
            ExprAst::Map {
                entries: vec![
                    (text("average"), text(&goal.average.to_string())),
                    (text("worst_scenes"), text(&goal.worst_scenes.to_string())),
                ],
                span,
            },
        ),
    ];
    match encoder {
        SOFTWARE_ENCODER => defaults.push(("preset", word("medium"))),
        GPU_ENCODER => defaults.push(("preset", word("p5"))),
        _ => {}
    }
    let mut expanded = settings
        .iter()
        .filter(|setting| setting.key.value != GOAL)
        .cloned()
        .collect::<Vec<_>>();
    for (key, value) in defaults {
        if !states(settings, key) {
            expanded.push(SettingAst {
                key: text(key),
                value,
            });
        }
    }
    Cow::Owned(expanded)
}

#[cfg(test)]
#[path = "goal_test.rs"]
mod tests;
