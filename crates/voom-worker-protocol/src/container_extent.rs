//! Detects a media file that stops before the end its own container declares.
//!
//! `FFmpeg` and `mkvmerge` both read such a file to its early end and exit 0, so
//! a worker has to look for itself. The declared and actual sizes in bytes are
//! compared, not durations: a track may legitimately end long before or after
//! the others, but a container never ends before its own last byte.
//!
//! The check prefers a missed cut to a wrong accusation. A container that
//! declares no length, is not recognized, or cannot be parsed is not reported.

use std::fmt::{Display, Formatter};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::file_observation::{FileObservationError, open_regular_file, unavailable};

const EBML_MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];
const MATROSKA_SEGMENT_ID: u64 = 0x1853_8067;
/// Box types that may open an MP4 or `QuickTime` file.
const MP4_LEADING_BOXES: [&[u8; 4]; 8] = [
    b"ftyp", b"styp", b"moov", b"moof", b"mdat", b"wide", b"free", b"skip",
];
/// Box types whose loss loses media. Bytes after the last real box can parse as
/// a huge box of some other type, and players ignore them.
const MP4_MEDIA_BOXES: [&[u8; 4]; 3] = [b"moov", b"moof", b"mdat"];
/// Some AVI writers count the 8-byte chunk header in the declared size.
const AVI_SIZE_SLACK: u64 = 8;
/// Bounds the header reads on a file made of very many tiny elements. An MP4
/// that fragments every packet holds two boxes per packet, so this covers about
/// two hours of video with audio in that rare layout.
const MAX_ELEMENTS: usize = 1_000_000;

/// A file that is shorter than its container says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteContainer {
    pub container: &'static str,
    pub declared_bytes: u64,
    pub actual_bytes: u64,
}

impl Display for IncompleteContainer {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "media ends early: the {} container declares {} bytes but the file has {}",
            self.container, self.declared_bytes, self.actual_bytes
        )
    }
}

/// Report how far short `path` falls of the length its container declares, or
/// `None` when it is complete or declares no usable length.
///
/// Reads only element headers, not media data.
///
/// # Errors
///
/// Returns [`FileObservationError::Unavailable`] when `path` is not a readable
/// regular file.
pub async fn find_incomplete_container(
    path: &Path,
) -> Result<Option<IncompleteContainer>, FileObservationError> {
    let (file, metadata) = open_regular_file(path).await?;
    let mut file = file.into_std().await;
    let actual_bytes = metadata.len();
    tokio::task::spawn_blocking(move || inspect(&mut file, actual_bytes))
        .await
        .map_err(|err| unavailable(path, err))?
        .map_err(|err| unavailable(path, err))
}

fn inspect<R: Read + Seek>(
    reader: &mut R,
    actual_bytes: u64,
) -> io::Result<Option<IncompleteContainer>> {
    let Some(head) = read_at::<12, _>(reader, 0)? else {
        return Ok(None);
    };
    let (container, declared_end) = if head.starts_with(&EBML_MAGIC) {
        ("Matroska", matroska_end(reader)?)
    } else if head.starts_with(b"RIFF") && head.ends_with(b"AVI ") {
        ("AVI", avi_end(reader, actual_bytes)?)
    } else if MP4_LEADING_BOXES.iter().any(|kind| head[4..8] == kind[..]) {
        ("MP4", mp4_end(reader, actual_bytes)?)
    } else {
        return Ok(None);
    };
    Ok(declared_end
        .filter(|declared_bytes| *declared_bytes > actual_bytes)
        .map(|declared_bytes| IncompleteContainer {
            container,
            declared_bytes,
            actual_bytes,
        }))
}

/// End of the first Segment, or `None` when its size is unknown, as in a live
/// recording that was never finalized.
fn matroska_end<R: Read + Seek>(reader: &mut R) -> io::Result<Option<u64>> {
    let mut offset = 0_u64;
    for _ in 0..MAX_ELEMENTS {
        let Some((id, id_len)) = read_vint(reader, offset, true)? else {
            return Ok(None);
        };
        let size_offset = offset + id_len;
        let Some((size, size_len)) = read_vint(reader, size_offset, false)? else {
            return Ok(None);
        };
        let unknown_size = (1_u64 << (7 * size_len)) - 1;
        if size == unknown_size {
            return Ok(None);
        }
        let end = (size_offset + size_len).checked_add(size);
        if id == MATROSKA_SEGMENT_ID {
            return Ok(end);
        }
        let Some(end) = end else {
            return Ok(None);
        };
        offset = end;
    }
    Ok(None)
}

/// Read an EBML variable-length integer and its length in bytes, keeping the
/// length marker for an element ID and dropping it for a size.
fn read_vint<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    keep_marker: bool,
) -> io::Result<Option<(u64, u64)>> {
    let Some([first]) = read_at::<1, _>(reader, offset)? else {
        return Ok(None);
    };
    let len = first.leading_zeros() + 1;
    if len > 8 {
        return Ok(None);
    }
    let mut bytes = [0_u8; 8];
    let start = 8 - len as usize;
    bytes[start] = if keep_marker {
        first
    } else {
        first & !(0x80_u8 >> (len - 1))
    };
    match reader.read_exact(&mut bytes[start + 1..]) {
        Ok(()) => Ok(Some((u64::from_be_bytes(bytes), u64::from(len)))),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

/// End of the first top-level media box that runs past `actual_bytes`.
fn mp4_end<R: Read + Seek>(reader: &mut R, actual_bytes: u64) -> io::Result<Option<u64>> {
    let mut offset = 0_u64;
    for _ in 0..MAX_ELEMENTS {
        let Some([s0, s1, s2, s3, kind @ ..]) = read_at::<8, _>(reader, offset)? else {
            return Ok(None);
        };
        let (size, header_len) = match u32::from_be_bytes([s0, s1, s2, s3]) {
            1 => match read_at::<8, _>(reader, offset + 8)? {
                Some(large) => (u64::from_be_bytes(large), 16),
                None => return Ok(None),
            },
            size => (u64::from(size), 8),
        };
        // Size 0 means "to the end of the file"; other short sizes are invalid.
        if size < header_len {
            return Ok(None);
        }
        let Some(end) = offset.checked_add(size) else {
            return Ok(None);
        };
        if end > actual_bytes {
            let is_media = MP4_MEDIA_BOXES.contains(&&kind);
            return Ok(is_media.then_some(end));
        }
        offset = end;
    }
    Ok(None)
}

/// End of the first RIFF chunk that runs past `actual_bytes`. An AVI over 1 GiB
/// is a sequence of such chunks.
fn avi_end<R: Read + Seek>(reader: &mut R, actual_bytes: u64) -> io::Result<Option<u64>> {
    let mut offset = 0_u64;
    for _ in 0..MAX_ELEMENTS {
        let Some([b'R', b'I', b'F', b'F', size @ ..]) = read_at::<8, _>(reader, offset)? else {
            return Ok(None);
        };
        let size = u32::from_le_bytes(size);
        // Writers leave 0 or the maximum when they never learn the final size.
        if size == 0 || size == u32::MAX {
            return Ok(None);
        }
        let end = offset + 8 + u64::from(size);
        if end > actual_bytes + AVI_SIZE_SLACK {
            return Ok(Some(end));
        }
        offset = end + end % 2;
    }
    Ok(None)
}

/// Read `N` bytes at `offset`, or `None` when the file ends first.
fn read_at<const N: usize, R: Read + Seek>(
    reader: &mut R,
    offset: u64,
) -> io::Result<Option<[u8; N]>> {
    let mut bytes = [0_u8; N];
    reader.seek(SeekFrom::Start(offset))?;
    match reader.read_exact(&mut bytes) {
        Ok(()) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
#[path = "container_extent_test.rs"]
mod tests;
