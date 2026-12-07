"""Compare dlna-lite and ReadyMedia (minidlna) on the same Linux filesystem and media corpus."""

import argparse
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import sqlite3
from statistics import median
import subprocess
import sys
import tempfile
import time


IO_FIELDS = ("rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes")
COUNTERS = ("cpu_ms", *IO_FIELDS)
TICKS = os.sysconf("SC_CLK_TCK") if sys.platform == "linux" else 1
POLL_SECONDS = 0.05
DLNA_REFRESH_SECONDS = 30


def proc_tree(pid):
    """Sample the server and live scanner children; proc counters include reaped children."""
    totals = dict.fromkeys((*COUNTERS, "rss_kib"), 0)
    pending = [pid]
    while pending:
        proc = Path("/proc") / str(pending.pop())
        try:
            fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
            io = dict(line.split(":", 1) for line in (proc / "io").read_text().splitlines())
            status = (proc / "status").read_text().splitlines()
            children = (proc / "task" / proc.name / "children").read_text().split()
        except (FileNotFoundError, ProcessLookupError):
            continue
        totals["cpu_ms"] += sum(int(tick) for tick in fields[11:15]) * 1000 / TICKS
        totals["rss_kib"] += next((int(row.split()[1]) for row in status if row.startswith("VmRSS:")), 0)
        for field in IO_FIELDS:
            totals[field] += int(io[field])
        pending.extend(map(int, children))
    return totals


class Sample:
    def __init__(self, pid, from_spawn=False):
        self.pid = pid
        base = proc_tree(pid)
        self.latest = base.copy()
        self.baseline = dict.fromkeys(COUNTERS, 0) if from_spawn else base
        self.rss_peak = base["rss_kib"]

    def update(self):
        current = proc_tree(self.pid)
        for field in COUNTERS:
            self.latest[field] = max(self.latest[field], current[field])
        self.rss_peak = max(self.rss_peak, current["rss_kib"])

    def result(self):
        self.update()
        return {**{key: self.latest[key] - self.baseline[key] for key in COUNTERS}, "peak_rss_kib": self.rss_peak}


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def responds(port, route):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=0.25)
    try:
        connection.request("GET", route)
        response = connection.getresponse()
        return response.status == 200 and b"MediaServer" in response.read()
    except (OSError, http.client.HTTPException):
        return False
    finally:
        connection.close()


def counted(database, query, count):
    try:
        connection = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=0.05)
        try:
            row = connection.execute(query).fetchone()
            return row is not None and row[0] >= count
        finally:
            connection.close()
    except sqlite3.OperationalError:
        return False  # The daemon may still be creating or writing its database.


def ready_process(process, log):
    if process.poll() is not None:
        raise RuntimeError(f"server exited with {process.returncode}:\n{log.read_text(errors='replace')[-3000:]}")


@contextmanager
def running(command, log):
    with log.open("wb") as out:
        launched = time.monotonic()
        with subprocess.Popen(command, stdout=out, stderr=subprocess.STDOUT, start_new_session=True) as process:
            try:
                yield process, launched
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait()


def config(name, binary, state, library, port, scan_rate):
    state.mkdir(exist_ok=True)
    if name == "dlna-lite":
        settings = state / "dlna-lite.toml"
        settings.write_text(f'''[server]
bind = "127.0.0.1:{port}"
ssdp = false
[library]
roots = [{json.dumps(str(library), ensure_ascii=False)}]
refresh_seconds = {DLNA_REFRESH_SECONDS}
scan_files_per_second = {scan_rate}
[database]
kind = "sqlite"
path = "index.sqlite3"
scan = true
''', encoding="utf-8")
        return [binary, settings], "/device.xml", state / "index.sqlite3", "SELECT count(*) FROM media"

    settings = state / "minidlna.conf"
    settings.write_text(f'''port={port}
network_interface=lo
media_dir={library}
db_dir={state}
log_dir={state}
friendly_name=ReadyMedia benchmark
inotify=yes
notify_interval=895
''', encoding="utf-8")
    query = (
        "SELECT (SELECT count(DISTINCT PATH) FROM DETAILS WHERE "
        "(MIME GLOB 'audio/*' OR MIME GLOB 'video/*' OR MIME GLOB 'image/*') "
        "AND PATH IS NOT NULL) WHERE EXISTS (SELECT 1 FROM SETTINGS WHERE KEY='media_dir')"
    )
    return [binary, "-S", "-f", settings, "-P", state / "minidlnad.pid"], "/rootDesc.xml", state / "files.db", query


def measure(name, binary, state, library, files, idle, scan_rate, image=None):
    port = free_port()
    command, route, database, query = config(name, binary, state, library, port, scan_rate)
    warm = database.exists()
    log = state / ("idle.log" if idle else "warm.log" if warm else "empty.log")
    with running(command, log) as (process, launched):
        sampler = Sample(process.pid, from_spawn=True)
        children = Path(f"/proc/{process.pid}/task/{process.pid}/children")
        http_ready = None
        deadline = launched + 240
        while True:
            ready_process(process, log)
            sampler.update()
            if http_ready is None and responds(port, route):
                http_ready = time.monotonic()
            if http_ready is not None and counted(database, query, files):
                # ReadyMedia records the directory and finishes playlist work after the last file.
                if name != "ReadyMedia" or not children.read_text().strip():
                    break
            if time.monotonic() > deadline:
                raise TimeoutError(f"{name} did not index all {files} fixtures:\n{log.read_text(errors='replace')[-3000:]}")
            time.sleep(POLL_SECONDS)

        ready = dict(http_ready_s=http_ready - launched, indexed_and_serving_s=time.monotonic() - launched, **sampler.result())
        if warm and name == "ReadyMedia" and "Scanning " in log.read_text(errors="replace"):
            raise RuntimeError(f"ReadyMedia rebuilt its supposedly warm index:\n{log.read_text(errors='replace')[-3000:]}")
        if idle:
            sampler = Sample(process.pid)
            begin = time.monotonic()
            while time.monotonic() - begin < idle:
                ready_process(process, log)
                time.sleep(0.1)
                sampler.update()
            steady = {"window_s": time.monotonic() - begin, **sampler.result()}

            sampler = Sample(process.pid)
            added = library / "added-after-start.jpg"
            shutil.copyfile(image, added)
            begin = time.monotonic()
            try:
                while not counted(database, query, files + 1):
                    ready_process(process, log)
                    sampler.update()
                    if time.monotonic() - begin > 65:
                        raise TimeoutError(f"{name} did not index the new fixture")
                    time.sleep(POLL_SECONDS)
                change = {"visible_in_index_s": time.monotonic() - begin, **sampler.result()}
            finally:
                added.unlink()
            return ready, steady, change

    ready["database_bytes"] = database.stat().st_size
    return ready, None, None


def summarize(runs):
    return {key: round(median(run[key] for run in runs), 3) for key in runs[0]}


def compare(args):
    fixtures = args.fixtures.resolve()
    video, audio, image = (fixtures / name for name in ("video.mp4", "audio.mp3", "image.jpg"))
    for source in (video, audio, image):
        if not source.is_file() or source.stat().st_size == 0:
            raise ValueError(f"missing playable fixture: {source}")
    binaries = {"dlna-lite": args.dlna_lite.resolve(), "ReadyMedia": shutil.which(args.minidlnad)}
    if not binaries["ReadyMedia"]:
        raise FileNotFoundError(args.minidlnad)
    with tempfile.TemporaryDirectory(prefix="dlna-compare-", dir=args.work_parent) as scratch:
        root = Path(scratch).resolve()
        # ReadyMedia uses a shell command to create a fresh index under db_dir.
        if not re.fullmatch(r"[\w/.-]+", str(root)):
            raise ValueError("use a test directory without spaces or shell metacharacters")
        library = root / "media"
        corpus_bytes = 0
        for index in range(args.files):
            source = video if index % 100 == 0 else audio if index % 100 < 10 else image
            folder = library / f"album-{index // 50:04d}"
            folder.mkdir(parents=True, exist_ok=True)
            corpus_bytes += source.stat().st_size
            shutil.copyfile(source, folder / f"media-{index:06d}{source.suffix}")

        report = {"files": args.files, "corpus_bytes": corpus_bytes, "repetitions": args.runs,
                  "dlna_lite_scan_files_per_second": args.scan_files_per_second, "servers": {}}
        cold = {name: [] for name in binaries}
        warm = {name: [] for name in binaries}
        states = {}
        for run in range(args.runs):
            order = list(binaries.items())
            if run % 2:
                order.reverse()
            for name, binary in order:
                state = root / f"{name}-{run}"
                cold[name].append(measure(name, binary, state, library, args.files, 0, args.scan_files_per_second)[0])
                warm[name].append(measure(name, binary, state, library, args.files, 0, args.scan_files_per_second)[0])
                states[name] = state
                print(f"{name} run {run + 1}: empty index {cold[name][-1]['indexed_and_serving_s']:.2f}s, warm {warm[name][-1]['indexed_and_serving_s']:.2f}s", file=sys.stderr, flush=True)

        for name, binary in binaries.items():
            _, idle, change = measure(name, binary, states[name], library, args.files, args.idle_seconds, args.scan_files_per_second, image)
            report["servers"][name] = {
                "executable_bytes": Path(binary).stat().st_size,
                "empty_index_median": summarize(cold[name]),
                "warm_start_median": summarize(warm[name]),
                "idle": summarize([idle]),
                "added_file": summarize([change]),
            }
            print(f"{name} idle and file addition complete", file=sys.stderr, flush=True)
        return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dlna-lite", type=Path, default=Path("target/release/dlna-lite"))
    parser.add_argument("--minidlnad", default="minidlnad")
    parser.add_argument("--fixtures", type=Path, required=True, help="directory with playable video.mp4, audio.mp3, image.jpg")
    parser.add_argument("--work-parent", type=Path, help="put the disposable corpus on this filesystem")
    parser.add_argument("--files", type=int, default=3000)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--idle-seconds", type=int, default=35)
    parser.add_argument("--scan-files-per-second", type=int, default=0, help="cap dlna-lite's scan rate (default: 0, unlimited)")
    options = parser.parse_args()
    if sys.platform != "linux" or options.files < 10 or options.runs < 1 or options.idle_seconds <= DLNA_REFRESH_SECONDS:
        parser.error("requires Linux, at least 10 files, at least 1 repetition, and more than 30 idle seconds")
    if options.scan_files_per_second < 0:
        parser.error("the scan rate must be nonnegative")
    print(json.dumps(compare(options), indent=2))
