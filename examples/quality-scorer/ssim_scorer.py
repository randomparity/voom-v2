"""An example scorer for VOOM: SSIM, an older measure of how alike two pictures are.

It needs only Python 3.9 or later and FFmpeg. docs/quality-scorers.md shows how to run it.
"""

import os
import re
import sys

import voom_worker

FFMPEG = os.environ.get("VOOM_FFMPEG_BIN")
SCENE_SECONDS = 4
# From the start of the line, because a title of the video could have the same text.
DECODED = rb"(?:\[in#[^]]*\])?\s*Input stream #([01]):\d+ \(video\):.* (\d+) frames decoded"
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
    scores, times, frames = compare(request, progress)
    new, old = frames["0"], frames["1"]
    if request["changes"]["deinterlace"] == "film":
        old = frames["spread"] - frames["spread"] // 5
    if new != old or new != len(scores):
        # Another scorer of this worker could still have scores, so this is not an error of the job.
        return not_scored(f"pictures are compared one by one, but the files have {new} and {old}")
    if len(times) != new or None in times or times != sorted(times):
        return not_scored("the times of the pictures are not known, so there are no scenes")
    scenes = split(scores, times)
    weakest = sorted(scenes, key=lambda scene: scene["value"])[:LISTED_SCENES]
    values = {"average": average(scores), "worst_scene": weakest[0]["value"]}
    result = {"scorer": SCORER["name"], "version": SCORER["version"], "values": values}
    return {"scores": [{**result, "weakest_scenes": weakest}]}


def not_scored(reason):
    return {"scores": [], "not_scored": [{"scorer": SCORER["name"], "reason": reason}]}


def compare(request, progress):
    """Returns the score and the time of each picture, and how many pictures each file has."""
    command = [FFMPEG, "-hide_banner", "-nostdin", "-nostats", "-v", "verbose"]
    command += ["-i", "file:" + request["converted_path"], "-i", "file:" + request["original_path"]]
    command += ["-filter_complex", graph(request["changes"])]
    command += ["-fps_mode", "passthrough", "-f", "null", "-"]
    scores, times, frames = [], [], {"0": 0, "1": 0, "spread": 0}
    time = None

    def on_output(line):
        nonlocal time
        name, _, value = line.decode().partition("=")
        if name.startswith("frame:"):
            found = re.search(r" pts:(-?\d+) ", line.decode())
            time = int(found[1]) if found else None
        elif name == "voom.time":
            times.append(time)
        elif name == "lavfi.ssim.All":
            scores.append(float(value))

    def on_log(line):
        found = re.match(DECODED, line)
        if found:
            file = found[1].decode()
            frames[file] = max(frames[file], int(found[2]))
        found = re.search(rb" frames in, (\d+) frames out;", line)
        if found:
            frames["spread"] = max(frames["spread"], int(found[1]))

    def tell():
        progress(f"{len(scores)} pictures compared")

    voom_worker.run_tool(command, tell, on_output, on_log)
    return scores, times, frames


def graph(changes):
    """Does to the original what the conversion did on purpose, and compares picture by picture."""
    filters = []
    if changes["deinterlace"] == "auto":
        filters.append("bwdif=mode=send_frame:deint=interlaced")
    if changes["deinterlace"] == "film":
        # Five frames of the original have four pictures of the film. See docs/quality-scorers.md.
        filters.append("setpts=PTS-STARTPTS+0.008/TB,fps=30000/1001:round=down")
        filters.append("fieldmatch=order=auto:combmatch=full")
        filters.append("bwdif=mode=send_frame:deint=interlaced,decimate")
    if changes["new_size"]:
        filters.append("scale={width}:{height}".format(**changes["new_size"]))
    same = "settb=1/25,setpts=N,format=yuv420p10le"
    # Prints the time of each picture in milliseconds, before all get the same distance.
    times = "settb=1/1000,metadata=add:key=voom.time:value=1,"
    times += "metadata=print:key=voom.time:file=-:direct=1"
    original = ",".join([*filters, same])
    return (
        f"[0:V:0]{times},{same}[new];[1:V:0]{original}[old];"
        "[new][old]ssim,metadata=print:key=lavfi.ssim.All:file=-:direct=1"
    )


def split(scores, times):
    """Cuts the video into scenes. `times` has the start of each picture in milliseconds."""
    starts = [0]
    for index, time in enumerate(times):
        if time - times[starts[-1]] >= 1000 * SCENE_SECONDS:
            starts.append(index)
    # The last picture has no next one that tells its length.
    usual = (times[-1] - times[0]) / (len(times) - 1) if len(times) > 1 else 40
    ends = [*times, round(times[-1] + usual)]
    scenes = []
    for start, end in zip(starts, [*starts[1:], len(times)]):
        length = ends[end] - times[start]
        # The last scene can be short, and then one picture would count too much.
        if length >= 1000 * SCENE_SECONDS or not scenes:
            scenes.append(
                {
                    "measure": "worst_scene",
                    "start_ms": max(0, times[start]),
                    "length_ms": max(1, length),
                    "value": average(scores[start:end]),
                }
            )
    return scenes


def average(scores):
    """In hundredths of a point, as VOOM wants it. FFmpeg gives 1 for the same picture.

    SSIM is below 0 for a picture and its negative, which is as bad as 0 here.
    """
    return max(0, round(100 * 100 * sum(scores) / len(scores)))


if __name__ == "__main__":
    if not FFMPEG:
        sys.exit("ffmpeg_bin is missing in the configuration of this worker")
    voom_worker.run([SCORER], score)
