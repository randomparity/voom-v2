#![expect(
    clippy::expect_used,
    reason = "test setup and measurements require successful local operations"
)]

//! Measured schedules for #1330. See docs/media-evidence-baseline/probe-reads.md.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime};

use serde_json::Value;
use voom_ffprobe_worker::{normalize_ffprobe_json, observe_file_facts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    Owner,
    Pre,
    Tool,
    Post,
    Replace,
    Restore,
    Crash,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
struct Reading {
    digest: blake3::Hash,
    facts: Value,
    hash_bytes: usize,
    tool_bytes: usize,
}

type Trial = Result<Reading, &'static str>;

fn scratch() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().expect("private scratch")
}

#[test]
fn clean_pairs() {
    let a = video("640x480");
    let dir = scratch();
    let mut reference = None;
    for first in [true, false, true, false] {
        for baseline in [first, !first] {
            let result = trial(dir.path(), &a, baseline, Fault::None).expect("clean trial");
            assert_eq!(result.digest, blake3::hash(&a));
            assert_eq!(result.hash_bytes, a.len() * if baseline { 3 } else { 2 });
            assert!(result.tool_bytes > 0);
            assert_eq!(result.facts["streams"][0]["width"], 640);
            assert_eq!(&result.facts, reference.get_or_insert(result.facts.clone()));
        }
    }
}

#[test]
fn substitution() {
    let dir = scratch();
    let a = video("640x480");
    let b = video("480x640");
    assert_eq!(a.len(), b.len());
    assert_eq!(trial(dir.path(), &a, true, Fault::Restore), Err("pre"));
    let control = trial(dir.path(), &b, true, Fault::None).expect("valid B");
    let mixed = trial(dir.path(), &a, false, Fault::Restore).expect("missed swap");
    assert_eq!(mixed.digest, blake3::hash(&a));
    assert_ne!(mixed.digest, control.digest);
    assert_eq!(control.facts["streams"][0]["width"], 480);
    assert_eq!(mixed.facts, control.facts);
    assert_eq!(
        fs::read(dir.path().join("source.mov")).expect("restored"),
        a
    );
}

#[test]
fn drift() {
    let dir = scratch();
    let a = video("640x480");
    for baseline in [true, false] {
        for (fault, stage) in [
            (Fault::Owner, "owner"),
            (Fault::Tool, "post"),
            (Fault::Post, "post"),
            (Fault::Replace, if baseline { "pre" } else { "post" }),
        ] {
            assert_eq!(
                trial(dir.path(), &a, baseline, fault),
                Err(stage),
                "{fault:?}"
            );
        }
    }
    assert_eq!(trial(dir.path(), &a, true, Fault::Pre), Err("pre"));
}

#[test]
fn failure_cleanup() {
    let a = video("640x480");
    for baseline in [true, false] {
        for (fault, stage) in [(Fault::Full, "scratch"), (Fault::Crash, "crash")] {
            let dir = scratch();
            assert_eq!(trial(dir.path(), &a, baseline, fault), Err(stage));
            let path = dir.path().to_owned();
            dir.close().expect("cleanup");
            assert!(!path.exists());
            let retry = scratch();
            let clean = trial(retry.path(), &a, baseline, Fault::None).expect("retry");
            assert_eq!(clean.digest, blake3::hash(&a));
        }
    }
}

#[tokio::test]
async fn revalidate() {
    let dir = scratch();
    let a = video("640x480");
    let path = dir.path().join("source.mov");
    for baseline in [true, false] {
        let evidence = trial(dir.path(), &a, baseline, Fault::None).expect("original");
        let before = observe_file_facts(&path).await.expect("current");
        assert_eq!(before.content_hash, format!("blake3:{}", evidence.digest));
        edit(&path, true);
        let after = observe_file_facts(&path).await.expect("revalidated");
        assert_eq!(before.modified_at, after.modified_at);
        assert_eq!(before.size_bytes, after.size_bytes);
        assert_ne!(before.content_hash, after.content_hash);
    }
}

fn video(dimensions: &str) -> Vec<u8> {
    let dir = scratch();
    let path = dir.path().join("fixture.mov");
    let status = Command::new("ffmpeg")
        .env_remove("FFREPORT")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            &format!("color=black:s={dimensions}:r=25"),
            "-frames:v",
            "4",
            "-c:v",
            "rawvideo",
            "-threads",
            "1",
            "-pix_fmt",
            "rgb24",
            "-movflags",
            "+faststart",
            "-fflags",
            "+bitexact",
        ])
        .arg(&path)
        .status()
        .expect("generate video");
    assert!(status.success());
    fs::read(path).expect("video")
}

fn edit(path: &Path, restore_time: bool) {
    let mut file = File::options().write(true).open(path).expect("open writer");
    let time = file.metadata().expect("stat").modified().expect("mtime");
    file.seek(SeekFrom::End(-1024)).expect("interior");
    file.write_all(&[129]).expect("change unread byte");
    let modified = if restore_time {
        time
    } else {
        SystemTime::UNIX_EPOCH
    };
    file.set_modified(modified).expect("set timestamp");
}

fn hash(path: &Path, inject: bool, bytes: &mut usize) -> Option<(blake3::Hash, u64, SystemTime)> {
    let mut file = File::open(path).expect("open live source");
    let stat = |file: &File| {
        let meta = file.metadata().expect("stat");
        (meta.len(), meta.modified().expect("mtime"))
    };
    let before = stat(&file);
    let mut buffer = vec![0; 1024 * 1024];
    let mut hasher = blake3::Hasher::new();
    let mut first = true;
    loop {
        let n = file.read(&mut buffer).expect("read");
        if n == 0 {
            break;
        }
        *bytes += n;
        hasher.update(&buffer[..n]);
        if inject && first {
            edit(path, false);
        }
        first = false;
    }
    (before == stat(&file)).then(|| (hasher.finalize(), before.0, before.1))
}

// Drain a controlled prefix through the pipe before changing the unread tail.
// This fault-only run has no role in the measured seekable clean pair.
fn pipe_probe(path: &Path, crash: bool) -> Result<Value, &'static str> {
    let mut child = Command::new("ffprobe")
        .env_remove("FFREPORT")
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-show_streams",
            "-count_packets",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start probe");
    let mut input = child.stdin.take().expect("pipe");
    let mut source = File::open(path).expect("source");
    let mut prefix = vec![0; 1024 * 1024];
    source.read_exact(&mut prefix).expect("prefix");
    input.write_all(&prefix).expect("feed probe");
    if crash {
        child.kill().expect("interrupt");
    } else {
        edit(path, true);
        std::io::copy(&mut source, &mut input).expect("tail");
    }
    drop(input);
    let output = child.wait_with_output().expect("reap probe");
    if !output.status.success() {
        return Err("crash");
    }
    let raw: Value = serde_json::from_slice(&output.stdout).expect("probe output");
    if raw["streams"][0]["nb_read_packets"] != "4" {
        return Err("incomplete pipe read");
    }
    Ok(raw)
}

fn probe(path: &Path) -> (Value, usize) {
    let output = Command::new("ffprobe")
        .env_remove("FFREPORT")
        .args([
            "-v",
            "debug",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .expect("run probe");
    assert!(output.status.success());
    let stats: Vec<usize> = String::from_utf8(output.stderr)
        .expect("diagnostics")
        .lines()
        .filter(|line| line.contains("AVIOContext"))
        .filter_map(|line| line.split_once("Statistics: "))
        .map(|(_, text)| {
            text.split_once(" bytes read")
                .expect("bytes")
                .0
                .parse()
                .expect("count")
        })
        .collect();
    assert_eq!(stats.len(), 1);
    let raw: Value = serde_json::from_slice(&output.stdout).expect("probe JSON");
    (raw, stats[0])
}

fn trial(dir: &Path, source: &[u8], baseline: bool, fault: Fault) -> Trial {
    let path = dir.join("source.mov");
    // Limit the staging writer instead of filling the host volume.
    let quota = if fault == Fault::Full {
        source.len() / 2
    } else {
        source.len()
    };
    let mut stage = vec![0; quota];
    stage
        .as_mut_slice()
        .write_all(source)
        .map_err(|_| "scratch")?;
    fs::write(&path, &stage).expect("stage fixture");
    let start = Instant::now();
    let mut hash_bytes = 0;
    let owner = hash(&path, fault == Fault::Owner, &mut hash_bytes).ok_or("owner")?;
    let saved = dir.join("saved.mov");
    if matches!(fault, Fault::Replace | Fault::Restore) {
        fs::rename(&path, &saved).expect("save A");
        fs::write(&path, video("480x640")).expect("install B");
        File::options()
            .write(true)
            .open(&path)
            .expect("B")
            .set_modified(owner.2)
            .expect("mtime");
        let installed = fs::metadata(&path).expect("installed B");
        if installed.len() != owner.1 || installed.modified().expect("mtime") != owner.2 {
            return Err("substitute metadata");
        }
    }
    if baseline && hash(&path, fault == Fault::Pre, &mut hash_bytes) != Some(owner) {
        return Err("pre");
    }
    let (raw, tool_bytes) = if matches!(fault, Fault::Tool | Fault::Crash) {
        (pipe_probe(&path, fault == Fault::Crash)?, 0)
    } else {
        probe(&path)
    };
    // An unstated video bitrate would trigger an extra packet scan in production.
    if fault != Fault::Tool
        && raw["streams"][0]["bit_rate"]
            .as_str()
            .and_then(|v| v.parse::<u64>().ok())
            .is_none_or(|n| n == 0)
    {
        return Err("fixture needs packet scan");
    }
    let mut facts =
        normalize_ffprobe_json(raw, "experiment", "2000-01-01T00:00:00Z").expect("normalize");
    facts.as_object_mut().expect("snapshot").remove("raw");
    if fault == Fault::Restore {
        fs::rename(saved, &path).expect("restore A");
    }
    if hash(&path, fault == Fault::Post, &mut hash_bytes) != Some(owner) {
        return Err("post");
    }
    let elapsed = start.elapsed();
    writeln!(
        std::io::stdout(),
        "baseline={baseline} fault={fault:?} digest={} hash_bytes={hash_bytes} tool_bytes={tool_bytes} elapsed={elapsed:?}",
        owner.0
    )
    .expect("record");
    Ok(Reading {
        digest: owner.0,
        facts,
        hash_bytes,
        tool_bytes,
    })
}
