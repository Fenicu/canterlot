"""Общая обвязка пробы: изолированное окружение, процесс CLI, доказательства."""

import json
import os
import re
import shutil
import signal
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from mock import Mock

REPO = Path(__file__).resolve().parents[2]
EVIDENCE = REPO / "docs/stage0/evidence/fork_at"


def command_id(n):
    """command_id canterlot в пробе: читаемый UUIDv7 с номером сообщения.

    Номер стоит и в начале: Claude Code сравнивает uuid по первым 24 знакам, а у
    настоящих UUIDv7 из разных миллисекунд начало разное.
    """
    return f"01900000-{n:04d}-7000-8000-{n:012d}"


class Bench:
    """Временный корень одного CLI: HOME, XDG, рабочий каталог и заглушка."""

    def __init__(self, cli):
        self.cli = cli
        self.root = Path(tempfile.mkdtemp(prefix=f"fp-{cli}.", dir="/tmp"))
        self.home = self.root / "home"
        self.work = self.root / "work"
        for sub in ("home", "work", "tmp", "xdg/data", "xdg/config", "xdg/state", "xdg/cache"):
            (self.root / sub).mkdir(parents=True)
        subprocess.run(["git", "init", "-q", str(self.work)], check=True, env=self.env())
        (self.work / "README").write_text("probe\n")
        self.mock = Mock(self.root / "requests.jsonl")
        self.procs = []
        self.verdicts = []
        out = EVIDENCE / cli
        out.mkdir(parents=True, exist_ok=True)
        for old in out.glob("*.jsonl"):
            old.unlink()
        self.out = out
        self.file = None

    def env(self, **extra):
        env = {
            "PATH": "/usr/local/bin:/usr/bin:/bin",
            "HOME": str(self.home),
            "TMPDIR": str(self.root / "tmp"),
            "XDG_DATA_HOME": str(self.root / "xdg/data"),
            "XDG_CONFIG_HOME": str(self.root / "xdg/config"),
            "XDG_STATE_HOME": str(self.root / "xdg/state"),
            "XDG_CACHE_HOME": str(self.root / "xdg/cache"),
            "LANG": "C.UTF-8",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        }
        if getattr(self, "mock", None):
            for key in ("HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"):
                env[key] = self.mock.url
        env.update(extra)
        return env

    # --- доказательства ---

    def section(self, name):
        self.file = self.out / f"{name}.jsonl"
        print(f"\n== {self.cli}: {name}")

    def clean(self, value):
        text = json.dumps(value, ensure_ascii=False)
        text = text.replace(str(self.root), "/tmp/probe")
        text = text.replace(str(self.root).replace("/", "-"), "-tmp-probe")
        text = text.replace(str(REPO), "/srv/canterlot")
        text = re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:PORT", text)
        if "/home/" in text:
            raise RuntimeError(f"real path in evidence: {text[:300]}")
        return text

    def write(self, direction, data):
        if self.file:
            with open(self.file, "a") as out:
                out.write(f'{{"dir": "{direction}", "data": {self.clean(data)}}}\n')

    def note(self, text, **data):
        print("  " + text + (" " + self.clean(data) if data else ""))
        self.write("note", {"text": text, **data})

    def mark(self):
        return len(self.mock.requests)

    def request_with(self, word, since=0, timeout=30):
        """Запрос к заглушке, последний ввод пользователя в котором несёт `word`."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            for entry in self.mock.requests[since:]:
                if f"msg-{word}" in entry["last_user"]:
                    return entry
            time.sleep(0.05)
        raise TimeoutError(f"no provider request with msg-{word}")

    def show_request(self, entry):
        shown = {k: entry[k] for k in ("n", "path", "model", "messages")}
        self.write("provider_request", shown)
        print(f"    request #{entry['n']} model={entry['model']}")
        for message in entry["messages"]:
            if message["role"] not in ("system", "developer"):
                print(f"      {message['role']}: {message['text'][:100]!r}")

    def history_check(self, word, since, has, lacks):
        """Решающее доказательство: что модель увидела в истории для `word`."""
        entry = self.request_with(word, since)
        self.show_request(entry)
        raw = entry["raw_history"]
        missing = [w for w in has if f"msg-{w}" not in raw and w != "SUMMARY"]
        missing += [f"ANSWER-{w}" for w in has if w != "SUMMARY" and w != word and f"ANSWER-{w}" not in raw]
        extra = [w for w in lacks if f"msg-{w}" in raw or f"ANSWER-{w}" in raw]
        if "SUMMARY" in has and "COMPACT-SUMMARY" not in raw:
            missing.append("COMPACT-SUMMARY")
        if "SUMMARY" in lacks and "COMPACT-SUMMARY" in raw:
            extra.append("COMPACT-SUMMARY")
        ok = not missing and not extra
        self.note(f"history of msg-{word}", expected=has, forbidden=lacks, missing=missing, leaked=extra, ok=ok)
        return ok

    def verdict(self, question, status, text):
        self.verdicts.append((question, status, text))
        self.write("verdict", {"question": question, "status": status, "text": text})
        print(f"  VERDICT {question}: {status} — {text}")

    def check(self, question, ok, text):
        self.verdict(question, "PASS" if ok else "FAIL", text)

    # --- процессы ---

    def spawn(self, argv, label, **env):
        proc = Proc(self, argv, label, self.env(**env))
        self.procs.append(proc)
        return proc

    def finish(self):
        for proc in self.procs:
            proc.kill()
        self.mock.close()
        self.file = self.out / "summary.jsonl"
        self.write("outside_network_refused", sorted(set(self.mock.refused)))
        for question, status, text in self.verdicts:
            self.write("verdict", {"question": question, "status": status, "text": text})
        print("\nrefused outside requests:", sorted(set(self.mock.refused)))
        if os.environ.get("FP_KEEP") == "1":
            print("kept", self.root)
        else:
            shutil.rmtree(self.root)


class Proc:
    """Процесс CLI в своей группе: гасится только она."""

    def __init__(self, bench, argv, label, env):
        self.bench = bench
        self.label = label
        self.frames = []
        self.cursor = 0
        self.cond = threading.Condition()
        self.stderr = bench.root / f"{label}.stderr"
        bench.write("spawn", {"label": label, "argv": [Path(argv[0]).name, *map(str, argv[1:])]})
        self.p = subprocess.Popen(
            [str(a) for a in argv],
            cwd=bench.work,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=open(self.stderr, "wb"),
            start_new_session=True,
        )
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.p.stdout:
            try:
                frame = json.loads(line)
            except ValueError:
                frame = {"unparsed": line.decode(errors="replace").rstrip()}
            with self.cond:
                self.frames.append(frame)
                self.cond.notify_all()
        with self.cond:
            self.frames.append({"eof": True})
            self.cond.notify_all()

    def send(self, frame, record=True):
        if record:
            self.bench.write(f"{self.label}>", frame)
        self.p.stdin.write((json.dumps(frame) + "\n").encode())
        self.p.stdin.flush()

    def wait(self, predicate, timeout=40, what="frame", record=True):
        deadline = time.time() + timeout
        with self.cond:
            while True:
                while self.cursor < len(self.frames):
                    frame = self.frames[self.cursor]
                    self.cursor += 1
                    if predicate(frame):
                        if record:
                            self.bench.write(f"{self.label}<", frame)
                        return frame
                    if frame.get("eof") is True:
                        raise RuntimeError(f"{self.label}: exited waiting for {what}: {self.errors()}")
                left = deadline - time.time()
                if left <= 0:
                    raise TimeoutError(f"{self.label}: no {what}; stderr: {self.errors()}")
                self.cond.wait(left)

    def errors(self):
        return self.stderr.read_text(errors="replace")[-2000:]

    def alive(self):
        return self.p.poll() is None

    def kill(self):
        if self.alive():
            try:
                os.killpg(self.p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.p.wait(10)

    def close(self, timeout=15):
        """Штатный конец: EOF на stdin, как при остановке сессии."""
        if self.alive():
            try:
                self.p.stdin.close()
            except BrokenPipeError:
                pass
            try:
                self.p.wait(timeout)
            except subprocess.TimeoutExpired:
                self.bench.note(f"{self.label}: no exit on stdin EOF, killing")
                self.kill()
        return self.p.returncode
