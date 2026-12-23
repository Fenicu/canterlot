import json
import socket
import subprocess
import sys
import threading

inner = sys.argv[1]
barrier_path = sys.argv[2]
args = sys.argv[3:]

child = subprocess.Popen(
    [inner, *args],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)
state = {"armed": False, "target": None}
lock = threading.Lock()


def forward_input():
    try:
        while True:
            line = sys.stdin.buffer.readline()
            if not line:
                break
            try:
                frame = json.loads(line)
                kind = frame.get("type")
                with lock:
                    if kind == "set_thinking_level" and frame.get("level") == "high":
                        state["armed"] = True
                    elif state["armed"] and kind == "get_state":
                        state["target"] = str(frame.get("id"))
                        state["armed"] = False
            except Exception:
                pass
            child.stdin.write(line)
            child.stdin.flush()
    except (BrokenPipeError, ValueError):
        pass
    finally:
        try:
            child.stdin.close()
        except Exception:
            pass


def release_held(rpc_id, line):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(barrier_path)
    sock.sendall((json.dumps({"command": "get_state", "rpc_id": rpc_id}) + "\n").encode())
    kept = b""
    while True:
        chunk = sock.recv(4096)
        if not chunk:
            break
        kept += chunk
        while b"\n" in kept:
            ready, kept = kept.split(b"\n", 1)
            if ready.decode().strip() == rpc_id:
                sock.close()
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
                return
    sock.close()


def forward_output():
    try:
        for line in child.stdout:
            with lock:
                target = state["target"]
                if target is not None:
                    try:
                        frame = json.loads(line)
                    except Exception:
                        frame = None
                    if frame is not None and frame.get("type") == "response" and str(frame.get("id")) == target:
                        state["target"] = None
                        release_held(target, line)
                        continue
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
    except (BrokenPipeError, ValueError, OSError):
        pass


reader = threading.Thread(target=forward_input, daemon=True)
reader.start()
writer = threading.Thread(target=forward_output, daemon=True)
writer.start()
status = child.wait()
sys.exit(status)
