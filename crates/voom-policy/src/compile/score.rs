//! Reads a `score video` statement (ADR 0189).

use voom_core::quality_score::{BuiltInScorer, QualityLimit, check_scorer_name};

use super::compiled::{CompiledScoreVideoOperation, OnLow};
use crate::text::{setting_value, statement_text};
use crate::{SourceSpan, StatementAst};

type Problems = Vec<(SourceSpan, String)>;

/// Validation and lowering both use it, so that they agree.
///
/// # Errors
/// Returns every problem of the statement with its place.
pub(super) fn score_video(
    statement: &StatementAst,
) -> Result<CompiledScoreVideoOperation, Problems> {
    let StatementAst::Block {
        name, statements, ..
    } = statement
    else {
        let help = "`score video` needs a block with `require` or `record`".to_owned();
        return Err(vec![(statement.span(), help)]);
    };
    if name.as_ref().is_none_or(|name| name.value != "video") {
        let help = "only `score video` is supported".to_owned();
        return Err(vec![(statement.span(), help)]);
    }
    let mut score = CompiledScoreVideoOperation {
        require: Vec::new(),
        record: Vec::new(),
        on_low: OnLow::default(),
    };
    let mut problems = Problems::new();
    let mut on_low = None;
    for line in statements {
        let read = match line.keyword().value.as_str() {
            "require" => limit(line, &score).map(|limit| score.require.push(limit)),
            "record" => recorded(line, &score).map(|scorer| score.record.push(scorer)),
            "on_low" if on_low.is_some() => Err("`on_low` is there twice".to_owned()),
            "on_low" => {
                on_low = Some(line.span());
                consequence(line).map(|on_low| score.on_low = on_low)
            }
            other => Err(format!(
                "`score video` has no `{other}`; it has require, record and on_low"
            )),
        };
        problems.extend(read.err().map(|problem| (line.span(), problem)));
    }
    if problems.is_empty() {
        if score.require.is_empty() && score.record.is_empty() {
            let help = "`score video` needs a `require` or a `record`".to_owned();
            problems.push((statement.span(), help));
        } else if let Some(span) = on_low
            && score.require.is_empty()
        {
            let help = "`on_low` needs a `require`, because only a limit can be missed".to_owned();
            problems.push((span, help));
        }
    }
    if problems.is_empty() {
        Ok(score)
    } else {
        Err(problems)
    }
}

/// `require vmaf.average >= 93`
fn limit(
    line: &StatementAst,
    so_far: &CompiledScoreVideoOperation,
) -> Result<QualityLimit, String> {
    let limit: QualityLimit = after_keyword(line)?.parse()?;
    check_scorer_name(&limit.scorer)?;
    if let Some(scorer) = BuiltInScorer::parse(&limit.scorer) {
        limit.check(&scorer.description())?;
    }
    let same =
        |other: &&QualityLimit| (&other.scorer, &other.measure) == (&limit.scorer, &limit.measure);
    if so_far.require.iter().any(|other| same(&other)) {
        return Err(format!(
            "`{}.{}` has two limits",
            limit.scorer, limit.measure
        ));
    }
    no_record_beside_limit(so_far.record.contains(&limit.scorer), &limit.scorer)?;
    Ok(limit)
}

/// `record xpsnr`
fn recorded(line: &StatementAst, so_far: &CompiledScoreVideoOperation) -> Result<String, String> {
    let name = after_keyword(line)?;
    check_scorer_name(name)?;
    let first = name.split('.').next().unwrap_or(name);
    if first != name && BuiltInScorer::parse(first).is_some() {
        return Err(format!(
            "`record` takes a scorer and stores all its measures: write `record {first}`"
        ));
    }
    if so_far.record.iter().any(|other| other == name) {
        return Err(format!("`record {name}` is there twice"));
    }
    let with_limit = so_far.require.iter().any(|limit| limit.scorer == name);
    no_record_beside_limit(with_limit, name)?;
    Ok(name.to_owned())
}

fn no_record_beside_limit(both: bool, scorer: &str) -> Result<(), String> {
    if both {
        return Err(format!(
            "`{scorer}` has a limit, and that already records all its measures; remove `record \
             {scorer}`"
        ));
    }
    Ok(())
}

/// `on_low: review`
fn consequence(line: &StatementAst) -> Result<OnLow, String> {
    let wrong = || "`on_low` must be review or report".to_owned();
    if !matches!(line, StatementAst::Raw { .. }) {
        return Err(wrong());
    }
    match setting_value(&statement_text(line)) {
        Some("review") => Ok(OnLow::Review),
        Some("report") => Ok(OnLow::Report),
        _ => Err(wrong()),
    }
}

fn after_keyword(line: &StatementAst) -> Result<&str, String> {
    let keyword = &line.keyword().value;
    let StatementAst::Raw { text, .. } = line else {
        return Err(format!("`{keyword}` has no block"));
    };
    Ok(text.strip_prefix(keyword.as_str()).unwrap_or(text).trim())
}

#[cfg(test)]
#[path = "score_test.rs"]
mod tests;
