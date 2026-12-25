use super::*;

async fn seeded_repo() -> (SqliteVideoProfileRepo, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    (SqliteVideoProfileRepo::new(pool.into()), tmp)
}

fn inline_av1_settings() -> VideoProfileSettings {
    VideoProfileSettings {
        encoder: "libsvtav1".to_owned(),
        crf: Some(28),
        cq: None,
        qp: None,
        bitrate_kbps: None,
        preset: Some("6".to_owned()),
        tune: None,
        codec_profile: None,
        codec_level: None,
        pixel_format: None,
        max_width: None,
        max_height: None,
        output_container: Some("mp4".to_owned()),
        copy_compatible: None,
        decode: voom_core::VideoDecodeMode::default(),
        deinterlace: voom_core::DeinterlaceMode::Off,
        tuning: voom_core::EncoderTuning::default(),
        encoder_options: voom_core::EncoderOptions::default(),
        max_size_percent: None,
        gpu_first: false,
        quality_target: None,
    }
}

#[tokio::test]
async fn resolves_named_profile_to_typed_settings() {
    let (repo, _tmp) = seeded_repo().await;
    let resolved = resolve_video_profile_ref(
        &repo,
        &voom_policy::VideoProfileRef::Named("hevc-archive".to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(resolved.profile.name, "hevc-archive");
    assert_eq!(
        resolved.profile.pixel_format.as_deref(),
        Some("yuv420p10le")
    );
    assert_eq!(resolved.output_container, "mkv");
}

#[tokio::test]
async fn unknown_named_profile_is_config_invalid() {
    let (repo, _tmp) = seeded_repo().await;
    let err = resolve_video_profile_ref(
        &repo,
        &voom_policy::VideoProfileRef::Named("nope".to_owned()),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "CONFIG_INVALID");
}

#[tokio::test]
async fn descriptor_invalid_named_profile_is_config_invalid() {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    // crf 60 passes the migration's coarse `crf >= 0` CHECK but exceeds
    // libx265's descriptor crf_max (51): a row the SQL constraints accept yet
    // the encoder descriptor refuses.
    sqlx::query(
        "INSERT INTO video_profiles \
         (id, name, target_codec, encoder, crf, preset, output_container, copy_compatible) \
         VALUES ('vp-bad-crf', 'bad-crf', 'hevc', 'libx265', 60, 'medium', 'mkv', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let repo = SqliteVideoProfileRepo::new(pool.into());

    let err = resolve_video_profile_ref(
        &repo,
        &voom_policy::VideoProfileRef::Named("bad-crf".to_owned()),
    )
    .await
    .unwrap_err();

    assert_eq!(err.code(), "CONFIG_INVALID");
    assert!(err.to_string().contains("crf=Some(60)"));
}

#[tokio::test]
async fn inline_profile_gets_synthetic_identity() {
    let (repo, _tmp) = seeded_repo().await;
    let settings = inline_av1_settings(); // libsvtav1, crf 28, preset 6, mp4
    let resolved = resolve_video_profile_ref(
        &repo,
        &voom_policy::VideoProfileRef::Inline(Box::new(settings)),
    )
    .await
    .unwrap();
    assert!(resolved.profile.name.starts_with("inline-"));
    assert_eq!(resolved.profile.target_codec, "av1");
    assert_eq!(resolved.output_container, "mp4");
}

#[test]
fn offline_resolution_rejects_named_profile_nested_in_rules() {
    let mut policy = voom_policy::compile_policy(
        "policy \"nested named\" { phase normalize { rules first { \
         rule \"encode\" when video.width >= 1 { transcode video to hevc } } } }",
    )
    .unwrap()
    .policy;

    let error = resolve_inline_profiles_in_policy(&mut policy).unwrap_err();

    assert_eq!(error.code(), "CONFIG_INVALID");
    assert!(error.to_string().contains("default-hevc"));
}

#[test]
fn inline_settings_reach_the_profile_that_the_planner_reads() {
    for (setting, expected, b_frames) in [
        ("deinterlace: auto", voom_core::DeinterlaceMode::Auto, None),
        ("deinterlace: off", voom_core::DeinterlaceMode::Off, None),
        ("b_frames: 2", voom_core::DeinterlaceMode::Off, Some(2)),
        ("", voom_core::DeinterlaceMode::Off, None),
    ] {
        let mut policy = voom_policy::compile_policy(&format!(
            r#"policy "p" {{ phase v {{ transcode video to hevc {{
                encoder: libx265 preset: medium crf: 20 {setting}
                encoder_options {{ "psy-rd": "1.5" }}
            }} }} }}"#
        ))
        .unwrap()
        .policy;
        resolve_inline_profiles_in_policy(&mut policy).unwrap();

        let voom_policy::CompiledOperation::TranscodeVideo(operation) =
            &policy.phases[0].operations[0]
        else {
            unreachable!("the phase transcodes video");
        };
        let resolved = operation.resolved_profile.as_ref().unwrap();
        assert_eq!(resolved.deinterlace, expected, "{setting}");
        assert_eq!(resolved.tuning.b_frames, b_frames, "{setting}");
        assert_eq!(resolved.encoder_options.get("psy-rd"), Some("1.5"));
    }
}

#[test]
fn an_inline_size_limit_reaches_the_profile_that_the_worker_gets() {
    for (setting, expected) in [
        ("max_size_percent: 80", Some(80)),
        ("max_size_percent: none", None),
        ("", None),
    ] {
        let mut policy = voom_policy::compile_policy(&format!(
            "policy \"p\" {{ phase v {{ transcode video to hevc {{ \
             encoder: libx265 preset: medium crf: 20 {setting} }} }} }}"
        ))
        .unwrap()
        .policy;
        resolve_inline_profiles_in_policy(&mut policy).unwrap();

        let voom_policy::CompiledOperation::TranscodeVideo(operation) =
            &policy.phases[0].operations[0]
        else {
            unreachable!("the phase transcodes video");
        };
        let resolved = operation.resolved_profile.as_ref().unwrap();
        assert_eq!(resolved.max_size_percent, expected, "{setting}");
    }
}

#[test]
fn an_inline_quality_target_reaches_the_worker_with_a_size_limit() {
    for (limit, expected) in [
        ("", Some(100)),
        ("max_size_percent: 80", Some(80)),
        ("max_size_percent: none", None),
    ] {
        let mut policy = voom_policy::compile_policy(&format!(
            "policy \"p\" {{ phase v {{ transcode video to hevc {{ \
             encoder: libx265 preset: medium on_conflict: favor_quality {limit} \
             quality_target {{ metric: xpsnr average: 40 worst_scenes: 36 }} }} }} }}"
        ))
        .unwrap()
        .policy;
        resolve_inline_profiles_in_policy(&mut policy).unwrap();

        let voom_policy::CompiledOperation::TranscodeVideo(operation) =
            &policy.phases[0].operations[0]
        else {
            unreachable!("the phase transcodes video");
        };
        let resolved = operation.resolved_profile.as_ref().unwrap();
        assert_eq!(resolved.max_size_percent, expected, "{limit}");
        assert_eq!(
            resolved.quality_target,
            Some(voom_core::QualityTarget {
                metric: voom_core::QualityMetric::Xpsnr,
                average: 40,
                worst_scenes: Some(36),
                on_conflict: voom_core::OnConflict::FavorQuality,
            })
        );
        assert_eq!(resolved.crf, None);
    }
}
