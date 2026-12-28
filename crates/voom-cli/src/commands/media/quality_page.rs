//! The HTML page of `voom quality report`.
//!
//! It is one file without scripts and without anything from elsewhere. Text from workers and file
//! names goes through [`escaped`].

use std::collections::BTreeMap;
use std::fmt::Write as _;

use voom_control_plane::file::{
    QualityCheck, QualityReport, ReportedFile, ReportedScene, ScoredMeasure, ScorerState,
};
use voom_core::JobId;
use voom_core::quality_score::{Better, QualityVerdict};

const STYLE: &str = include_str!("quality_page.css");

/// `(scorer, measure)`
type MeasureName<'a> = (&'a str, &'a str);

/// The order in which the files are listed: what needs a look comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Low,
    NotScored,
    Waiting,
    Accepted,
    Scored,
    Passed,
}

impl Status {
    fn of(check: Option<&QualityCheck>) -> Self {
        let Some(check) = check else {
            return Self::NotScored;
        };
        if check.decision.as_ref().is_some_and(|made| made.accepted) {
            return Self::Accepted;
        }
        match check.verdict {
            Some(QualityVerdict::Low) => return Self::Low,
            Some(QualityVerdict::NotScored) => return Self::NotScored,
            Some(QualityVerdict::Passed) => return Self::Passed,
            None => {}
        }
        let states = || check.scorers.iter().map(|scorer| &scorer.state);
        if states().any(|state| *state == ScorerState::Waiting) {
            Self::Waiting
        } else if states().any(|state| matches!(state, ScorerState::Scored { .. })) {
            Self::Scored
        } else {
            Self::NotScored
        }
    }

    /// Its class, sign and name.
    const fn shown(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Low => ("bad", "✕", "Too low"),
            Self::NotScored => ("warn", "!", "Not scored"),
            Self::Waiting => ("warn", "…", "Waiting for scores"),
            Self::Accepted => ("good", "✓", "Accepted by you"),
            Self::Scored => ("none", "·", "No limits"),
            Self::Passed => ("good", "✓", "Passed"),
        }
    }

    fn badge(self) -> String {
        let (class, sign, name) = self.shown();
        format!(r#"<span class="badge {class}"><i aria-hidden="true">{sign}</i>{name}</span>"#)
    }

    const fn needs_a_look(self) -> bool {
        matches!(self, Self::Low | Self::NotScored | Self::Waiting)
    }
}

pub(super) fn page(job: JobId, report: &QualityReport) -> String {
    let mut files: Vec<_> = report
        .files
        .iter()
        .map(|file| (Status::of(file.check.as_ref()), file))
        .collect();
    files.sort_by_key(|(status, _)| *status);
    let measures = all_measures(&files);
    let mut html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" \
         content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Quality report for job {job}</title><style>{STYLE}</style></head><body><main>\n\
         <h1>Quality report for job {job}</h1>\n{}{}",
        tiles(&files),
        not_converted(report.not_converted),
        job = job.0,
    );
    if !files.is_empty() {
        html.push_str(&table(&files, &measures));
        html.push_str("<h2>Weakest scenes</h2>\n");
        for (number, (status, file)) in files.iter().enumerate() {
            html.push_str(&section(number, *status, file));
        }
        html.push_str(&meanings(&measures));
    }
    html.push_str("</main></body></html>\n");
    html
}

/// What each measure means, by its name.
fn all_measures<'a>(
    files: &[(Status, &'a ReportedFile)],
) -> BTreeMap<MeasureName<'a>, &'a ScoredMeasure> {
    let checks = files.iter().filter_map(|(_, file)| file.check.as_ref());
    checks.flat_map(measures_of).collect()
}

fn measures_of(check: &QualityCheck) -> impl Iterator<Item = (MeasureName<'_>, &ScoredMeasure)> {
    check.scorers.iter().flat_map(|scorer| {
        let measures = match &scorer.state {
            ScorerState::Scored { measures, .. } => measures.as_slice(),
            ScorerState::Waiting | ScorerState::Failed { .. } => &[],
        };
        let name = scorer.scorer.as_str();
        measures.iter().map(move |m| ((name, m.name.as_str()), m))
    })
}

fn tiles(files: &[(Status, &ReportedFile)]) -> String {
    let mut html = "<div class=\"tiles\">".to_owned();
    let mut tile = |value: &str, name: &str| {
        let _ = write!(html, "<div class=\"tile\"><b>{value}</b>{name}</div>");
    };
    tile(&files.len().to_string(), "converted files");
    let total = |size: fn(&ReportedFile) -> u64| files.iter().map(|(_, file)| size(file)).sum();
    let (before, after) = (total(|f| f.original_bytes), total(|f| f.converted_bytes));
    if before > 0 {
        let sizes = format!("{} → {}", size(before), size(after));
        tile(&sizes, &format!("size, {}", change(before, after)));
    }
    let mut counts: BTreeMap<Status, usize> = BTreeMap::new();
    for (status, _) in files {
        *counts.entry(*status).or_default() += 1;
    }
    for (status, count) in counts {
        tile(&count.to_string(), &status.badge());
    }
    html.push_str("</div>\n");
    html
}

fn not_converted(files: usize) -> String {
    match files {
        0 => String::new(),
        1 => "<p class=\"sub\">One other file of the job has no converted file that is still \
              there.</p>\n"
            .to_owned(),
        _ => format!(
            "<p class=\"sub\">{files} other files of the job have no converted file that is still \
             there.</p>\n"
        ),
    }
}

fn table(
    files: &[(Status, &ReportedFile)],
    measures: &BTreeMap<MeasureName<'_>, &ScoredMeasure>,
) -> String {
    let mut html = "<div class=\"card\"><table><thead><tr><th scope=\"col\">File</th>\
                    <th scope=\"col\">Result</th><th scope=\"col\" class=\"n\">Original</th>\
                    <th scope=\"col\" class=\"n\">Converted</th>\
                    <th scope=\"col\" class=\"n\">Change</th>"
        .to_owned();
    for (scorer, measure) in measures.keys() {
        let (scorer, measure) = (escaped(scorer), escaped(measure));
        let _ = write!(
            html,
            "<th scope=\"col\" class=\"n\">{scorer}<br>{measure}</th>"
        );
    }
    html.push_str("</tr></thead><tbody>\n");
    for (number, (status, file)) in files.iter().enumerate() {
        let _ = write!(
            html,
            "<tr><td><a href=\"#f{number}\">{}</a></td><td>{}</td><td class=\"n\">{}</td>\
             <td class=\"n\">{}</td><td class=\"n\">{}</td>",
            escaped(file_name(&file.path)),
            status.badge(),
            size(file.original_bytes),
            size(file.converted_bytes),
            change(file.original_bytes, file.converted_bytes),
        );
        let found: BTreeMap<_, _> = file.check.iter().flat_map(measures_of).collect();
        for name in measures.keys() {
            let value = found.get(name).map(|measure| measure.value);
            html.push_str(&value_cell(file.check.as_ref(), *name, value));
        }
        html.push_str("</tr>\n");
    }
    html.push_str("</tbody></table></div>\n");
    html
}

/// The value with its limits, and a sign when it misses one of them.
fn value_cell(
    check: Option<&QualityCheck>,
    (scorer, measure): MeasureName<'_>,
    value: Option<f64>,
) -> String {
    let Some(value) = value else {
        return "<td class=\"n\">–</td>".to_owned();
    };
    let limits = check.into_iter().flat_map(|check| &check.limits);
    let mut misses = false;
    let mut wanted = String::new();
    for limit in limits.filter(|limit| limit.scorer == scorer && limit.measure == measure) {
        let limit_value = limit.value.decimal();
        misses |= if limit.at_least {
            value < limit_value
        } else {
            value > limit_value
        };
        let sign = if limit.at_least { "≥" } else { "≤" };
        let _ = write!(wanted, "<small>wanted {sign} {}</small>", limit.value);
    }
    if misses {
        format!(
            "<td class=\"n missed\"><span aria-hidden=\"true\">✕ </span>{value:.2}{wanted}</td>"
        )
    } else {
        format!("<td class=\"n\">{value:.2}{wanted}</td>")
    }
}

fn section(number: usize, status: Status, file: &ReportedFile) -> String {
    let mut html = format!(
        "<details id=\"f{number}\"{}><summary><span>{}</span> {}</summary>\n<p class=\"sub\">{}</p>\n",
        if status.needs_a_look() { " open" } else { "" },
        escaped(file_name(&file.path)),
        status.badge(),
        escaped(&file.path),
    );
    let mut line = |text: &str| {
        let _ = writeln!(html, "<p>{}</p>", escaped(text));
    };
    match &file.check {
        None => line("This file was not scored; `voom quality score` does it."),
        Some(check) => {
            check.missed.iter().for_each(|missed| line(missed));
            if let Some(failed) = &check.failed {
                line(failed);
            }
            for scorer in &check.scorers {
                if let ScorerState::Failed { reason } = &scorer.state
                    // A missed limit has the reason already.
                    && !check.missed.iter().any(|missed| missed.contains(reason))
                {
                    line(&format!("{} failed: {reason}", scorer.scorer));
                }
            }
            if let Some(advice) = &check.advice {
                line(advice);
            }
        }
    }
    if !file.scenes.is_empty() {
        html.push_str("<div class=\"scenes\">");
        for (index, scene) in file.scenes.iter().enumerate() {
            html.push_str(&scene_html(&format!("f{number}s{index}"), scene));
        }
        html.push_str("</div>");
    }
    html.push_str("</details>\n");
    html
}

/// Both pictures lie at the same place, so that a difference is seen when one replaces the other.
fn scene_html(id: &str, scene: &ReportedScene) -> String {
    let found = &scene.scene;
    let at = found.start_ms.saturating_add(found.length_ms / 2);
    let title = format!(
        "At {}: {} {} is {:.2}",
        clock(at),
        escaped(&scene.scorer),
        escaped(&found.measure),
        found.value
    );
    let pictures = match &scene.pictures {
        Ok(pictures) => pictures,
        Err(reason) => {
            return format!(
                "<div class=\"scene\"><p>{title}</p><p class=\"sub\">No pictures: {}</p></div>\n",
                escaped(reason)
            );
        }
    };
    let mut html = format!("<fieldset class=\"scene\"><legend>{title}</legend>");
    for (name, label) in [("original", "Original"), ("converted", "Converted")] {
        let checked = if name == "converted" { " checked" } else { "" };
        let _ = write!(
            html,
            "<input type=\"radio\" name=\"{id}\" id=\"{id}{name}\" class=\"{name}\"{checked}>\
             <label for=\"{id}{name}\">{label}</label>"
        );
    }
    let _ = writeln!(
        html,
        "<div class=\"frame\"><img class=\"original\" alt=\"Original, {title}\" \
         src=\"data:image/jpeg;base64,{}\"><img class=\"converted\" alt=\"Converted, {title}\" \
         src=\"data:image/jpeg;base64,{}\"></div></fieldset>",
        pictures.original.base64(),
        pictures.converted.base64(),
    );
    html
}

fn meanings(measures: &BTreeMap<MeasureName<'_>, &ScoredMeasure>) -> String {
    if measures.is_empty() {
        return String::new();
    }
    let mut html = "<h2>What the numbers mean</h2>\n<ul>".to_owned();
    for ((scorer, name), measure) in measures {
        let better = match measure.better {
            Better::Higher => "higher is better",
            Better::Lower => "lower is better",
        };
        let _ = writeln!(
            html,
            "<li><b>{} {}</b>, {} to {}, {better}: {}</li>",
            escaped(scorer),
            escaped(name),
            measure.min,
            measure.max,
            escaped(&measure.meaning),
        );
    }
    html.push_str(
        "</ul>\n<p class=\"sub\">The pictures are smaller and more compressed than the videos, both \
         in the same way. Fine detail and motion can only be judged in the video itself.</p>\n",
    );
    html
}

/// Text for an element or a quoted attribute. Characters that move or hide text are replaced.
fn escaped(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            '"' => safe.push_str("&quot;"),
            '\'' => safe.push_str("&#39;"),
            '\n' => safe.push('\n'),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => safe.push('\u{fffd}'),
            other if other.is_control() => safe.push('\u{fffd}'),
            other => safe.push(other),
        }
    }
    safe
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}

fn size(bytes: u64) -> String {
    let tenths = |unit: u64| {
        let tenths = (bytes + unit / 20) / (unit / 10);
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    if bytes >= 1_000_000_000 {
        format!("{} GB", tenths(1_000_000_000))
    } else {
        format!("{} MB", tenths(1_000_000))
    }
}

fn change(before: u64, after: u64) -> String {
    if before == 0 {
        return "–".to_owned();
    }
    let difference = u128::from(before.abs_diff(after));
    let percent = (difference * 100 + u128::from(before) / 2) / u128::from(before);
    format!(
        "{percent}\u{a0}% {}",
        if after > before { "more" } else { "less" }
    )
}

#[cfg(test)]
#[path = "quality_page_test.rs"]
mod tests;
