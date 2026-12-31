#!/usr/bin/env python3
"""Find videos with film judder: film stored at a video frame rate.

Film has 24 pictures a second. When it is stored at about 30 (or 60) a second,
some pictures are shown longer than others in a pattern that comes back every
five frames, and slow camera movement looks jerky.

The script only reads the videos. It needs Python 3.9+, ffmpeg and ffprobe.

    film-judder.py FOLDER_OR_FILE... --out REPORT_FOLDER

Verdicts in REPORT_FOLDER/report.csv:
  repeated   film with repeated pictures (the usual case)
  uneven     a five-frame pattern without true repeats, for example film whose
             fields were blended together
  partly     the pattern is there in only some of the moving parts
  no         enough movement and no pattern
  unclear    too little movement in the samples to tell, or a damaged file
  interlaced the pictures are still interlaced; a player can often still fix it
  error      the file could not be read

Files at other frame rates, and MPEG-2 files (normally untouched disc or TV
recordings), are counted but not tested; see --mpeg2.
Results are kept in REPORT_FOLDER/results.jsonl, so a second run only tests
files that are new, changed, or could not be read. Other --spots or --length
test everything again. The report covers the paths of the last run. Names that
begin with "." or "@" inside a folder are left out.

Animation with fewer than 24 drawings a second can look like "partly" or
"repeated". Look at a few pictures before you act on a verdict.
"""
import argparse
import csv
import json
import os
import re
import statistics
import subprocess
import sys
import threading
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor, as_completed

VERSION = 1  # raise when the test changes, so that old results are not reused
EXTENSIONS = {
    ".mkv", ".mp4", ".m4v", ".avi", ".ts", ".m2ts", ".mpg", ".mpeg", ".mov",
    ".wmv", ".webm", ".divx", ".ogm", ".flv", ".vob",
}
CYCLE = 5  # film to video repeats its pattern every five frames
WINDOW = 6 * CYCLE  # one second at 30 frames a second
MOVING = 0.5  # mean brightness change (0-255) that counts as movement
SAME = 0.5  # a repeated picture changes less than this share of its neighbours
LESS = 0.75  # a blended picture changes less than this share
YES, SOME = 0.6, 0.2  # share of moving windows
ENOUGH = 8  # moving windows needed for a verdict
STOP = threading.Event()  # set when the run is stopped, so that no new command starts


def find_files(paths):
    for path in paths:
        if os.path.isfile(path):
            yield os.path.abspath(path)
            continue
        for folder, subfolders, names in os.walk(path, onerror=warn):
            subfolders[:] = sorted(d for d in subfolders if d[0] not in ".@")
            for name in sorted(names):
                if name[0] != "." and os.path.splitext(name)[1].lower() in EXTENSIONS:
                    yield os.path.abspath(os.path.join(folder, name))


def warn(error):
    print(f"warning: {error}", file=sys.stderr)


def rate(text):
    top, _, bottom = (text or "0/1").partition("/")
    return float(top) / float(bottom) if float(bottom or 0) else 0.0


def run(command, seconds):
    if STOP.is_set():
        raise ValueError("stopped")
    return subprocess.run(command, capture_output=True, text=True, errors="replace",
                          timeout=seconds)


def probe(path):
    done = run(
        ["ffprobe", "-v", "error", "-of", "json", "-show_entries",
         "format=duration:stream=codec_type,codec_name,width,height,avg_frame_rate,"
         "r_frame_rate,field_order:stream_disposition=attached_pic", "file:" + path], 120)
    data = json.loads(done.stdout or "{}")
    for stream in data.get("streams", []):
        if stream.get("codec_type") == "video" and not stream["disposition"]["attached_pic"]:
            return {
                "codec": stream.get("codec_name"),
                "size": f"{stream.get('width')}x{stream.get('height')}",
                "fps": round(rate(stream.get("avg_frame_rate"))
                             or rate(stream.get("r_frame_rate")), 3),
                "field_order": stream.get("field_order", "unknown"),
                "seconds": float(data.get("format", {}).get("duration") or 0),
            }
    raise ValueError(done.stderr.strip()[:200] or "no video track")


def sample(path, start, length):
    """Brightness change of each frame, and whether each frame looks interlaced."""
    done = run(
        ["ffmpeg", "-nostdin", "-v", "error", "-threads", "2", "-ss", f"{start:.2f}",
         "-i", "file:" + path, "-t", str(length), "-map", "0:V:0", "-an", "-sn", "-dn",
         "-vf", "idet,scale=160:90:flags=area,format=gray,signalstats,"
                "metadata=mode=print:file=-",
         "-fps_mode", "passthrough", "-f", "null", "-"], 300)
    if done.returncode:
        raise ValueError(done.stderr.strip()[:200] or f"ffmpeg ended with {done.returncode}")
    changes = [float(x) for x in re.findall(r"signalstats\.YDIF=([\d.]+)", done.stdout)]
    kinds = Counter(re.findall(r"idet\.multiple\.current_frame=(\w+)", done.stdout))
    return changes[1:], kinds  # the first frame has nothing before it


def judge_window(changes):
    """None without enough movement, else 'repeated', 'uneven' or 'no'."""
    groups = [changes[i:i + CYCLE] for i in range(0, WINDOW, CYCLE)]
    moving = [g for g in groups if sorted(g)[-2] > MOVING]
    if len(moving) < len(groups) - 1:
        return None
    need = len(moving) - 1

    def phases_below(share):
        # Compare with the second largest change: a cut must not set the scale.
        return [p for p in range(CYCLE)
                if sum(g[p] < share * sorted(g)[-2] for g in moving) >= need]

    # Two phases must move, or this is drawn animation that changes rarely.
    active = sum(statistics.median(g[p] for g in moving) > MOVING for p in range(CYCLE))
    if active >= 2 and 1 <= len(phases_below(SAME)) <= CYCLE - 2:
        return "repeated"
    if active >= 2 and 1 <= len(phases_below(LESS)) <= CYCLE - 2:
        return "uneven"
    return "no"


def judge(path, info, spots, length):
    windows, kinds = Counter(), Counter()
    # Skip the first and last twentieth: titles and credits have other patterns.
    span = info["seconds"] * 0.9
    count = max(1, min(spots, int(span // length)))
    for i in range(count):
        start = info["seconds"] * 0.05 + (i + 0.5) * span / count - length / 2
        changes, seen = sample(path, max(0.0, start), length)
        kinds += seen
        for w in range(0, len(changes) - WINDOW + 1, WINDOW):
            windows[judge_window(changes[w:w + WINDOW]) or "still"] += 1
    moving = windows["repeated"] + windows["uneven"] + windows["no"]
    frames = kinds["tff"] + kinds["bff"] + kinds["progressive"]
    interlaced = (kinds["tff"] + kinds["bff"]) / frames if frames else 0.0
    repeated = windows["repeated"] / moving if moving else 0.0
    pattern = repeated + (windows["uneven"] / moving if moving else 0.0)
    measured = {"moving": moving, "repeated": round(repeated, 2),
                "pattern": round(pattern, 2), "interlaced": round(interlaced, 2)}
    return {"verdict": decide(measured), **measured}


def decide(measured):
    enough = measured["moving"] >= ENOUGH
    # First: film that is still interlaced has no two equal frames, so true
    # repeats outweigh ffmpeg's guess that the frames look interlaced.
    if enough and measured["repeated"] >= YES:
        return "repeated"
    if measured["interlaced"] > 0.25:
        return "interlaced"
    if not enough:
        return "unclear"
    if measured["pattern"] >= YES:
        return "uneven"
    return "partly" if measured["pattern"] >= SOME else "no"


def wanted(info, mpeg2):
    if info["codec"] == "mpeg2video" and not mpeg2:
        return False
    return 28 < info["fps"] < 31 or 56 < info["fps"] < 61


def examine(path, stamp, options):
    result = {"path": path, "stamp": stamp}
    try:
        result.update(probe(path))
        if wanted(result, options.mpeg2):
            result.update(judge(path, result, options.spots, options.length))
        else:
            result["verdict"] = "not tested"
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        result.update(verdict="error", error=str(error)[:300])
    return result


def load(path):
    kept = {}
    if os.path.exists(path):
        with open(path, encoding="utf-8") as lines:
            for line in lines:
                try:
                    item = json.loads(line)
                    kept[item["path"]] = item
                except (ValueError, KeyError):
                    continue  # a line cut off when a run was stopped
    return kept


def write_report(results, out):
    columns = ["verdict", "path", "codec", "size", "fps", "field_order", "moving",
               "repeated", "pattern", "interlaced", "error"]
    order = ["repeated", "uneven", "partly", "interlaced", "unclear", "error", "no"]
    rows = [r for r in results if r["verdict"] in order]
    rows.sort(key=lambda r: (order.index(r["verdict"]), r["path"]))
    with open(os.path.join(out, "report.csv"), "w", newline="", encoding="utf-8",
              errors="surrogateescape") as file:
        writer = csv.DictWriter(file, columns, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(rows)
    print(f"\n{len(results)} files: " + ", ".join(
        f"{n} {v}" for v, n in Counter(r["verdict"] for r in results).most_common()))
    folders = defaultdict(Counter)
    for r in rows:
        if r["verdict"] in order[:3]:
            folders[os.path.dirname(r["path"])][r["verdict"]] += 1
    for folder, counts in sorted(folders.items()):
        print(f"  {folder}: " + ", ".join(f"{n} {v}" for v, n in counts.items()))


def count_of(text):
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("must be 1 or more")
    return number


def main():
    # A name that is not UTF-8 must not end the run when it is printed.
    sys.stdout.reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("paths", nargs="+", help="folders or video files")
    parser.add_argument("--out", required=True, help="folder for the results")
    parser.add_argument("--jobs", type=count_of, default=8, help="files at a time (8)")
    parser.add_argument("--spots", type=count_of, default=8, help="samples per file (8)")
    parser.add_argument("--length", type=count_of, default=10, help="seconds per sample (10)")
    parser.add_argument("--mpeg2", action="store_true", help="test MPEG-2 files too")
    options = parser.parse_args()
    for path in options.paths:
        if not os.path.exists(path):
            parser.error(f"no such file or folder: {path}")
    os.makedirs(options.out, exist_ok=True)
    store = os.path.join(options.out, "results.jsonl")
    settings = [VERSION, options.spots, options.length]
    known, results, work = load(store), [], []
    for path in dict.fromkeys(find_files(options.paths)):
        try:
            status = os.stat(path)
        except OSError as error:
            warn(error)
            continue
        stamp = [status.st_size, status.st_mtime_ns, *settings]
        old = known.get(path)
        if old and old["stamp"] == stamp and old["verdict"] != "error" and not (
                old["verdict"] == "not tested" and wanted(old, options.mpeg2)):
            if "moving" in old:
                old["verdict"] = decide(old)
            results.append(old)
        else:
            work.append((path, stamp))
    print(f"{len(results)} files known, {len(work)} to look at", flush=True)
    with open(store, "a", encoding="utf-8") as file, \
            ThreadPoolExecutor(options.jobs) as pool:
        file.write("\n")  # ends a line that a stopped run cut off
        running = [pool.submit(examine, *item, options) for item in work]
        try:
            for n, future in enumerate(as_completed(running), 1):
                results.append(future.result())
                file.write(json.dumps(results[-1]) + "\n")
                file.flush()
                if n % 200 == 0:
                    print(f"{n} of {len(work)}", flush=True)
        except BaseException:
            STOP.set()
            raise
    write_report(results, options.out)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit("stopped; the same command goes on where it stopped")
