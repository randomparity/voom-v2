#!/usr/bin/env python3
"""Exercise ADR 0188 on generated files with Linux directory and file access watches."""

import ctypes
from datetime import datetime
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import tempfile
import time


PRIMARY = "A/movie.mkv"
SUBTITLE = "B/movie.en.srt"
NOTE = "B/movie.en.nfo"
SIDECARS = [NOTE, SUBTITLE]
TIE = "D/movie.mkv"
COMPETITOR = "C/movie.en.mkv"


def watch(root):
    # IN_ACCESS on a directory reports enumeration, unlike opening it for read.
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "inotify_init1")
    folders = {}
    for folder in [root, *[path for path in root.iterdir() if path.is_dir()]]:
        wd = libc.inotify_add_watch(fd, os.fsencode(folder), 1)
        if wd < 0:
            raise OSError(ctypes.get_errno(), "inotify_add_watch")
        folders[wd] = folder
    return fd, folders


def reads(fd, folders, root):
    files = set()
    directories = set()
    while True:
        try:
            batch = os.read(fd, 65536)
        except BlockingIOError:
            return sorted(directories), sorted(files)
        offset = 0
        while offset < len(batch):
            wd, mask, _, length = struct.unpack_from("iIII", batch, offset)
            offset += 16
            if mask & 0x4000 or wd not in folders:
                raise RuntimeError("inotify coverage lost")
            name = os.fsdecode(batch[offset:offset + length].rstrip(b"\0"))
            offset += length
            path = (folders[wd] / name).relative_to(root).as_posix()
            (directories if mask & 0x40000000 else files).add(path)


def wait_for_verification(db, selection):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        status, detail = db.execute("SELECT status,terminal_reason FROM scan_sessions WHERE id=?",
                                    (selection["scan_session_id"],)).fetchone()
        if status == "succeeded":
            return selection["scan_session_id"]
        if status not in ("requested", "running"):
            raise RuntimeError(f"selection {status}: {detail}")
        time.sleep(0.05)
    raise RuntimeError("verification deadline exceeded")


def evidence(db, session, path):
    row = db.execute(
        "SELECT o.provider_object_identity, o.size_bytes, o.modified_at, o.evidence_json, "
        "s.storage_root_id, s.root_epoch, s.owner_node_id, s.owner_incarnation_id "
        "FROM scan_observations o JOIN scan_sessions s ON s.id=o.scan_session_id "
        "WHERE s.id=? AND o.provider_relative_locator=?", (session, path)
    ).fetchone()
    assert row is not None and row[3] and all(v is not None for v in row[4:])
    facts = json.loads(row[3])
    assert facts["content_hash"].startswith("blake3:") and facts["probe_snapshot"]["streams"]
    assert [(s["provider_relative_locator"], s["role"]) for s in facts["sidecars"]] == [
        (NOTE, "nfo"), (SUBTITLE, "external_subtitle")
    ]
    # Each fresh probe has its own wall time. Check it against its session
    # before comparing every other field, including provider and hash source.
    probed = datetime.fromisoformat(facts["probe_snapshot"]["probe"].pop("probed_at"))
    started, completed = db.execute(
        "SELECT started_at,terminal_at FROM scan_sessions WHERE id=? AND status='succeeded'",
        (session,)).fetchone()
    assert datetime.fromisoformat(started) <= probed <= datetime.fromisoformat(completed)
    return row[:3], facts, row[4:]


def published(db, primary):
    rows = db.execute(
        "SELECT p.bundle_id, l.provider_relative_locator, m.role, v.content_hash, v.size_bytes "
        "FROM file_locations origin JOIN file_versions main ON main.id=origin.file_version_id "
        "JOIN asset_bundle_members p ON p.file_asset_id=main.file_asset_id "
        "JOIN asset_bundle_members m ON m.bundle_id=p.bundle_id "
        "JOIN file_versions v ON v.file_asset_id=m.file_asset_id "
        "JOIN file_locations l ON l.file_version_id=v.id "
        "WHERE origin.provider_relative_locator=? AND origin.retired_at IS NULL "
        "AND l.retired_at IS NULL ORDER BY l.provider_relative_locator", (primary,)).fetchall()
    assert sorted(r[1:3] for r in rows) == sorted([
        (primary, "primary_video"), (NOTE, "nfo"), (SUBTITLE, "external_subtitle")]), rows
    return rows


def exercise(stack, root, db):
    root_id = next(r["root_id"] for r in stack.roots if r["role"] == "input")

    def inventory():
        return stack.voom("scan", "--root", root_id, "--inventory-only")["data"]

    timings = {}
    requests = set()

    def select(path, revision):
        entry, = db.execute("SELECT id FROM inventory_entries WHERE provider_relative_locator=?",
                            (path,)).fetchone()
        cursor = ["--after-id", entry - 1] if entry > 1 else []
        listing = stack.voom("inventory", "list", "--root", root_id,
                             *cursor, "--limit", 1)["data"]
        assert listing[0]["id"] == entry and listing[0].get("membership_session_id") == revision
        start = time.monotonic()
        selection = stack.voom("inventory", "verify", "--id", entry)["data"]
        assert selection.get("membership_session_id") == revision, selection
        request = selection.get("request_id")
        assert request and request not in requests and selection["status"] == "admitted", selection
        requests.add(request)
        session = wait_for_verification(db, selection)
        result = stack.voom("inventory", "status", "--request-id", request)["data"]
        assert (result["status"], result["scan_session_id"], result["ticket_id"],
                result["observation_count"]) == ("succeeded", session, selection["ticket_id"], 1), result
        timings.setdefault("verification", time.monotonic() - start)
        return session

    def members(revision, path):
        raw, = db.execute("SELECT sidecars_json FROM inventory_groups WHERE session_id=? "
                          "AND primary_locator=?", (revision, path)).fetchone()
        return [s["provider_relative_locator"] for s in json.loads(raw)]

    expected_cost = sum(
        path.stat().st_size * (3 if path.suffix == ".mkv" else 1)
        for path in root.rglob("*") if path.is_file()
    )
    fd, folders = watch(root)
    try:
        reads(fd, folders, root)  # Discard watcher setup.
        start = time.monotonic()
        initial = inventory()
        timings["inventory"] = time.monotonic() - start
        revision = initial["scan_session_id"]
        assert initial["observation_count"] == 5463 and initial["coverage_complete"], initial
        walked, files = reads(fd, folders, root)
        assert "." in walked and not files, (walked, files)
        assert members(revision, "sample-0256.mkv") == ["sample-0256.srt"]
        grouped, = db.execute("SELECT count(*) FROM inventory_groups WHERE session_id=? "
                              "AND json_array_length(sidecars_json)>0", (revision,)).fetchone()
        assert grouped == 258, grouped
        expected_ids = [row[0] for row in db.execute(
            "SELECT id FROM inventory_entries WHERE storage_root_id=? ORDER BY id", (root_id,))]
        assert len(expected_ids) == 5463
        start = time.monotonic()
        report = stack.voom("inventory", "coverage", "--root", root_id)["data"]
        timings["coverage"] = time.monotonic() - start
        assert (report["total"], report["pending"], report["verified"], report["pending_bytes"]) == (
            5463, 5463, 0, expected_cost), report
        start = time.monotonic()
        ids = []
        cost = 0
        cursor = []
        while True:
            page = stack.voom("inventory", "list", "--root", root_id, "--state", "pending",
                              "--limit", 1000, *cursor)
            items = page["data"]
            assert 0 < len(items) <= 1000
            ids.extend(item["id"] for item in items)
            assert ids == expected_ids[:len(ids)]
            cost += sum(item["logical_bytes"] for item in items)
            if "next_cursor" not in page:
                break
            assert page["next_cursor"] == ids[-1]
            cursor = ["--after-id", ids[-1]]
        timings["pending_listing"] = time.monotonic() - start
        assert ids == expected_ids and cost == expected_cost
        assert reads(fd, folders, root) == ([], [])
        assert db.execute("SELECT count(*) FROM scan_requests WHERE entry_id IS NOT NULL").fetchone() == (0,)
        selected = select(PRIMARY, revision)
        dirs, accessed = reads(fd, folders, root)
        assert not dirs and accessed == [PRIMARY, *SIDECARS], (dirs, accessed)
        repeated = select(PRIMARY, revision)
        assert repeated != selected and reads(fd, folders, root) == (dirs, accessed)
        assert evidence(db, repeated, PRIMARY) == evidence(db, selected, PRIMARY)
    finally:
        os.close(fd)

    assert members(revision, PRIMARY) == SIDECARS and not members(revision, TIE)
    first_revision = revision
    selected_bundle = published(db, PRIMARY)
    start = time.monotonic()
    baseline = stack.voom("scan", "--root", root_id)["data"]
    timings["full"] = time.monotonic() - start
    assert baseline["observation_count"] == 5463, baseline
    assert selected_bundle == published(db, PRIMARY)
    original = evidence(db, selected, PRIMARY)
    assert original == evidence(db, baseline["scan_session_id"], PRIMARY), "full evidence drift"
    # A full sighting invalidates selection. Capture the same tree again.
    revision = inventory()["scan_session_id"]
    (root / COMPETITOR).write_bytes((root / PRIMARY).read_bytes() + b"new")
    assert evidence(db, select(PRIMARY, revision), PRIMARY) == original
    # Alter the interior of a known Matroska metadata field. Preserve the
    # inode, length, mtime and decodability of the generated primary.
    movie = root / PRIMARY
    before = movie.stat()
    marker = movie.read_bytes().index(b"verification-fixture")
    with movie.open("r+b") as stream:
        stream.seek(marker + 5)
        stream.write(b"X")
    os.utime(movie, ns=(before.st_atime_ns, before.st_mtime_ns))
    after = movie.stat()
    assert (before.st_size, before.st_mtime_ns) == (after.st_size, after.st_mtime_ns)
    refreshed = evidence(db, select(PRIMARY, revision), PRIMARY)
    assert refreshed[1]["content_hash"] != original[1]["content_hash"]
    latest = inventory()["scan_session_id"]
    assert members(revision, PRIMARY) == SIDECARS
    pinned, = db.execute("SELECT inventory_session_id FROM verification_membership "
                         "WHERE session_id=? AND lease_id IS NOT NULL", (selected,)).fetchone()
    assert pinned == first_revision
    assert not members(latest, PRIMARY) and not members(latest, TIE)
    assert members(latest, COMPETITOR) == SIDECARS
    evidence(db, select(COMPETITOR, latest), COMPETITOR)
    published(db, COMPETITOR)
    return {"primaries": 5463, "nonempty_groups": grouped, "first_revision": first_revision,
            "current_revision": latest, "unit": "unique paths", "elapsed_local_seconds": timings,
            "inventory_directories": walked, "inventory_payload_paths": files,
            "inventory_directory_count": len(walked), "inventory_payload_count": len(files),
            "verification_directory_count": len(dirs), "verification_payload_count": len(accessed),
            "verification_directories": dirs, "verification_payload_paths": accessed,
            "restored_mtime_refresh": True, "full_evidence_parity": True, "reassignment": True, "fresh_smb_counters": "unavailable"}


def main():
    if not __debug__:
        raise RuntimeError("run with assertions enabled")
    os.umask(0o077)
    spec = importlib.util.spec_from_file_location("bootstrap", Path(__file__).with_name("acceptance-bootstrap.py"))
    bootstrap = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(bootstrap)
    with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parents[1] / ".test-tmp") as temporary:
        base = Path(temporary)
        root = base / "library"
        for name in "ABCD":
            (root / name).mkdir(parents=True)
        subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                        "color=size=32x32:rate=1:duration=1", "-c:v", "libx264", "-threads", "1",
                        "-metadata", "comment=verification-fixture",
                        root / PRIMARY], check=True, timeout=30)
        media = (root / PRIMARY).read_bytes()
        (root / SUBTITLE).write_text("1\n00:00:00,000 --> 00:00:00,900\nTest\n")
        (root / NOTE).write_text("generated")
        (root / TIE).write_bytes(media + b"tie")
        for n in range(5461):
            if n < 257:
                (root / f"sample-{n:04}.srt").write_text(str(n))
            (root / f"sample-{n:04}.mkv").write_bytes(media + struct.pack("<I", n))
        args = bootstrap.parser().parse_args(["serve", "--workdir", str(base / "stack"),
                                             "--input", str(root), "--execution-timeout", "900"])
        with bootstrap.Bootstrap(args) as stack, sqlite3.connect(stack.workdir / "voom.db") as db:
            print(json.dumps(exercise(stack, root, db)))


if __name__ == "__main__":
    main()
