use serde_json::json;
use voom_store::repo::execution::jobs::NewJob;
use voom_store::repo::execution::tickets::TicketState;

use crate::cases::cp;

use crate::workflow::coordinator::dispositions::Disposition;
use crate::workflow::coordinator::dispositions::continued_disposition;
use crate::workflow::coordinator::planning::classify_phase;
use crate::workflow::coordinator::tests::*;

#[tokio::test]
async fn phase_dispatch_rejects_multiple_same_file_mutations() {
    let (cp, _tmp) = crate::cases::cp().await;
    let payload = json!({
        "format": "sprint16-v1",
        "probe": { "provider": "ffprobe", "provider_version": "7.0" },
        "container": { "format_name": "mkv" },
        "streams": [
            {
                "id": "stream-0",
                "index": 0,
                "kind": "video",
                "codec_name": "hevc"
            },
            {
                "id": "stream-1",
                "index": 1,
                "kind": "audio",
                "codec_name": "ac3",
                "channels": 6,
                "channel_layout": "5.1",
                "language": "eng"
            }
        ]
    });
    let version = seed_version(
        &cp,
        "/srv/multiple-mutations.mkv",
        "multiple-mutations",
        payload,
    )
    .await;
    let file = phase_file(&cp, version, "multiple-mutations").await;
    let policy = voom_policy::compile_policy(
        "policy \"multiple mutations\" { phase audio { \
         transcode audio to eac3 where language in [\"eng\"] \
         synthesize audio from channels >= 6 { codec aac channels 2 } \
         } }",
    )
    .unwrap()
    .policy;
    let plan = voom_plan::plan_phase(
        voom_plan::PlanningRequest {
            policy,
            input: file_draft("multiple-mutations", std::slice::from_ref(&file.snapshot)),
            context: voom_plan::PlanningContext::default(),
        },
        "audio",
    )
    .unwrap();

    let error = classify_phase(std::slice::from_ref(&file), &plan).unwrap_err();

    assert_eq!(error.code(), "POLICY_EXECUTION_ERROR");
    assert!(error.to_string().contains("split same-file mutations"));
    assert!(error.to_string().contains("multiple-mutations"));
}

#[test]
fn continued_disposition_blocks_failed_nodes_and_preserves_successful_nodes() {
    let failed = continued_disposition(
        &Disposition::Planned {
            node_ids: vec!["failed".to_owned()],
        },
        &[TicketState::Failed],
    )
    .unwrap();
    let succeeded = continued_disposition(
        &Disposition::Planned {
            node_ids: vec!["succeeded".to_owned()],
        },
        &[TicketState::Succeeded],
    )
    .unwrap();

    let Disposition::Blocked = failed else {
        panic!("failed node must be blocked");
    };
    let Disposition::Planned { node_ids } = succeeded else {
        panic!("successful node must remain planned");
    };
    assert_eq!(node_ids, ["succeeded"]);
}

#[test]
fn continued_disposition_rejects_missing_or_non_terminal_ticket_state() {
    let disposition = Disposition::Planned {
        node_ids: vec!["node".to_owned()],
    };

    let missing = continued_disposition(&disposition, &[]).unwrap_err();
    let ready = continued_disposition(&disposition, &[TicketState::Ready]).unwrap_err();

    assert!(missing.to_string().contains("has no tickets"));
    assert!(ready.to_string().contains("non-terminal"));
}

#[tokio::test]
async fn continued_dispositions_resolve_each_file_from_its_own_nodes_in_file_order() {
    let (cp, _db) = cp().await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    // File 11: two nodes, all succeeded. File 12: one node with a failed ticket.
    // File 13: skipped. File 14 shares node `a` but its ticket is for another phase.
    phase_node_ticket(&cp, job.id, 2, "a", 11, TicketState::Succeeded).await;
    phase_node_ticket(&cp, job.id, 2, "b", 11, TicketState::Succeeded).await;
    phase_node_ticket(&cp, job.id, 2, "a", 12, TicketState::Succeeded).await;
    phase_node_ticket(&cp, job.id, 2, "a", 12, TicketState::Failed).await;
    phase_node_ticket(&cp, job.id, 1, "a", 14, TicketState::Failed).await;
    phase_node_ticket(&cp, job.id, 2, "a", 14, TicketState::Succeeded).await;
    let files: Vec<_> = [11, 12, 13, 14].map(synthetic_phase_file).into();
    let dispositions = vec![
        planned(&["a", "b"]),
        planned(&["a"]),
        Disposition::Skipped,
        planned(&["a"]),
    ];

    let resolved = cp
        .continued_dispositions(job.id, 2, &files, &dispositions)
        .await
        .unwrap();

    let shape: Vec<_> = resolved
        .iter()
        .map(|d| match d {
            Disposition::Blocked => "blocked".to_owned(),
            Disposition::Skipped => "skipped".to_owned(),
            Disposition::Planned { node_ids } => format!("planned {}", node_ids.join(",")),
        })
        .collect();
    assert_eq!(shape, ["planned a,b", "blocked", "skipped", "planned a"]);
}

#[tokio::test]
async fn continued_dispositions_reject_missing_and_non_terminal_tickets() {
    let (cp, _db) = cp().await;
    let job = cp
        .open_job(NewJob {
            kind: "synthetic.workflow".to_owned(),
            priority: 0,
            created_at: T0,
        })
        .await
        .unwrap();
    let files = vec![synthetic_phase_file(21)];

    let none = cp
        .continued_dispositions(job.id, 2, &files, &[planned(&["a"])])
        .await
        .unwrap_err();
    assert_eq!(none.code(), "INTERNAL");
    assert!(
        none.to_string()
            .contains("no tickets for planned nodes `a`")
    );

    phase_node_ticket(&cp, job.id, 2, "a", 21, TicketState::Ready).await;
    let pending = cp
        .continued_dispositions(job.id, 2, &files, &[planned(&["a"])])
        .await
        .unwrap_err();
    assert!(
        pending
            .to_string()
            .contains("non-terminal ticket state `ready`")
    );
}

/// Continued-phase resolution costs the same number of statements for 2 files
/// as for 12 (#1037).
#[tokio::test]
async fn continued_dispositions_do_not_grow_with_file_count() {
    let mut counts = Vec::new();
    for file_count in [2_u64, 12] {
        let (cp, _db, gate) = crate::query_counter::cp_with_statement_events().await;
        let job = cp
            .open_job(NewJob {
                kind: "synthetic.workflow".to_owned(),
                priority: 0,
                created_at: T0,
            })
            .await
            .unwrap();
        let mut files = Vec::new();
        let mut dispositions = Vec::new();
        for version in 1..=file_count {
            phase_node_ticket(&cp, job.id, 2, "a", version, TicketState::Succeeded).await;
            phase_node_ticket(&cp, job.id, 2, "b", version, TicketState::Succeeded).await;
            files.push(synthetic_phase_file(version));
            dispositions.push(planned(&["a", "b"]));
        }
        let (resolved, count) = crate::query_counter::count_statements(
            &gate,
            cp.continued_dispositions(job.id, 2, &files, &dispositions),
        )
        .await;
        assert_eq!(resolved.unwrap().len(), files.len());
        counts.push(count);
    }
    assert_eq!(counts[0], counts[1]);
    assert_eq!(
        counts[0], 2,
        "one ticket-ref read and one ticket-state read"
    );
}
