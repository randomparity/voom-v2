use std::collections::BTreeMap;

use voom_core::{FileVersionId, JobId, PolicyVersionId};
use voom_plan::DecisionOutcome;
use voom_policy::RunIfTrigger;
use voom_store::repo::execution::workflow_summaries::FilePhaseOutcome;

use super::*;
use crate::cases::cp;
use crate::workflow::coordinator::tests::{policy_with_run_if, seed_version, synthetic_phase_file};

fn gated_policy() -> voom_policy::CompiledPolicy {
    let mut policy = policy_with_run_if(RunIfTrigger::Modified);
    policy.phases[1].operations = vec![voom_policy::CompiledOperation::ClearTags(
        voom_policy::compiled::CompiledClearTagsOperation {},
    )];
    policy
}

fn file_after(version: u64, outcome: FilePhaseOutcome) -> PhaseFile {
    PhaseFile {
        phase_history: BTreeMap::from([(0, outcome)]),
        ..synthetic_phase_file(version)
    }
}

fn planned(version: u64) -> PolicyDecision {
    let policy = gated_policy();
    let gate = DecisionCondition::run_if(policy.phases[1].run_if.as_ref().unwrap(), None, false);
    let target = TargetRef::FileVersion {
        id: FileVersionId(version),
    };
    let mut decision = gated_out_decisions(&policy.phases[1].operations, &target, &gate).remove(0);
    decision.conditions.clear();
    decision.outcome = DecisionOutcome::Run;
    decision.node_id = Some("node".to_owned());
    decision.settings = Some(json!({}));
    decision
}

#[test]
fn the_gate_is_part_of_every_decision_and_a_refused_file_has_skipped_ones() {
    let files = [
        file_after(1, FilePhaseOutcome::Committed),
        file_after(2, FilePhaseOutcome::Skipped),
    ];

    let decisions = phase_decisions(
        &gated_policy(),
        "normalize",
        &files,
        &[true, false],
        vec![planned(1)],
    )
    .unwrap();

    assert_eq!(decisions.len(), 2);
    assert_eq!(decisions[0].outcome, DecisionOutcome::Run);
    let admitted = json!(decisions[0].conditions);
    assert_eq!(admitted[0]["source"], "run_if");
    assert_eq!(decisions[1].outcome, DecisionOutcome::Skipped);
    assert_eq!(
        decisions[1].target,
        TargetRef::FileVersion {
            id: FileVersionId(2)
        }
    );
    let refused = json!(decisions[1].conditions).to_string();
    assert!(refused.contains("skipped"), "{refused}");
}

#[tokio::test]
async fn only_the_decisions_for_the_subjects_file_are_stored() {
    let (cp, _tmp) = cp().await;
    let version = seed_version(&cp, "/lib/decision.mkv", "decision", json!({})).await;
    let subject = DecisionSubject {
        job_id: JobId(1),
        branch_id: "branch".to_owned(),
        phase_ordinal: 1,
        phase_name: "normalize".to_owned(),
        policy_version_id: Some(PolicyVersionId(4)),
        file_version_id: version,
        media_snapshot_id: voom_core::MediaSnapshotId(1),
    };

    cp.record_phase_decisions(&subject, &[planned(version.0), planned(version.0 + 1)])
        .await
        .unwrap();

    let mut tx = begin_write_first(&cp.pool, "test").await.unwrap();
    let stored = cp
        .policy_decisions()
        .list_for_branch_in_tx(&mut tx, JobId(1), "branch")
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].subject, subject);
    assert_eq!(stored[0].decision.outcome, "run");
}
