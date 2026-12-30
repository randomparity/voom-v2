"""The part of a VOOM scorer that talks to the node agent. It needs only Python 3.9 or later.

Copy this file next to your own program. docs/quality-scorers.md describes the messages.
"""

import hmac
import json
import os
import socketserver
import struct
import subprocess
import sys
import threading
import time
from collections import OrderedDict, deque
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PROTOCOL_VERSION = 23
MOST_REQUEST_BYTES = 1024 * 1024
MOST_MESSAGE_BYTES = 64 * 1024
KEPT_ANSWERS = 100
PROGRESS_SECONDS = 5
LONGEST_SILENCE_SECONDS = 600
OPEN_OUTPUT_SECONDS = 10


class Refused(Exception):
    """The request is wrong, so no work starts."""


class Failed(Exception):
    """The files could not be scored at all. The guide lists the classes."""

    def __init__(self, message, failure_class="external_system_unavailable"):
        super().__init__(message)
        self.failure_class = failure_class


class Stopped(Exception):
    """The agent no longer waits for this answer."""


def run(scorers, score):
    """Offers `scorers` until the agent closes stdin.

    `score(request, progress)` gets the request as a dict and returns the result as a dict. It calls
    `progress(text)` again and again while the work goes on, and lets `Stopped` pass through.
    """
    worker = _Worker(scorers, score)
    host, port = os.environ.get("VOOM_WORKER_BIND", "127.0.0.1:0").rsplit(":", 1)
    server = _Server((host, int(port)), _Handler)
    server.worker = worker
    threading.Thread(target=server.serve_forever, daemon=True).start()
    address = "{}:{}".format(*server.server_address)
    print("BOUND " + json.dumps({"addr": address, "scorers": scorers}), flush=True)
    while sys.stdin.buffer.read(1024):
        pass
    # The agent stops the tools too, but not if it was killed itself. The lock stays closed, so that
    # no new tool starts.
    _tools_lock.acquire()
    for tool in _tools:
        tool.kill()
    os._exit(0)


_tools = set()
_tools_lock = threading.Lock()
# Each request is worked on in its own thread.
_request = threading.local()


def run_tool(command, progress, on_output, on_log):
    """Runs a tool, and gives each line of its stdout and stderr to a function, as bytes.

    It calls `progress()` every few seconds, also while the tool writes nothing, and ends the tool
    if the agent no longer waits. A tool that writes nothing for a long time hangs and is ended too.
    Only the tool itself is ended: a script that starts another program must do so with `exec`.
    """
    # The tool does not need to know the secret.
    env = {name: value for name, value in os.environ.items() if name != "VOOM_WORKER_SECRET"}
    pipe = subprocess.PIPE
    with _tools_lock:
        tool = subprocess.Popen(
            command, stdin=subprocess.DEVNULL, stdout=pipe, stderr=pipe, env=env
        )
        _tools.add(tool)
    heard = time.monotonic()
    is_over = False
    problems = []
    tail = deque(maxlen=20)

    def read(stream, use):
        nonlocal heard
        try:
            # A longer line comes in parts, so that it does not fill the memory.
            for line in iter(lambda: stream.readline(4096), b""):
                if is_over:
                    break
                heard = time.monotonic()
                use(line)
        except Exception as error:
            problems.append(error)
            tool.kill()
        finally:
            stream.close()

    def log(line):
        tail.append(line)
        on_log(line)

    readers = [
        threading.Thread(target=read, args=(tool.stdout, on_output), daemon=True),
        threading.Thread(target=read, args=(tool.stderr, log), daemon=True),
    ]
    for reader in readers:
        reader.start()
    pause = getattr(_request, "progress_seconds", PROGRESS_SECONDS)
    told = time.monotonic()
    ended = None
    try:
        while True:
            reading = [reader for reader in readers if reader.is_alive()]
            if tool.poll() is not None:
                now = time.monotonic()
                ended = ended or now
                # Another program can still have the output open, and even write to it.
                silent = now - max(ended, heard) > OPEN_OUTPUT_SECONDS
                if not reading or silent or now - ended > LONGEST_SILENCE_SECONDS:
                    break
            if reading:
                reading[0].join(pause)
            else:
                try:
                    tool.wait(pause)
                except subprocess.TimeoutExpired:
                    pass
            if time.monotonic() - told >= pause:
                progress()
                told = time.monotonic()
            if time.monotonic() - heard > LONGEST_SILENCE_SECONDS:
                raise Failed(f"the tool wrote nothing for {LONGEST_SILENCE_SECONDS} seconds")
    finally:
        tool.kill()
        tool.wait()
        for reader in readers:
            reader.join(1)
        is_over = True
        with _tools_lock:
            _tools.discard(tool)
    if problems:
        raise problems[0]
    if tool.returncode != 0:
        text = b"".join(tail).decode(errors="replace")[-2000:]
        raise Failed(f"the tool ended with {tool.returncode}: {text}")
    if any(reader.is_alive() for reader in readers):
        raise Failed("the tool ended, but a program that it started still runs")


class _Worker:
    def __init__(self, scorers, score):
        self.id = int(os.environ["VOOM_WORKER_ID"])
        self.epoch = int(os.environ["VOOM_WORKER_EPOCH"])
        self.secret = os.environ["VOOM_WORKER_SECRET"]
        self.names = {scorer["name"] for scorer in scorers}
        self.score = score
        # Each request has a key. The value is its body and the answer, or None while it runs.
        self.answers = OrderedDict()
        self.lock = threading.Lock()


class _Server(ThreadingHTTPServer):
    daemon_threads = True

    # The one of HTTPServer asks for the name of this computer, which can take many seconds.
    server_bind = socketserver.TCPServer.server_bind


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 30

    def do_POST(self):
        self.close_connection = True
        routes = {
            "/v1/handshake": self.handshake,
            "/v1/identity": self.identity,
            "/v1/operations": self.operation,
        }
        route = routes.get(self.path)
        if route is None:
            self.answer(404, {"code": "NOT_FOUND"})
        elif route != self.operation or self.is_allowed():
            try:
                length = int(self.headers.get("Content-Length", ""))
                if not 0 <= length <= MOST_REQUEST_BYTES:
                    raise ValueError("the body is too large")
                body = self.rfile.read(length)
                if len(body) != length:
                    raise ValueError("the body is cut")
                request = json.loads(body)
                if not isinstance(request, dict):
                    raise ValueError("the body is not an object")
            except (ValueError, RecursionError) as error:
                self.refuse("INVALID_PAYLOAD", detail=str(error))
            else:
                route(request, body)

    def log_message(self, *_):
        """Says nothing: the agent's log would show each request."""

    def answer(self, status, message):
        body = json.dumps(message).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def refuse(self, code, status=400, **details):
        self.answer(status, {"code": code, **details})

    def refuse_version(self, offered):
        self.refuse("UNSUPPORTED_PROTOCOL_VERSION", offered=offered, expected=PROTOCOL_VERSION)

    def number(self, header):
        text = self.headers.get(header, "")
        return int(text) if text.isascii() and text.isdigit() and len(text) <= 20 else -1

    def is_allowed(self):
        """Checks the headers of a request for work, and refuses it if they are wrong."""
        worker = self.server.worker
        version = self.number("X-Voom-Protocol-Version")
        worker_id = self.number("X-Voom-Worker-Id")
        epoch = self.number("X-Voom-Worker-Epoch")
        secret = self.headers.get("Authorization", "").encode()
        if version < 0:
            self.refuse("INVALID_PAYLOAD", detail="the protocol version is missing")
        elif version != PROTOCOL_VERSION:
            self.refuse_version(version)
        elif min(worker_id, epoch) < 0:
            self.refuse("UNAUTHORIZED_BEARER", 401)
        elif worker_id != worker.id:
            self.refuse("UNKNOWN_WORKER_ID", 401, presented=worker_id)
        elif epoch != worker.epoch:
            self.refuse("STALE_WORKER_EPOCH", 401, presented=epoch, current=worker.epoch)
        elif not hmac.compare_digest(secret, f"Bearer {worker.secret}".encode()):
            self.refuse("UNAUTHORIZED_BEARER", 401)
        else:
            return True
        return False

    def handshake(self, request, _):
        if request.get("offered") == PROTOCOL_VERSION:
            self.answer(200, {"agreed": PROTOCOL_VERSION})
        else:
            self.refuse_version(request.get("offered"))

    def identity(self, request, _):
        """Proves that this is the program the agent started: only it knows the secret."""
        offered = request.get("offered")
        if offered != PROTOCOL_VERSION:
            self.refuse_version(offered)
            return
        try:
            challenge = bytes.fromhex(request.get("challenge"))
            if len(challenge) != 16:
                raise ValueError("it does not have 16 bytes")
        except (TypeError, ValueError) as error:
            self.refuse("INVALID_PAYLOAD", detail=f"the challenge cannot be used: {error}")
            return
        worker = self.server.worker
        self.answer(
            200,
            {
                "worker_id": worker.id,
                "worker_epoch": worker.epoch,
                "protocol_version": PROTOCOL_VERSION,
                "proof": identity_proof(worker.secret, challenge, worker.id, worker.epoch).hex(),
            },
        )

    def operation(self, request, body):
        worker = self.server.worker
        if request.get("operation") != "score_quality":
            self.refuse("UNKNOWN_OPERATION", name=str(request.get("operation")))
            return
        lease = request.get("lease_id")
        key = self.headers.get("X-Voom-Idempotency-Key", "").strip()
        if not key or not isinstance(lease, int):
            self.refuse("INVALID_PAYLOAD", detail="the key or the lease_id is missing")
            return
        with worker.lock:
            known = worker.answers.get(key)
            if known is None:
                worker.answers[key] = (body, None)
        silence = request.get("progress_idle_deadline_ms")
        if not isinstance(silence, int) or silence <= 0:
            silence = 1000 * LONGEST_SILENCE_SECONDS
        _request.progress_seconds = min(PROGRESS_SECONDS, silence / 3000)
        if known is None:
            self.work(key, body, lease, request.get("payload"))
        elif known[1] is None:
            self.refuse("DUPLICATE_IDEMPOTENCY_KEY", key=key, original_status="active")
        elif known[0] != body:
            self.refuse("DUPLICATE_IDEMPOTENCY_KEY", key=key, original_status="completed")
        else:
            self.start_stream()
            self.wfile.write(known[1])

    def work(self, key, body, lease, payload):
        worker = self.server.worker

        def remember(answer):
            with worker.lock:
                worker.answers[key] = (body, answer)
                finished = [old for old, (_, sent) in worker.answers.items() if sent]
                for old in finished[:-KEPT_ANSWERS]:
                    del worker.answers[old]

        def forget():
            with worker.lock:
                if key in worker.answers and worker.answers[key][1] is None:
                    del worker.answers[key]

        try:
            check_request(payload, worker.names)
        except Refused as error:
            forget()
            self.refuse("INVALID_PAYLOAD", detail=str(error))
            return
        try:
            self.stream(lease, payload, remember)
        except Stopped:
            pass
        finally:
            forget()

    def start_stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/x-ndjson")
        self.send_header("Connection", "close")
        self.end_headers()

    def stream(self, lease, payload, remember):
        """Sends one JSON object in each line, and gives `remember` all of them."""
        sent = bytearray()
        count = 0

        def send(message, is_last=False):
            line = json.dumps(message).encode() + b"\n"
            if len(line) > MOST_MESSAGE_BYTES:
                raise Failed("the result is too large", "malformed_worker_result")
            sent.extend(line)
            if is_last:
                # The same request can come again as soon as the agent has the last line.
                remember(bytes(sent))
            try:
                self.wfile.write(line)
            except OSError as error:
                raise Stopped from error

        def frame(kind, **fields):
            nonlocal count
            message = {"kind": kind, "lease_id": lease, "seq": count, "emitted_at": _now()}
            send({**message, **fields}, is_last=kind != "progress")
            count += 1

        def progress(text):
            frame("progress", percent=None, message=text, payload=None)

        try:
            self.start_stream()
        except OSError as error:
            raise Stopped from error
        send({"lease_id": lease, "accepted_at": _now()})
        progress("started")
        try:
            frame("result", payload=self.server.worker.score(payload, progress))
        except Stopped:
            raise
        except Exception as error:  # Whatever it is, the agent must hear of it.
            failure_class = getattr(error, "failure_class", "malformed_worker_result")
            frame(
                "error",
                **{"class": failure_class},
                code=failure_class.upper(),
                message=str(error)[:4000] or repr(error),
                payload=None,
            )


def check_request(request, names):
    if not isinstance(request, dict):
        raise Refused("the payload is not an object")
    for field in ("converted_path", "original_path"):
        if not isinstance(request.get(field), str):
            raise Refused(f"{field} is missing")
    if not isinstance(request.get("changes"), dict):
        raise Refused("changes is missing")
    wanted = request.get("scorers")
    if not isinstance(wanted, list) or not wanted:
        raise Refused("no scorer is wanted")
    for name in wanted:
        if not isinstance(name, str) or name not in names:
            raise Refused(f"there is no scorer {name}")


def _now():
    return datetime.now(timezone.utc).isoformat()


def identity_proof(secret, challenge, worker_id, epoch):
    context = b"voom-worker-identity-v1"
    key = _blake3(secret.encode(), _blake3(context, flags=_CONTEXT), _KEY_MATERIAL)
    numbers = struct.pack(">QQI", worker_id, epoch, PROTOCOL_VERSION)
    message = context + struct.pack(">I", PROTOCOL_VERSION) + challenge + numbers
    return _blake3(message, key, _KEYED)


# BLAKE3 for at most 1024 bytes, because Python has none. The package `blake3` does the same.
_START, _END, _ROOT, _KEYED, _CONTEXT, _KEY_MATERIAL = 1, 2, 8, 16, 32, 64
_IV = struct.pack(
    "<8I",
    *(0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A),
    *(0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19),
)
_ORDER = (2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8)
_MIXED = (
    *((0, 4, 8, 12), (1, 5, 9, 13), (2, 6, 10, 14), (3, 7, 11, 15)),
    *((0, 5, 10, 15), (1, 6, 11, 12), (2, 7, 8, 13), (3, 4, 9, 14)),
)


def _blake3(data, key=_IV, flags=0):
    if len(data) > 1024:
        raise ValueError("this small BLAKE3 takes at most 1024 bytes")
    blocks = [data[start : start + 64] for start in range(0, len(data), 64)] or [b""]
    for index, block in enumerate(blocks):
        last = index == len(blocks) - 1
        here = flags | (_START if index == 0 else 0) | (_END | _ROOT if last else 0)
        key = _compress(key, block, here)
    return key


def _compress(key, block, flags):
    words = struct.unpack("<16I", block.ljust(64, b"\0"))
    state = [*struct.unpack("<8I", key), *struct.unpack("<4I", _IV[:16]), 0, 0, len(block), flags]
    for _ in range(7):
        for index, (a, b, c, d) in enumerate(_MIXED):
            for word, turn_d, turn_b in (
                (words[2 * index], 16, 12),
                (words[2 * index + 1], 8, 7),
            ):
                state[a] = (state[a] + state[b] + word) & 0xFFFFFFFF
                state[d] = _turn(state[d] ^ state[a], turn_d)
                state[c] = (state[c] + state[d]) & 0xFFFFFFFF
                state[b] = _turn(state[b] ^ state[c], turn_b)
        words = [words[old] for old in _ORDER]
    return struct.pack("<8I", *(state[i] ^ state[i + 8] for i in range(8)))


def _turn(word, bits):
    return (word >> bits) | (word << (32 - bits)) & 0xFFFFFFFF
