#!/usr/bin/env python3
"""Self-test of film-judder.py with small videos made by ffmpeg."""

import csv
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "film-judder.py"


def motion(rate):
    # Soft: the thin lines of the plain pattern look like an interlaced picture.
    return f"testsrc2=size=320x240:rate={rate}:duration=24,gblur=sigma=2,scroll=h=0.01"


FILM = motion("24000/1001")
TELECINE = "telecine=first_field=top:pattern=23,setfield=tff"
BLEND = "separatefields,tblend=all_mode=average,framestep=2,scale=320:240,setfield=prog"
# file name: (source, verdict); the encoder follows from the name
CLIPS = {
    "film-30.mkv": (f"{FILM},fps=30000/1001", "repeated"),
    "film-60.mkv": (f"{FILM},fps=60000/1001", "repeated"),
    "film-deinterlaced.mkv": (f"{FILM},{TELECINE},yadif=0", "repeated"),
    "film-blended.mkv": (f"{FILM},{TELECINE},{BLEND}", "uneven"),
    "film-woven.mkv": (f"{FILM},{TELECINE}", "interlaced"),
    "video-30.mkv": (motion("30000/1001"), "no"),
    "video-60.mkv": (motion("60000/1001"), "no"),
    "video-15-in-30.mkv": (f"{motion('15000/1001')},fps=30000/1001", "no"),
    "still.mkv": ("color=gray:size=320x240:rate=30000/1001:duration=24", "unclear"),
    "film-24.mkv": (FILM, None),
    "film-30-mpeg2.mpg": (f"{FILM},fps=30000/1001", None),
}


def make(folder, name, source):
    codec = ["libx264", "-preset", "veryfast"]
    if name.endswith(".mpg"):
        codec = ["mpeg2video", "-q:v", "3"]
    subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", source,
         "-pix_fmt", "yuv420p", "-c:v", *codec, str(folder / name)], check=True)


class FilmJudderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name).resolve()
        cls.media = cls.root / "media"
        (cls.media / "sub").mkdir(parents=True)
        (cls.media / ".hidden").mkdir()
        with ThreadPoolExecutor(4) as pool:
            list(pool.map(lambda clip: make(cls.media / "sub", clip[0], clip[1][0]),
                          CLIPS.items()))
        (cls.media / "broken.mkv").write_bytes(b"not a video")
        (cls.media / ".hidden" / "film.mkv").write_bytes(b"not looked at")
        (cls.media / "notes.txt").write_text("not a video")

    def run_script(self, *arguments, out="out"):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *map(str, arguments), "--out", str(self.root / out),
             "--spots", "2", "--jobs", "4"], capture_output=True, text=True, check=False)

    def verdicts(self, out="out"):
        with open(self.root / out / "report.csv", newline="", encoding="utf-8") as file:
            return {Path(row["path"]).name: row["verdict"] for row in csv.DictReader(file)}

    def test_each_kind_of_video_gets_its_verdict(self):
        before = {p: p.stat().st_mtime_ns for p in self.media.rglob("*")}
        done = self.run_script(self.media, out="kinds")
        self.assertEqual(done.returncode, 0, done.stderr)
        expected = {name: verdict for name, (_, verdict) in CLIPS.items() if verdict}
        self.assertEqual(self.verdicts("kinds"), {**expected, "broken.mkv": "error"})
        self.assertIn("2 not tested", done.stdout)
        kinds = Counter(expected.values())
        self.assertIn(f"sub: {kinds['repeated']} repeated, 1 uneven", done.stdout)
        self.assertEqual(before, {p: p.stat().st_mtime_ns for p in self.media.rglob("*")})

    def test_mpeg2_is_tested_on_request(self):
        file = self.media / "sub" / "film-30-mpeg2.mpg"
        self.assertIn("1 not tested", self.run_script(file, out="mpeg2").stdout)
        done = self.run_script(file, "--mpeg2", out="mpeg2")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.verdicts("mpeg2"), {file.name: "repeated"})
        self.assertIn("1 files known", self.run_script(file, "--mpeg2", out="mpeg2").stdout)

    def fake_ffmpeg(self, folder, script):
        """A PATH where ffmpeg is this shell script."""
        fake = self.root / folder / "ffmpeg"
        fake.parent.mkdir()
        fake.write_text("#!/bin/sh\n" + script)
        fake.chmod(0o755)
        return dict(os.environ, PATH=f"{fake.parent}{os.pathsep}{os.environ['PATH']}")

    def test_output_of_a_failed_ffmpeg_is_no_verdict(self):
        env = self.fake_ffmpeg(
            "fails", "for i in $(seq 900); do echo signalstats.YDIF=2.0; done; exit 1")
        done = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.media / "sub" / "film-30.mkv"),
             "--out", str(self.root / "failed")],
            env=env, capture_output=True, text=True, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.verdicts("failed"), {"film-30.mkv": "error"})

    def test_a_stopped_run_ends_soon_and_goes_on_later(self):
        folder = self.root / "many"
        folder.mkdir()
        for n in range(12):
            os.link(self.media / "sub" / "film-30.mkv", folder / f"{n}.mkv")
        started = self.root / "started"
        env = self.fake_ffmpeg("slow", f"echo x >> '{started}'; sleep 1")
        real = shutil.which("ffprobe")
        fake = self.root / "slow" / "ffprobe"
        fake.write_text(f"#!/bin/sh\necho x >> '{started}'\nexec '{real}' \"$@\"")
        fake.chmod(0o755)
        run = subprocess.Popen(
            [sys.executable, str(SCRIPT), str(folder), "--out", str(self.root / "many-out"),
             "--jobs", "2", "--length", "2"], env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            # A shell that runs the tests in the background makes them ignore this signal.
            preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
        deadline = time.monotonic() + 60
        # Both files were probed, and the first sample runs.
        while time.monotonic() < deadline:
            if started.exists() and len(started.read_text().split()) >= 3:
                break
            time.sleep(0.05)
        run.send_signal(signal.SIGINT)
        _, errors = run.communicate(timeout=60)
        self.assertEqual(run.returncode, 1)
        self.assertIn("goes on where it stopped", errors)
        # The two files alone would need 18 commands, and the other ten one each to begin with.
        self.assertLess(len(started.read_text().split()), 8)

    def test_a_folder_name_that_is_not_utf8_can_be_printed(self):
        name = b"caf\xe9"
        try:
            os.mkdir(os.fsencode(self.root) + b"/" + name)
        except OSError:
            self.skipTest("this file system takes only UTF-8 names")
        folder = os.fsencode(self.root) + b"/" + name
        os.link(os.fsencode(self.media / "sub" / "film-30.mkv"), folder + b"/film.mkv")
        done = subprocess.run(
            [sys.executable, os.fsencode(SCRIPT), folder, b"--out", os.fsencode(self.root / "name"),
             b"--spots", b"2"], capture_output=True, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn(b"1 repeated", done.stdout)

    def test_options_below_one_are_refused(self):
        self.assertEqual(self.run_script(self.media, "--length", "0", out="zero").returncode, 2)

    def test_a_second_run_tests_only_what_changed(self):
        folder = self.root / "changing"
        folder.mkdir()
        for name in ("a.mkv", "b.mkv"):
            (folder / name).write_bytes((self.media / "sub" / "film-30.mkv").read_bytes())
        self.assertIn("0 files known, 2 to look at", self.run_script(folder, out="again").stdout)
        with open(self.root / "again" / "results.jsonl", "a", encoding="utf-8") as file:
            file.write('{"path": "cut off')
        self.assertIn("2 files known, 0 to look at", self.run_script(folder, out="again").stdout)
        (folder / "b.mkv").write_bytes((self.media / "sub" / "video-30.mkv").read_bytes())
        self.assertIn("1 files known, 1 to look at", self.run_script(folder, out="again").stdout)
        self.assertEqual(self.verdicts("again"), {"a.mkv": "repeated", "b.mkv": "no"})
        self.assertIn("2 files known, 0 to look at", self.run_script(folder, out="again").stdout)

    def test_a_missing_folder_is_refused(self):
        done = self.run_script(self.root / "missing", out="none")
        self.assertEqual(done.returncode, 2)
        self.assertIn("no such file or folder", done.stderr)


if __name__ == "__main__":
    unittest.main()
