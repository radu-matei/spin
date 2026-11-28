#!/usr/bin/env python3
"""Exercise lifecycle exports through a built Spin CLI with local SQLite.

Build the repository-owned fixtures with:
    cargo build --release --target wasm32-wasip2 \
        --manifest-path tests/test-components/components/Cargo.toml \
        --target-dir target/stateful-fixtures \
        -p stateful-router -p stateful-lifecycle-probe

Only Python's standard library is used. Each scenario owns a temporary directory
and localhost listener. Explicit --router/--probe paths can exercise older ABIs.
"""

import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


def wait_until(predicate, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.005)
    raise AssertionError("condition did not become true before the deadline")


def startup_validation(args, root):
    """Invalid apps and unsupported SQLite backends fail before listening."""
    local = 'type = "spin"\npath = "data"'
    cases = [
        ("missing-lifecycle", args.router, True, False, local, "missing spin:stateful-component/lifecycle@0.2.0 export"),
        ("missing-directory", args.probe, True, False, 'type = "spin"', "instance-db requires a directory path"),
        ("remote-backend", args.probe, True, False, 'type = "sqlite-cloud-sync"', "instance-db requires local SQLite"),
        ("attach-files", args.probe, True, False, local + '\nallow_attach_file = true', "instance-db disallows allow_attach_file"),
        ("ambiguous-public-route", args.probe, True, True, local, "public route without an instance identity"),
        ("stateless-private-database", args.router, False, False, local, "private instance-db but is not stateful"),
    ]
    for name, source, stateful, public, config, expected in cases:
        directory = root / name
        directory.mkdir()
        manifest = directory / "spin.toml"
        manifest.write_text(f'''spin_manifest_version = 2
[application]
name = "invalid-stateful-app"
version = "0.1.0"
[[trigger.http]]
route = "/..."
component = "{'target' if public else 'router'}"
[component.router]
source = {json.dumps(str(args.router))}
allowed_outbound_hosts = ["https://spin.alt"]
[component.target]
source = {json.dumps(str(source))}
stateful = {str(stateful).lower()}
sqlite_databases = ["instance-db"]
''')
        runtime = directory / "runtime.toml"
        runtime.write_text(f"[sqlite_database.instance-db]\n{config}\n")
        result = subprocess.run([
            str(args.spin), "up", "-f", str(manifest),
            "--runtime-config-file", str(runtime), "--listen", "127.0.0.1:0",
        ], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=30)
        (directory / "spin.log").write_text(result.stdout)
        assert result.returncode != 0 and expected in result.stdout, (name, result.stdout)
        assert "Serving http" not in result.stdout, result.stdout
        assert not list(directory.rglob("*.db")), "invalid app created a database"
    print("PASS lifecycle, private database and route validation before listening", flush=True)


class Spin:
    def __init__(self, args, root, name, with_database=True, components=None, **limits):
        self.directory = root / name
        self.directory.mkdir(exist_ok=True)
        self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        manifest = self.directory / "spin.toml"
        manifest.write_text(f"""spin_manifest_version = 2
[application]
name = "stateful-lifecycle-e2e"
version = "0.1.0"
[[trigger.http]]
route = "/..."
component = "router"
[component.router]
source = {json.dumps(str(args.router))}
allowed_outbound_hosts = ["https://spin.alt"]
""")
        with manifest.open("a") as output:
            for component, source in (components or {"counter": args.probe}).items():
                output.write(f"""[component.{component}]
source = {json.dumps(str(source))}
stateful = true
{'sqlite_databases = ["instance-db"]' if with_database else ''}
allowed_outbound_hosts = ["https://spin.alt"]
""")
        runtime = self.directory / "runtime.toml"
        runtime.write_text(f"""[sqlite_database.instance-db]
type = "spin"
path = {json.dumps(str(self.directory / 'data'))}
""")
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.port = listener.getsockname()[1]
        defaults = dict(
            idle_timeout="60s",
            snapshot_interval="0s",
            lifecycle_timeout="1s",
            drain_timeout="1s",
            max_instances="16",
            max_requests="8",
        )
        defaults.update(limits)
        command = [
            str(args.spin), "up", "-f", str(manifest),
            "--runtime-config-file", str(runtime),
            "--listen", f"127.0.0.1:{self.port}",
        ]
        for key, value in defaults.items():
            command.extend(["--stateful-" + key.replace("_", "-"), str(value)])
        self.log = (self.directory / "spin.log").open("w")
        self.process = subprocess.Popen(
            command, stdout=self.log, stderr=subprocess.STDOUT, start_new_session=True
        )
        try:
            wait_until(self.ready, 30)
        except BaseException:
            self.stop()
            raise

    def ready(self):
        if self.process.poll() is not None:
            raise AssertionError((self.directory / "spin.log").read_text())
        try:
            with socket.create_connection(("127.0.0.1", self.port), timeout=0.1):
                return True
        except OSError:
            return False

    def request(self, path, method="GET"):
        try:
            with self.http.open(
                urllib.request.Request(f"http://127.0.0.1:{self.port}/{path}", method=method),
                timeout=10,
            ) as response:
                return response.status, response.read().decode().strip()
        except urllib.error.HTTPError as error:
            return error.code, error.read().decode().strip()

    def get(self, path):
        return self.request("counter/" + path)

    def state(self, instance):
        status, text = self.get(instance + "/")
        assert status == 200, (status, text)
        return dict((key, int(value)) for key, value in (part.split("=") for part in text.split()))

    def database_path(self, instance, component="counter"):
        # Locate the logical database by the documented versioned identity key.
        digest = hashlib.sha256(bytes([1]))
        for part in (component, instance):
            value = part.encode()
            digest.update(len(value).to_bytes(8, "big"))
            digest.update(value)
        path = self.directory / "data" / (digest.hexdigest() + ".db")
        return path if path.is_file() else None

    def rows(self, instance):
        path = self.database_path(instance)
        if path is None:
            return {}
        with sqlite3.connect(path) as database:
            return dict(database.execute("SELECT id, value FROM lifecycle"))

    def request_shutdown(self):
        # Signal spin up itself, exercising its forwarding to the HTTP trigger.
        self.process.send_signal(signal.SIGINT)

    def stop(self):
        try:
            if self.process.poll() is None:
                self.request_shutdown()
            assert self.process.wait(timeout=10) == 0
        except subprocess.TimeoutExpired:
            # This process group contains only the test's Spin and its trigger.
            import os
            os.killpg(self.process.pid, signal.SIGKILL)
            self.process.wait()
            raise AssertionError("Spin did not finish graceful shutdown") from None
        finally:
            self.log.close()


def cadence_and_chaining(args, root):
    spin = Spin(args, root, "cadence", idle_timeout="600ms", snapshot_interval="200ms")
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            first = list(pool.map(spin.state, ["alice"] * 4))
        assert first == [{"epoch": 1, "snapshots": 0}] * 4, first
        state = wait_until(lambda: (s if (s := spin.state("alice"))["snapshots"] >= 1 else None))
        assert state["epoch"] == 1, state
        assert spin.state("bob") == {"epoch": 1, "snapshots": 0}
        time.sleep(1)
        assert spin.state("alice") == {"epoch": 2, "snapshots": 0}
        assert spin.get("caller/call-other") == (200, "epoch=1 snapshots=0")
        assert spin.rows("callee")["epoch"] == 1
        assert spin.state("self-initialize") == {"epoch": 1, "snapshots": 0}
        assert spin.state("self-snapshot") == {"epoch": 1, "snapshots": 0}
        state = wait_until(lambda: (s if (s := spin.state("self-snapshot"))["snapshots"] >= 1 else None))
        assert state["epoch"] == 1, state
    finally:
        spin.stop()
    print("PASS concurrent initialization, periodic snapshots, idle reload, isolation, chaining, lifecycle self-call rejection", flush=True)


def traps(args, root):
    spin = Spin(args, root, "traps", snapshot_interval="500ms")
    try:
        assert spin.state("handler") == {"epoch": 1, "snapshots": 0}
        assert spin.get("handler/trap")[0] >= 500
        assert spin.rows("handler") == {"epoch": 1}
        assert spin.state("handler") == {"epoch": 2, "snapshots": 0}
        for epoch in (1, 2):
            assert spin.get("trap-initialize/")[0] >= 500
            assert spin.rows("trap-initialize") == {"epoch": epoch}
        assert spin.state("trap-snapshot") == {"epoch": 1, "snapshots": 0}
        wait_until(lambda: spin.rows("trap-snapshot").get("snapshots") == 1)
        # Native commit can precede delivery of the guest trap by a few polls.
        time.sleep(0.1)
        assert spin.state("trap-snapshot") == {"epoch": 2, "snapshots": 0}
    finally:
        spin.stop()
    print("PASS handler/initialize/snapshot traps, no snapshot after handler trap, committed storage survives", flush=True)


def capacity(args, root):
    spin = Spin(args, root, "capacity", max_instances=1, max_requests=1)
    try:
        assert spin.state("one") == {"epoch": 1, "snapshots": 0}
        with concurrent.futures.ThreadPoolExecutor() as pool:
            slow = pool.submit(spin.get, "one/slow")
            wait_until(lambda: spin.rows("one").get("slow-started") == 1)
            assert spin.get("one/")[0] == 503
            assert spin.get("two/")[0] == 503
            assert slow.result() == (200, "epoch=1 snapshots=0")
        assert spin.get("two/")[0] == 503  # Requests an idle victim to drain.
        wait_until(lambda: spin.get("two/") == (200, "epoch=1 snapshots=0"))
        assert spin.rows("one")["snapshots"] == 1
    finally:
        spin.stop()
    print("PASS bounded request/instance admission and capacity eviction snapshot", flush=True)


def shutdown(args, root, times_out):
    name = "drain-timeout" if times_out else "shutdown"
    spin = Spin(args, root, name, drain_timeout="20ms" if times_out else "1s")
    try:
        assert spin.state("probe") == {"epoch": 1, "snapshots": 0}
        with concurrent.futures.ThreadPoolExecutor() as pool:
            slow = pool.submit(spin.get, "probe/slow")
            wait_until(lambda: spin.rows("probe").get("slow-started") == 1)
            spin.request_shutdown()
            if times_out:
                try:
                    assert slow.result()[0] >= 500
                except (OSError, urllib.error.URLError):
                    pass  # The terminating HTTP listener may close the socket.
            else:
                assert slow.result() == (200, "epoch=1 snapshots=0")
        spin.stop()
        expected = {"epoch": 1, "slow-started": 1}
        if not times_out:
            expected["snapshots"] = 1
        assert spin.rows("probe") == expected
    finally:
        if not spin.log.closed:
            spin.stop()
    print("PASS " + ("drain deadline destroys without snapshot" if times_out else "Ctrl-C drains slow request and persists final snapshot"), flush=True)


def python_smoke(args, root):
    python_args = argparse.Namespace(**vars(args))
    python_args.probe = args.python_probe
    spin = Spin(
        python_args, root, "python", with_database=False,
        idle_timeout="800ms", snapshot_interval="200ms", lifecycle_timeout="5s",
    )
    try:
        assert spin.get("alice/") == (200, "counter alice = 1")
        assert spin.get("alice/") == (200, "counter alice = 2")
        assert spin.get("bob/") == (200, "counter bob = 1")
        time.sleep(0.4)
        assert spin.get("alice/") == (200, "counter alice = 3")
        time.sleep(1.2)
        assert spin.get("alice/") == (200, "counter alice = 1")
    finally:
        spin.stop()
    logs = "".join(p.read_text() for p in (spin.directory / ".spin/logs").glob("*"))
    assert "snapshotting counter alice" in logs
    print("PASS Python async lifecycle, per-instance memory, repeated snapshots, idle reinitialization", flush=True)


def transactions_and_response_bodies(args, root):
    spin = Spin(args, root, "transaction", snapshot_interval="100ms")
    try:
        assert spin.state("probe")["epoch"] == 1
        status, text = spin.get("probe/begin")
        assert status == 200
        initial = dict((key, int(value)) for key, value in (part.split("=") for part in text.split()))
        time.sleep(.4)
        assert spin.state("probe") == initial, "snapshot ran with an open guest transaction"
        assert "transaction-write" not in spin.rows("probe"), "uncommitted write became visible"
        assert spin.get("probe/commit")[0] == 200
        wait_until(lambda: spin.state("probe")["snapshots"] > initial["snapshots"])
        assert spin.rows("probe")["transaction-write"] == 1
    finally:
        spin.stop()

    spin = Spin(args, root, "transaction-final")
    try:
        assert spin.state("probe")["epoch"] == 1
        assert spin.get("probe/begin")[0] == 200
    finally:
        spin.stop()
    assert spin.rows("probe") == {"epoch": 1}, "final drain failed to roll back an open transaction"
    print("PASS open transaction defers periodic snapshot and rolls back on final destruction", flush=True)

    spin = Spin(args, root, "response-body", snapshot_interval="100ms")
    try:
        assert spin.state("probe")["epoch"] == 1
        assert spin.get("probe/slow-body") == (200, "body-start\nbody-end")
        wait_until(lambda: spin.state("probe")["snapshots"] >= 1)
        assert spin.rows("probe")["body-finished"] == 1
        assert spin.state("probe")["epoch"] == 1, "snapshot overlapped a live response body"
    finally:
        spin.stop()
    print("PASS periodic snapshot drains the complete streamed response body", flush=True)


def restart_isolation(args, root):
    for epoch in (1, 2):
        spin = Spin(args, root, "restart", components={"counter": args.probe, "other": args.probe})
        try:
            paths = set()
            for component, instance in (("counter", "a.b"), ("counter", "a_b"), ("other", "a.b")):
                assert spin.request(f"{component}/{instance}/") == (200, f"epoch={epoch} snapshots=0")
                path = spin.database_path(instance, component)
                assert path is not None
                paths.add(path)
                with sqlite3.connect(path) as database:
                    tables = {row[0] for row in database.execute(
                        "SELECT name FROM sqlite_master WHERE type = 'table'"
                    )}
                    assert tables == {"lifecycle", "only_dotted" if instance == "a.b" else "only_underscored"}
            assert len(paths) == 3
        finally:
            spin.stop()
    print("PASS committed rows survive a fresh Spin process with distinct files for components and instance IDs", flush=True)


def sqlite_examples(args, root):
    components = {
        name: args.sqlite_examples / f"stateful_sqlite_{name}.wasm"
        for name in ("counter", "todo", "guestbook")
    }
    for source in components.values():
        assert source.is_file(), source
    spin = Spin(args, root, "sqlite-examples", components=components, idle_timeout="500ms")

    def successful(path, method="GET"):
        status, body = spin.request(path, method)
        assert status == 200, (path, status, body)
        return body

    def persisted():
        assert successful("counter/shared/") == "counter = 5 (2 events)"
        assert successful("counter/tagged-shared/") == "counter = 7 (1 events)"
        assert "[x]" in successful("todo/shared/")
        assert "ada: hello" in successful("guestbook/shared/")

    try:
        assert successful("counter/shared/") == "counter = 0 (0 events)"
        assert successful("counter/shared/incr?by=2", "POST") == "counter = 2 (+2)"
        assert successful("counter/shared/incr?by=3", "POST") == "counter = 5 (+3)"
        assert successful("counter/tagged-shared/incr?by=7", "POST") == "counter = 7 (+7)"
        added = successful("todo/shared/add?text=milk", "POST")
        item_id = added.split("#", 1)[1].split(":", 1)[0]
        assert "[ ]" in successful("todo/shared/")
        assert "(1 updated)" in successful(f"todo/shared/done?id={item_id}", "POST")
        assert successful("todo/other/") == "(empty list)"
        assert "signed by ada" in successful("guestbook/shared/sign?who=ada&msg=hello", "POST")
        persisted()
        normal = spin.database_path("shared")
        tagged = spin.database_path("tagged-shared")
        assert normal != tagged
        with sqlite3.connect(normal) as database:
            assert database.execute("SELECT SUM(delta), COUNT(*) FROM events").fetchone() == (5, 2)
        with sqlite3.connect(tagged) as database:
            assert database.execute("SELECT SUM(delta), COUNT(*) FROM events").fetchone() == (7, 1)
        assert len({normal, spin.database_path("shared", "todo"), spin.database_path("shared", "guestbook")}) == 3
        time.sleep(0.9)
        persisted()
    finally:
        spin.stop()
    # Reopen the same database directory after the first owner has exited.
    spin = Spin(args, root, "sqlite-examples", components=components)
    try:
        persisted()
    finally:
        spin.stop()
    print("PASS counter/tagged counter/todo/guestbook CRUD, component and instance isolation, idle/restart persistence", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    repository = Path(__file__).resolve().parent.parent
    target = Path(os.environ.get("CARGO_TARGET_DIR", repository / "target")).resolve()
    fixtures = target / "stateful-fixtures/wasm32-wasip2/release"
    parser.add_argument("--spin", type=Path, default=target / "release/spin")
    parser.add_argument("--router", type=Path, default=fixtures / "stateful_router.wasm")
    parser.add_argument("--probe", type=Path,
                        help="override the repository probe, e.g. an older SDK ABI fixture")
    parser.add_argument("--extended-probe", action="store_true",
                        help="also require transaction/body routes from an explicitly supplied probe")
    parser.add_argument("--python-probe", type=Path, help="optional Python spin-stateful example Wasm")
    parser.add_argument("--sqlite-examples", type=Path, help="optional directory containing built Rust stateful_sqlite examples")
    parser.add_argument("--keep", action="store_true", help="keep test files after success")
    args = parser.parse_args()
    extended_probe = args.probe is None or args.extended_probe
    if args.probe is None:
        args.probe = fixtures / "stateful_lifecycle_probe.wasm"
    for field in ("spin", "router", "probe"):
        value = getattr(args, field).expanduser().resolve(strict=True)
        if not value.is_file():
            parser.error(f"--{field} is not a regular file: {value}")
        setattr(args, field, value)
    if args.python_probe:
        args.python_probe = args.python_probe.resolve(strict=True)
    if args.sqlite_examples:
        args.sqlite_examples = args.sqlite_examples.resolve(strict=True)
    root = Path(tempfile.mkdtemp(prefix="spin-stateful-lifecycle-"))
    print(f"Test files: {root}", flush=True)
    startup_validation(args, root)
    cadence_and_chaining(args, root)
    traps(args, root)
    capacity(args, root)
    shutdown(args, root, False)
    shutdown(args, root, True)
    if extended_probe:
        restart_isolation(args, root)
        transactions_and_response_bodies(args, root)
    if args.python_probe:
        python_smoke(args, root)
    if args.sqlite_examples:
        sqlite_examples(args, root)
    if not args.keep:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
