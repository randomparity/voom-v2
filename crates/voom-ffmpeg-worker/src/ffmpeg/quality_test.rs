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

#[test]
fn the_compared_size_is_that_of_the_scaled_picture() {
    let uhd = (3840, 2160);
    for (source, max_width, max_height, size, model) in [
        (uhd, None, None, uhd, "vmaf_4k_v0.6.1"),
        (uhd, Some(1920), None, (1920, 1080), "vmaf_v0.6.1"),
        (uhd, None, Some(1080), (1920, 1080), "vmaf_v0.6.1"),
        (
            (3840, 1600),
            Some(1920),
            Some(1080),
            (1920, 800),
            "vmaf_v0.6.1",
        ),
        (
            (1440, 1080),
            Some(1280),
            Some(720),
            (960, 720),
            "vmaf_v0.6.1",
        ),
        ((1998, 1080), Some(1920), None, (1920, 1038), "vmaf_v0.6.1"),
        ((721, 577), Some(1920), None, (721, 577), "vmaf_v0.6.1"),
    ] {
        assert_eq!(
            voom_core::capped_video_size(source, max_width, max_height),
            size
        );
        assert_eq!(score::vmaf_model(size.0, size.1), model);
    }
}
