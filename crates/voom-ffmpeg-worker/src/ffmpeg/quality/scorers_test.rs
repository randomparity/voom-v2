use super::*;

/// Four seconds have 100 frames.
fn video(frames: usize) -> Video {
    let duration_ms = u64::try_from(frames).unwrap() * 40;
    Video {
        frames,
        duration_ms,
    }
}

fn values(values: Values) -> BTreeMap<&'static str, i64> {
    values.map(|(name, value)| (name, value.0)).collect()
}

fn starts(scenes: &[WeakScene]) -> Vec<(u64, u64, i64)> {
    let scene = |scene: &WeakScene| (scene.start_ms, scene.length_ms, scene.value.0);
    scenes.iter().map(scene).collect()
}

#[test]
fn the_weakest_scenes_come_first_with_their_times() {
    // The rest at the end is shorter than a scene.
    let scores = [[90.0; 100], [70.0; 100], [80.0; 100]].concat();
    let scores = [scores.as_slice(), &[0.0; 50]].concat();
    let (all, scenes) = likeness(&scores, 1, video(350));
    assert_eq!(
        values(all),
        BTreeMap::from([("average", 6857), ("worst_scenes", 7000)])
    );
    assert_eq!(
        starts(&scenes),
        [(4000, 4000, 7000), (8000, 4000, 8000), (0, 4000, 9000)]
    );
}

#[test]
fn one_scene_of_twenty_may_be_worse_and_ten_are_listed() {
    let scores: Vec<f64> = (0..4000).map(|frame| f64::from(frame / 100)).collect();
    let (all, scenes) = likeness(&scores, 1, video(4000));
    assert_eq!(values(all)["worst_scenes"], 200);
    assert_eq!(scenes.len(), LISTED_SCENES);
}

#[test]
fn a_scene_has_the_same_length_when_only_every_third_frame_was_compared() {
    let (_, scenes) = likeness(&[50.0; 100], 3, video(300));
    let mut found = starts(&scenes);
    found.sort_unstable();
    assert_eq!(found.len(), 3);
    assert_eq!(found[0], (0, 3960, 5000));
    assert_eq!(found[1].0, 3960);
}

#[test]
fn a_video_without_a_whole_scene_is_one_scene() {
    let (all, scenes) = likeness(&[60.0, 70.0], 3, video(5));
    assert_eq!(values(all)["worst_scenes"], 6500);
    assert_eq!(starts(&scenes), [(0, 200, 6500)]);
    // Its length may not be known.
    let unknown = Video {
        frames: 5,
        duration_ms: 0,
    };
    let (_, scenes) = likeness(&[60.0, 70.0], 3, unknown);
    assert_eq!(starts(&scenes), [(0, 1, 6500)]);
}

#[test]
fn added_banding_is_the_difference_of_the_two_shown_values() {
    let (all, scenes) = banding(&[2.004, 6.004], &[1.0, 1.012], video(6));
    let all = values(all);
    assert_eq!(
        all,
        BTreeMap::from([("new", 400), ("original", 101), ("added", 299)])
    );
    assert_eq!(scenes[0].measure, "added");

    // The worst scene is the one with the most.
    let new = [[1.0; 34], [5.0; 34]].concat();
    let (_, scenes) = banding(&new, &[1.0; 68], video(204));
    assert!(scenes[0].start_ms > 0 && scenes[0].value > scenes[1].value);
}

#[test]
fn only_the_wanted_scores_are_read_and_banding_has_a_highest_value() {
    let folder = tempfile::tempdir().unwrap();
    let log = "Frame,cambi,vmaf,cambi_source,\n0,30.5,91.0,2.5,\n3,1.5,92.0,0.5,\n";
    std::fs::write(folder.path().join(LIBVMAF_LOG), log).unwrap();

    let both = [BuiltInScorer::Banding, BuiltInScorer::Vmaf].into();
    let frames = read_logs(folder.path(), &both, (1920, 576)).unwrap();
    assert_eq!(frames.new_banding, [24.0, 1.5]);
    assert_eq!(frames.old_banding, [2.5, 0.5]);
    assert_eq!(frames.vmaf, [91.0, 92.0]);
    assert_eq!(frames.lists().count(), 3);

    let one = read_logs(folder.path(), &[BuiltInScorer::Vmaf].into(), (1920, 576)).unwrap();
    assert_eq!(one.lists().count(), 1);
    assert!(read_logs(folder.path(), &[BuiltInScorer::Xpsnr].into(), (1920, 1080)).is_err());
    std::fs::write(folder.path().join(XPSNR_LOG), "n: 1 XPSNR y: 40.0 \n").unwrap();
    for (width, expected) in [(1920, 4000), (720, 3965)] {
        let frames =
            read_logs(folder.path(), &[BuiltInScorer::Xpsnr].into(), (width, 576)).unwrap();
        assert_eq!(mean(&frames.xpsnr), Hundredths(expected), "{width}");
    }
}

/// Each filter weighs its two videos differently, and swapped videos still give plausible values.
#[test]
fn each_filter_gets_the_videos_in_its_own_order() {
    let wanted = [BuiltInScorer::Vmaf, BuiltInScorer::Xpsnr].into();
    let (graph, outputs) = graph(&wanted, "bwdif", (1920, 1080), 4);
    assert_eq!(outputs, ["[out1]", "[out2]"]);
    for part in [
        "[0:v:0]settb",
        "split=2[new1][new2];",
        "[1:V:0]bwdif,",
        "split=2[old1][old2];",
        "[new1][old1]libvmaf=",
        "[old2]pad=",
        "[whole_old][whole_new]xpsnr=",
    ] {
        assert!(graph.contains(part), "{part}: {graph}");
    }
}
