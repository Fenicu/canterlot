def snapshot_probe_gate():
    # При переподключении обе пробы ждут, пока тест прочитает начальный снимок.
    gate = root / "snapshot-gate.sock"
    if home not in (root / "prepared-main", root / "prepared-pi") or not gate.exists():
        return
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.connect(str(gate))
        peer.sendall(b"O" if cli == "opencode" else b"P")
        assert peer.recv(1) == b"!"


def snapshot_model():
    # Модель заменённого корня видна только CLI, запущенному в этом корне.
    marker = read(home / "fixture-model").strip()
    return "replacement-fixture" if marker == "replacement-fixture" else "opencode-fixture"


def snapshot_model_gate():
    # HTTP-запрос уже принят, ответ с моделями ждёт изменения файла стенда.
    gate = root / "models-gate.sock"
    if home != root / "prepared-main" or not gate.exists():
        return
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.connect(str(gate))
        peer.sendall(b"M")
        assert peer.recv(1) == b"!"
