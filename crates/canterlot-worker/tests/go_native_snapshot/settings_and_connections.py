def snapshot_connections(connections):
    mode = read(home / "fixture-connections").strip()
    if mode == "ambiguous":
        return [{}], mode
    if mode == "unknown":
        return [{"type": "unknown"}], mode
    if mode == "legacy":
        return [{
            "type": "credential", "id": "fixture-private-credential",
            "label": "fixture-private-connection", "method": "oauth",
        }], mode
    return connections, "ordinary"


def snapshot_settings_write(kind, request):
    if (kind != "set_model" or home != root / "prepared-pi"
            or not (root / "exercise-pi-settings").is_file()):
        return {}
    # Как Pi, записываем выбор в переданный agent-dir. Граница записи — стенд.
    assert cli == "node" and env["agent_arg"] and agent.is_dir()
    assert request["provider"] == provider and request["modelId"] == "pi-fixture"
    settings = agent / "settings.json"
    assert fixture_path(settings) and not settings.is_symlink()
    contents = json.loads(read(settings) or "{}")
    previous = contents.get("defaultModel")
    contents.update(defaultProvider=provider, defaultModel=request["modelId"])
    settings.write_text(json.dumps(contents))
    return {"settings_previous": previous, "settings_prepared": settings.resolve() == (
        root / "prepared-pi/.pi/agent/settings.json"
    )}
