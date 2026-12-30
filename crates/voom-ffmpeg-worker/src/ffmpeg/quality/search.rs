//! Decides, from the numbers measured so far, what a video step with a quality target does next.
//!
//! A higher setting always means a smaller file with a lower score.

use voom_core::{EncoderDescriptor, OnConflict, QualityDomain, QualityMetric, QualityTarget};
use voom_worker_protocol::{
    EstimateOverSizeLimit, MissedTarget, OriginalKeptReason, OverSizeLimit, QualityEncode,
    QualityScores, QualityTry, Score, TargetOutOfReach, TranscodeVideoProfile,
};

const MAX_TRIES: usize = 8;
/// The largest distance between two tries while the target is not yet between two of them.
const MAX_STEP: f64 = 12.0;
/// How far the third encode may go beyond the second one. Two results that hardly differ would
/// otherwise lead to a setting that is far away.
const MAX_THIRD_STEP: u8 = 4;
/// How far the average of the whole file may be below the target, in hundredths. Samples differ
/// from the whole file by up to this much in 95 % of cases.
const TOLERATED_MISS: u32 = 50;

#[derive(Debug, Clone, Copy)]
pub(super) struct Plan {
    target: QualityTarget,
    source_bytes: u64,
    max_size_percent: Option<u32>,
    lowest: u8,
    highest: u8,
    first: u8,
    /// Loss of score per setting, in hundredths, as long as there is no measurement.
    slope: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Step {
    Try(u8),
    Encode(u8),
    Keep(OriginalKeptReason),
}

/// A finished encode of the whole file.
#[derive(Debug, Clone, Copy)]
pub(super) struct Encoded {
    pub(super) setting: u8,
    pub(super) size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    Accept,
    Again(u8),
    Keep(OriginalKeptReason),
}

/// What the tries say about one limit.
enum Boundary {
    Try(u8),
    /// The highest setting tried that is still on the good side of the limit.
    Known(Option<u8>),
}

impl Plan {
    /// `None` when the encoder has no quality setting, which profile validation rejects.
    pub(super) fn new(
        profile: &TranscodeVideoProfile,
        target: QualityTarget,
        descriptor: &EncoderDescriptor,
        source_bytes: u64,
    ) -> Option<Self> {
        let (lowest, highest) = match descriptor.quality_domain {
            QualityDomain::Crf { min, max }
            | QualityDomain::Cq { min, max }
            | QualityDomain::Qp { min, max } => (min, max),
            QualityDomain::BitrateKbps { .. } => return None,
        };
        // FFmpeg ignores 0 for this encoder and uses its default setting instead.
        let lowest = lowest.max(u8::from(descriptor.encoder == "libsvtav1"));
        // Settings that gave a VMAF near 94 in trials, and the usual loss per setting there.
        let (middle, vmaf_slope) = match descriptor.encoder {
            "hevc_nvenc" => (31.0, 75.0),
            "libsvtav1" | "libaom-av1" => (32.0, 45.0),
            _ => (25.0, 75.0),
        };
        let (centre, slope) = match target.metric {
            QualityMetric::Vmaf => (94.0, vmaf_slope),
            QualityMetric::Xpsnr => (39.0, vmaf_slope * 2.0 / 3.0),
        };
        let first = middle - (f64::from(target.average) - centre) * 100.0 / slope;
        Some(Self {
            target,
            source_bytes,
            max_size_percent: profile.max_size_percent,
            lowest,
            highest,
            first: to_setting(first, lowest, highest),
            slope,
        })
    }

    fn wanted_average(&self) -> u32 {
        u32::from(self.target.average) * 100
    }

    /// Zero if the target has no limit for the worst scenes.
    fn wanted_worst_scenes(&self) -> u32 {
        u32::from(self.target.worst_scenes.unwrap_or(0)) * 100
    }

    /// The limit in percent, unless quality goes before size.
    fn binding_percent(&self) -> Option<u32> {
        self.max_size_percent
            .filter(|_| self.target.on_conflict != OnConflict::FavorQuality)
    }

    fn is_over(&self, bytes: u64, percent: u32) -> bool {
        u128::from(bytes) * 100 > u128::from(self.source_bytes) * u128::from(percent)
    }

    /// An estimate may be a tenth over the limit before it decides against the long encode.
    fn is_clearly_over(&self, bytes: u64) -> bool {
        self.binding_percent().is_some_and(|percent| {
            u128::from(bytes) * 1000 > u128::from(self.source_bytes) * u128::from(percent) * 11
        })
    }

    pub(super) fn next(&self, tries: &[QualityTry]) -> Step {
        let Some(best) = tries.iter().min_by_key(|t| t.setting) else {
            return Step::Try(self.first);
        };
        let wanted = self.wanted_average();
        // Even better quality would only be larger.
        if best.average.0 < wanted && self.is_clearly_over(best.estimated_bytes) {
            return self.over_limit(tries, best);
        }
        let boundary = self.boundary(
            tries,
            |t| t.average.0 >= wanted,
            |t| f64::from(t.average.0),
            f64::from(wanted),
            self.slope,
        );
        match boundary {
            Boundary::Try(setting) => Step::Try(setting),
            Boundary::Known(Some(setting)) => match tries.iter().find(|t| t.setting == setting) {
                Some(chosen) if self.is_clearly_over(chosen.estimated_bytes) => {
                    self.over_limit(tries, chosen)
                }
                _ => Step::Encode(setting),
            },
            Boundary::Known(None) if self.target.on_conflict == OnConflict::FavorSize => {
                self.over_limit(tries, best)
            }
            Boundary::Known(None) => {
                Step::Keep(OriginalKeptReason::TargetOutOfReach(TargetOutOfReach {
                    best_average: tries.iter().map(|t| t.average).max().unwrap_or(Score(0)),
                    wanted_average: self.target.average,
                }))
            }
        }
    }

    /// Target and size limit cannot both be met; `measured` shows it.
    fn over_limit(&self, tries: &[QualityTry], measured: &QualityTry) -> Step {
        let Some(percent) = self.binding_percent() else {
            return Step::Encode(measured.setting);
        };
        let keep = |estimated_bytes| {
            Step::Keep(OriginalKeptReason::EstimateOverSizeLimit(
                EstimateOverSizeLimit {
                    source_bytes: self.source_bytes,
                    estimated_bytes,
                    max_size_percent: percent,
                },
            ))
        };
        if self.target.on_conflict != OnConflict::FavorSize {
            return keep(measured.estimated_bytes);
        }
        let boundary = self.boundary(
            tries,
            |t| self.is_over(t.estimated_bytes, percent),
            |t| log_size(t.estimated_bytes),
            self.log_limit(percent),
            0.1,
        );
        let last_over = match boundary {
            Boundary::Try(setting) => return Step::Try(setting),
            Boundary::Known(last_over) => last_over,
        };
        tries
            .iter()
            .filter(|t| last_over.is_none_or(|over| t.setting > over))
            .min_by_key(|t| t.setting)
            .map_or_else(
                || keep(tries.iter().map(|t| t.estimated_bytes).min().unwrap_or(0)),
                |t| Step::Encode(t.setting),
            )
    }

    fn log_limit(&self, percent: u32) -> f64 {
        log_size(self.source_bytes) + (f64::from(percent) / 100.0).ln()
    }

    /// Looks for the highest setting that `holds`. `value` falls towards `goal` as the setting
    /// rises, by about `slope` per setting.
    fn boundary(
        &self,
        tries: &[QualityTry],
        holds: impl Fn(&QualityTry) -> bool,
        value: impl Fn(&QualityTry) -> f64,
        goal: f64,
        slope: f64,
    ) -> Boundary {
        let good = tries.iter().filter(|t| holds(t)).max_by_key(|t| t.setting);
        let bad = tries
            .iter()
            .filter(|t| !holds(t) && good.is_none_or(|good| t.setting > good.setting))
            .min_by_key(|t| t.setting);
        let known = Boundary::Known(good.map(|t| t.setting));
        if tries.len() >= MAX_TRIES {
            return known;
        }
        let next = match (good, bad) {
            (Some(good), Some(bad)) => {
                if bad.setting - good.setting <= 1 {
                    return known;
                }
                let share = (value(good) - goal) / (value(good) - value(bad));
                let at = f64::from(good.setting) + share * f64::from(bad.setting - good.setting);
                to_setting(at, good.setting + 1, bad.setting - 1)
            }
            (Some(good), None) if good.setting < self.highest => {
                let step = step(tries, good, &value, goal, slope);
                to_setting(
                    f64::from(good.setting) + step,
                    good.setting + 1,
                    self.highest,
                )
            }
            (None, Some(bad)) if bad.setting > self.lowest => {
                let step = step(tries, bad, &value, goal, slope);
                to_setting(f64::from(bad.setting) - step, self.lowest, bad.setting - 1)
            }
            _ => return known,
        };
        Boundary::Try(next)
    }

    /// Decides on the size of a finished encode, before it is scored. `earlier` has the encodes of
    /// the whole file that were discarded.
    pub(super) fn judge_size(
        &self,
        tries: &[QualityTry],
        earlier: &[QualityEncode],
        encoded: Encoded,
    ) -> Verdict {
        let Some(max_size_percent) = self
            .binding_percent()
            .filter(|percent| self.is_over(encoded.size_bytes, *percent))
        else {
            return Verdict::Accept;
        };
        let limit = self.log_limit(max_size_percent);
        let next = match earlier {
            [] if self.target.on_conflict == OnConflict::FavorSize => {
                // Aim below the limit by as much as this encode went over it.
                let goal = 2.0 * limit - log_size(encoded.size_bytes);
                self.smaller(tries, encoded.setting, goal)
            }
            [first] => self.third_smaller(first, encoded, limit),
            _ => None,
        };
        if let Some(setting) = next {
            return Verdict::Again(setting);
        }
        Verdict::Keep(OriginalKeptReason::OverSizeLimit(OverSizeLimit {
            source_bytes: self.source_bytes,
            result_bytes: encoded.size_bytes,
            max_size_percent,
        }))
    }

    /// Decides on the scores of a finished encode whose size is accepted.
    pub(super) fn judge_scores(
        &self,
        tries: &[QualityTry],
        earlier: &[QualityEncode],
        encoded: Encoded,
        scores: QualityScores,
    ) -> Verdict {
        let average_miss = self.wanted_average().saturating_sub(scores.average.0);
        let worst_miss = self
            .wanted_worst_scenes()
            .saturating_sub(scores.worst_scenes.0);
        let missed = average_miss > TOLERATED_MISS || worst_miss > 0;
        if !missed || self.target.on_conflict == OnConflict::FavorSize {
            return Verdict::Accept;
        }
        let next = match earlier {
            [] => {
                let goal = f64::from(self.wanted_average() + average_miss.max(worst_miss));
                self.better(tries, encoded.setting, goal)
            }
            [first] => self.third_better(first, encoded, scores),
            _ => None,
        };
        if let Some(setting) = next {
            return Verdict::Again(setting);
        }
        Verdict::Keep(OriginalKeptReason::MissedTarget(MissedTarget {
            average: scores.average,
            wanted_average: self.target.average,
            worst_scenes: scores.worst_scenes,
            wanted_worst_scenes: self.target.worst_scenes,
        }))
    }

    /// The highest setting below `current` that should score `goal`.
    fn better(&self, tries: &[QualityTry], current: u8, goal: f64) -> Option<u8> {
        let curve = Curve::new(tries, |t| f64::from(t.average.0));
        (curve.first()..current)
            .rev()
            .find(|setting| curve.at(*setting) >= goal)
            .or_else(|| {
                let untried = curve
                    .first()
                    .min(current)
                    .saturating_sub(1)
                    .max(self.lowest);
                (untried < current).then_some(untried)
            })
    }

    /// The lowest setting above `current` that should not be larger than `goal`.
    fn smaller(&self, tries: &[QualityTry], current: u8, goal: f64) -> Option<u8> {
        let curve = Curve::new(tries, |t| log_size(t.estimated_bytes));
        (current.saturating_add(1)..=curve.last())
            .find(|setting| curve.at(*setting) <= goal)
            .or_else(|| {
                let untried = curve
                    .last()
                    .max(current)
                    .saturating_add(1)
                    .min(self.highest);
                (untried > current).then_some(untried)
            })
    }

    /// The highest setting below the second encode that should reach every wanted score, judged by
    /// the line through both encodes, unless it should be over the size limit.
    fn third_better(
        &self,
        first: &QualityEncode,
        second: Encoded,
        scores: QualityScores,
    ) -> Option<u8> {
        let first_scores = first.scores?;
        let wanted = [
            (
                self.wanted_average().saturating_sub(TOLERATED_MISS),
                first_scores.average,
                scores.average,
            ),
            (
                self.wanted_worst_scenes(),
                first_scores.worst_scenes,
                scores.worst_scenes,
            ),
        ];
        let reaches = |setting| {
            wanted.iter().all(|(goal, from, to)| {
                to.0 >= *goal
                    || on_line(
                        (first.setting, f64::from(from.0)),
                        (second.setting, f64::from(to.0)),
                        setting,
                    ) >= f64::from(*goal)
            })
        };
        let nearest = second.setting.saturating_sub(MAX_THIRD_STEP);
        let setting = (self.lowest.max(nearest)..second.setting)
            .rev()
            .find(|setting| reaches(*setting))?;
        let fits = self
            .binding_percent()
            .is_none_or(|percent| size_on_line(first, second, setting) <= self.log_limit(percent));
        fits.then_some(setting)
    }

    /// The lowest setting above the second encode that should be within the limit, judged by the
    /// line through both encodes. A first encode that scored too low is not reached again.
    fn third_smaller(&self, first: &QualityEncode, second: Encoded, limit: f64) -> Option<u8> {
        let end = if first.setting > second.setting {
            first.setting - 1
        } else {
            self.highest
                .min(second.setting.saturating_add(MAX_THIRD_STEP))
        };
        (second.setting.saturating_add(1)..=end)
            .find(|setting| size_on_line(first, second, *setting) <= limit)
    }
}

fn size_on_line(first: &QualityEncode, second: Encoded, setting: u8) -> f64 {
    on_line(
        (first.setting, log_size(first.size_bytes)),
        (second.setting, log_size(second.size_bytes)),
        setting,
    )
}

/// The value at `setting` on the line through two measurements at different settings.
fn on_line(from: (u8, f64), to: (u8, f64), setting: u8) -> f64 {
    let share = (f64::from(setting) - f64::from(from.0)) / (f64::from(to.0) - f64::from(from.0));
    from.1 + share * (to.1 - from.1)
}

/// The distance from the outermost try to the goal, by the slope between it and its neighbour.
fn step(
    tries: &[QualityTry],
    outer: &QualityTry,
    value: impl Fn(&QualityTry) -> f64,
    goal: f64,
    slope: f64,
) -> f64 {
    let measured = tries
        .iter()
        .filter(|t| t.setting != outer.setting)
        .min_by_key(|t| t.setting.abs_diff(outer.setting))
        .map(|t| {
            let distance = f64::from(t.setting) - f64::from(outer.setting);
            (value(outer) - value(t)) / distance
        })
        // A flat stretch says nothing about the distance.
        .filter(|measured| *measured > slope / 4.0);
    ((value(outer) - goal).abs() / measured.unwrap_or(slope)).clamp(1.0, MAX_STEP)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to a range of u8 first"
)]
fn to_setting(value: f64, lowest: u8, highest: u8) -> u8 {
    value.round().clamp(f64::from(lowest), f64::from(highest)) as u8
}

/// Sizes fall by about the same share per setting, so their logarithm falls evenly.
#[expect(
    clippy::cast_precision_loss,
    reason = "a rounding error of a few bytes does not matter for an estimate"
)]
fn log_size(bytes: u64) -> f64 {
    (bytes.max(1) as f64).ln()
}

/// Measured values, with straight lines between them.
struct Curve(Vec<(u8, f64)>);

impl Curve {
    fn new(tries: &[QualityTry], value: impl Fn(&QualityTry) -> f64) -> Self {
        let mut points: Vec<(u8, f64)> = tries.iter().map(|t| (t.setting, value(t))).collect();
        points.sort_by_key(|(setting, _)| *setting);
        Self(points)
    }

    fn first(&self) -> u8 {
        self.0.first().map_or(0, |(setting, _)| *setting)
    }

    fn last(&self) -> u8 {
        self.0.last().map_or(0, |(setting, _)| *setting)
    }

    /// The value at a setting between the first and the last one.
    fn at(&self, setting: u8) -> f64 {
        let after = self.0.partition_point(|(tried, _)| *tried < setting);
        match (
            after.checked_sub(1).and_then(|i| self.0.get(i)),
            self.0.get(after),
        ) {
            (_, Some((tried, value))) if *tried == setting => *value,
            (Some((low, from)), Some((high, to))) => {
                let share = f64::from(setting - low) / f64::from(high - low);
                from + share * (to - from)
            }
            (Some((_, value)), None) | (None, Some((_, value))) => *value,
            (None, None) => 0.0,
        }
    }
}

#[cfg(test)]
#[path = "search_test.rs"]
mod tests;
