use serde_json::{Value, json};
use voom_policy::{
    CompiledPolicy, MediaSnapshotInput, PolicyInputSetDraft, PolicyInputSourceKind, RunIfTrigger,
    TargetKind, TargetRef, compile_policy,
};

use crate::{
    DecisionCondition, DecisionOutcome, PlanningContext, PlanningRequest, PolicyDecision,
    gated_out_decisions, plan_phase, plan_phase_with_decisions,
};

fn policy(body: &str) -> CompiledPolicy {
    compile_policy(&format!("policy \"p\" {{ phase a {{ {body} }} }}"))
        .unwrap()
        .policy
}

fn snapshot() -> MediaSnapshotInput {
    MediaSnapshotInput {
        ordinal: 0,
        target: TargetRef::Synthetic {
            key: "file".to_owned(),
            kind: TargetKind::MediaVariant,
        },
        container: Some("mp4".to_owned()),
        stream_summary: json!({
            "video_stream_count": 1,
            "streams": [
                {"id": "stream-0", "index": 0, "kind": "video", "codec_name": "h264"},
                {"id": "stream-1", "index": 1, "kind": "audio", "codec_name": "aac",
                 "language": "eng", "channels": 6}
            ]
        }),
        video_codec: Some("h264".to_owned()),
        width: Some(1920),
        height: None,
        hdr: None,
        bitrate: None,
        duration_millis: None,
        audio_languages: Vec::new(),
        subtitle_languages: Vec::new(),
        health_flags: Vec::new(),
        existing_media_snapshot_id: None,
    }
}

fn request(policy: CompiledPolicy) -> PlanningRequest {
    PlanningRequest {
        policy,
        input: PolicyInputSetDraft {
            slug: "input".to_owned(),
            schema_version: 1,
            display_name: "Input".to_owned(),
            source_kind: PolicyInputSourceKind::Test,
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            description: None,
            synthetic_targets: Vec::new(),
            fixture_labels: Vec::new(),
            media_snapshots: vec![snapshot()],
            identity_evidence: Vec::new(),
            bundle_targets: Vec::new(),
            quality_profiles: Vec::new(),
            issues: Vec::new(),
        },
        context: PlanningContext::default(),
    }
}

/// Every plan made with a trace must equal the plan made without one, hash included.
fn decisions(body: &str) -> Vec<PolicyDecision> {
    let (plan, decisions) = plan_phase_with_decisions(request(policy(body)), "a").unwrap();
    assert_eq!(plan, plan_phase(request(policy(body)), "a").unwrap());
    let mut node_ids = decisions
        .iter()
        .filter_map(|decision| decision.node_id.clone())
        .collect::<Vec<_>>();
    node_ids.dedup();
    let planned = plan
        .nodes
        .iter()
        .map(|node| node.node_id.clone())
        .collect::<Vec<_>>();
    assert!(planned.iter().all(|node| node_ids.contains(node)));
    decisions
}

fn summary(decisions: &[PolicyDecision]) -> Vec<(&str, &str, DecisionOutcome)> {
    decisions
        .iter()
        .map(|decision| {
            (
                decision.location.as_str(),
                decision.kind.as_str(),
                decision.outcome,
            )
        })
        .collect()
}

#[test]
fn a_statement_without_conditions_takes_the_outcome_of_its_node() {
    let decisions = decisions("container mkv");

    assert_eq!(
        summary(&decisions),
        [("operations[0]", "set_container", DecisionOutcome::Run)]
    );
    assert_eq!(decisions[0].reason, "container mp4 will be changed to mkv");
    assert_eq!(
        decisions[0]
            .settings
            .as_ref()
            .map(|value| &value["container"]),
        Some(&json!("mkv"))
    );
    assert!(decisions[0].conditions.is_empty());
}

#[test]
fn an_unmatched_condition_records_the_value_it_saw() {
    let decisions = decisions("when video.codec == hevc { container mkv }");

    assert_eq!(
        summary(&decisions),
        [(
            "operations[0].operations[0]",
            "set_container",
            DecisionOutcome::Skipped
        )]
    );
    assert_eq!(decisions[0].reason, "the condition did not match");
    assert_eq!(decisions[0].settings, None);
    let condition = json!(decisions[0].conditions[0]);
    assert_eq!(condition["source"], "when");
    assert_eq!(condition["result"], "not_matched");
    assert_eq!(condition["seen"], json!({"video.codec": "h264"}));
}

#[test]
fn a_matched_skip_if_skips_every_statement() {
    let decisions = decisions("skip when video.codec == h264 container mkv clear_tags");

    assert_eq!(decisions.len(), 2);
    for decision in &decisions {
        assert_eq!(decision.outcome, DecisionOutcome::Skipped);
        assert_eq!(decision.reason, "the phase's skip_if matched");
        assert_eq!(json!(decision.conditions[0])["source"], "skip_if");
    }
}

#[test]
fn an_unknown_fact_blocks_and_is_shown_as_null() {
    let decisions = decisions("when video.height > 1080 { container mkv }");

    assert_eq!(decisions[0].outcome, DecisionOutcome::Blocked);
    assert!(decisions[0].reason.contains("video.height not known"));
    let condition = json!(decisions[0].conditions[0]);
    assert_eq!(condition["result"], "unknown");
    assert_eq!(condition["seen"], json!({"video.height": null}));
}

#[test]
fn every_part_of_a_combined_condition_is_shown() {
    let decisions = decisions("when video.codec == hevc and not count audio > 3 { container mkv }");

    let condition = json!(decisions[0].conditions[0]);
    assert_eq!(condition["condition"], json!({"type": "and"}));
    let parts = condition["parts"].as_array().unwrap();
    assert_eq!(parts[0]["result"], "not_matched");
    assert_eq!(parts[1]["result"], "matched");
    let count = &parts[1]["parts"][0];
    assert_eq!(count["result"], "not_matched");
    assert_eq!(count["seen"]["tracks"][0]["language"], "eng");
    assert_eq!(count["seen"]["tracks"][0]["channels"], 6);
}

#[test]
fn first_rules_say_which_rule_decided() {
    let decisions = decisions(
        "rules first { \
           rule \"hevc\" when video.codec == hevc { clear_tags }\n\
           rule \"mp4\" when media.container == mp4 { container mkv }\n\
           rule \"rest\" when exists audio { clear_tags } }",
    );

    assert_eq!(
        summary(&decisions),
        [
            (
                "operations[0].rules[0].operations[0]",
                "clear_tags",
                DecisionOutcome::Skipped
            ),
            (
                "operations[0].rules[1].operations[0]",
                "set_container",
                DecisionOutcome::Run
            ),
            (
                "operations[0].rules[2].operations[0]",
                "clear_tags",
                DecisionOutcome::Skipped
            ),
        ]
    );
    assert_eq!(json!(decisions[1].conditions[0])["rule"], "mp4");
    assert_eq!(
        decisions[2].reason,
        "the earlier rule `mp4` decided this block"
    );
}

#[test]
fn statements_merged_into_one_remux_share_its_node() {
    let decisions = decisions("container mkv\n keep audio where language in [\"eng\"]");

    assert_eq!(decisions.len(), 2);
    assert!(decisions[0].node_id.is_some());
    assert_eq!(decisions[0].node_id, decisions[1].node_id);
    assert_eq!(decisions[1].outcome, DecisionOutcome::Run);
}

#[test]
fn a_closed_run_if_gate_skips_every_statement() {
    let policy = policy("container mkv");
    let gate = voom_policy::CompiledRunIf {
        trigger: RunIfTrigger::Completed,
        phase: "earlier".to_owned(),
    };

    let decisions = gated_out_decisions(
        &policy.phases[0].operations,
        &snapshot().target,
        &DecisionCondition::run_if(&gate, Some("blocked"), false),
    );

    assert_eq!(
        summary(&decisions),
        [("operations[0]", "set_container", DecisionOutcome::Skipped)]
    );
    let condition: Value = json!(decisions[0].conditions[0]);
    assert_eq!(condition["source"], "run_if");
    assert_eq!(condition["result"], "not_matched");
    assert_eq!(condition["seen"], json!({"earlier": "blocked"}));
}
