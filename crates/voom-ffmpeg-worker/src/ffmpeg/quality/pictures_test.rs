use super::*;

#[test]
fn the_wanted_time_is_between_two_pictures() {
    // Picture 100 of 25 a second is at 4 s.
    assert_eq!(offset_us(4000, Some((25, 1))), 3_980_000);
    assert_eq!(offset_us(4039, Some((25, 1))), 3_980_000);
    assert_eq!(offset_us(4000, Some((24000, 1001))), 3_941_437);
    assert_eq!(offset_us(0, Some((25, 1))), -20_000);
    assert_eq!(offset_us(4000, None), 3_980_000);
    assert_eq!(offset_us(4000, Some((0, 1))), 3_980_000);
    assert_eq!(offset_us(u64::MAX, Some((25, 1))), i64::MAX / 4);
}

#[test]
fn times_are_read_and_written_exactly() {
    let printed = "frame:0    pts:95443717689 pts_time:95443.7\nlavfi.signalstats.YMIN=16\n";
    assert_eq!(first_time(printed), Some(95_443_717_689));
    assert_eq!(first_time(""), None);
    assert_eq!(seconds(95_443_717_689), "95443.717689");
    assert_eq!(seconds(-20_000), "-0.020000");
}
