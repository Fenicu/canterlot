def arch_model_gate():
    gate = root / "models-gate.sock"
    if home != root / "prepared-main" or not gate.exists():
        return
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.connect(str(gate))
        peer.sendall(b"M")
        assert peer.recv(1) == b"!"
