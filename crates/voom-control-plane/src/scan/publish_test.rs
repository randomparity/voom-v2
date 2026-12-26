use super::{PublicationSummary, publish_evidence_in_tx};

use std::sync::{Arc, Mutex};

use serde_json::json;
use time::OffsetDateTime;
use voom_core::clock_test_support::ManualClock;
use voom_core::rng_test_support::FrozenRng;
use voom_core::{FileKeyFacts, ScanObservationEvidence};
use voom_core::{ProviderRelativeLocator, StorageRootId, VoomError};
use voom_store::repo::scan::sessions::ScanObservation;

const T0: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const ROOT: StorageRootId = StorageRootId(9_000_001);

async fn publish(
    cp: &crate::ControlPlane,
    observations: Vec<ScanObservation>,
) -> Result<PublicationSummary, VoomError> {
    voom_store::test_support::seed_test_storage_root(cp.pool_for_test())
        .await
        .unwrap();
    let mut tx = voom_store::test_support::begin_test_tx(cp.pool_for_test())
        .await
        .unwrap();
    let summary = publish_evidence_in_tx(
        cp,
        &mut tx,
        &observations,
        (voom_core::ScanSessionId(1), ROOT),
        T0,
    )
    .await?;
    tx.commit().await.unwrap();
    Ok(summary)
}

fn observation(locator: &str, evidence: Option<ScanObservationEvidence>) -> ScanObservation {
    ScanObservation {
        provider_relative_locator: ProviderRelativeLocator::new(locator.to_owned()).unwrap(),
        provider_object_identity: "dev=1;ino=2".to_owned(),
        size_bytes: evidence.as_ref().map_or(1, |e| e.size_bytes),
        modified_at: T0,
        stability_started_at: T0,
        stability_confirmed_at: T0,
        evidence,
    }
}

fn evidence(content_hash: &str) -> ScanObservationEvidence {
    evidence_with_inode(content_hash, None)
}

fn evidence_with_inode(
    content_hash: &str,
    file_key: Option<FileKeyFacts>,
) -> ScanObservationEvidence {
    ScanObservationEvidence {
        content_hash: content_hash.to_owned(),
        size_bytes: 123,
        modified_at: "1970-01-01T00:00:00Z".to_owned(),
        file_key,
        sidecars: Vec::new(),
        probe_snapshot: json!({
            "format": "publish-v1",
            "streams": [{ "index": 0, "codec_name": "h264", "disposition": { "default": true } }],
        }),
        hash_source: None,
    }
}

fn blake3(hex: &str) -> String {
    format!("blake3:{hex}")
}

#[tokio::test]
async fn publishes_identity_and_media_snapshot_from_agreed_evidence() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;

    let summary = publish(
        &cp,
        vec![observation(
            "library/movie.mkv",
            Some(evidence(&blake3(&"a".repeat(64)))),
        )],
    )
    .await
    .unwrap();

    assert_eq!(summary.published, 1);
    assert_eq!(table_count(&cp, "file_assets").await, 1);
    assert_eq!(table_count(&cp, "file_versions").await, 1);
    assert_eq!(table_count(&cp, "file_locations").await, 1);
    assert_eq!(table_count(&cp, "media_snapshots").await, 1);

    // Provenance is the session's batches, not a control-plane worker row.
    let probed_by: Option<i64> = sqlx::query_scalar("SELECT probed_by FROM media_snapshots")
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap();
    assert_eq!(probed_by, None);

    let stream_id: String =
        sqlx::query_scalar("SELECT json_extract(payload, '$.streams[0].id') FROM media_snapshots")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(stream_id, "stream-0");
}

#[tokio::test]
async fn evidence_less_observation_publishes_nothing() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;

    let summary = publish(&cp, vec![observation("library/mutated.mkv", None)])
        .await
        .unwrap();

    assert_eq!(summary.published, 0);
    assert_eq!(table_count(&cp, "file_assets").await, 0);
    assert_eq!(table_count(&cp, "file_locations").await, 0);
}

#[tokio::test]
async fn republishing_same_content_refreshes_snapshot_without_new_identity() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let mut legacy = evidence(&blake3(&"b".repeat(64)));
    legacy.probe_snapshot = json!({
        "streams": [
            {"index": 0, "kind": "video", "codec_name": "h264"},
            {"index": 1, "kind": "video", "codec_name": "mjpeg"}
        ]
    });
    let first = publish(
        &cp,
        vec![observation("library/replay.mp4", Some(legacy.clone()))],
    )
    .await
    .unwrap();
    assert_eq!(first.published, 1);
    let original: (i64, i64, String) =
        sqlx::query_as("SELECT id, file_version_id, payload FROM media_snapshots")
            .fetch_one(cp.pool_for_test())
            .await
            .unwrap();
    let events_before = table_count(&cp, "events").await;

    // Provider facts evolve independently of bytes. Equal timestamps also
    // prove the existing greatest-ID reader can distinguish these observations.
    legacy.probe_snapshot["streams"][1]["disposition"] = json!({"attached_pic": true});
    let second = publish(&cp, vec![observation("library/replay.mp4", Some(legacy))])
        .await
        .unwrap();

    assert_eq!(second.published, 1);
    assert_eq!(second.hardlinked, 0);
    assert_eq!(table_count(&cp, "file_assets").await, 1);
    assert_eq!(table_count(&cp, "file_versions").await, 1);
    assert_eq!(table_count(&cp, "file_locations").await, 1);
    let history: Vec<(i64, i64, String)> =
        sqlx::query_as("SELECT id, file_version_id, payload FROM media_snapshots ORDER BY id ASC")
            .fetch_all(cp.pool_for_test())
            .await
            .unwrap();
    assert_eq!(history.len(), 2, "rescan must retain its new probe facts");
    assert_eq!(history[0], original, "historical snapshots are immutable");
    assert!(history[1].0 > original.0);
    assert_eq!(
        history[1].1, original.1,
        "unchanged bytes keep their version"
    );
    let refreshed: serde_json::Value = serde_json::from_str(&history[1].2).unwrap();
    assert_eq!(refreshed["streams"][1]["id"], "stream-1");
    assert_eq!(refreshed["streams"][1]["disposition"]["attached_pic"], true);
    assert_eq!(table_count(&cp, "events").await, events_before + 1);
}

#[tokio::test]
async fn refresh_event_abort_preserves_previous_snapshot() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let agreed = evidence(&blake3(&"b".repeat(64)));
    publish(&cp, vec![observation("a.mp4", Some(agreed.clone()))])
        .await
        .unwrap();
    let events_before = table_count(&cp, "events").await;
    sqlx::query(
        "CREATE TRIGGER reject_refresh_event BEFORE INSERT ON events \
         WHEN NEW.kind = 'media_snapshot.recorded' \
         BEGIN SELECT RAISE(ABORT, 'forced refresh event rollback'); END",
    )
    .execute(cp.pool_for_test())
    .await
    .unwrap();

    let error = publish(&cp, vec![observation("a.mp4", Some(agreed))])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "DB_UNREACHABLE");
    assert!(error.to_string().contains("forced refresh event rollback"));
    assert_eq!(table_count(&cp, "media_snapshots").await, 1);
    assert_eq!(table_count(&cp, "file_versions").await, 1);
    assert_eq!(table_count(&cp, "events").await, events_before);
}

#[tokio::test]
async fn malformed_refresh_preserves_previous_snapshot() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let mut agreed = evidence(&blake3(&"b".repeat(64)));
    publish(&cp, vec![observation("a.mp4", Some(agreed.clone()))])
        .await
        .unwrap();
    let events_before = table_count(&cp, "events").await;
    agreed.probe_snapshot = json!({"streams": [{"kind": "video"}]});

    let error = publish(&cp, vec![observation("a.mp4", Some(agreed))])
        .await
        .unwrap_err();

    assert_eq!(error.code(), "CONFIG_INVALID");
    assert!(error.to_string().contains("numeric index"));
    assert_eq!(table_count(&cp, "media_snapshots").await, 1);
    assert_eq!(table_count(&cp, "events").await, events_before);
}

#[tokio::test]
async fn a_hardlinked_file_that_changed_stays_one_file() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let key = FileKeyFacts {
        dev: 7,
        ino: 8,
        nlink: 3,
    };
    let links = |content: &str| {
        ["library/one.mkv", "library/two.mkv", "library/three.mkv"]
            .map(|path| {
                let evidence = evidence_with_inode(&blake3(&content.repeat(64)), Some(key));
                observation(path, Some(evidence))
            })
            .to_vec()
    };
    publish(&cp, links("c")).await.unwrap();

    let summary = publish(&cp, links("d")).await.unwrap();

    assert_eq!(summary.published, 3);
    assert_eq!(summary.hardlinked, 2);
    let live: Vec<(i64, String)> = sqlx::query_as(
        "SELECT file_version_id, provider_relative_locator FROM file_locations \
         WHERE retired_at IS NULL ORDER BY id",
    )
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap();
    let live: Vec<_> = live.iter().map(|(id, path)| (*id, path.as_str())).collect();
    assert_eq!(
        live,
        [
            (2, "library/one.mkv"),
            (2, "library/two.mkv"),
            (2, "library/three.mkv")
        ]
    );
}

fn file(path: &str, content: &str, ino: u64) -> ScanObservation {
    let key = FileKeyFacts {
        dev: 7,
        ino,
        nlink: 1,
    };
    let content = blake3(&content.repeat(64));
    observation(path, Some(evidence_with_inode(&content, Some(key))))
}

/// The live files with their paths, by path.
async fn live_files(cp: &crate::ControlPlane) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT l.provider_relative_locator, v.file_asset_id FROM file_locations AS l \
         JOIN file_versions AS v ON v.id = l.file_version_id \
         WHERE l.retired_at IS NULL ORDER BY l.provider_relative_locator",
    )
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_file_renamed_to_make_room_for_another_copy_keeps_its_asset() {
    let old = || file("library/film.old.mkv", "a", 1);
    let new = || file("library/film.mkv", "b", 2);
    for batches in [
        vec![vec![old(), new()]],
        vec![vec![new(), old()]],
        vec![vec![new()], vec![old()]],
    ] {
        let (cp, _tmp) = cp_with_manual_clock(T0).await;
        publish(&cp, vec![file("library/film.mkv", "a", 1)])
            .await
            .unwrap();
        for batch in batches {
            publish(&cp, batch).await.unwrap();
        }
        assert_eq!(
            live_files(&cp).await,
            [
                ("library/film.mkv".to_owned(), 2),
                ("library/film.old.mkv".to_owned(), 1)
            ]
        );
    }
}

#[tokio::test]
async fn a_file_that_comes_back_to_its_place_keeps_its_asset() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let film = "library/film.mkv";
    for (content, ino, asset) in [("a", 1, 1), ("b", 2, 2), ("a", 1, 1)] {
        publish(&cp, vec![file(film, content, ino)]).await.unwrap();
        assert_eq!(live_files(&cp).await, [(film.to_owned(), asset)]);
    }
}

#[tokio::test]
async fn two_files_that_swap_their_names_keep_their_assets() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let (one, two) = ("library/one.mkv", "library/two.mkv");
    publish(&cp, vec![file(one, "a", 1), file(two, "b", 2)])
        .await
        .unwrap();
    publish(&cp, vec![file(one, "b", 2), file(two, "a", 1)])
        .await
        .unwrap();
    assert_eq!(
        live_files(&cp).await,
        [(one.to_owned(), 2), (two.to_owned(), 1)]
    );
}

#[tokio::test]
async fn hardlink_pair_attaches_two_locations_to_one_asset() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let key = FileKeyFacts {
        dev: 7,
        ino: 8,
        nlink: 2,
    };

    let summary = publish(
        &cp,
        vec![
            observation(
                "library/one.mkv",
                Some(evidence_with_inode(&blake3(&"e".repeat(64)), Some(key))),
            ),
            observation(
                "library/two.mkv",
                Some(evidence_with_inode(&blake3(&"e".repeat(64)), Some(key))),
            ),
        ],
    )
    .await
    .unwrap();

    assert_eq!(summary.published, 2);
    assert_eq!(summary.hardlinked, 1);
    assert_eq!(table_count(&cp, "file_assets").await, 1);
    assert_eq!(table_count(&cp, "file_versions").await, 1);
    assert_eq!(table_count(&cp, "file_locations").await, 2);
    // Each agreed probe is an observation of the shared content version.
    assert_eq!(table_count(&cp, "media_snapshots").await, 2);
}

#[tokio::test]
async fn sidecar_evidence_attaches_bundle_membership() {
    let (cp, _tmp) = cp_with_manual_clock(T0).await;
    let mut primary = evidence(&blake3(&"f".repeat(64)));
    primary.sidecars.push(voom_core::ScanSidecarEvidence {
        provider_relative_locator: "library/movie.srt".to_owned(),
        role: "external_subtitle".to_owned(),
        blake3_hex: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
        size_bytes: 42,
    });

    let summary = publish(&cp, vec![observation("library/movie.mkv", Some(primary))])
        .await
        .unwrap();

    assert_eq!(summary.published, 1);
    assert_eq!(table_count(&cp, "asset_bundles").await, 1);
    let members: Vec<(i64, String)> = sqlx::query_as(
        "SELECT file_asset_id, role FROM asset_bundle_members ORDER BY file_asset_id ASC",
    )
    .fetch_all(cp.pool_for_test())
    .await
    .unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].1, "primary_video");
    assert_eq!(members[1].1, "external_subtitle");
}

async fn table_count(cp: &crate::ControlPlane, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    sqlx::query_scalar(&sql)
        .fetch_one(cp.pool_for_test())
        .await
        .unwrap()
}

async fn cp_with_manual_clock(
    now: OffsetDateTime,
) -> (crate::ControlPlane, voom_test_support::TempDatabase) {
    let tmp = voom_test_support::TempDatabase::new().unwrap();
    let url = format!("sqlite://{}", tmp.path().display());
    voom_store::init(&url).await.unwrap();
    let pool = voom_store::connect(&url).await.unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let cp = crate::ControlPlane::open_with_pool_and_rng(
        pool.into(),
        clock,
        Arc::new(Mutex::new(FrozenRng::new(u32::MAX))),
    )
    .await
    .unwrap();
    (cp, tmp)
}
