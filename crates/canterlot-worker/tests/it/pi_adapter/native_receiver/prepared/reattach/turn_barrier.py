import json
import socket
import subprocess
import sys

inner, address, *args = sys.argv[1:]
with subprocess.Popen([inner, *args], stdout=subprocess.PIPE) as child:
    with socket.socket(socket.AF_UNIX) as barrier:
        turns = 0
        for line in child.stdout:
            if json.loads(line).get("type") == "agent_settled":
                turns += 1
                if turns == 1:
                    barrier.connect(address)
                    barrier.sendall(b"1")
                    assert barrier.recv(1) == b"+"
                elif turns == 2:
                    barrier.sendall(b"2")
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
    sys.exit(child.wait())
