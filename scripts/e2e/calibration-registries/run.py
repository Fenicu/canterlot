"""Два настоящих хранилища, отправитель и проверки со стороны получателей."""

import ctypes
import errno
import hashlib
import http.client
import json
import os
import socket
import subprocess
import sys
import threading
import time
from collections import Counter
from contextlib import ExitStack
from pathlib import Path

from observe import HOST, REPOSITORY, TAG
from relay import FINAL_PATH, Relay

IDENTITY = Path("/sealed/identity.json")
READ_METHODS = {"GET", "HEAD"}
WRITE_METHODS = {"POST", "PUT", "PATCH", "DELETE"}
JOURNAL = threading.Lock()


class Mismatch(Exception):
    pass


def require(condition, message):
    if not condition:
        raise Mismatch(message)


def emit(event, **details):
    with JOURNAL:
        print(json.dumps({"event": event, "monotonic_ns": time.monotonic_ns(),
                          "utc_ns": time.time_ns(), **details}), flush=True)


def check_sandbox(host_net):
    net = os.readlink("/proc/self/ns/net")
    interfaces = socket.if_nameindex()
    if net == host_net or [name for _, name in interfaces] != ["lo"]:
        raise RuntimeError("expected private loopback-only network")
    if len(Path("/proc/net/route").read_text().splitlines()) != 1:
        raise RuntimeError("unexpected IPv4 route")
    # UDP connect только ищет маршрут. Никакая датаграмма не отправляется.
    for family, address in [(socket.AF_INET, ("192.0.2.1", 9)),
                            (socket.AF_INET6, ("2001:db8::1", 9, 0, 0))]:
        try:
            with socket.socket(family, socket.SOCK_DGRAM) as probe:
                probe.connect(address)
        except OSError as error:
            if error.errno not in (errno.ENETUNREACH, errno.EAFNOSUPPORT):
                raise
        else:
            raise RuntimeError("unexpected outside route")
    hidden = ["/run/docker.sock", "/var/run/docker.sock", "/home", "/root",
              "/etc/passwd", "/etc/docker", "/etc/resolv.conf"]
    if any(Path(path).exists() for path in hidden) or list(Path(os.environ["HOME"]).iterdir()):
        raise RuntimeError("unexpected host mount or profile")
    readonly = (IDENTITY, Path("/oci/index.json"), Path("/sealed/registry"), Path("/sealed/regctl"))
    if any(not (os.statvfs(path).f_flag & os.ST_RDONLY) for path in readonly):
        raise RuntimeError("expected read-only input and executable mounts")
    for path in readonly[:2]:
        try:
            fd = os.open(path, os.O_WRONLY)
        except OSError as error:
            if error.errno != errno.EROFS:
                raise
        else:
            os.close(fd)
            raise RuntimeError("expected a read-only mount")
    # Ожидания и выходной журнал находятся вне области записи дочерних процессов.
    if ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "PR_SET_DUMPABLE failed")
    emit("isolation", host_network=host_net, sandbox_network=net, interfaces=interfaces,
         outside_routes=False, host_paths_visible=False, profile_empty=True, expected_readonly=True)


def version(executable, arg, sha):
    with open(executable, "rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != sha:
            raise RuntimeError(f"executable checksum mismatch: {executable}")
    result = subprocess.run([executable, arg], check=True, capture_output=True, text=True, timeout=10)
    emit("version", command=[executable, arg], sha256=sha, version=result.stdout.strip())


class Receiver:
    def __init__(self, name, port, stack):
        self.name, self.port = name, port
        self.store = Path("/tmp") / f"store-{name}"
        self.store.mkdir()
        emit("store", receiver=name, empty=not any(self.store.iterdir()), path=str(self.store))
        self.config = Path("/tmp") / f"registry-{name}.yml"
        self.config.write_text(f"""version: 0.1
log:
  level: error
storage:
  filesystem:
    rootdirectory: {self.store}
http:
  addr: {HOST}:{port}
  relativeurls: true
""")
        self.process = None
        self.logs = stack.enter_context(open(f"/tmp/registry-{name}.log", "w+"))
        stack.callback(self.stop)
        self.start()
        self.relay = Relay(port, name, emit)
        stack.callback(self.relay.server_close)
        thread = threading.Thread(target=self.relay.serve_forever)
        thread.start()
        stack.callback(thread.join)
        stack.callback(self.relay.shutdown)

    def start(self):
        command = ["/sealed/registry", "serve", str(self.config)]
        self.process = subprocess.Popen(command, stdout=self.logs, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            conn = http.client.HTTPConnection(HOST, self.port, timeout=1)
            try:
                conn.request("GET", "/v2/")
                with conn.getresponse() as res:
                    res.read()
                    if res.status == 200 and res.getheader("Docker-Distribution-Api-Version"):
                        emit("ready", receiver=self.name, backend=self.port, pid=self.process.pid,
                             status=res.status, command=command)
                        return
            except ConnectionRefusedError:
                pass
            finally:
                conn.close()
            try:
                self.process.wait(timeout=0.025)
                break
            except subprocess.TimeoutExpired:
                continue
        self.logs.seek(0)
        raise RuntimeError(f"registry {self.name} did not become ready: {self.logs.read()[-2000:]}")

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        if self.process:
            emit("stop", receiver=self.name, pid=self.process.pid, exit=self.process.returncode)
            self.process = None


def observe(receiver, phase, expected):
    command = ["/usr/bin/python3", "-IB", "/checks/observe.py", str(receiver.port)]
    result = subprocess.run(command, capture_output=True, text=True, timeout=30)
    if result.returncode not in (0, 1):
        raise RuntimeError(f"observer failed on {receiver.name}: {result.stderr.strip()}")
    readback = json.loads(result.stdout)
    emit("readback", phase=phase, receiver=receiver.name, exit=result.returncode, objects=readback)
    statuses = list(item["result"] for item in readback)
    expected_statuses = expected(len(readback))
    require(len(readback) >= 3 and statuses == expected_statuses
            and result.returncode == int(any(value != "matching" for value in expected_statuses)),
            f"unexpected read-back on {receiver.name} during {phase}")
    return readback


def matches(count):
    return ["matching"] * count


def missing(count):
    return ["missing"] * count


def differs(count):
    return ["different", *matches(count - 1)]


def send(receiver, phase, variant="input", fault=False):
    relay = receiver.relay
    relay.phase = phase
    relay.fault = fault
    before = len(relay.events)
    destination = f"{HOST}:{relay.server_port}"
    command = ["/sealed/regctl", "--host", f"reg={destination},tls=disabled", "image", "copy",
               f"ocidir:///oci:{variant}", f"{destination}/{REPOSITORY}:{TAG}"]
    start = time.monotonic_ns()
    result = subprocess.run(command, capture_output=True, text=True, timeout=60)
    end = time.monotonic_ns()
    events = relay.requests_since(before)
    emit("send", receiver=receiver.name, phase=phase, command=command, exit=result.returncode,
         start_ns=start, end_ns=end, stdout=result.stdout, stderr=result.stderr,
         methods=dict(Counter(row["method"] for row in events)),
         read_requests=sum(row["method"] in READ_METHODS for row in events),
         write_requests=sum(row["method"] in WRITE_METHODS for row in events),
         request_bytes=sum(row["request_bytes"] for row in events))
    if any(row.get("error") for row in events):
        raise RuntimeError(f"relay error during {phase}")
    return result.returncode, events


def accepted(events, object_bytes, manifest_bytes):
    accepted_rows = [row for row in events if row["upstream"] == 201]
    finals = [row for row in accepted_rows if row["path"] == FINAL_PATH and row["method"] == "PUT"]
    blobs = sum(row["request_bytes"] for row in events if "/blobs/uploads/" in row["path"]
                and row["upstream"] in (201, 202))
    require(len(finals) == 1 and finals[0]["request_bytes"] == manifest_bytes,
            "expected one accepted final manifest PUT")
    require(blobs == object_bytes, f"expected {object_bytes} accepted blob bytes, got {blobs}")
    return finals[0]


def exercise(a, b, identity):
    objects = identity["objects"]
    blobs = {desc["digest"]: desc["size"] for desc in [objects["config"], *objects["layers"]]}
    manifest_bytes = objects["manifest"]["size"]
    for receiver in (a, b):
        observe(receiver, "empty", missing)
    code, events = send(a, "cold-control")
    require(code == 0, "cold sender control failed")
    accepted(events, sum(blobs.values()), manifest_bytes)
    observe(a, "partial-transfer", matches)
    observe(b, "partial-transfer", missing)

    code, events = send(b, "lost-final-response", fault=True)
    require(code == 1, f"expected a sender error from the lost response, got {code}")
    final = accepted(events, sum(blobs.values()), manifest_bytes)
    require(final["client"] == "eof" and b.relay.cut, "expected durable acceptance followed by EOF")
    b.stop()
    b.start()
    observe(a, "reconcile-before-retry", matches)
    observe(b, "reconcile-before-retry", matches)
    b.relay.fault = False

    for receiver in (a, b):
        code, events = send(receiver, "warm-same-input")
        require(code == 0 and bool(events) and all(row["method"] in READ_METHODS
                and row["request_bytes"] == 0 for row in events), "warm copy issued writes or failed")
        observe(receiver, "warm-same-input", matches)

    code, events = send(b, "different-tag", "different")
    require(code == 0, "failed to install the negative-control tag")
    with Path(f"/oci/blobs/sha256/{identity['manifests']['different']}").open("rb") as stream:
        accepted(events, 0, os.fstat(stream.fileno()).st_size)
    observe(a, "different-tag", matches)
    readback = observe(b, "different-tag", differs)
    require(readback[0]["digest"] == "sha256:" + identity["manifests"]["different"],
            "tag pointed to an unexpected negative-control object")
    emit("result", exit=0)


def main():
    try:
        check_sandbox(sys.argv[1])
        identity = json.loads(IDENTITY.read_text())
        version("/sealed/registry", "--version", identity["executables"]["registry"])
        version("/sealed/regctl", "version", identity["executables"]["regctl"])
        with ExitStack() as stack:
            a = Receiver("a", 5101, stack)
            b = Receiver("b", 5102, stack)
            exercise(a, b, identity)
    except Mismatch as error:
        emit("mismatch", error=str(error))
        return 41
    except (OSError, ValueError, RuntimeError, http.client.HTTPException, subprocess.SubprocessError) as error:
        emit("fixture_error", error=str(error))
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
