use crate::{CompiledCondition, CompiledOperation, TrackFilter};

use super::*;

#[test]
fn compatibility_operations_are_strict() {
    for source in [
        "policy \"p\" { phase a { ensure audio compatibility } }",
        "policy \"p\" { phase a { place audio compatibility } }",
        "policy \"p\" { phase a { ensure audio compatibility place audio compatibility } }",
        "policy \"p\" { phase a { when media.container == mkv { ensure audio compatibility } } }",
    ] {
        assert!(
            compile_policy(source).is_ok(),
            "valid compatibility policy: {source}"
        );
    }
    for operation in [
        "ensure audio compatibility extra",
        "place audio compatibility where commentary",
        "ensure video compatibility",
        "place audio",
        "ensure audio compatibility { codec aac }",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ {operation} }} }}");
        assert!(
            compile_policy(&source).is_err(),
            "invalid bounded operation: {operation}"
        );
    }
}

#[test]
fn compile_policy_preserves_sprint12_video_hevc_transcode() {
    let out = compile_policy("policy \"p\" { phase a { transcode video to hevc } }").unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        CompiledOperation::TranscodeVideo(crate::compiled::CompiledTranscodeVideoOperation {
            target_codec: "hevc".to_owned(),
            container: "mkv".to_owned(),
            profile: crate::VideoProfileRef::Named("default-hevc".to_owned()),
            resolved_profile: None,
        })
    );
}

#[test]
fn compile_policy_lowers_defaults_where_to_filter_addressed_default() {
    let out = compile_policy(
        "policy \"p\" { phase a { \
         defaults audio where language in [\"eng\"] and not commentary \
         } }",
    )
    .unwrap();

    let CompiledOperation::SetDefaults(crate::compiled::CompiledSetDefaultsOperation {
        target,
        strategy,
        filter: Some(TrackFilter::And(crate::compiled::AndTrackFilter { filters })),
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected filter-addressed default");
    };

    assert_eq!(*target, crate::TrackTarget::Audio);
    // In filter mode the strategy is inert (ADR 0023): lowered to Preserve so
    // an unresolved filter never applies a group-wide default.
    assert_eq!(*strategy, crate::DefaultStrategy::Preserve);
    assert_eq!(filters.len(), 2);
}

#[test]
fn compile_policy_keeps_strategy_default_without_filter() {
    let out = compile_policy("policy \"p\" { phase a { defaults audio first } }").unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        CompiledOperation::SetDefaults(crate::compiled::CompiledSetDefaultsOperation {
            target: crate::TrackTarget::Audio,
            strategy: crate::DefaultStrategy::First,
            filter: None,
        })
    );
}

#[test]
fn compile_policy_lowers_order_tracks_where_to_head_filter() {
    let out = compile_policy(
        "policy \"p\" { phase a { order tracks [video, audio] where language in [\"eng\"] } }",
    )
    .unwrap();

    let CompiledOperation::ReorderTracks(crate::compiled::CompiledReorderTracksOperation {
        targets,
        head_filter:
            Some(TrackFilter::LanguageIn(crate::compiled::LanguageInTrackFilter { values })),
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected head-filter reorder");
    };

    assert_eq!(targets.len(), 2);
    assert_eq!(values, &["eng".to_owned()]);
}

#[test]
fn compile_policy_keeps_group_order_without_head_filter() {
    let out = compile_policy("policy \"p\" { phase a { order tracks [video, audio] } }").unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        CompiledOperation::ReorderTracks(crate::compiled::CompiledReorderTracksOperation {
            targets: vec![crate::TrackTarget::Video, crate::TrackTarget::Audio],
            head_filter: None,
        })
    );
}

#[test]
fn compile_policy_produces_phase_order() {
    let out = compile_policy("policy \"p\" { phase a {} phase b { depends_on: [a] } }").unwrap();
    assert_eq!(out.policy.phase_order, ["a", "b"]);
}

#[test]
fn compile_policy_topologically_sorts_phase_order() {
    let out = compile_policy("policy \"p\" { phase b { depends_on: [a] } phase a {} }").unwrap();

    assert_eq!(out.policy.phase_order, ["a", "b"]);
}

#[test]
fn compile_policy_lowers_published_run_if_triggers_to_typed_gates() {
    let out = compile_policy(
        "policy \"p\" { \
         phase inspect {} \
         phase normalize { depends_on: [inspect] run_if completed inspect } \
         phase organize { depends_on: [normalize] run_if modified normalize } \
         }",
    )
    .unwrap();

    assert_eq!(
        out.policy.phases[1].run_if,
        Some(crate::CompiledRunIf {
            trigger: crate::RunIfTrigger::Completed,
            phase: "inspect".to_owned(),
        })
    );
    assert_eq!(
        out.policy.phases[2].run_if,
        Some(crate::CompiledRunIf {
            trigger: crate::RunIfTrigger::Modified,
            phase: "normalize".to_owned(),
        })
    );
}

#[test]
fn compile_policy_rejects_run_if_reference_that_is_not_a_predecessor() {
    let error = compile_policy(
        "policy \"p\" { \
         phase first { run_if completed second } \
         phase second {} \
         }",
    )
    .unwrap_err();

    assert!(
        error
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "unknown_phase_reference")
    );
}

#[test]
fn compile_policy_lowers_negated_exists_phase_skip_condition() {
    let out = compile_policy("policy \"p\" { phase a { skip when not exists audio } }").unwrap();

    assert_eq!(
        out.policy.phases[0].skip_if,
        Some(CompiledCondition::Not(
            crate::compiled::CompiledNotCondition {
                inner: Box::new(CompiledCondition::Exists(
                    crate::compiled::CompiledExistsCondition {
                        target: crate::TrackTarget::Audio,
                        filter: None,
                    }
                )),
            }
        ))
    );
}

#[test]
fn compile_policy_lowers_count_phase_skip_condition() {
    let out = compile_policy("policy \"p\" { phase a { skip when count audio < 2 } }").unwrap();

    assert_eq!(
        out.policy.phases[0].skip_if,
        Some(CompiledCondition::Count(
            crate::compiled::CompiledCountCondition {
                target: crate::TrackTarget::Audio,
                op: crate::ComparisonOp::Lt,
                value: 2,
            }
        ))
    );
}

#[test]
fn compile_policy_preserves_boolean_track_filters() {
    let out = compile_policy(
        "policy \"p\" { phase a { keep audio where language in [\"eng\"] or commentary } }",
    )
    .unwrap();
    let CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
        filter: Some(TrackFilter::Or(crate::compiled::OrTrackFilter { filters })),
        ..
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected boolean track filter");
    };

    assert_eq!(filters.len(), 2);
    assert!(matches!(
        filters[0],
        TrackFilter::LanguageIn(crate::compiled::LanguageInTrackFilter { .. })
    ));
    assert!(matches!(
        filters[1],
        TrackFilter::Commentary(crate::compiled::CommentaryTrackFilter {})
    ));
}

#[test]
fn compile_policy_preserves_quoted_title_filter_with_boolean_words() {
    let out = compile_policy(
        "policy \"p\" { phase a { keep subtitle where title contains \"Director or Commentary\" } }",
    )
    .unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        crate::CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
            target: crate::TrackTarget::Subtitle,
            filter: Some(crate::TrackFilter::TitleContains(
                crate::compiled::TitleContainsTrackFilter {
                    value: "Director or Commentary".to_owned(),
                }
            )),
        })
    );
}

#[test]
fn compile_policy_preserves_boolean_conditions() {
    let out = compile_policy(
        "policy \"p\" { phase a { when exists audio or exists subtitle { container mkv } } }",
    )
    .unwrap();
    let CompiledOperation::Conditional(crate::compiled::CompiledConditionalOperation {
        condition: CompiledCondition::Or(crate::compiled::CompiledOrCondition { conditions }),
        ..
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected boolean condition");
    };

    assert_eq!(conditions.len(), 2);
    assert!(matches!(
        conditions[0],
        CompiledCondition::Exists(crate::compiled::CompiledExistsCondition { .. })
    ));
    assert!(matches!(
        conditions[1],
        CompiledCondition::Exists(crate::compiled::CompiledExistsCondition { .. })
    ));
}

#[test]
fn compile_policy_preserves_parenthesized_boolean_conditions() {
    let out = compile_policy(
        "policy \"p\" { phase a { when (exists audio or exists subtitle) and count audio > 0 { container mkv } } }",
    )
    .unwrap();
    let CompiledOperation::Conditional(crate::compiled::CompiledConditionalOperation {
        condition: CompiledCondition::And(crate::compiled::CompiledAndCondition { conditions }),
        ..
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected parenthesized boolean condition");
    };

    assert_eq!(conditions.len(), 2);
    assert!(matches!(
        conditions[0],
        CompiledCondition::Or(crate::compiled::CompiledOrCondition { .. })
    ));
    assert_eq!(
        conditions[1],
        CompiledCondition::Count(crate::compiled::CompiledCountCondition {
            target: crate::TrackTarget::Audio,
            op: crate::ComparisonOp::Gt,
            value: 0,
        })
    );
}

#[test]
fn compile_policy_preserves_parenthesized_boolean_track_filters() {
    let out = compile_policy(
        "policy \"p\" { phase a { \
         keep audio where (language in [\"eng\"] or commentary) and not forced \
         } }",
    )
    .unwrap();
    let CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
        filter: Some(TrackFilter::And(crate::compiled::AndTrackFilter { filters })),
        ..
    }) = &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected parenthesized boolean track filter");
    };

    assert_eq!(filters.len(), 2);
    assert!(matches!(
        filters[0],
        TrackFilter::Or(crate::compiled::OrTrackFilter { .. })
    ));
    assert!(matches!(
        filters[1],
        TrackFilter::Not(crate::compiled::NotTrackFilter { .. })
    ));
}

#[test]
fn compile_policy_preserves_quoted_condition_comparison_value() {
    let out = compile_policy(
        "policy \"p\" { phase a { when video.title contains \"Director or Commentary\" { clear_tags } } }",
    )
    .unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        CompiledOperation::Conditional(crate::compiled::CompiledConditionalOperation {
            condition: CompiledCondition::FieldComparison(
                crate::compiled::CompiledFieldComparisonCondition {
                    path: vec!["video".to_owned(), "title".to_owned()],
                    op: crate::ComparisonOp::Contains,
                    value: crate::CompiledValue::String(crate::compiled::CompiledStringValue {
                        value: "Director or Commentary".to_owned(),
                    }),
                }
            ),
            operations: vec![CompiledOperation::ClearTags(
                crate::compiled::CompiledClearTagsOperation {}
            )],
        })
    );
}

#[test]
fn compile_policy_preserves_channel_count_track_filter() {
    let out =
        compile_policy("policy \"p\" { phase a { keep audio where channels >= 6 } }").unwrap();

    assert_eq!(
        out.policy.phases[0].operations[0],
        CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
            target: crate::TrackTarget::Audio,
            filter: Some(TrackFilter::Channels(
                crate::compiled::ChannelsTrackFilter {
                    op: crate::ComparisonOp::Gte,
                    value: 6,
                }
            )),
        })
    );
}

#[test]
fn compile_policy_preserves_quoted_tag_value_with_dot_as_string() {
    let out =
        compile_policy("policy \"p\" { phase a { set_tag \"title\" \"Movie.Name\" } }").unwrap();
    let CompiledOperation::SetTag(crate::compiled::CompiledSetTagOperation { value, .. }) =
        &out.policy.phases[0].operations[0]
    else {
        unreachable!("expected set_tag operation");
    };

    assert_eq!(
        *value,
        crate::CompiledValue::String(crate::compiled::CompiledStringValue {
            value: "Movie.Name".to_owned()
        })
    );
}

// ---- Issue #271: V1 grammar conformance ----------------------------------
//
// Each production below is quoted verbatim from the DSL V1 grammar in
// docs/specs/voom-control-plane-design.md (lines 640-692). The suite pins the
// three forms fixed by #271 (`language == <token>`, the `media.*` field-path
// root, and the optional `where` on transcode/extract audio) plus the
// already-working productions, so grammar drift in either direction fails a
// test. `verify artifact` is covered by the #273 forms below.

/// Diagnostic codes produced by a policy that fails to compile.
fn compile_error_codes(source: &str) -> Vec<String> {
    let err = compile_policy(source).unwrap_err();
    err.diagnostics.into_iter().map(|d| d.code).collect()
}

/// Assert a policy body compiles with no diagnostics at all.
fn assert_compiles_clean(body: &str) {
    let source = format!("policy \"p\" {{ phase a {{ {body} }} }}");
    let out = compile_policy(&source)
        .unwrap_or_else(|err| panic!("`{body}` failed to compile: {:?}", err.diagnostics));
    assert!(
        out.diagnostics.is_empty(),
        "`{body}` compiled with diagnostics: {:?}",
        out.diagnostics
    );
}

fn single_op(body: &str) -> CompiledOperation {
    let source = format!("policy \"p\" {{ phase a {{ {body} }} }}");
    compile_policy(&source)
        .unwrap_or_else(|err| panic!("`{body}` failed to compile: {:?}", err.diagnostics))
        .policy
        .phases[0]
        .operations[0]
        .clone()
}

// Form 1 — `language == <quoted-token>` (track-filter).

#[test]
fn conformance_language_equals_lowers_to_single_language_in() {
    assert_eq!(
        single_op("keep audio where language == \"eng\""),
        CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
            target: crate::TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                crate::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned()],
                }
            )),
        })
    );
}

#[test]
fn conformance_quoted_filter_lists_lower_without_quote_characters() {
    assert_eq!(
        single_op("keep audio where language in [\"eng\", \"und\"]"),
        CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
            target: crate::TrackTarget::Audio,
            filter: Some(TrackFilter::LanguageIn(
                crate::compiled::LanguageInTrackFilter {
                    values: vec!["eng".to_owned(), "und".to_owned()],
                }
            )),
        })
    );
    assert_eq!(
        single_op("keep audio where codec in [\"aac\", \"eac3\"]"),
        CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
            target: crate::TrackTarget::Audio,
            filter: Some(TrackFilter::CodecIn(crate::compiled::CodecInTrackFilter {
                values: vec!["aac".to_owned(), "eac3".to_owned()],
            })),
        })
    );
}

#[test]
fn conformance_language_equals_rejects_bare_token() {
    assert!(
        compile_policy("policy \"p\" { phase a { keep audio where language == eng } }").is_err()
    );
}

#[test]
fn conformance_rejects_unpublished_track_filter_spellings() {
    for filter in [
        "lang in [\"eng\"]",
        "language in [eng]",
        "codec in [aac]",
        "title matches \"Signs\"",
        "channels = 2",
        "language in []",
        "language in [\"eng\",]",
        "language in [\"eng\",, \"und\"]",
        "language == \"eng\" trailing",
        "commentary trailing",
        "commentary and and forced",
        "(commentary",
        "()",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ keep audio where {filter} }} }}");
        assert!(compile_policy(&source).is_err(), "accepted `{filter}`");
    }
}

#[test]
fn conformance_every_track_filter_consumer_rejects_aliases() {
    for operation in [
        "keep audio where lang in [\"eng\"]",
        "remove audio where lang in [\"eng\"]",
        "transcode audio to aac where lang in [\"eng\"]",
        "extract audio where lang in [\"eng\"]",
        "defaults audio where lang in [\"eng\"]",
        "order tracks [video, audio] where lang in [\"eng\"]",
        "synthesize audio from lang in [\"eng\"] { codec aac channels 2 }",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ {operation} }} }}");
        assert!(compile_policy(&source).is_err(), "accepted `{operation}`");
    }
}

#[test]
fn conformance_every_track_filter_consumer_accepts_canonical_source() {
    for operation in [
        "keep audio where language in [\"eng\"]",
        "remove audio where language in [\"eng\"]",
        "transcode audio to aac where language in [\"eng\"]",
        "extract audio where language in [\"eng\"]",
        "defaults audio where language in [\"eng\"]",
        "order tracks [video, audio] where language in [\"eng\"]",
        "synthesize audio from language in [\"eng\"] { codec aac channels 2 }",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ {operation} }} }}");
        assert!(compile_policy(&source).is_ok(), "rejected `{operation}`");
    }
}

#[test]
fn conformance_spec_example_language_equals_and_not_commentary() {
    // The spec's own example (design doc line ~590).
    let CompiledOperation::KeepTracks(crate::compiled::CompiledKeepTracksOperation {
        filter: Some(TrackFilter::And(crate::compiled::AndTrackFilter { filters })),
        ..
    }) = single_op("keep audio where language == \"eng\" and not commentary")
    else {
        unreachable!("expected boolean track filter");
    };
    assert_eq!(filters.len(), 2);
    assert_eq!(
        filters[0],
        TrackFilter::LanguageIn(crate::compiled::LanguageInTrackFilter {
            values: vec!["eng".to_owned()],
        })
    );
    assert!(matches!(
        filters[1],
        TrackFilter::Not(crate::compiled::NotTrackFilter { .. })
    ));
}

#[test]
fn conformance_language_equals_rejects_invalid_code() {
    assert!(
        compile_error_codes(
            "policy \"p\" { phase a { keep audio where language == \"english\" } }"
        )
        .contains(&"invalid_language_code".to_owned())
    );
}

// Form 2 — `media.container` / `media.duration_millis` (condition).

#[test]
fn conformance_media_container_condition_compiles_and_lowers() {
    let CompiledOperation::Conditional(crate::compiled::CompiledConditionalOperation {
        condition,
        ..
    }) = single_op("when media.container == mkv { container mkv }")
    else {
        unreachable!("expected conditional");
    };
    assert_eq!(
        condition,
        CompiledCondition::FieldComparison(crate::compiled::CompiledFieldComparisonCondition {
            path: vec!["media".to_owned(), "container".to_owned()],
            op: crate::ComparisonOp::Eq,
            value: crate::CompiledValue::String(crate::compiled::CompiledStringValue {
                value: "mkv".to_owned(),
            }),
        })
    );
}

#[test]
fn conformance_media_duration_millis_condition_compiles_and_lowers() {
    let CompiledOperation::Conditional(crate::compiled::CompiledConditionalOperation {
        condition,
        ..
    }) = single_op("when media.duration_millis > 1000 { container mkv }")
    else {
        unreachable!("expected conditional");
    };
    assert_eq!(
        condition,
        CompiledCondition::FieldComparison(crate::compiled::CompiledFieldComparisonCondition {
            path: vec!["media".to_owned(), "duration_millis".to_owned()],
            op: crate::ComparisonOp::Gt,
            value: crate::CompiledValue::Number(crate::compiled::CompiledNumberValue {
                value: "1000".to_owned(),
            }),
        })
    );
}

#[test]
fn conformance_unknown_media_field_still_rejected() {
    assert!(
        compile_error_codes(
            "policy \"p\" { phase a { when media.bogus == mkv { container mkv } } }"
        )
        .contains(&"invalid_core_field_path".to_owned())
    );
}

// Form 3 — optional `where` on `transcode audio` / `extract audio`.

#[test]
fn conformance_transcode_audio_without_where_selects_all() {
    assert_eq!(
        single_op("transcode audio to aac"),
        CompiledOperation::TranscodeAudio(crate::compiled::CompiledTranscodeAudioOperation {
            target_codec: "aac".to_owned(),
            container: "mkv".to_owned(),
            filter: None,
        })
    );
}

#[test]
fn conformance_extract_audio_without_where_selects_all() {
    assert_eq!(
        single_op("extract audio"),
        CompiledOperation::ExtractAudio(crate::compiled::CompiledExtractAudioOperation {
            target_codec: "opus".to_owned(),
            container: "ogg".to_owned(),
            filter: None,
        })
    );
}

// Form 4 (#273) — `verify artifact`. The spec production takes no arguments;
// it compiles to the fieldless `VerifyArtifact` operation.

#[test]
fn conformance_verify_artifact_compiles_and_lowers() {
    assert_eq!(
        single_op("verify artifact"),
        CompiledOperation::VerifyArtifact(crate::compiled::CompiledVerifyArtifactOperation {})
    );
}

#[test]
fn conformance_verify_artifact_serializes_with_snake_case_tag() {
    let value = serde_json::to_value(CompiledOperation::VerifyArtifact(
        crate::compiled::CompiledVerifyArtifactOperation {},
    ))
    .unwrap();
    assert_eq!(value, serde_json::json!({ "type": "verify_artifact" }));
}

#[test]
fn conformance_verify_without_artifact_target_is_rejected() {
    assert_eq!(
        compile_error_codes("policy \"p\" { phase a { verify } }"),
        vec!["unknown_phase_statement_or_operation".to_owned()]
    );
}

#[test]
fn conformance_verify_artifact_rejects_extra_arguments() {
    assert_eq!(
        compile_error_codes("policy \"p\" { phase a { verify artifact now } }"),
        vec!["unknown_phase_statement_or_operation".to_owned()]
    );
}

// Form 5 (#276) — `synthesize audio from <track-filter> { codec … channels … }`.
// Adds a downmixed companion track; see ADR 0026 and the V1.1 grammar delta.
// `synthesize` is no longer a deferred keyword: a bare `synthesize` is now an
// unknown-shape operation, and the full block form compiles.

#[test]
fn conformance_bare_synthesize_is_unknown_operation() {
    assert_eq!(
        compile_error_codes("policy \"p\" { phase a { synthesize } }"),
        vec!["unknown_phase_statement_or_operation".to_owned()]
    );
}

#[test]
fn conformance_synthesize_audio_downmix_compiles_clean() {
    assert_compiles_clean("synthesize audio from codec in [\"eac3\"] { codec aac  channels 2 }");
}

#[test]
fn conformance_synthesize_audio_downmix_lowers_to_synthesize_operation() {
    assert_eq!(
        single_op("synthesize audio from channels >= 6 { codec aac  channels 2 }"),
        CompiledOperation::SynthesizeAudio(crate::compiled::CompiledSynthesizeAudioOperation {
            target_codec: "aac".to_owned(),
            container: "mkv".to_owned(),
            target_channels: 2,
            filter: Some(TrackFilter::Channels(
                crate::compiled::ChannelsTrackFilter {
                    op: crate::ComparisonOp::Gte,
                    value: 6,
                }
            )),
        })
    );
}

#[test]
fn conformance_synthesize_audio_rejects_bad_codec() {
    assert_eq!(
        compile_error_codes(
            "policy \"p\" { phase a { synthesize audio from commentary { codec mp3  channels 2 } } }"
        ),
        vec!["unknown_phase_statement_or_operation".to_owned()]
    );
}

#[test]
fn conformance_synthesize_audio_rejects_missing_channels() {
    assert_eq!(
        compile_error_codes(
            "policy \"p\" { phase a { synthesize audio from commentary { codec aac } } }"
        ),
        vec!["unknown_phase_statement_or_operation".to_owned()]
    );
}

#[test]
fn conformance_transcode_audio_with_where_still_lowers_filter() {
    let CompiledOperation::TranscodeAudio(crate::compiled::CompiledTranscodeAudioOperation {
        filter: Some(filter),
        ..
    }) = single_op("transcode audio to aac where language == \"eng\"")
    else {
        unreachable!("expected filter");
    };
    assert_eq!(
        filter,
        TrackFilter::LanguageIn(crate::compiled::LanguageInTrackFilter {
            values: vec!["eng".to_owned()],
        })
    );
}

// Regression guard: #271 changes only transcode/extract audio. `keep`/`remove`
// already accept an omitted `where` (pre-existing behavior, out of #271 scope);
// this pins that #271 does not alter it.

#[test]
fn conformance_keep_audio_without_where_unchanged() {
    assert_compiles_clean("keep audio");
}

// The already-working V1 productions still compile clean, so a regression in the
// validator surfaces here too.

#[test]
fn conformance_working_v1_productions_compile_clean() {
    for body in [
        "container mkv",
        "transcode video to hevc",
        "keep audio where language in [\"eng\", \"und\"]",
        "keep subtitle where codec in [\"srt\"]",
        "remove audio where commentary",
        "keep audio where channels >= 6",
        "keep attachment where font",
        "keep subtitle where title contains \"Director\"",
        "order tracks [video, audio, subtitle]",
        "defaults audio first",
        "defaults subtitle preserve",
        "when exists audio { container mkv }",
        "when count audio >= 2 { container mkv }",
        "when video.codec == hevc { container mkv }",
        "when video.width >= 1920 { container mkv }",
        "verify artifact",
    ] {
        assert_compiles_clean(body);
    }
}

#[test]
fn conformance_published_rule_header_lowers_condition_and_operations() {
    let CompiledOperation::Rules(crate::compiled::CompiledRulesOperation { mode, rules }) =
        single_op("rules first { rule \"has audio\" when exists audio { container mkv } }")
    else {
        unreachable!("expected rules operation");
    };
    assert_eq!(mode, crate::RuleMatchMode::First);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "has audio");
    assert_eq!(
        rules[0].condition,
        Some(CompiledCondition::Exists(
            crate::compiled::CompiledExistsCondition {
                target: crate::TrackTarget::Audio,
                filter: None,
            }
        ))
    );
    assert_eq!(
        rules[0].operations,
        vec![CompiledOperation::SetContainer(
            crate::compiled::CompiledSetContainerOperation {
                container: "mkv".to_owned(),
            }
        )]
    );
}

#[test]
fn conformance_published_rule_header_accepts_escaped_quotes_in_name() {
    let CompiledOperation::Rules(crate::compiled::CompiledRulesOperation { rules, .. }) =
        single_op(r#"rules first { rule "has \"named\" audio" when exists audio {} }"#)
    else {
        unreachable!("expected rules operation");
    };

    assert_eq!(rules[0].name, r#"has \"named\" audio"#);
}

// ---- Issue #292: spec/impl divergence — `order tracks` target list and
// optional `where` on keep/remove --------------------------------------------
//
// The V1 grammar (docs/specs/voom-control-plane-design.md lines 646-648) was
// corrected to match the validator, which is the intended contract:
//
//   keep audio|subtitle|attachment [where <track-filter>]
//   remove audio|subtitle|attachment [where <track-filter>]
//   order tracks [<track-target>, ...]
//
// These cases pin the aligned spec + impl so grammar drift in either direction
// fails a test.

#[test]
fn conformance_order_tracks_requires_target_list() {
    // The base group form is `order tracks [<track-target>, ...]`; a bare
    // `order tracks` with no target list (and no `where` filter) is rejected.
    assert!(
        compile_error_codes("policy \"p\" { phase a { order tracks } }")
            .contains(&"invalid_track_target".to_owned())
    );
}

#[test]
fn conformance_order_tracks_with_target_list_compiles_clean() {
    assert_compiles_clean("order tracks [video, audio]");
}

#[test]
fn conformance_keep_without_where_compiles_clean() {
    // `where` is optional: an omitted filter selects all tracks of the kind.
    assert_compiles_clean("keep audio");
}

#[test]
fn conformance_remove_without_where_compiles_clean() {
    assert_compiles_clean("remove subtitle");
}

#[test]
fn compile_policy_lowers_decimal_condition_values_to_numbers() {
    let out = compile_policy(
        "policy \"p\" { phase a { when video.bits_per_pixel < 0.05 { clear_tags } } }",
    )
    .unwrap();
    let CompiledOperation::Conditional(conditional) = &out.policy.phases[0].operations[0] else {
        unreachable!("expected a conditional operation");
    };
    let CompiledCondition::FieldComparison(comparison) = &conditional.condition else {
        unreachable!("expected a field comparison");
    };

    assert_eq!(
        comparison.value,
        crate::CompiledValue::Number(crate::compiled::CompiledNumberValue {
            value: "0.05".to_owned()
        })
    );
}

#[test]
fn compile_policy_rejects_malformed_or_oversized_decimals() {
    for value in [
        "0.",
        ".5",
        "1.2.3",
        "1.5x",
        "0.1234567890",
        "12345678901.5",
        "-0.5",
    ] {
        let source = format!(
            "policy \"p\" {{ phase a {{ when video.frame_rate > {value} {{ clear_tags }} }} }}"
        );
        assert!(compile_policy(&source).is_err(), "{value}");
    }
}

#[test]
fn compile_policy_rejects_decimals_that_are_not_compared() {
    for body in [
        "when 0.5 { clear_tags }",
        "when not 0.5 { clear_tags }",
        "when 1.5 > video.width { clear_tags }",
        "when video.width > 1.5, { clear_tags }",
        "when video.width > (1.5) { clear_tags }",
        "skip when 1.5:",
        "set_tag \"title\" 1.5",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ {body} }} }}");
        assert!(compile_policy(&source).is_err(), "{body}");
    }
    let grouped = "policy \"p\" { phase a { when (video.frame_rate > 1.5) and \
                   (video.width > 1 or video.frame_rate < 2.5) { clear_tags } } }";
    assert!(compile_policy(grouped).is_ok());
}

#[test]
fn compile_policy_accepts_every_video_fact() {
    for condition in [
        "video.bit_depth >= 10",
        "video.hdr == \"hdr10\"",
        "video.interlaced == true",
        "video.frame_rate > 29.97",
        "video.stream_bitrate > 8000000",
        "video.bits_per_pixel < 0.05",
        "video.stream_bitrate",
    ] {
        let source = format!("policy \"p\" {{ phase a {{ when {condition} {{ clear_tags }} }} }}");
        assert!(compile_policy(&source).is_ok(), "{condition}");
    }
}

#[test]
fn a_filtered_exists_lowers_to_the_filter_keep_uses() {
    let filter = "language in [\"eng\"] and not commentary";
    let CompiledOperation::KeepTracks(keep) = single_op(&format!("keep audio where {filter}"))
    else {
        unreachable!("expected keep");
    };
    let CompiledOperation::Conditional(conditional) = single_op(&format!(
        "when exists audio where {filter} {{ container mkv }}"
    )) else {
        unreachable!("expected conditional");
    };
    assert_eq!(
        conditional.condition,
        crate::CompiledCondition::Exists(crate::compiled::CompiledExistsCondition {
            target: crate::TrackTarget::Audio,
            filter: keep.filter,
        })
    );
}
