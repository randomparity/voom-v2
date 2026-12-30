use crate::compiled::CompiledOperation;
use crate::{VideoProfileRef, VideoProfileSettings, compile_policy};

fn video_step(settings: &str) -> VideoProfileSettings {
    let policy = compile_policy(&format!(
        "policy \"p\" {{ phase a {{ transcode video to hevc {{ {settings} }} }} }}"
    ))
    .unwrap_or_else(|error| unreachable!("{settings}: {error:?}"))
    .policy;
    let CompiledOperation::TranscodeVideo(step) = &policy.phases[0].operations[0] else {
        unreachable!("the policy has a video step")
    };
    let VideoProfileRef::Inline(inline) = &step.profile else {
        unreachable!("the step states its settings")
    };
    inline.as_ref().clone()
}

#[test]
fn a_goal_is_the_same_as_the_settings_it_stands_for() {
    for (goal, written_out) in [
        (
            "goal: balanced",
            "encoder: libx265 preset: medium deinterlace: auto max_size_percent: 80 \
             quality_target { average: 94 worst_scenes: 88 }",
        ),
        (
            "goal: archive",
            "encoder: libx265 preset: medium deinterlace: auto max_size_percent: 90 \
             quality_target { average: 96 worst_scenes: 92 }",
        ),
        (
            "goal: \"compact\"",
            "encoder: libx265 preset: medium deinterlace: auto max_size_percent: 70 \
             quality_target { average: 91 worst_scenes: 84 }",
        ),
        (
            "goal: balanced quality_target { metric: xpsnr average: 40 }",
            "encoder: libx265 preset: medium deinterlace: auto max_size_percent: 80 \
             quality_target { metric: xpsnr average: 40 }",
        ),
        (
            "max_size_percent: none deinterlace: off on_conflict: favor_quality goal: balanced",
            "encoder: libx265 preset: medium deinterlace: off max_size_percent: none \
             on_conflict: favor_quality quality_target { average: 94 worst_scenes: 88 }",
        ),
        (
            "goal: balanced deinterlace: film",
            "encoder: libx265 preset: medium deinterlace: film max_size_percent: 80 \
             quality_target { average: 94 worst_scenes: 88 }",
        ),
        (
            "goal: balanced b_frames: 3 pixel_format: yuv420p10le",
            "encoder: libx265 preset: medium deinterlace: auto max_size_percent: 80 \
             b_frames: 3 pixel_format: yuv420p10le \
             quality_target { average: 94 worst_scenes: 88 }",
        ),
    ] {
        let mut expected = video_step(written_out);
        assert!(!expected.gpu_first, "{written_out}");
        expected.gpu_first = true;
        assert_eq!(video_step(goal), expected, "{goal}");
    }
}

#[test]
fn a_goal_with_an_encoder_uses_only_that_encoder() {
    let target = "deinterlace: auto max_size_percent: 80 \
                  quality_target { average: 94 worst_scenes: 88 }";
    for (goal, written_out) in [
        (
            "goal: balanced encoder: libx265",
            "encoder: libx265 preset: medium",
        ),
        (
            "goal: balanced encoder: hevc_nvenc",
            "encoder: hevc_nvenc preset: p5",
        ),
        (
            "goal: balanced encoder: hevc_nvenc preset: p7 decode: nvidia tune: uhq",
            "encoder: hevc_nvenc preset: p7 decode: nvidia tune: uhq",
        ),
        (
            "goal: balanced encoder: libx265 encoder_options { \"sao\": \"0\" }",
            "encoder: libx265 preset: medium encoder_options { \"sao\": \"0\" }",
        ),
        ("goal: balanced encoder: hevc_vaapi", "encoder: hevc_vaapi"),
    ] {
        let expected = video_step(&format!("{written_out} {target}"));
        assert_eq!(video_step(goal), expected, "{goal}");
    }
}

#[test]
fn a_policy_without_a_goal_is_stored_as_before() {
    let settings = video_step("encoder: libx265 crf: 23 preset: medium");
    let stored = serde_json::to_value(&settings).unwrap();
    assert!(stored.get("gpu_first").is_none(), "{stored}");
}
