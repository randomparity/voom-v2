use super::*;

#[test]
fn reading_starts_between_two_pictures_and_two_before_the_wanted_one() {
    // Picture 100 of 25 a second is at 4 s, so the first picture read is number 99.
    assert_eq!(seek_before(4000, Some((25, 1))), "3.940000");
    assert_eq!(seek_before(4039, Some((25, 1))), "3.940000");
    assert_eq!(seek_before(4000, Some((24000, 1001))), "3.899729");
    // There is always one to skip.
    assert_eq!(seek_before(0, Some((25, 1))), "0.020000");
    assert_eq!(seek_before(4000, None), "3.940000");
    assert_eq!(seek_before(4000, Some((0, 1))), "3.940000");
}
