use super::*;

use voom_core::ArtifactAccessRight::{Delete, Read, Write};

const ROOT: StorageRootId = StorageRootId(7);
const LOCATION: FileLocationId = FileLocationId(42);

fn location_source() -> TicketStorageSource {
    TicketStorageSource::Location {
        storage_root_id: ROOT,
        file_location_id: LOCATION,
    }
}

fn root_source() -> TicketStorageSource {
    TicketStorageSource::Root {
        storage_root_id: ROOT,
    }
}

/// The destination a same-root render resolves: the source root for an
/// output-producing operation, nothing for any other.
fn same_root(operation: OperationKind) -> Option<StorageRootId> {
    destination_role(operation).map(|_| ROOT)
}

fn root_entry(rights: &[ArtifactAccessRight]) -> ArtifactAccessEntry {
    entry(root_target(ROOT), rights)
}

fn location_entry(rights: &[ArtifactAccessRight]) -> ArtifactAccessEntry {
    entry(location_target(ROOT, LOCATION), rights)
}

/// The expected declaration for one operation, per source variant.
///
/// `None` means the operation is not byte-touching.
/// `check_finished_file` and `take_pictures` are missing because they need two files; see
/// `a_comparison_with_the_original_reads_two_locations`.
type ExpectedCell = Option<(Vec<ArtifactAccessEntry>, Vec<ArtifactAccessEntry>)>;

/// Every cell of the mapping table, transcribed literally.
fn mapping() -> Vec<(OperationKind, ExpectedCell)> {
    let read_only = || (vec![location_entry(&[Read])], vec![root_entry(&[Read])]);
    let read_write = || {
        (
            vec![root_entry(&[Write]), location_entry(&[Read])],
            vec![root_entry(&[Read, Write])],
        )
    };
    vec![
        // scan_library projects a location source to its root.
        (
            OperationKind::ScanLibrary,
            Some((vec![root_entry(&[Read])], vec![root_entry(&[Read])])),
        ),
        (OperationKind::ProbeFile, Some(read_only())),
        (OperationKind::HashFile, Some(read_only())),
        (OperationKind::VerifyArtifact, Some(read_only())),
        (OperationKind::Remux, Some(read_write())),
        (OperationKind::TranscodeVideo, Some(read_write())),
        (OperationKind::TranscodeAudio, Some(read_write())),
        (OperationKind::ExtractAudio, Some(read_write())),
        (OperationKind::EditTracks, Some(read_write())),
        (OperationKind::BackUpFile, Some(read_write())),
        (OperationKind::CommitArtifact, Some(read_write())),
        (
            OperationKind::DeleteArtifact,
            Some((
                vec![location_entry(&[Read, Delete])],
                vec![root_entry(&[Read, Delete])],
            )),
        ),
        (
            OperationKind::ScoreQuality,
            Some((vec![location_entry(&[Read])], vec![root_entry(&[Read])])),
        ),
        (OperationKind::IdentifyMedia, None),
        (OperationKind::SyncExternalSystem, None),
    ]
}

const NEED_TWO_FILES: [OperationKind; 2] = [
    OperationKind::CheckFinishedFile,
    OperationKind::TakePictures,
];

fn one_source_operations() -> impl Iterator<Item = &'static OperationKind> {
    OperationKind::ALL
        .iter()
        .filter(|operation| !NEED_TWO_FILES.contains(operation))
}

#[test]
fn the_mapping_table_covers_every_operation_exactly_once() {
    let table = mapping();
    assert_eq!(table.len(), OperationKind::ALL.len() - NEED_TWO_FILES.len());
    for operation in one_source_operations() {
        assert_eq!(
            table
                .iter()
                .filter(|(candidate, _)| candidate == operation)
                .count(),
            1,
            "coverage of {operation:?}"
        );
    }
}

#[test]
fn declaration_for_matches_the_mapping_for_every_operation_and_source() {
    for (operation, expected) in mapping() {
        let Some((from_location, from_root)) = expected else {
            assert_eq!(
                declaration_for(operation, Some(&location_source()), same_root(operation)).unwrap(),
                None,
                "{operation:?} is not byte-touching"
            );
            assert_eq!(
                declaration_for(operation, Some(&root_source()), same_root(operation)).unwrap(),
                None,
                "{operation:?} is not byte-touching"
            );
            continue;
        };
        let cases = [
            (location_source(), from_location),
            (root_source(), from_root),
        ];
        for (source, expected_entries) in cases {
            let declaration = declaration_for(operation, Some(&source), same_root(operation))
                .unwrap()
                .unwrap_or_else(|| panic!("{operation:?} declared nothing"));
            assert_eq!(
                declaration.entries(),
                expected_entries.as_slice(),
                "{operation:?} against {source:?}"
            );
        }
    }
}

#[test]
fn every_produced_declaration_is_canonical_in_construction_order() {
    // `declaration_for` does not sort. If it built entries out of order, `new`
    // would reject them, so this proves the table is transcribed canonically.
    for operation in one_source_operations() {
        for source in [location_source(), root_source()] {
            let produced =
                declaration_for(*operation, Some(&source), same_root(*operation)).unwrap();
            let Some(declaration) = produced else {
                continue;
            };
            assert_eq!(
                ArtifactAccessDeclaration::new(declaration.entries().to_vec()).unwrap(),
                declaration,
                "{operation:?} against {source:?}"
            );
        }
    }
}

#[test]
fn scan_library_projects_a_location_source_to_its_root() {
    let declaration = declaration_for(OperationKind::ScanLibrary, Some(&location_source()), None)
        .unwrap()
        .unwrap();

    assert_eq!(declaration.entries(), [root_entry(&[Read])]);
    assert_eq!(declaration.file_location_ids().count(), 0);
}

#[test]
fn a_byte_touching_operation_without_a_source_is_a_config_error() {
    for operation in OperationKind::ALL.iter().filter(|o| o.is_byte_touching()) {
        let error = declaration_for(*operation, None, same_root(*operation)).unwrap_err();
        assert!(
            matches!(error, VoomError::Config(_)),
            "{operation:?} returned {error:?}"
        );
        assert!(
            error.to_string().contains(operation.as_str()),
            "message names the operation: {error}"
        );
    }
}

#[test]
fn a_non_byte_touching_operation_declares_nothing_even_without_a_source() {
    for operation in OperationKind::ALL.iter().filter(|o| !o.is_byte_touching()) {
        assert_eq!(declaration_for(*operation, None, None).unwrap(), None);
    }
}

#[test]
fn a_root_source_never_names_a_location() {
    for operation in one_source_operations() {
        let Some(declaration) =
            declaration_for(*operation, Some(&root_source()), same_root(*operation)).unwrap()
        else {
            continue;
        };
        assert_eq!(
            declaration.file_location_ids().count(),
            0,
            "{operation:?} named a location from a root source"
        );
        for root in declaration.storage_root_ids() {
            assert_eq!(root, ROOT);
        }
    }
}

const DESTINATION: StorageRootId = StorageRootId(9);

fn output_operations() -> impl Iterator<Item = OperationKind> {
    OperationKind::ALL
        .iter()
        .copied()
        .filter(|operation| destination_role(*operation).is_some())
}

#[test]
fn destination_roles_are_backup_for_back_up_file_and_staging_for_the_other_outputs() {
    use media_dispatch::DestinationRole::{Backup, Staging};
    let roles: Vec<_> = OperationKind::ALL
        .iter()
        .filter_map(|operation| destination_role(*operation).map(|role| (*operation, role)))
        .collect();
    assert_eq!(
        roles,
        OperationKind::ALL
            .iter()
            .filter_map(|operation| match operation {
                OperationKind::BackUpFile => Some((*operation, Backup)),
                OperationKind::Remux
                | OperationKind::TranscodeVideo
                | OperationKind::TranscodeAudio
                | OperationKind::ExtractAudio
                | OperationKind::EditTracks
                | OperationKind::CommitArtifact => Some((*operation, Staging)),
                _ => None,
            })
            .collect::<Vec<_>>()
    );
}

#[test]
fn output_write_names_the_destination_root_and_read_keeps_the_source_location() {
    for operation in output_operations() {
        let declaration = declaration_for(operation, Some(&location_source()), Some(DESTINATION))
            .unwrap()
            .unwrap();
        assert_eq!(
            declaration.entries(),
            [
                entry(root_target(DESTINATION), &[Write]),
                location_entry(&[Read]),
            ],
            "{operation:?}"
        );
    }
}

#[test]
fn root_source_with_a_distinct_destination_declares_two_roots() {
    // Both orders of the two ids, so the result is canonical whichever sorts first.
    for destination in [StorageRootId(3), DESTINATION] {
        let declaration = declaration_for(
            OperationKind::Remux,
            Some(&root_source()),
            Some(destination),
        )
        .unwrap()
        .unwrap();
        let mut expected = vec![
            root_entry(&[Read]),
            entry(root_target(destination), &[Write]),
        ];
        expected.sort();
        assert_eq!(declaration.entries(), expected.as_slice());
    }
}

#[test]
fn destination_presence_must_match_the_destination_role() {
    for operation in OperationKind::ALL.iter().copied() {
        let wrong = if destination_role(operation).is_some() {
            None
        } else {
            Some(DESTINATION)
        };
        let error = declaration_for(operation, Some(&location_source()), wrong).unwrap_err();
        assert!(
            matches!(error, VoomError::Config(_)),
            "{operation:?} returned {error:?}"
        );
    }
}

#[test]
fn declare_stamps_the_destination_it_declares() {
    let mut payload = serde_json::json!({"operation": "remux"});
    let declaration = declare(
        OperationKind::Remux,
        Some(&location_source()),
        Some(DESTINATION),
        &mut payload,
    )
    .unwrap()
    .unwrap();
    assert_eq!(payload[DESTINATION_KEY], serde_json::json!(DESTINATION.0));
    assert_eq!(declaration.storage_root_ids().next(), Some(DESTINATION));

    let mut payload = serde_json::json!({"operation": "probe_file"});
    declare(
        OperationKind::ProbeFile,
        Some(&location_source()),
        None,
        &mut payload,
    )
    .unwrap();
    assert!(payload.get(DESTINATION_KEY).is_none());
}

#[test]
fn a_comparison_with_the_original_reads_two_locations() {
    let other = (StorageRootId(3), FileLocationId(9));
    let pair = TicketStorageSource::Pair {
        finished: (ROOT, LOCATION),
        original: (other.0, Some(other.1)),
    };

    let original = entry(location_target(other.0, other.1), &[Read]);
    let expected = [original, location_entry(&[Read])];
    for operation in [
        OperationKind::CheckFinishedFile,
        OperationKind::ScoreQuality,
        OperationKind::TakePictures,
    ] {
        let declared = declaration_for(operation, Some(&pair), None);
        let declared = declared.unwrap().unwrap();
        assert_eq!(declared.entries(), expected.as_slice(), "{operation:?}");
    }
    assert!(declaration_for(OperationKind::ProbeFile, Some(&pair), None).is_err());
    let held = TicketStorageSource::Pair {
        finished: (ROOT, LOCATION),
        original: (ROOT, None),
    };
    for operation in [OperationKind::ScoreQuality, OperationKind::TakePictures] {
        let declared = declaration_for(operation, Some(&held), None);
        let declared = declared.unwrap().unwrap();
        let whole_root = entry(root_target(ROOT), &[Read]);
        assert_eq!(declared.entries(), [whole_root, location_entry(&[Read])]);
    }
    assert!(declaration_for(OperationKind::CheckFinishedFile, Some(&held), None).is_err());
    for source in [location_source(), root_source()] {
        for operation in NEED_TWO_FILES {
            assert!(declaration_for(operation, Some(&source), None).is_err());
        }
    }
}
