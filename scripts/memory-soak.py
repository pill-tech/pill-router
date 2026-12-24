#!/usr/bin/env python3
"""Does the router give memory back once it goes idle?

  scripts/memory-soak.py BINARY [--live]        about a minute
  scripts/memory-soak.py BINARY --cycles 6 --load-secs 25 --idle-secs 20 --final-idle 300
  scripts/memory-soak.py BINARY --latency-only

Runs a release build of pill-router against a fake upstream on this machine
(synthetic data, no network, no real accounts) and repeats load / idle cycles.
Load is what a busy router sees: concurrent requests of up to several MB,
streamed and not, through subscription accounts and API providers, passed
through and translated, with bursts on fresh connections, while the portal's
planner views are read. After each phase it prints one row:

  rss_mb     resident memory of the router process
  swap_mb    its swapped-out memory
  heaps      64 MiB glibc arena heaps mapped (glibc malloc only)
  heap_mb    resident memory in those heaps
  threads    its threads
  live_mb    bytes allocated and not freed (--live)

Reading it: idle RSS far above live_mb is memory the allocator keeps; live_mb
climbing from cycle to cycle is a leak.

--live counts live bytes with a small C shim put in front of malloc
(LD_PRELOAD, needs `cc`). It sees only allocations that go through the C
library's malloc, so with another global allocator it reports the C parts only.

--max-idle-mb N exits 1 when RSS after the final idle is above N.
--env K=V (repeatable) sets a variable for the router, such as
MALLOC_ARENA_MAX=2. --harness PATH adds requests through the workspace's
mock-acp-harness. Linux only; Python standard library only. Allow about
6 GiB of memory with the default load.
"""

import argparse
import asyncio
import json
import multiprocessing as mp
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

MIB = 1024 * 1024
HEAP = 64 * MIB

SHIM = r"""
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <malloc.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>
extern void *__libc_malloc(size_t);
extern void *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t);
extern void *__libc_memalign(size_t, size_t);
extern void __libc_free(void *);
struct counter { atomic_long live, calls; };
static struct counter boot;
static struct counter *_Atomic c = &boot;
static void add(void *p) {
    if (!p) return;
    struct counter *k = atomic_load_explicit(&c, memory_order_relaxed);
    atomic_fetch_add_explicit(&k->live, (long)malloc_usable_size(p), memory_order_relaxed);
    atomic_fetch_add_explicit(&k->calls, 1, memory_order_relaxed);
}
static void sub(size_t n) {
    struct counter *k = atomic_load_explicit(&c, memory_order_relaxed);
    atomic_fetch_sub_explicit(&k->live, (long)n, memory_order_relaxed);
}
__attribute__((constructor)) static void attach(void) {
    const char *path = getenv("SOAK_LIVE_FILE");
    if (!path) return;
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0) return;
    struct counter *k = mmap(0, sizeof *k, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    close(fd);
    /* Only the router itself counts, not what it starts. */
    unsetenv("LD_PRELOAD");
    if (k == MAP_FAILED) return;
    atomic_fetch_add(&k->live, atomic_load(&boot.live));
    atomic_store(&c, k);
}
void *malloc(size_t n) { void *p = __libc_malloc(n); add(p); return p; }
void *calloc(size_t a, size_t b) { void *p = __libc_calloc(a, b); add(p); return p; }
void free(void *p) { if (p) sub(malloc_usable_size(p)); __libc_free(p); }
void *realloc(void *p, size_t n) {
    size_t old = p ? malloc_usable_size(p) : 0;
    void *q = __libc_realloc(p, n);
    if (q || (p && !n)) { sub(old); add(q); }
    return q;
}
void *memalign(size_t a, size_t n) { void *p = __libc_memalign(a, n); add(p); return p; }
void *aligned_alloc(size_t a, size_t n) { return memalign(a, n); }
int posix_memalign(void **out, size_t a, size_t n) {
    void *p = memalign(a, n);
    if (!p) return ENOMEM;
    *out = p;
    return 0;
}
"""


# ------------------------------------------------------------ fake upstream

LOREM = ("the quick brown fox reads a long file and writes a short answer " * 64)[:4096]


def http_head(status, headers):
    lines = [f"HTTP/1.1 {status}"] + [f"{k}: {v}" for k, v in headers]
    return ("\r\n".join(lines) + "\r\n\r\n").encode()


def json_reply(value):
    body = json.dumps(value).encode()
    return http_head("200 OK", [("content-type", "application/json"), ("content-length", len(body))]) + body


async def read_request(r):
    """(method, path, first 4 KiB of the body), the rest read and dropped."""
    head = (await r.readuntil(b"\r\n\r\n")).decode("latin-1").split("\r\n")
    method, path, _ = head[0].split(" ", 2)
    headers = {k.strip().lower(): v.strip() for k, _, v in (h.partition(":") for h in head[1:] if h)}
    first = b""

    async def take(n):
        nonlocal first
        while n:
            chunk = await r.read(min(n, 256 * 1024))
            if not chunk:
                raise asyncio.IncompleteReadError(b"", n)
            if len(first) < 4096:
                first += chunk[: 4096 - len(first)]
            n -= len(chunk)

    if headers.get("transfer-encoding", "").lower() == "chunked":
        while size := int((await r.readuntil(b"\r\n")).split(b";")[0], 16):
            await take(size)
            await r.readexactly(2)
        await r.readuntil(b"\r\n")
    else:
        await take(int(headers.get("content-length", "0")))
    return method, path.split("?")[0], first


def anthropic_events(n, chunks):
    sig = f"sig{n:x}".ljust(4096, "A")
    yield "message_start", {"message": {"id": f"msg_{n:x}", "type": "message", "role": "assistant", "content": [],
                                        "model": "claude-opus-5-5", "usage": {"input_tokens": 1000, "output_tokens": 1}}}
    yield "content_block_start", {"index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}
    yield "content_block_delta", {"index": 0, "delta": {"type": "thinking_delta", "thinking": f"thought {n:x}"}}
    yield "content_block_delta", {"index": 0, "delta": {"type": "signature_delta", "signature": sig}}
    yield "content_block_stop", {"index": 0}
    yield "content_block_start", {"index": 1, "content_block": {"type": "text", "text": ""}}
    for _ in range(chunks):
        yield "content_block_delta", {"index": 1, "delta": {"type": "text_delta", "text": LOREM[:512]}}
    yield "content_block_stop", {"index": 1}
    yield "message_delta", {"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 500}}
    yield "message_stop", {}


def openai_events(n, chunks):
    base = {"id": f"chatcmpl-{n:x}", "object": "chat.completion.chunk", "model": "gpt-soak"}
    for _ in range(chunks):
        yield {**base, "choices": [{"index": 0, "delta": {"content": LOREM[:512]}, "finish_reason": None}]}
    yield {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
           "usage": {"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}}


async def answer(w, path, first):
    n = random.getrandbits(60)
    stream = b'"stream": true' in first
    # The body says how long the reply takes, so latency runs need no pauses.
    pause = 0.0 if b'"soak-fast' in first else 0.02
    chunks = 40
    if path == "/v1/messages":
        if stream:
            w.write(http_head("200 OK", [("content-type", "text/event-stream"), ("transfer-encoding", "chunked")]))
            frames = (f"event: {k}\ndata: {json.dumps({'type': k, **v})}\n\n".encode() for k, v in anthropic_events(n, chunks))
        else:
            content = [{"type": "thinking", "thinking": f"thought {n:x}", "signature": f"sig{n:x}".ljust(4096, "A")},
                       {"type": "text", "text": LOREM * 64}]
            w.write(json_reply({"id": f"msg_{n:x}", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
                                "content": content, "stop_reason": "end_turn",
                                "usage": {"input_tokens": 1000, "output_tokens": 500}}))
            return
    elif path == "/v1/chat/completions":
        if stream:
            w.write(http_head("200 OK", [("content-type", "text/event-stream"), ("transfer-encoding", "chunked")]))
            frames = [f"data: {json.dumps(v)}\n\n".encode() for v in openai_events(n, chunks)] + [b"data: [DONE]\n\n"]
        else:
            w.write(json_reply({"id": f"chatcmpl-{n:x}", "object": "chat.completion", "model": "gpt-soak",
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": LOREM * 64},
                                             "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}}))
            return
    elif path == "/oauth/token":
        w.write(json_reply({"access_token": f"at-{n:x}", "refresh_token": f"rt-{n:x}", "expires_in": 86400}))
        return
    elif path == "/api/oauth/usage":
        w.write(json_reply({"five_hour": {"utilization": n % 60, "resets_at": "2035-01-01T05:00:00Z"},
                            "seven_day": {"utilization": n % 70, "resets_at": "2035-01-07T00:00:00Z"}}))
        return
    elif path == "/api/oauth/profile":
        w.write(json_reply({"organization": {"rate_limit_tier": "default_claude_max_20x"}}))
        return
    else:
        w.write(http_head("404 Not Found", [("content-length", 0)]))
        return
    for f in frames:
        w.write(b"%x\r\n%s\r\n" % (len(f), f))
        await w.drain()
        if pause:
            await asyncio.sleep(pause)
    w.write(b"0\r\n\r\n")


async def upstream_conn(r, w):
    try:
        while True:
            _, path, first = await read_request(r)
            await answer(w, path, first)
            await w.drain()
    except (asyncio.IncompleteReadError, ConnectionError, ValueError):
        pass
    finally:
        w.close()


def upstream_worker(port):
    async def run():
        s = await asyncio.start_server(upstream_conn, "127.0.0.1", port, reuse_port=True, limit=MIB, backlog=1024)
        async with s:
            await s.serve_forever()

    signal.signal(signal.SIGINT, signal.SIG_IGN)
    asyncio.run(run())


# ------------------------------------------------------------ load

def conversation(size, images, openai):
    """The messages of an agent conversation of about `size` bytes, as JSON text."""
    out, total, i = [], 0, 0
    if images:
        data = "iVBORw0KGgo" + "A" * (size // 2)
        part = ({"type": "image_url", "image_url": {"url": f"data:image/png;base64,{data}"}} if openai else
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}})
        out.append({"role": "user", "content": [{"type": "text", "text": "look"}, part]})
        out.append({"role": "assistant", "content": "seen"})
        total = size // 2
    while total < size:
        text = LOREM[: 256 + (i * 977) % 3800]
        if openai:
            out += [{"role": "assistant", "content": None, "tool_calls": [
                        {"id": f"call_{i}", "type": "function", "function": {"name": "read", "arguments": json.dumps({"path": f"f{i}"})}}]},
                    {"role": "tool", "tool_call_id": f"call_{i}", "content": text}]
        else:
            out += [{"role": "assistant", "content": [{"type": "tool_use", "id": f"toolu_{i}", "name": "read", "input": {"path": f"f{i}"}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": f"toolu_{i}", "content": [{"type": "text", "text": text}]}]}]
        total += len(text) + 250
        i += 1
    if not out or out[0]["role"] != "user":
        out.insert(0, {"role": "user", "content": "start"})
    out.append({"role": "user", "content": "go on"})
    return json.dumps(out)


def tools(openai):
    schema = {"type": "object", "properties": {f"p{i}": {"type": "string", "description": LOREM[:120]} for i in range(12)}}
    return json.dumps([{"type": "function", "function": {"name": f"tool{i}", "description": LOREM[:400], "parameters": schema}} if openai else
                       {"name": f"tool{i}", "description": LOREM[:400], "input_schema": schema} for i in range(30)]
                      + ([{"type": "function", "function": {"name": "read", "parameters": schema}}] if openai else
                         [{"name": "read", "input_schema": schema}]))


ROUTES = {
    # name: (path, model, body in the OpenAI chat shape)
    "subscription": ("/v1/messages", "claude-opus-5-5", False),
    "translated": ("/v1/messages", "gpt-soak", False),
    "openai": ("/v1/chat/completions", "gpt-soak", True),
    "openai-to-claude": ("/v1/chat/completions", "claude-opus-5-5", True),
}


class Bodies:
    def __init__(self, sizes):
        self.parts = {}
        for openai in (False, True):
            for size in sizes:
                for images in (False, True):
                    self.parts[openai, size, images] = conversation(size, images, openai).encode()
            self.parts[openai, "tools"] = tools(openai).encode()
        self.sizes = sizes

    def make(self, route, size, stream, images, fast=False):
        path, model, openai = ROUTES[route]
        session = f"{'soak-fast' if fast else 'soak'}-{random.randrange(400)}"
        # `stream` and the session come first: the upstream reads only the start.
        head = {"model": model, "stream": stream, "max_tokens": 4096, "metadata": {"user_id": session}}
        if openai and stream:
            head["stream_options"] = {"include_usage": True}
        if not openai:
            head["system"] = [{"type": "text", "text": LOREM * 4, "cache_control": {"type": "ephemeral"}}]
        body = [json.dumps(head).encode()[:-1], b', "tools": ', self.parts[openai, "tools"],
                b', "messages": ', self.parts[openai, size, images], b"}"]
        return path, body


async def request(port, path, body, reader=None, writer=None):
    """One request on a new connection: (status, seconds to first body byte, seconds in all)."""
    t0 = time.perf_counter()
    r, w = await asyncio.open_connection("127.0.0.1", port, limit=MIB)
    try:
        n = sum(map(len, body))
        verb = "POST" if body else "GET"
        w.write((f"{verb} {path} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nconnection: close\r\n"
                 f"content-type: application/json\r\ncontent-length: {n}\r\n\r\n").encode())
        for part in body:
            w.write(part)
            await w.drain()
        head = await r.readuntil(b"\r\n\r\n")
        status = int(head.split(b" ", 2)[1])
        first = await r.read(65536)
        t1 = time.perf_counter()
        tail = first
        while chunk := await r.read(MIB):
            tail = chunk
        if status != 200:
            raise RuntimeError(f"{path}: {status} {tail[-300:]!r}")
        return t1 - t0, time.perf_counter() - t0
    finally:
        w.close()


def load_worker(port, seed, until, concurrency, sizes, routes, counts):
    random.seed(seed)
    bodies = Bodies(sizes)
    done = failed = 0
    last = None

    async def client(burst):
        nonlocal done, failed, last
        while time.time() < until:
            route = random.choice(routes)
            size = random.choice(sizes)
            path, body = bodies.make(route, size, random.random() < 0.7, random.random() < 0.2)
            try:
                await request(port, path, body)
                done += 1
            except (OSError, RuntimeError, asyncio.IncompleteReadError) as e:
                failed += 1
                last = str(e)[:300]
            if burst:
                # Everybody arrives together, then waits: threads and
                # connections grow and shrink.
                await asyncio.sleep(3 - time.time() % 3)

    async def run():
        await asyncio.gather(*(client(i % 2 == 0) for i in range(concurrency)))

    asyncio.run(run())
    counts.put((done, failed, last))


def portal_worker(port, until, counts):
    done = failed = 0
    last = None

    async def run():
        nonlocal done, failed, last
        i = 0
        while time.time() < until:
            i += 1
            urls = ["/api/overview", "/api/quotas", "/api/resets", f"/api/forecast?days={1 + i % 30}",
                    f"/api/forecast?days={1 + (i * 7) % 30}", "/api/usage", "/api/accounts", "/api/events"]
            for r in await asyncio.gather(*(request(port, u, []) for u in urls), return_exceptions=True):
                if isinstance(r, Exception):
                    failed, last = failed + 1, str(r)[:300]
                else:
                    done += 1
            await asyncio.sleep(0.5)

    asyncio.run(run())
    counts.put((done, failed, last))


# ------------------------------------------------------------ the router

def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def call(port, method, path, value=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method,
                                 data=None if value is None else json.dumps(value).encode(),
                                 headers={"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {path}: {e.code} {e.read()[:500]!r}")


def config(work, port, up, harness):
    # A name (not an address) makes every new upstream connection resolve it,
    # which runs on the blocking pool as it does with a real host name.
    try:
        found = {i[4][0] for i in socket.getaddrinfo("localhost", up, socket.AF_INET, socket.SOCK_STREAM)}
    except OSError:
        found = set()
    host = "localhost" if "127.0.0.1" in found else "127.0.0.1"
    text = f"""
[server]
bind = "127.0.0.1:{port}"
data_dir = {json.dumps(work + "/data")}

[pollers]
interval_secs = 60
anthropic_base_url = "http://{host}:{up}"
openai_base_url = "http://{host}:{up}"
antigravity_quota_base_url = "http://127.0.0.1:9"

[signin.claude_code]
token_url = "http://{host}:{up}/oauth/token"
[signin.codex]
token_url = "http://{host}:{up}/oauth/token"

[[api_providers]]
id = "soak"
dialect = "openai_chat"
base_url = "http://{host}:{up}/v1"
api_keys = ["sk-soak"]

[[models]]
model = "gpt-soak"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["soak"] }}

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"""
    if harness:
        text += f"""
[harness.binaries.codex]
path = {json.dumps(harness)}

[[models]]
model = "gpt-harness"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "codex" }}
"""
    path = work + "/pill-router.toml"
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    os.chmod(path, 0o600)
    return path


def add_accounts(port, n, harness):
    seats = [{"provider": "claude_code", "label": f"seat {i}"} for i in range(n)]
    if harness:
        seats.append({"provider": "codex", "label": "harness", "http_oauth_enabled": False})
    for seat in seats:
        start = call(port, "POST", "/api/accounts/signin/start", seat)
        state = urllib.parse.parse_qs(urllib.parse.urlparse(start["auth_url"]).query)["state"][0]
        call(port, "POST", "/api/accounts/signin/complete", {"flow_id": start["flow_id"], "input": f"code#{state}"})


def wait_for(port):
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", port), 1).close()
            return
        except OSError:
            time.sleep(0.1)
    sys.exit("the fake upstream did not start")


class Router:
    def __init__(self, a, work, up):
        self.port = free_port()
        self.live = None
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PILL_ROUTER_", "MALLOC_", "NOTIFY_")) and not k.lower().endswith("_proxy")}
        env.update(HOME=work, RUST_LOG="warn", **dict(e.split("=", 1) for e in a.env))
        if a.live:
            with open(work + "/shim.c", "w", encoding="utf-8") as f:
                f.write(SHIM)
            subprocess.run(["cc", "-O2", "-shared", "-fPIC", "-fno-builtin", "-o", work + "/shim.so", work + "/shim.c"], check=True)
            self.live = work + "/live"
            with open(self.live, "wb") as f:
                f.write(bytes(16))
            env.update(LD_PRELOAD=work + "/shim.so", SOAK_LIVE_FILE=self.live)
        self.log = open(work + "/router.log", "wb")
        self.proc = subprocess.Popen([a.binary, "--config", config(work, self.port, up, a.harness), "serve"],
                                     env=env, stdout=self.log, stderr=self.log)
        for _ in range(300):
            try:
                call(self.port, "GET", "/api/auth/status")
                break
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.1)
        else:
            self.proc.kill()
        if self.proc.poll() is not None:
            with open(work + "/router.log", encoding="utf-8", errors="replace") as f:
                sys.exit(f"the router did not start:\n{f.read()[-4000:]}")

    def sample(self):
        pid = self.proc.pid
        status = {}
        with open(f"/proc/{pid}/status", encoding="utf-8") as f:
            for line in f:
                k, _, v = line.partition(":")
                status[k] = v.split()
        heaps = heap_kb = 0
        in_heap = False
        with open(f"/proc/{pid}/smaps", encoding="utf-8") as f:
            for line in f:
                word = line.split(None, 1)[0]
                if "-" in word and not word.endswith(":"):
                    lo, hi = (int(x, 16) for x in word.split("-"))
                    in_heap = lo % HEAP == 0 and hi - lo <= HEAP and " rw-p 00000000 00:00 0" in line
                    heaps += in_heap
                elif in_heap and word in ("Rss:", "Swap:"):
                    heap_kb += int(line.split()[1])
        with open(f"/proc/{pid}/stat", encoding="utf-8") as f:
            stat = f.read().rpartition(")")[2].split()
        out = {"rss_mb": int(status["VmRSS"][0]) / 1024, "swap_mb": int(status["VmSwap"][0]) / 1024,
               "peak_mb": int(status["VmHWM"][0]) / 1024, "heaps": heaps, "heap_mb": heap_kb / 1024,
               "threads": int(status["Threads"][0]), "live_mb": None,
               "cpu_s": (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK")}
        if self.live:
            with open(self.live, "rb") as f:
                out["live_mb"] = int.from_bytes(f.read(8), sys.byteorder, signed=True) / MIB
        return out

    def stop(self):
        self.proc.terminate()
        try:
            self.proc.wait(60)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.log.close()


COLUMNS = ("rss_mb", "swap_mb", "peak_mb", "heaps", "heap_mb", "threads", "live_mb", "cpu_s")


def row(phase, s):
    cells = ("-" if s[c] is None else f"{s[c]:.0f}" for c in COLUMNS)
    print(f"{phase:<14}" + "".join(f"{c:>9}" for c in cells), flush=True)


def load(a, router, seconds):
    until = time.time() + seconds
    counts = mp.Queue()
    routes = list(ROUTES)
    jobs = [mp.Process(target=load_worker, args=(router.port, random.random(), until, a.concurrency // a.workers,
                                                 a.sizes, routes, counts)) for _ in range(a.workers)]
    jobs.append(mp.Process(target=portal_worker, args=(router.port, until, counts)))
    if a.harness:
        jobs.append(mp.Process(target=harness_worker, args=(router.port, until, counts)))
    for j in jobs:
        j.start()
    peak = router.sample()
    results = []
    while len(results) < len(jobs):
        try:
            results.append(counts.get(timeout=1))
        except Exception:  # noqa: BLE001 - queue.Empty
            if not any(j.is_alive() for j in jobs) and counts.empty():
                sys.exit("a load worker died")
        s = router.sample()
        peak = s if s["rss_mb"] > peak["rss_mb"] else peak
    for j in jobs:
        j.join()
    done, failed = sum(r[0] for r in results), sum(r[1] for r in results)
    if failed:
        print(f"  {failed} of {done + failed} requests failed, e.g. {next(r[2] for r in results if r[2])}", flush=True)
    if failed > done // 20:
        sys.exit("too many requests failed for this run to mean anything")
    return peak, done


def harness_worker(port, until, counts):
    done = failed = 0
    last = None

    async def one():
        nonlocal done, failed, last
        text = LOREM * random.choice((1, 16, 64))
        body = json.dumps({"model": "gpt-harness", "stream": True, "messages": [{"role": "user", "content": text}]})
        try:
            await request(port, "/v1/chat/completions", [body.encode()])
            done += 1
        except (OSError, RuntimeError, asyncio.IncompleteReadError) as e:
            failed, last = failed + 1, str(e)[:300]

    async def run():
        while time.time() < until:
            await asyncio.gather(*(one() for _ in range(4)))

    asyncio.run(run())
    counts.put((done, failed, last))


def latency(a, router):
    """p50 / p95 of streamed and plain requests, and CPU per request."""
    bodies = Bodies([MIB])

    async def run(route, stream):
        gate = asyncio.Semaphore(8)

        async def one():
            path, body = bodies.make(route, MIB, stream, False, fast=True)
            async with gate:
                return await request(router.port, path, body)

        await asyncio.gather(*(one() for _ in range(40)))
        cpu = router.sample()["cpu_s"]
        times = await asyncio.gather(*(one() for _ in range(a.rounds)))
        return times, router.sample()["cpu_s"] - cpu

    out = {}
    for route in ("subscription", "translated"):
        for stream in (True, False):
            times, cpu = asyncio.run(run(route, stream))
            first, total = (sorted(t[i] * 1000 for t in times) for i in (0, 1))
            p = lambda v, q: v[min(len(v) - 1, int(len(v) * q))]  # noqa: E731
            name = f"{route} {'streamed' if stream else 'plain'}"
            out[name] = {"first_p50": p(first, .5), "first_p95": p(first, .95), "total_p50": p(total, .5),
                         "total_p95": p(total, .95), "cpu_ms": cpu * 1000 / a.rounds}
            print(f"latency {name:<24}" + "".join(f"  {k}={v:.1f}" for k, v in out[name].items()), flush=True)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("binary")
    ap.add_argument("--cycles", type=int, default=3)
    ap.add_argument("--load-secs", type=float, default=8)
    ap.add_argument("--idle-secs", type=float, default=4)
    ap.add_argument("--final-idle", type=float, default=20)
    ap.add_argument("--concurrency", type=int, default=96)
    ap.add_argument("--workers", type=int, default=4, help="load and upstream processes")
    ap.add_argument("--accounts", type=int, default=40)
    ap.add_argument("--sizes", type=lambda s: [int(float(x) * MIB) for x in s.split(",")], default="0.25,1,2,5",
                    help="request body sizes in MiB")
    ap.add_argument("--live", action="store_true")
    ap.add_argument("--harness")
    ap.add_argument("--env", action="append", default=[], metavar="K=V")
    ap.add_argument("--latency-only", action="store_true")
    ap.add_argument("--rounds", type=int, default=200, help="requests per latency case")
    ap.add_argument("--max-idle-mb", type=float)
    ap.add_argument("--json", help="write every sample here")
    a = ap.parse_args()
    if not sys.platform.startswith("linux"):
        sys.exit("needs Linux (/proc)")
    a.binary = os.path.realpath(a.binary)
    a.harness = a.harness and os.path.realpath(a.harness)
    work = tempfile.mkdtemp(prefix="memory-soak-")
    up = free_port()
    upstream = [mp.Process(target=upstream_worker, args=(up,), daemon=True) for _ in range(a.workers)]
    router = None
    code = 0
    try:
        for p in upstream:
            p.start()
        wait_for(up)
        router = Router(a, work, up)
        add_accounts(router.port, a.accounts, a.harness)
        if a.latency_only:
            result = latency(a, router)
        else:
            result = []
            print(f"{'phase':<14}" + "".join(f"{c:>9}" for c in COLUMNS), flush=True)

            def note(phase, s=None):
                s = s or router.sample()
                row(phase, s)
                result.append({"phase": phase, **s})

            note("start")
            for i in range(1, a.cycles + 1):
                peak, done = load(a, router, a.load_secs)
                note(f"load {i}", peak)
                time.sleep(a.final_idle if i == a.cycles else a.idle_secs)
                note(f"idle {i}")
                print(f"  {done} requests", flush=True)
            idle = result[-1]["rss_mb"] + result[-1]["swap_mb"]
            if a.max_idle_mb and idle > a.max_idle_mb:
                print(f"FAIL {idle:.0f} MB held after {a.final_idle:.0f} s idle, over {a.max_idle_mb:.0f} MB")
                code = 1
        if a.json:
            with open(a.json, "w", encoding="utf-8") as f:
                json.dump(result, f, indent=1)
    finally:
        if router:
            router.stop()
        for p in upstream:
            p.terminate()
        shutil.rmtree(work, ignore_errors=True)
    sys.exit(code)


if __name__ == "__main__":
    main()
