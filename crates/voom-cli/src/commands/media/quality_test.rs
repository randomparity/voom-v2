use super::*;

#[test]
fn a_file_that_cannot_be_written_completely_does_not_stay() {
    let folder = tempfile::tempdir().unwrap();
    let output = folder.path().join("report.html");
    let full = create(&output, |file| {
        file.write_all(b"half")?;
        Err(io::ErrorKind::StorageFull.into())
    });
    assert_eq!(full.unwrap_err().kind(), io::ErrorKind::StorageFull);
    assert!(!output.exists());

    create(&output, |file| file.write_all(b"page")).unwrap();
    let again = create(&output, |file| file.write_all(b"other"));
    assert_eq!(again.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&output).unwrap(), b"page");
}
