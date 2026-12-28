"""An example scorer for VOOM: SSIM, an older measure of how alike two pictures are.

It needs only Python 3.9 or later and FFmpeg. docs/quality-scorers.md shows how to run it.
"""

import os
import re
import subprocess
import sys
import threading
import time

import voom_worker

FFMPEG = os.environ.get("VOOM_FFMPEG_BIN")
SCENE_SECONDS = 4
LISTED_SCENES = 5
SCORER = {
    "name": "example.ssim",
    "version": "1",
    "measures": [
        {
            "name": "average",
            "better": "higher",
            "min": 0,
            "max": 100,
            "meaning": "how alike both videos are, over the whole video; 100 is the same picture",
        },
        {
            "name": "worst_scene",
            "better": "higher",
            "min": 0,
            "max": 100,
            "meaning": "the lowest score of a scene of 4 seconds",
        },
    ],
}


def score(request, progress):
    scores, log = compare(request, progress)
    new, old = frames_decoded(log, 0), frames_decoded(log, 1)
    if new != old or new != len(scores):
        # Another scorer of this worker could still have scores, so this is not an error of the job.
        reason = f"pictures are compared one by one, but the files have {new} and {old}"
        return {"scores": [], "not_scored": [{"scorer": SCORER["name"], "reason": reason}]}
    scenes = split(scores, seconds(log))
    weakest = sorted(scenes, key=lambda scene: scene["value"])[:LISTED_SCENES]
    values = {"average": average(scores), "worst_scene": weakest[0]["value"]}
    result = {"scorer": SCORER["name"], "version": SCORER["version"], "values": values}
    return {"scores": [{**result, "weakest_scenes": weakest}]}


def compare(request, progress):
    """Returns the score of each picture, and what FFmpeg wrote about the files."""
    command = [FFMPEG, "-hide_banner", "-nostdin", "-nostats", "-v", "verbose"]
    command += ["-i", "file:" + request["converted_path"], "-i", "file:" + request["original_path"]]
    command += ["-filter_complex", graph(request["changes"])]
    command += ["-fps_mode", "passthrough", "-f", "null", "-"]
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    log = []
    reader = threading.Thread(target=lambda: log.extend(process.stderr))
    reader.start()
    scores = []
    told = time.monotonic()
    try:
        for line in process.stdout:
            name, _, value = line.partition(b"=")
            if name == b"lavfi.ssim.All":
                scores.append(float(value))
            if time.monotonic() - told > 5:
                progress(f"{len(scores)} pictures compared")
                told = time.monotonic()
    finally:
        # After an exception the agent no longer waits, so FFmpeg must not go on.
        if sys.exc_info()[0]:
            process.kill()
        process.wait()
        reader.join()
    text = b"".join(log).decode(errors="replace")
    if process.returncode != 0:
        raise voom_worker.Failed(f"FFmpeg ended with {process.returncode}: {text[-2000:]}")
    return scores, text


def graph(changes):
    """Does to the original what the conversion did on purpose, and compares picture by picture."""
    filters = []
    if changes["deinterlaced"]:
        filters.append("bwdif=mode=send_frame:deint=interlaced")
    if changes["new_size"]:
        filters.append("scale={width}:{height}".format(**changes["new_size"]))
    same = "settb=1/25,setpts=N,format=yuv420p10le"
    original = ",".join([*filters, same])
    return (
        f"[0:V:0]{same}[new];[1:V:0]{original}[old];"
        "[new][old]ssim,metadata=print:key=lavfi.ssim.All:file=-"
    )


def frames_decoded(log, file):
    found = re.findall(rf"Input stream #{file}:\d+ \(video\):.*?(\d+) frames decoded", log)
    return max(map(int, found), default=0)


def seconds(log):
    """The length of the converted file, or None if FFmpeg does not know it."""
    found = re.search(r"Duration: (\d+):(\d+):(\d+\.\d+)", log)
    if not found:
        return None
    hours, minutes, rest = found.groups()
    return int(hours) * 3600 + int(minutes) * 60 + float(rest)


def split(scores, length):
    length = length or SCENE_SECONDS
    size = max(1, round(len(scores) * SCENE_SECONDS / length))
    scenes = []
    for start in range(0, len(scores), size):
        part = scores[start : start + size]
        # The last scene can be short, and then one picture would count too much.
        if len(part) == size or not scenes:
            scenes.append(
                {
                    "measure": "worst_scene",
                    "start_ms": round(1000 * length * start / len(scores)),
                    "length_ms": max(1, round(1000 * length * len(part) / len(scores))),
                    "value": average(part),
                }
            )
    return scenes


def average(scores):
    """In hundredths of a point, as VOOM wants it. FFmpeg gives 1 for the same picture."""
    return round(100 * 100 * sum(scores) / len(scores))


if __name__ == "__main__":
    if not FFMPEG:
        sys.exit("ffmpeg_bin is missing in the configuration of this worker")
    voom_worker.run([SCORER], score)
