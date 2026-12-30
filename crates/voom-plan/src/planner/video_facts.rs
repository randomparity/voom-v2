//! Facts about the primary video stream that policy conditions can test.

use serde_json::Value;
use voom_policy::{ComparisonOp, MediaSnapshotInput};

use super::remux::is_cover_art;

/// A non-negative fraction. Decimal literals and frame rates are compared exactly.
#[derive(Debug, Clone, Copy)]
pub(super) struct Ratio {
    numerator: u128,
    denominator: u128,
}

impl std::fmt::Display for Ratio {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}/{}", self.numerator, self.denominator)
    }
}

impl Ratio {
    pub(super) fn whole(value: u64) -> Self {
        Self {
            numerator: u128::from(value),
            denominator: 1,
        }
    }

    /// Whether this is 29.97 frames per second. Files state it in slightly different ways.
    pub(super) fn is_ntsc_video(&self) -> bool {
        let rate = self.numerator.saturating_mul(1000);
        let at = |thousandths: u128| self.denominator.saturating_mul(thousandths);
        (at(29_960)..=at(29_980)).contains(&rate)
    }

    /// Parses `12.5`; the policy compiler bounds the number of digits.
    pub(super) fn from_decimal(text: &str) -> Option<Self> {
        let (whole, fraction) = text.split_once('.')?;
        let digits = u32::try_from(fraction.len()).ok()?;
        Some(Self {
            numerator: format!("{whole}{fraction}").parse().ok()?,
            denominator: 10_u128.checked_pow(digits)?,
        })
    }

    fn from_fraction(text: &str) -> Option<Self> {
        let (numerator, denominator) = text.split_once('/')?;
        Self::new(numerator.parse().ok()?, denominator.parse().ok()?)
    }

    fn new(numerator: u128, denominator: u128) -> Option<Self> {
        (numerator > 0 && denominator > 0).then_some(Self {
            numerator,
            denominator,
        })
    }

    /// `None` when the operator does not apply to numbers or the values are too large.
    pub(super) fn compare(self, op: ComparisonOp, other: Self) -> Option<bool> {
        let left = self.numerator.checked_mul(other.denominator)?;
        let right = other.numerator.checked_mul(self.denominator)?;
        match op {
            ComparisonOp::Eq => Some(left == right),
            ComparisonOp::Ne => Some(left != right),
            ComparisonOp::Lt => Some(left < right),
            ComparisonOp::Lte => Some(left <= right),
            ComparisonOp::Gt => Some(left > right),
            ComparisonOp::Gte => Some(left >= right),
            ComparisonOp::Contains | ComparisonOp::Matches => None,
        }
    }
}

pub(super) fn primary_video_stream(snapshot: &MediaSnapshotInput) -> Option<&Value> {
    snapshot
        .stream_summary
        .get("streams")
        .and_then(Value::as_array)?
        .iter()
        .find(|stream| {
            stream.get("kind").and_then(Value::as_str) == Some("video") && !is_cover_art(stream)
        })
}

pub(super) fn hdr(snapshot: &MediaSnapshotInput) -> Option<&str> {
    snapshot.hdr.as_deref().or_else(|| {
        primary_video_stream(snapshot)?
            .get("hdr_format")
            .and_then(Value::as_str)
    })
}

pub(super) fn interlaced(snapshot: &MediaSnapshotInput) -> Option<bool> {
    primary_video_stream(snapshot)?
        .get("interlaced")
        .and_then(Value::as_bool)
}

pub(super) fn bit_depth(snapshot: &MediaSnapshotInput) -> Option<u64> {
    primary_video_stream(snapshot)?
        .get("pixel_format")
        .and_then(Value::as_str)
        .and_then(voom_core::pixel_format_bit_depth)
        .map(u64::from)
}

pub(super) fn stream_bitrate(snapshot: &MediaSnapshotInput) -> Option<u64> {
    primary_video_stream(snapshot)?
        .get("bit_rate")
        .and_then(Value::as_u64)
}

pub(super) fn frame_rate(snapshot: &MediaSnapshotInput) -> Option<Ratio> {
    primary_video_stream(snapshot)?
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .and_then(Ratio::from_fraction)
}

pub(super) fn bits_per_pixel(snapshot: &MediaSnapshotInput) -> Option<Ratio> {
    let rate = frame_rate(snapshot)?;
    let pixels = u128::from(snapshot.width?).checked_mul(u128::from(snapshot.height?))?;
    Ratio::new(
        u128::from(stream_bitrate(snapshot)?).checked_mul(rate.denominator)?,
        pixels.checked_mul(rate.numerator)?,
    )
}
