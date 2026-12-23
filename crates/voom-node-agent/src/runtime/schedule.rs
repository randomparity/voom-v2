use std::time::Duration;

use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng, TryRngCore};
use voom_core::VoomError;

pub(super) fn schedule_rng_from<R>(source: &mut R) -> Result<StdRng, VoomError>
where
    R: TryRngCore,
{
    StdRng::try_from_rng(source).map_err(|error| {
        VoomError::Internal(format!(
            "seed node-agent schedule RNG from OS entropy: {error}"
        ))
    })
}

pub(super) fn derive_schedule_rng(parent: &mut StdRng) -> StdRng {
    StdRng::from_rng(parent)
}

pub(super) fn acquisition_poll_delay(interval: Duration, rng: &mut impl Rng) -> Duration {
    centered_jitter(interval, rng)
}

pub(crate) fn centered_jitter(interval: Duration, rng: &mut impl Rng) -> Duration {
    let half = interval / 2;
    let lower = half.as_nanos();
    let upper = interval.saturating_add(half).as_nanos();
    duration_from_nanos(rng.random_range(lower..=upper))
}

pub(super) fn duration_from_nanos(nanos: u128) -> Duration {
    const NANOS_PER_SECOND: u128 = 1_000_000_000;
    let seconds = u64::try_from(nanos / NANOS_PER_SECOND).unwrap_or(u64::MAX);
    let subsecond = u32::try_from(nanos % NANOS_PER_SECOND).unwrap_or(999_999_999);
    Duration::new(seconds, subsecond)
}

pub(super) fn duration_seconds_i64(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

pub(crate) fn duration_millis_u32(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

pub(crate) fn new_key(prefix: &str) -> String {
    format!("{prefix}-{}", random_hex(16))
}

pub(super) fn random_hex(byte_count: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0_u8; byte_count];
    StdRng::from_os_rng().fill_bytes(&mut bytes);
    let mut encoded = String::with_capacity(byte_count * 2);
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}
