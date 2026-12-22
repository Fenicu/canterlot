def arch_connections(connections):
    shape = read(home / "fixture-shape").strip()
    if shape == "multiple":
        return [
            {"label": "fixture-private-connection", "status": {"status": "connected"}},
            {"label": "second-fixture", "status": {"status": "connected"}},
        ], shape
    if shape == "bad_method":
        return [{
            "type": "credential", "id": "fixture-private-credential",
            "label": "fixture-private-connection", "method": "password",
        }], shape
    if shape == "needs_auth":
        return [{
            "type": "credential", "id": "fixture-private-credential",
            "label": "fixture-private-connection", "method": "oauth",
            "status": {"status": "needs_auth"},
        }], shape
    if shape == "unknown_statusless":
        return [{"type": "unknown"}], shape
    return connections, "ordinary"
