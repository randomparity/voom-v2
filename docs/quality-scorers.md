# Write a Quality Scorer

A quality scorer compares a converted video with its original and returns numbers. VOOM stores them,
shows them and checks them against limits. VOOM comes with `vmaf`, `banding` and `xpsnr`. You can add
your own in any language, without a change in VOOM
([ADR 0189](adr/0189-scorers-are-workers.md)).

A scorer is part of a worker: a program that the node agent starts and asks over HTTP. This guide
describes **worker protocol 23**.

> A scorer has all rights of the agent's user. VOOM does not put it in a sandbox. Only install
> programs that you trust.

## Start from the example

[`examples/quality-scorer`](../examples/quality-scorer) has a working scorer in Python. It needs Python
3.9 or later and FFmpeg, and no packages:

- `ssim_scorer.py` describes the scorer and compares the videos. Replace this part.
- `voom_worker.py` talks to the node agent and runs tools such as FFmpeg. Copy it next to your program.
  If you write in Python, you need the sections *Describe the scorer*, *Request*, *Result* and *Errors*
  only.

### Check your program

Make a short video and a converted version of it, then:

```bash
cargo run -p voom-conformance --bin check-scorer -- \
  --original old.mkv --converted new.mkv --ffmpeg-bin /usr/bin/ffmpeg \
  /usr/bin/python3 "$PWD/examples/quality-scorer/ssim_scorer.py"
```

This starts the program as the agent does, sends good and bad requests, and prints the scores and the
result of each check. The exit code is 0 if all checks passed, 2 if one failed, and 1 if the checks
could not run. Use `--deinterlace auto` (or `film`) and `--new-size 1280x720` for a video that was converted that way.
The checks cannot tell whether a score is right. `works_once_for_one_key` sends a second request while the
first one is worked on, so it proves nothing for a scorer that answers at once. They fail a program that sends nothing for 30 seconds
while it works. `--longest-silence` changes this limit.

### Add it to a node agent

Add a worker to the [configuration of the agent](runbooks/operator-node-agent.md) and start the agent
again:

```toml
[[workers]]
name = "ssim"
program = "/usr/bin/python3"
args = ["/usr/local/libexec/voom/ssim_scorer.py"]
operations = ["score_quality"]
artifact_access = ["shared_mount"]
max_parallel = 1

[workers.dependencies]
ffmpeg_bin = "/usr/bin/ffmpeg"
```

`program` is an absolute path. Then `voom quality score "<path>" --scorer example.ssim` stores the scores,
and `voom quality show "<path>"` shows them.

A policy can use it like a built-in one:

```text
score video {
  require example.ssim.average >= 95
}
```

The operator guide describes [the limits](runbooks/operator-real-media-execution.md#minimum-quality)
and [what to do with a file that misses one](runbooks/operator-real-media-execution.md#decide-about-a-file-with-low-quality).

## Describe the scorer

The worker lists its scorers when it starts:

```json
{
  "name": "example.ssim",
  "version": "1",
  "measures": [
    {
      "name": "average",
      "better": "higher",
      "min": 0,
      "max": 100,
      "meaning": "how alike both videos are; 100 is the same picture"
    }
  ]
}
```

- `name` is made of words with dots between them, at most 64 bytes. It needs a prefix, such as your own
  name. Only VOOM's scorers have none.
- `version` is one line of text. Change it when the same files can get other values.
- A scorer has at least one measure. Each has its own name of one word, at most 64 bytes. `better` is
  `higher` or `lower`. `min` and `max` are the lowest and highest possible value, in whole units, and `min`
  is below `max`. `meaning` is one line for the user.
- A word has lowercase letters, digits and `_`, and starts with a letter.
- All scorers of a worker together have at most 8 KiB, and no other fields.

Test at the start whether the scorer can work, and leave it out if it cannot. The user then learns that
the scorer does not exist, and not that every video fails.

## Start and end

The agent sets these variables. There is no `PATH` and no `HOME`:

| Variable | Meaning |
|---|---|
| `VOOM_WORKER_BIND` | the address to listen on, `127.0.0.1:0`. Port 0 means any free port |
| `VOOM_WORKER_ID`, `VOOM_WORKER_EPOCH` | numbers that identify this start of the program |
| `VOOM_WORKER_SECRET` | a secret that only the agent and this program know. Do not log it |
| `VOOM_PARALLEL_JOBS` | how many jobs the whole node can run at the same time |
| `VOOM_FFMPEG_BIN`, `VOOM_FFPROBE_BIN` | `ffmpeg_bin` and `ffprobe_bin` of the configuration, if they are there |
| `VOOM_FFMPEG_PROFILE`, `VOOM_FFPROBE_PROFILE` | `native` or `container`, beside the above |
| `VOOM_STARTUP_TOOL_RUNS` | only for VOOM's own workers. Ignore it |

Within 10 seconds the program listens and prints one line of at most 16 KiB to stdout. The address
is `127.0.0.1` with the real port. The agent refuses others, such as `0.0.0.0` or an IPv6 address:

```text
BOUND {"addr":"127.0.0.1:40123","scorers":[…]}
```

The line is all that the agent reads from stdout. It then closes its end, so a program that writes more to
stdout can fail. What the program writes to stderr goes to the log of the agent.

The agent closes stdin when the program has to end. Stop your tools and end within a few seconds. A
shell script around a tool must start it with `exec`, or only the script is stopped. The agent then stops the program and its tools if they still run, but it cannot do that if it was killed itself.

## Messages

All requests are HTTP `POST` with a JSON object of at most 1 MiB. A refusal has the status 400, or 401 if
the sender is wrong, or 404 if there is no such address, and a JSON object with a `code`. The first two
requests below must be answered within 10 seconds.

### `/v1/handshake`

`{"offered": 23}` gets the answer `{"agreed": 23}`. For another version answer
`{"code": "UNSUPPORTED_PROTOCOL_VERSION", "offered": 22, "expected": 23}`.

### `/v1/identity`

The program proves that it is the one that the agent started. The request is
`{"offered": 23, "challenge": "<16 bytes in hex>"}` and the answer:

```json
{"worker_id": 7, "worker_epoch": 2, "protocol_version": 23, "proof": "<32 bytes in hex>"}
```

The proof uses [BLAKE3](https://github.com/BLAKE3-team/BLAKE3). Numbers are big-endian:

```text
context = "voom-worker-identity-v1"
key     = derive_key(context, VOOM_WORKER_SECRET)
message = context ‖ u32(23) ‖ challenge ‖ u64(worker_id) ‖ u64(worker_epoch) ‖ u32(23)
proof   = keyed_hash(key, message)
```

### `/v1/operations`

This is the request for work. Check these headers first:

| Header | Value | Otherwise refuse with |
|---|---|---|
| `X-Voom-Protocol-Version` | `23` | `UNSUPPORTED_PROTOCOL_VERSION` with `offered` and `expected` |
| `X-Voom-Worker-Id` | `VOOM_WORKER_ID` | 401 `UNKNOWN_WORKER_ID` with `presented` |
| `X-Voom-Worker-Epoch` | `VOOM_WORKER_EPOCH` | 401 `STALE_WORKER_EPOCH` with `presented` and `current` |
| `Authorization` | `Bearer <VOOM_WORKER_SECRET>` | 401 `UNAUTHORIZED_BEARER` |

`X-Voom-Idempotency-Key` names the request. If the same key comes again with the same body, send the same
answer again and do not repeat the work. Remember the answer before you send its last line, because the
request can come again right after it. If the body is another one, or the work still runs, refuse with
`DUPLICATE_IDEMPOTENCY_KEY`, the `key`, and the `original_status` `completed` or `active`.

The body has the `operation`, a `lease_id` and the `payload`, which is described below. It also has
`progress_idle_deadline_ms`, the longest time without a `progress` line, and `heartbeat_deadline_ms`, which you
can ignore.

Refuse any operation but `score_quality` with `UNKNOWN_OPERATION` and its `name`, and a payload that you
cannot use with `INVALID_PAYLOAD` and a `detail`.

The answer has the status 200 and is a stream of lines. Each line is a JSON object of at most 64 KiB.
The first comes within 30 seconds, or within `progress_idle_deadline_ms` if that is shorter. The second is a
`progress` line, also if the work takes no time:

```text
{"lease_id":12,"accepted_at":"2026-12-27T10:00:00Z"}
{"kind":"progress","lease_id":12,"seq":0,"emitted_at":"2026-12-27T10:00:00Z","percent":null,"message":"started","payload":null}
{"kind":"result","lease_id":12,"seq":1,"emitted_at":"2026-12-27T10:04:10Z","payload":{…}}
```

`seq` starts at 0 and has no gaps. The last line is a `result` or an `error`, and nothing follows it.

**Send a `progress` line every few seconds.** If there is none for the time
`progress_idle_timeout_seconds` of the agent, the job fails. If the agent closes the connection, stop the
work.

## Request

```json
{
  "converted_path": "/media/show/episode.mkv",
  "converted_expected": {"size_bytes": 1, "content_hash": "blake3:…"},
  "original_path": "/media/.voom-held/episode.mkv",
  "original_expected": {"size_bytes": 2, "content_hash": "blake3:…"},
  "scorers": ["example.ssim"],
  "changes": {"deinterlace": "off", "new_size": {"width": 1280, "height": 720}}
}
```

- Only read the files. The agent compares their size and hash before and after the work, and drops the
  scores if a file changed. You do not need the `…_expected` fields.
- `scorers` are the ones to use. Do not run the others.
- `changes` is what the conversion did on purpose. Do the same to the original before you compare.
  `new_size` is `null` if the size is the same. `deinterlace` is one of:
  - `off`: nothing.
  - `auto`: FFmpeg's `bwdif=mode=send_frame:parity=auto:deint=interlaced`.
  - `film`: the pictures of a film were rebuilt, so the converted video has four frames for every five
    of the original. VOOM uses these filters, one after the other:
    `setpts=PTS-STARTPTS+0.008/TB,fps=30000/1001:round=down`, `fieldmatch=order=auto:combmatch=full`,
    `bwdif=mode=send_frame:parity=auto:deint=interlaced`, `decimate`. If the original is interlaced
    HEVC, AV1, VP8 or VP9, put `setfield=tff` before `fieldmatch`, or `setfield=bff` if ffprobe states
    the `field_order` `bb` or `bt`.

## Result

```json
{
  "scores": [
    {
      "scorer": "example.ssim",
      "version": "1",
      "values": {"average": 9630},
      "weakest_scenes": [{"measure": "average", "start_ms": 8000, "length_ms": 4000, "value": 9102}]
    }
  ],
  "not_scored": [{"scorer": "example.other", "reason": "HDR video is not supported"}]
}
```

- **Values are whole numbers in hundredths:** 9630 means 96.30. They are between `min` and `max`.
- Every scorer of the request is in `scores` or in `not_scored`, once.
- `values` has every measure of the scorer. `version` is the one from the start.
- `weakest_scenes` helps the user to find bad places. It can be left out, and has at most 20 scenes for
  each measure. A scene has a length above 0.
- `reason` is for the user. It is not empty and has at most 4 KiB.

VOOM refuses the whole result if one of these rules is broken, or if there are other fields.

Do not return a number that means nothing. If the files cannot be compared, for example because they have
different numbers of pictures, use `not_scored` with the reason.

## Errors

Use `not_scored` when one scorer cannot score the files. Use an `error` line when the whole job failed:

```text
{"kind":"error","lease_id":12,"seq":4,"emitted_at":"…","class":"external_system_unavailable","code":"EXTERNAL_SYSTEM_UNAVAILABLE","message":"FFmpeg ended with 1: …","payload":null}
```

`class` says what failed, and `code` is the same in capitals. VOOM does not repeat a failed check by itself.
The user can ask for it again.

| `class` | Use it when |
|---|---|
| `artifact_unavailable` | a file cannot be opened |
| `external_system_unavailable` | a tool failed, perhaps only this time |
| `worker_crash` | a signal ended a tool |
| `malformed_media` | a file is damaged |
| `malformed_worker_result` | your program has a bug |

## New versions of the protocol

A worker works with one version of the protocol. After an update of VOOM with another version, the agent
does not use an old worker. If the worker only scores, the agent logs the reason and goes on without it.
Compare this guide with the one of the new release, change the program and the number, and run
`check-scorer` of the new release.

## Limits

- The commands of tools that your program starts are not recorded, as they are for VOOM's own workers.
- VOOM does not install or update scorers.
