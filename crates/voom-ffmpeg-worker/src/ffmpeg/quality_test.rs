use super::*;

#[test]
fn samples_are_spread_evenly_and_a_short_video_is_used_whole() {
    assert_eq!(samples(159_999), None);
    let samples = samples(1_200_000).unwrap();
    assert_eq!(samples.length_ms, 4000);
    assert_eq!(samples.positions_ms.len(), 20);
    assert_eq!(samples.positions_ms[..2], [28_000, 88_000]);
    assert_eq!(samples.positions_ms[19], 1_168_000);
}
