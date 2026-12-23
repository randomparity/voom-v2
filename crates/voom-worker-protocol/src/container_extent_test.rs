use std::io::Cursor;

use super::*;

const EBML_HEADER: [u8; 8] = [0x1a, 0x45, 0xdf, 0xa3, 0x83, 1, 2, 3];
const SEGMENT_ID: [u8; 4] = [0x18, 0x53, 0x80, 0x67];

/// `(declared, actual)` when the bytes are reported as incomplete.
fn shortfall(bytes: &[u8]) -> Option<(u64, u64)> {
    let actual = bytes.len() as u64;
    inspect(&mut Cursor::new(bytes), actual)
        .unwrap()
        .map(|found| (found.declared_bytes, found.actual_bytes))
}

fn matroska(size: &[u8], body_len: usize) -> Vec<u8> {
    [&EBML_HEADER[..], &SEGMENT_ID, size, &vec![0; body_len]].concat()
}

fn mp4_box(kind: [u8; 4], declared: u32, body_len: usize) -> Vec<u8> {
    [&declared.to_be_bytes()[..], &kind, &vec![0; body_len]].concat()
}

fn riff(form: [u8; 4], declared: u32, body_len: usize) -> Vec<u8> {
    [
        &b"RIFF"[..],
        &declared.to_le_bytes(),
        &form,
        &vec![0; body_len],
    ]
    .concat()
}

#[test]
fn matroska_segment_past_the_end_of_the_file_is_incomplete() {
    // Header 8 bytes, ID 4, size 2, body 200.
    assert_eq!(shortfall(&matroska(&[0x40, 200], 200)), None);
    assert_eq!(shortfall(&matroska(&[0x40, 200], 199)), Some((214, 213)));
    let eight_byte_size = [0x01, 0, 0, 0, 0, 0, 0, 200];
    assert_eq!(shortfall(&matroska(&eight_byte_size, 200)), None);
    assert_eq!(shortfall(&matroska(&eight_byte_size, 50)), Some((220, 70)));
}

#[test]
fn matroska_segment_is_found_after_other_elements() {
    let void = [0xec, 0x82, 0, 0];
    let bytes = [&EBML_HEADER[..], &void, &SEGMENT_ID, &[0x8a], &[0; 4]].concat();
    assert_eq!(shortfall(&bytes), Some((27, 21)));
}

#[test]
fn matroska_segment_of_unknown_size_is_not_reported() {
    assert_eq!(shortfall(&matroska(&[0xff], 20)), None);
    let eight_byte_unknown = [0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    assert_eq!(shortfall(&matroska(&eight_byte_unknown, 20)), None);
}

#[test]
fn bytes_after_the_declared_end_are_not_reported() {
    assert_eq!(shortfall(&matroska(&[0x84], 40)), None);
    let mp4 = [mp4_box(*b"ftyp", 16, 8), mp4_box(*b"mdat", 28, 20)].concat();
    assert_eq!(shortfall(&mp4), None);
    let trailer = [mp4, b"TAG trailing text".to_vec()].concat();
    assert_eq!(shortfall(&trailer), None);
}

#[test]
fn mp4_media_box_past_the_end_of_the_file_is_incomplete() {
    for kind in [*b"mdat", *b"moov", *b"moof"] {
        let bytes = [mp4_box(*b"ftyp", 16, 8), mp4_box(kind, 100, 91)].concat();
        assert_eq!(shortfall(&bytes), Some((116, 115)));
    }
}

#[test]
fn mp4_large_and_open_ended_box_sizes_are_understood() {
    let large = |declared: u64, body_len| {
        [
            mp4_box(*b"ftyp", 16, 8),
            mp4_box(*b"mdat", 1, 0),
            declared.to_be_bytes().to_vec(),
            vec![0; body_len],
        ]
        .concat()
    };
    assert_eq!(shortfall(&large(36, 20)), None);
    assert_eq!(
        shortfall(&large(5_000_000_000, 20)),
        Some((5_000_000_016, 52))
    );
    assert_eq!(shortfall(&large(u64::MAX, 20)), None);
    let to_end_of_file = [mp4_box(*b"ftyp", 16, 8), mp4_box(*b"mdat", 0, 20)].concat();
    assert_eq!(shortfall(&to_end_of_file), None);
}

#[test]
fn avi_riff_chunk_past_the_end_of_the_file_is_incomplete() {
    // The declared size counts the 4-byte form type.
    assert_eq!(shortfall(&riff(*b"AVI ", 104, 100)), None);
    assert_eq!(shortfall(&riff(*b"AVI ", 204, 100)), Some((212, 112)));
    let second = [riff(*b"AVI ", 104, 100), riff(*b"AVIX", 204, 100)].concat();
    assert_eq!(shortfall(&second), Some((324, 224)));
    // An odd-sized chunk is followed by one pad byte.
    let padded = [riff(*b"AVI ", 105, 102), riff(*b"AVIX", 204, 100)].concat();
    assert_eq!(shortfall(&padded), Some((326, 226)));
}

#[test]
fn avi_size_quirks_are_not_reported() {
    let counts_its_own_header = riff(*b"AVI ", 112, 100);
    assert_eq!(shortfall(&counts_its_own_header), None);
    assert_eq!(shortfall(&riff(*b"AVI ", 0, 100)), None);
    assert_eq!(shortfall(&riff(*b"AVI ", u32::MAX, 100)), None);
}

#[test]
fn unrecognized_or_unreadable_structure_is_not_reported() {
    for bytes in [
        &b""[..],
        b"short",
        b"a file that is not a media container",
        &riff(*b"WAVE", 900, 10),
        &[&EBML_HEADER[..], &[0; 20]].concat(),
        &mp4_box(*b"mdat", 3, 20),
    ] {
        assert_eq!(shortfall(bytes), None, "{bytes:?}");
    }
}

#[tokio::test]
async fn reports_the_sizes_of_a_cut_file_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.mkv");
    tokio::fs::write(&path, matroska(&[0x40, 200], 50))
        .await
        .unwrap();

    let found = find_incomplete_container(&path).await.unwrap().unwrap();

    assert_eq!(
        found.to_string(),
        "media ends early: the Matroska container declares 214 bytes but the file has 64"
    );
}

#[tokio::test]
async fn a_missing_file_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let result = find_incomplete_container(&dir.path().join("missing.mkv")).await;
    assert!(matches!(result, Err(FileObservationError::Unavailable(_))));
}
