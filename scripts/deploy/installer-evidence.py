#!/usr/bin/env python3
"""Доказательства установщика: раскладка, записи операций, отчёты docker и воркера.

Все команды только читают переданные файлы и печатают ключ=значение. Записи операций
читаются целиком (а не `status --json`): предупреждения, ручные шаги и история фаз
есть только в них.
"""
import argparse
import glob
import hashlib
import json
import os
import sys

HEX = "0123456789abcdef"


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    return 2


def load_json(path):
    try:
        with open(path, encoding="utf-8") as file:
            return json.load(file)
    except (OSError, ValueError) as err:
        raise ValueError(f"{path}: {err}") from err


def load_toml(path):
    try:
        import tomllib

        with open(path, "rb") as file:
            return tomllib.load(file)
    except (OSError, ValueError) as err:
        raise ValueError(f"{path}: {err}") from err


def records(directory):
    found = []
    for path in sorted(glob.glob(os.path.join(directory, "*.json"))):
        record = load_json(path)
        if not isinstance(record, dict) or "id" not in record or "kind" not in record:
            raise ValueError(f"{path}: not an operation record")
        record["_path"] = path
        found.append(record)
    # uuid v7 упорядочен по времени создания; имя файла — тот же id.
    found.sort(key=lambda rec: rec["id"])
    return found


def result_name(record):
    result = record.get("result")
    if result is None:
        return None
    if isinstance(result, str):
        return result
    if isinstance(result, dict) and len(result) == 1:
        return next(iter(result))
    return str(result)


def history(record):
    return [item[1] for item in record.get("history") or [] if isinstance(item, list) and len(item) == 2]


def record_hash(record):
    clean = {key: value for key, value in record.items() if key != "_path"}
    body = json.dumps(clean, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(body).hexdigest()


def records_digest(found):
    body = "".join(f"{rec['id']} {record_hash(rec)}\n" for rec in sorted(found, key=lambda r: r["id"]))
    return hashlib.sha256(body.encode()).hexdigest()


def cmd_install(args):
    state = load_toml(args.file)
    components = state.get("components") or {}
    if state.get("format") != 1:
        raise ValueError("install.toml: unsupported format")
    if components.get("hub") is not True or components.get("worker") is not False:
        raise ValueError("install.toml: the hub host must be hub-only (hub=true, worker=false)")
    for name in ("postgres", "web", "caddy"):
        if components.get(name) is not True:
            raise ValueError(f"install.toml: components.{name} is not installed")
    tls = str(state.get("tls") or "").lower()
    if tls != "external":
        raise ValueError(f"install.toml: tls is {state.get('tls')!r}, not external")
    origin = str(state.get("origin") or "").rstrip("/")
    if origin != args.origin.rstrip("/"):
        raise ValueError(f"install.toml: origin {origin!r} is not the site origin {args.origin!r}")
    grpc = str(state.get("grpc_endpoint") or "")
    if not grpc or ":" not in grpc:
        raise ValueError("install.toml: grpc_endpoint is missing")
    manifest = str(state.get("manifest_dir") or "")
    if not manifest:
        raise ValueError("install.toml: manifest_dir is missing")
    for key in ("hub_uid", "hub_gid"):
        if not isinstance(state.get(key), int):
            raise ValueError(f"install.toml: {key} is missing")
    facts = {
        "install_origin": origin,
        "grpc_endpoint": grpc,
        "grpc_publish_ip": state.get("grpc_publish_ip") or "",
        "http_publish_ip": state.get("http_publish_ip") or "",
        "front_ip": state.get("front_ip") or "",
        "manifest_dir": manifest,
        "speech_socket": state.get("speech_socket") or "",
        "hub_uid": state.get("hub_uid"),
        "hub_gid": state.get("hub_gid"),
    }
    return facts


def cmd_manifest(args):
    text = load_toml(args.file)
    installation = text.get("installation_id")
    restore = text.get("restore_generation")
    if not installation or not restore:
        raise ValueError(f"{args.file}: missing installation_id or restore_generation")
    if text.get("restore_in_progress") not in (None, False):
        raise ValueError(f"{args.file}: restore_in_progress is set")
    return {"manifest_installation_id": installation, "manifest_restore_generation": restore}


def baseline(directory):
    found = records(directory)
    unresolved = [rec for rec in found if rec.get("result") is None]
    if unresolved:
        rec = unresolved[-1]
        raise ValueError(f"unresolved operation {rec['id']} ({rec.get('kind')}) at phase {rec.get('phase')}")
    last = found[-1] if found else None
    if last is not None and result_name(last) == "NeedsOwner":
        raise ValueError(f"operation {last['id']} needs the owner before anything else")
    adopts = [rec for rec in found if rec.get("kind") == "Adopt"]
    if not adopts or result_name(adopts[-1]) != "Done":
        raise ValueError("no completed adoption identity in the operation records")
    identity = None
    for rec in reversed(found):
        if rec.get("db_identity"):
            identity = rec["db_identity"]
            break
    if not identity or not identity.get("installation_id"):
        raise ValueError("no database identity in the operation records")
    ids = [rec["id"] for rec in found]
    return found, {
        "count": len(found),
        "digest": records_digest(found),
        "hashes": {rec["id"]: record_hash(rec) for rec in found},
        "installation_id": identity.get("installation_id"),
        "restore_generation": identity.get("restore_generation"),
        "owner_id": identity.get("owner_id"),
        "database_oid": identity.get("database_oid"),
        "system_identifier": identity.get("system_identifier"),
        "ids": ids,
        "last_id": last["id"] if last else "",
        "last_kind": last.get("kind", "") if last else "",
        "last_phase": last.get("phase", "") if last else "",
        "last_result": result_name(last) or "" if last else "",
    }


def cmd_ops_baseline(args):
    if args.role == "worker":
        found = records(args.dir)
        unresolved = [rec for rec in found if rec.get("result") is None]
        if unresolved:
            raise ValueError(f"unresolved operation {unresolved[-1]['id']}")
        last = found[-1] if found else None
        if last is not None and result_name(last) == "NeedsOwner":
            raise ValueError(f"operation {last['id']} needs the owner before anything else")
        ids = [rec["id"] for rec in found]
        facts = {
            "count": len(found),
            "digest": records_digest(found),
            "hashes": {rec["id"]: record_hash(rec) for rec in found},
            "installation_id": "",
            "restore_generation": "",
            "owner_id": "",
            "database_oid": "",
            "system_identifier": "",
            "ids": ids,
            "last_id": last["id"] if last else "",
            "last_kind": last.get("kind", "") if last else "",
            "last_phase": last.get("phase", "") if last else "",
            "last_result": result_name(last) or "" if last else "",
        }
    else:
        _, facts = baseline(args.dir)
    os.makedirs(args.out.rsplit("/", 1)[0] or ".", exist_ok=True)
    with open(args.out + ".tmp", "w", encoding="utf-8") as file:
        json.dump(facts, file, indent=2)
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
    os.replace(args.out + ".tmp", args.out)
    prefix = args.prefix
    return {
        f"{prefix}count": facts["count"],
        f"{prefix}digest": facts["digest"],
        f"{prefix}installation_id": facts["installation_id"],
        f"{prefix}restore_generation": facts["restore_generation"],
        f"{prefix}owner_id": facts["owner_id"],
        f"{prefix}last_id": facts["last_id"],
        f"{prefix}last_kind": facts["last_kind"],
        f"{prefix}last_phase": facts["last_phase"],
        f"{prefix}last_result": facts["last_result"],
        f"{prefix}database_oid": facts["database_oid"],
        f"{prefix}system_identifier": facts["system_identifier"],
    }


def cmd_ops_after(args):
    with open(args.baseline, encoding="utf-8") as file:
        base = json.load(file)
    found, facts = baseline_before_after(args.dir, allow_needs_owner=args.outcome_only)
    ids = [rec["id"] for rec in found]
    unknown = set(base["ids"]) - set(ids)
    if unknown:
        raise ValueError(f"operation records disappeared: {sorted(unknown)}")
    for rec in found:
        before = (base.get("hashes") or {}).get(rec["id"])
        if before is not None and before != record_hash(rec):
            raise ValueError(f"operation record {rec['id']} changed since the preflight")
    fresh = [rec for rec in found if rec["id"] not in set(base["ids"])]
    if len(fresh) != 1:
        raise ValueError(
            f"expected exactly one new operation, found {len(fresh)}: {[rec['id'] for rec in fresh]}"
        )
    rec = fresh[0]
    if args.expect_id and rec["id"] != args.expect_id:
        raise ValueError(f"the new operation is {rec['id']}, not the recorded {args.expect_id}")
    target = rec.get("target")
    if isinstance(target, dict):
        target = target.get("Version")
    if target != args.target:
        raise ValueError(f"operation target is {target!r}, not {args.target}")
    if rec.get("kind") != "Update":
        raise ValueError(f"the new operation is {rec.get('kind')}, not Update")
    if args.outcome_only:
        details = rec.get("details") or {}
        identity = rec.get("db_identity") or {}
        return {
            "new_ops": len(fresh),
            "record_id": rec["id"],
            "record_kind": rec.get("kind"),
            "record_target": target,
            "record_previous": rec.get("previous") if rec.get("previous") else "none",
            "record_phase": rec.get("phase"),
            "record_result": result_name(rec),
            "record_traffic": rec.get("traffic") or "",
            "record_dump": rec.get("dump") or "",
            "record_manual": len(details.get("manual") or []),
            "record_warnings": len(details.get("warnings") or []),
            "record_installation_id": identity.get("installation_id") or "",
        }
    if rec.get("phase") != "done" or result_name(rec) != "Done":
        raise ValueError(f"operation {rec['id']} is {result_name(rec)} at phase {rec.get('phase')}")
    details = rec.get("details") or {}
    if details.get("manual"):
        raise ValueError(f"operation {rec['id']} has manual steps: {details['manual']}")
    if details.get("warnings"):
        raise ValueError(f"operation {rec['id']} has warnings: {details['warnings']}")
    phases = history(rec)
    identity = rec.get("db_identity") or {}
    if args.role == "hub":
        for key in ("installation_id", "restore_generation", "owner_id", "system_identifier", "database_oid"):
            if not identity.get(key) or not base.get(key):
                raise ValueError(f"the hub database identity is missing ({key})")
            if identity.get(key) != base.get(key):
                raise ValueError(f"the hub database identity changed ({key})")
        if rec.get("traffic") != "Admitted":
            raise ValueError(f"operation {rec['id']} is not Admitted")
        if not rec.get("dump"):
            raise ValueError(f"operation {rec['id']} records no pre-update dump")
        for phase in ("prepare", "fence", "dump", "candidate", "admit", "post", "done"):
            if phase not in phases:
                raise ValueError(f"operation {rec['id']} has no {phase} phase")
        previous = rec.get("previous")
        if args.previous and args.previous != "none" and previous != args.previous:
            raise ValueError(f"operation previous is {previous!r}, not {args.previous}")
    else:
        for phase in ("switch", "verify", "done"):
            if phase not in phases:
                raise ValueError(f"operation {rec['id']} has no {phase} phase (no actual switch)")
    return {
        "new_ops": len(fresh),
        "record_id": rec["id"],
        "record_kind": rec.get("kind"),
        "record_target": target,
        "record_previous": rec.get("previous") if rec.get("previous") else "none",
        "record_phase": rec.get("phase"),
        "record_result": result_name(rec),
        "record_traffic": rec.get("traffic") or "",
        "record_dump": rec.get("dump") or "",
        "record_installation_id": identity.get("installation_id") or "",
        "record_database_oid": identity.get("database_oid") or "",
        "record_phases": ",".join(phases),
    }


def baseline_before_after(directory, allow_needs_owner=False):
    found = records(directory)
    unresolved = [rec for rec in found if rec.get("result") is None]
    if unresolved:
        raise ValueError(f"unfinished operation {unresolved[-1]['id']}")
    last = found[-1] if found else None
    if last is not None and result_name(last) == "NeedsOwner" and not allow_needs_owner:
        raise ValueError(f"operation {last['id']} needs the owner")
    return found, {}


def cmd_status(args):
    status = load_json(args.file)
    if status.get("connected") is not True:
        raise ValueError(f"worker is not connected (version {status.get('version')})")
    if status.get("version") != args.version:
        raise ValueError(f"worker runs {status.get('version')}, want {args.version}")
    if args.hub_version and status.get("hub_version") != args.hub_version:
        raise ValueError(
            f"worker sees hub {status.get('hub_version')!r}, want {args.hub_version!r}"
        )
    executions = status.get("executions") or []
    if executions:
        raise ValueError(f"worker still has {len(executions)} execution(s)")
    return {
        "worker_connected": "yes",
        "worker_version": status.get("version"),
        "worker_hub_version": status.get("hub_version") or "",
        "worker_executions": len(executions),
    }


def parse_time(text):
    if not text:
        return None
    try:
        import datetime

        return datetime.datetime.fromisoformat(str(text).replace("Z", "+00:00"))
    except ValueError:
        return None


def execution_snapshot(status, max_age):
    # connected_since — начало соединения, не heartbeat; свежесть доказывают
    # журнал юнита и строка machines в базе установщика.
    _ = max_age
    executions = status.get("executions")
    if not isinstance(executions, list):
        raise ValueError("worker status has no execution list")
    seen = set()
    snapshot = []
    for execution in executions:
        exec_id = execution.get("id")
        if not isinstance(exec_id, str) or not exec_id or any(c in exec_id for c in ",\r\n") or exec_id in seen:
            raise ValueError(f"bad or duplicate execution id {exec_id!r}")
        seen.add(exec_id)
        if execution.get("attached") is not True:
            raise ValueError(f"execution {exec_id} is not attached")
        exe = execution.get("supervisor_exe")
        if not exe or not os.path.isabs(exe) or any(c in exe for c in ",\r\n"):
            raise ValueError(f"execution {exec_id} has no absolute supervisor_exe")
        if not os.path.isfile(exe):
            raise ValueError(f"execution {exec_id}: supervisor binary {exe} is missing")
        digest = hashlib.sha256()
        with open(exe, "rb") as file:
            for chunk in iter(lambda: file.read(1024 * 1024), b""):
                digest.update(chunk)
        snapshot.append(
            {
                "id": exec_id,
                "attached": True,
                "supervisor_exe": exe,
                "sha256": digest.hexdigest(),
            }
        )
    return {
        "version": status.get("version"),
        "hub_version": status.get("hub_version"),
        "connected_since": status.get("connected_since"),
        "executions": snapshot,
    }


def cmd_worker_snapshot(args):
    status = load_json(args.file)
    if status.get("connected") is not True:
        raise ValueError(f"worker is not connected (version {status.get('version')})")
    if args.version and status.get("version") != args.version:
        raise ValueError(f"worker runs {status.get('version')}, want {args.version}")
    if args.hub_version and status.get("hub_version") != args.hub_version:
        raise ValueError(f"worker sees hub {status.get('hub_version')!r}, want {args.hub_version!r}")
    snapshot = execution_snapshot(status, args.max_age)
    os.makedirs(args.out.rsplit("/", 1)[0] or ".", exist_ok=True)
    with open(args.out + ".tmp", "w", encoding="utf-8") as file:
        json.dump(snapshot, file, indent=2)
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
    os.replace(args.out + ".tmp", args.out)
    ids = [item["id"] for item in snapshot["executions"]]
    exes = sorted({item["supervisor_exe"] for item in snapshot["executions"]})
    return {
        "worker_connected": "yes",
        "worker_version": status.get("version"),
        "worker_hub_version": status.get("hub_version") or "",
        "worker_executions": len(ids),
        "worker_execution_ids": ",".join(ids),
        "worker_supervisor_exes": ",".join(exes),
        "worker_connected_since": status.get("connected_since") or "",
    }


def cmd_worker_after(args):
    status = load_json(args.file)
    snapshot = load_json(args.snapshot)
    if status.get("connected") is not True:
        raise ValueError("the worker is not connected after the update")
    if status.get("version") != args.version:
        raise ValueError(f"the worker runs {status.get('version')}, want {args.version}")
    if args.hub_version and status.get("hub_version") != args.hub_version:
        raise ValueError(f"the worker sees hub {status.get('hub_version')!r}, want {args.hub_version!r}")
    have = execution_snapshot(status, 0)
    want = snapshot.get("executions") or []
    want_by_id = {item["id"]: item for item in want}
    have_by_id = {item["id"]: item for item in have["executions"]}
    missing = sorted(set(want_by_id) - set(have_by_id))
    extra = sorted(set(have_by_id) - set(want_by_id))
    if missing:
        raise ValueError(f"executions missing after the switch: {missing}")
    if extra:
        raise ValueError(f"executions unknown before the switch: {extra}")
    for exec_id, before in want_by_id.items():
        after = have_by_id[exec_id]
        if after["supervisor_exe"] != before["supervisor_exe"]:
            raise ValueError(f"execution {exec_id} changed its supervisor exe")
        if after["sha256"] != before["sha256"]:
            raise ValueError(f"execution {exec_id} changed its supervisor binary")
    return {
        "worker_connected": "yes",
        "worker_executions": len(have["executions"]),
        "worker_execution_ids": ",".join(sorted(have_by_id)),
    }


def cmd_identity(args):
    _, facts = baseline(args.dir)
    manifest = load_toml(args.manifest)
    if manifest.get("installation_id") != facts["installation_id"]:
        raise ValueError("the installation manifest and the last operation name different installations")
    if not manifest.get("restore_generation") or manifest.get("restore_generation") != facts.get("restore_generation"):
        raise ValueError("the installation manifest and the last operation name different restore generations")
    return {
        "installation_id": facts["installation_id"],
        "restore_generation": facts["restore_generation"],
        "database_oid": facts["database_oid"],
        "system_identifier": facts["system_identifier"],
    }


def one_inspect(inspect):
    if isinstance(inspect, list):
        return inspect[0] if inspect else {}
    return inspect


def bindings(inspect, port):
    inspect = one_inspect(inspect)
    # `docker inspect --format '{{json .NetworkSettings}}'` печатает сам объект:
    # {"Ports": {...}}, а не полный ответ с ключом NetworkSettings.
    network = inspect.get("NetworkSettings") or inspect
    network = network.get("Ports") or {}
    found = []
    for key, value in network.items():
        if not str(key).endswith(f"/{port.get('proto', 'tcp')}"):
            continue
        if not str(key).startswith(f"{port['container']}/"):
            continue
        for item in value or []:
            found.append((item.get("HostIp") or "", item.get("HostPort") or ""))
    return found


def command_ports(inspect, container_port, proto):
    inspect = one_inspect(inspect)
    network = inspect.get("NetworkSettings") or inspect
    ports = network.get("Ports") or {}
    found = []
    for key, values in ports.items():
        if key != f"{container_port}/{proto}":
            continue
        for item in values or []:
            host_port = item.get("HostPort") or ""
            host_ip = item.get("HostIp") or ""
            if host_port:
                found.append((host_ip, host_port))
    return found


def expected_hosts(host_ip):
    if host_ip:
        return {str(host_ip)}
    # Без явного адреса docker публикует на всех интерфейсах и показывает IPv4 и IPv6.
    return {"0.0.0.0", "::"}


def cmd_ports(args):
    state = load_toml(args.install_toml)
    grpc = str(state.get("grpc_endpoint") or "")
    grpc_port = grpc.rsplit(":", 1)[1] if ":" in grpc else "7443"
    if not grpc_port.isdigit():
        raise ValueError(f"grpc_endpoint {grpc!r} has no port")
    checks = [
        ("hub", load_json(args.hub), 7443, "tcp", grpc_port, state.get("grpc_publish_ip")),
        # render.rs: публикация external — 8080:80.
        ("caddy", load_json(args.caddy), 80, "tcp", "8080", state.get("http_publish_ip")),
    ]
    facts = {}
    for name, inspect, container_port, proto, host_port, host_ip in checks:
        found = command_ports(inspect, container_port, proto)
        allowed_hosts = expected_hosts(host_ip)
        if not found:
            raise ValueError(f"the {name} container publishes no {container_port}/{proto} port")
        bad = [item for item in found if item[1] != host_port or item[0] not in allowed_hosts]
        if bad:
            raise ValueError(
                f"the {name} container publishes {sorted(set(found))}, expected {host_port} on {sorted(allowed_hosts)}"
            )
        facts[f"{name}_port"] = f"{sorted(set(found))[0][0]}:{host_port}"
        # Никаких других опубликованных портов у этой службы быть не должно.
        inspect_one = one_inspect(inspect)
        network = inspect_one.get("NetworkSettings") or inspect_one
        extra = []
        for key, values in (network.get("Ports") or {}).items():
            if key == f"{container_port}/{proto}":
                continue
            for item in values or []:
                if item.get("HostPort"):
                    extra.append((key, item.get("HostIp"), item.get("HostPort")))
        if extra:
            raise ValueError(f"the {name} container publishes unexpected ports {extra}")
    return facts


def cmd_mounts(args):
    inspect = load_json(args.file)
    mounts = inspect if isinstance(inspect, list) else (inspect.get("Mounts") or [])
    for mount in mounts:
        if mount.get("Destination") == args.dest and mount.get("Source") == args.source:
            if mount.get("Type") not in (None, "bind"):
                raise ValueError(f"{args.dest} is mounted as {mount.get('Type')}")
            if mount.get("RW"):
                raise ValueError(f"{args.dest} is mounted read-write")
            return {"mount": "ok", "mount_source": args.source}
    found = [(mount.get("Source"), mount.get("Destination")) for mount in mounts]
    raise ValueError(f"no mount {args.source} -> {args.dest} (found {found})")


def cmd_mount_guard(args):
    inspect = load_json(args.file)
    mounts = inspect if isinstance(inspect, list) else (inspect.get("Mounts") or [])
    forbidden = {"/", "/etc", "/etc/canterlot", "/var/lib/canterlot", "/var/lib"}
    for mount in mounts:
        source = mount.get("Source") or ""
        if source in forbidden:
            raise ValueError(f"the hub container mounts {source} broadly")
    return {"mounts": len(mounts)}


def cmd_cargo_artifact(args):
    """Единственный исполняемый тест из вывода cargo --message-format json.

    Cargo печатает по строке JSON на артефакт; не-JSON строки (диагностика) не
    считаются артефактами. Две разные исполняемые копии одного теста — отказ:
    закреплять неясный набор нельзя.
    """
    found = []
    with open(args.file, encoding="utf-8") as file:
        for number, line in enumerate(file, 1):
            text = line.strip()
            if not text.startswith("{"):
                continue
            try:
                item = json.loads(text)
            except ValueError as err:
                raise ValueError(f"{args.file}:{number}: not a Cargo JSON line: {err}") from err
            if item.get("reason") != "compiler-artifact":
                continue
            target = item.get("target") or {}
            if target.get("name") != args.target or "test" not in (target.get("kind") or []):
                continue
            executable = item.get("executable")
            if executable:
                found.append(executable)
    unique = sorted(set(found))
    if len(unique) != 1:
        raise ValueError(f"expected exactly one test executable for {args.target}, found {len(unique)}: {unique}")
    executable = unique[0]
    if not os.path.isabs(executable):
        raise ValueError(f"the test executable is not absolute: {executable}")
    if not os.path.isfile(executable) or not os.access(executable, os.X_OK):
        raise ValueError(f"the test executable is missing or not executable: {executable}")
    return {"compat_executable": executable}


def cmd_test_list(args):
    """Ровно один исполняемый тест с закреплённым именем, а не пропуск или bench."""
    wanted = f"{args.name}: test"
    seen = 0
    with open(args.file, encoding="utf-8") as file:
        for line in file:
            if line.strip() == wanted:
                seen += 1
    if seen != 1:
        raise ValueError(f"the test list names {seen} copies of {args.name}, want exactly one executed test")
    return {"compat_test": args.name}


def cmd_db_identity(args):
    row = args.row.strip()
    fields = row.split("|")
    if len(fields) != 5:
        raise ValueError(f"the database identity query returned an unexpected shape: {row!r}")
    names = ("system_identifier", "database_oid", "installation_id", "restore_generation", "owner_id")
    values = dict(zip(names, fields))
    empty = [name for name in names if not values[name]]
    if empty:
        raise ValueError(f"the database identity is incomplete: {empty}")
    return {f"db_{name}": values[name] for name in names}


def _canonical_pbs_volid(value, storage):
    """Канонический путь архива: `ct/<id>/<time>`.

    Принимаются только реальная форма `<storage>:backup/ct/<id>/<time>`, её
    историческая форма `<storage>:ct/<id>/<time>` (стенд) и голая
    `ct/<id>/<time>`. Любой другой префикс или хвост — не тот архив.
    """
    text = str(value or "").strip()
    if not text:
        return ""
    colon = text.find(":")
    slash = text.find("/")
    if colon != -1 and (slash == -1 or colon < slash):
        prefix, rest = text.split(":", 1)
        if prefix != storage:
            return ""
        parts = [part for part in rest.split("/") if part]
        if len(parts) == 4 and parts[0] == "backup" and parts[1] == "ct":
            parts = parts[1:]
        elif len(parts) == 3 and parts[0] == "ct":
            pass
        else:
            return ""
    else:
        parts = [part for part in text.split("/") if part]
        if len(parts) != 3 or parts[0] != "ct":
            return ""
    return "/".join(parts)


def cmd_pbs_state(args):
    """Состояние именно того снимка PBS, который назвал vzdump.

    Если volid известен, совпадение по одной заметке не принимается: нужен
    канонически тот же архив, тот же CT и проверка не старше запуска.
    """
    rows = load_json(args.file)
    if not isinstance(rows, list):
        raise ValueError(f"{args.file}: the PBS content list is not a JSON list")
    volid = args.volid
    notes = args.notes
    started = args.started
    vmid = str(args.vmid)
    storage = args.storage
    wanted = _canonical_pbs_volid(volid, storage) if volid else ""
    if volid and not wanted:
        return {"pbs_state": "failed"}
    for row in rows:
        if not isinstance(row, dict):
            continue
        rid = str(row.get("volid") or "")
        rnotes = str(row.get("notes") or "")
        if wanted:
            match = _canonical_pbs_volid(rid, storage) == wanted
        elif notes:
            match = rnotes == notes
        else:
            try:
                ctime = float(row.get("ctime") or 0)
            except (TypeError, ValueError):
                return {"pbs_state": "failed"}
            match = str(row.get("vmid")) == vmid and ctime >= started
        if not match:
            continue
        if str(row.get("vmid")) != vmid:
            return {"pbs_state": "failed"}
        try:
            ctime = float(row.get("ctime") or 0)
        except (TypeError, ValueError):
            return {"pbs_state": "failed"}
        if ctime + 60 < started:
            return {"pbs_state": "missing"}
        verify = ((row.get("verification") or {}).get("state") or "").lower()
        if verify == "ok":
            return {"pbs_state": "ok"}
        if verify in ("failed", "error"):
            return {"pbs_state": "failed"}
        return {"pbs_state": "pending"}
    return {"pbs_state": "missing"}


def compare_snapshots(args, *, retained_only=False):
    """Нормализованное сравнение снимков исполнений.

    Переподключение (connected_since) и порядок списка не меняют набор; id,
    attached, путь и sha256 сопровождения и версии обязаны совпасть.
    """
    first = load_json(args.a)
    second = load_json(args.b)
    for key in ("version", "hub_version"):
        if first.get(key) != second.get(key):
            raise ValueError(f"the worker snapshots name different {key}: {first.get(key)!r} vs {second.get(key)!r}")

    def normalized(snapshot):
        found = {}
        for item in snapshot["executions"]:
            exec_id = item.get("id")
            if not exec_id or exec_id in found:
                raise ValueError(f"bad or duplicate execution id {exec_id!r}")
            found[exec_id] = {
                "attached": item.get("attached"),
                "supervisor_exe": item.get("supervisor_exe"),
                "sha256": item.get("sha256"),
            }
        return found

    left = normalized(first)
    right = normalized(second)
    missing = sorted(set(left) - set(right))
    extra = sorted(set(right) - set(left))
    changed = sorted(key for key in set(left) & set(right) if left[key] != right[key])
    if changed or (not retained_only and (missing or extra)):
        raise ValueError(
            f"the worker execution snapshots differ (missing {missing}, extra {extra}, changed {changed})"
        )
    return {"worker_snapshot": "retained" if retained_only else "same"}


def cmd_worker_same(args):
    return compare_snapshots(args)


def cmd_worker_retained(args):
    # Только между окнами до отправки: прежний id не может сменить сопровождение.
    return compare_snapshots(args, retained_only=True)


def cmd_web_version(args):
    text = load_json(args.file)
    version = text.get("version")
    if version != args.sha12:
        raise ValueError(f"the PWA version is {version!r}, not {args.sha12}")
    return {"web_version": version}


def tree(directory, suffix):
    root = os.path.join(directory, suffix)
    found = {}
    for base, _, files in os.walk(root):
        for name in files:
            path = os.path.join(base, name)
            if os.path.islink(path):
                raise ValueError(f"{path}: symbolic link in the PWA tree")
            found[os.path.relpath(path, root)] = os.path.getsize(path)
    return found


def hash_list(path):
    found = {}
    with open(path, encoding="utf-8") as file:
        for line in file:
            line = line.rstrip("\n")
            if not line:
                continue
            parts = line.split(None, 1)
            if len(parts) != 2 or len(parts[0]) != 64:
                raise ValueError(f"{path}: not a sha256sum line: {line}")
            name = parts[1].strip().removeprefix("./")
            if name in found:
                raise ValueError(f"{path}: duplicate path {name}")
            found[name] = parts[0]
    return found


def cmd_old_chunks(args):
    previous = hash_list(args.previous)
    current = hash_list(args.current)
    if not previous:
        raise ValueError("the previous PWA has no _app/immutable files")
    if not current:
        raise ValueError("the new PWA has no _app/immutable files")
    missing = [name for name in previous if name not in current]
    changed = [name for name in previous if name in current and previous[name] != current[name]]
    if missing or changed:
        raise ValueError(
            f"the new PWA tree lost {len(missing)} old chunk(s) and changed {len(changed)}: "
            f"{(missing + changed)[:5]}"
        )
    return {"merged_chunks": len(previous)}


QUEUE_TABLES = (
    ("commands", "t.id::text"),
    ("idempotency_keys",
     "t.owner_id::text || ':' || encode(sha256(convert_to(t.key, 'UTF8')), 'hex')"),
    ("inputs", "t.id::text"),
    ("job_wait_reservations", "t.conversation_id::text"),
    ("jobs", "t.id::text"),
    ("maintenance_fence_attempts",
     "t.installation_id::text || ':' || t.round::text || ':' || t.job_id::text || ':' || t.attempt::text"),
    ("maintenance_fence_members",
     "t.installation_id::text || ':' || t.round::text || ':' || t.machine_id::text || ':' || t.role::text"),
    ("maintenance_fence_withdrawals", "t.command_id::text"),
    ("maintenance_fences", "t.installation_id::text || ':' || t.round::text"),
    ("scheduled_jobs", "t.id::text"),
)


def queue_sql_text():
    lines = ["-- canterlot queue boundary"]
    for index, (table, key) in enumerate(QUEUE_TABLES):
        if index:
            lines.append("union all")
        lines.append(
            "select '%s', count(*)::text, encode(sha256(convert_to(coalesce(string_agg(k || ':' || h, ',' order by k), ''), 'UTF8')), 'hex') "
            "from (select %s as k, encode(sha256(convert_to(to_jsonb(t)::text, 'UTF8')), 'hex') as h from public.%s t) s"
            % (table, key, table)
        )
    return "\n".join(lines) + ";\n"


def cmd_queue_sql(_args):
    return queue_sql_text()


def hex64(value):
    return isinstance(value, str) and len(value) == 64 and all(
        ch in "0123456789abcdef" for ch in value)


def cmd_rollback_evidence(args):
    import uuid
    with open(args.baseline, encoding="utf-8") as file:
        base = json.load(file)
    with open(args.state, encoding="utf-8") as file:
        state = json.load(file)
    if not isinstance(state, dict):
        raise ValueError("maintenance state is not an object")
    target = args.target
    previous = args.previous
    if target == previous:
        raise ValueError("rollback target and previous are identical")
    binding = state.get("binding")
    operation = state.get("operation")
    pinned = state.get("target")
    if not all(isinstance(item, dict) for item in (binding, operation, pinned)):
        raise ValueError("maintenance state is missing binding evidence")
    if pinned.get("version") != target:
        raise ValueError("maintenance state target does not match the release target")
    build = pinned.get("build_identity")
    if not (isinstance(build, str) and len(build) == 40 and all(ch in "0123456789abcdef" for ch in build)):
        raise ValueError("maintenance state target build identity is invalid")
    found, _ = baseline_before_after(args.dir, allow_needs_owner=True)
    ids = [rec["id"] for rec in found]
    unknown = set(base["ids"]) - set(ids)
    if unknown:
        raise ValueError(f"operation records disappeared: {sorted(unknown)}")
    for rec in found:
        before = (base.get("hashes") or {}).get(rec["id"])
        if before is not None and before != record_hash(rec):
            raise ValueError(f"operation record {rec['id']} changed since the preflight")
    fresh = [rec for rec in found if rec["id"] not in set(base["ids"])]
    if len(fresh) != 1:
        raise ValueError(f"expected exactly one new operation, found {len(fresh)}")
    rec = fresh[0]
    if rec.get("kind") != "Update":
        raise ValueError(f"the new operation is {rec.get('kind')}, not Update")
    if rec.get("phase") != "done" or result_name(rec) != "RolledBack":
        raise ValueError("the new operation is not a RolledBack/done record")
    rec_target = rec.get("target")
    if isinstance(rec_target, dict):
        rec_target = rec_target.get("Version")
    if rec_target != target or rec.get("previous") != previous:
        raise ValueError("the rollback record target/previous does not match the pinned update")
    record_id = rec.get("id")
    try:
        parsed_id = uuid.UUID(str(record_id))
    except (ValueError, TypeError, AttributeError):
        raise ValueError("the rollback record id is not a UUID")
    if parsed_id.int == 0:
        raise ValueError("the rollback record id is nil")
    identity = rec.get("db_identity")
    if not isinstance(identity, dict):
        raise ValueError("the rollback record has no database identity")
    for key in ("system_identifier", "database_oid", "installation_id", "restore_generation", "owner_id"):
        if identity.get(key) in (None, ""):
            raise ValueError(f"the rollback record database identity has no {key}")
    oid = identity.get("database_oid")
    if type(oid) is not int or oid <= 0 or oid > 4294967295:
        raise ValueError("the rollback record database oid is invalid")
    if (identity.get("installation_id") != state.get("installation_id")
            or identity.get("restore_generation") != state.get("restore_generation")):
        raise ValueError("the rollback record names another installation")
    dump = rec.get("dump")
    if not isinstance(dump, str) or not dump.startswith("/"):
        raise ValueError("the rollback record names no absolute pre-update dump")
    details = rec.get("details") if isinstance(rec.get("details"), dict) else {}
    proof = details.get("managed_rollback")
    if not isinstance(proof, dict):
        raise ValueError("the rollback record has no managed rollback proof")
    expected_proof = {
        "maintenance_operation_id", "maintenance_round", "maintenance_coordinator_id",
        "maintenance_coordinator_generation", "maintenance_carrier_id",
        "installation_id", "restore_generation", "scope_digest",
        "external_record_sha256", "target_version", "target_build_identity",
        "original_database_oid", "dump_sha256", "queue_boundary",
    }
    if not expected_proof <= set(proof.keys()):
        raise ValueError("the managed rollback proof is incomplete")
    if (proof["maintenance_operation_id"] != operation.get("operation_id")
            or proof["maintenance_round"] != operation.get("round")
            or proof["maintenance_coordinator_id"] != operation.get("coordinator_id")
            or proof["maintenance_coordinator_generation"] != operation.get("coordinator_generation")
            or proof["maintenance_carrier_id"] != state.get("carrier_id")
            or proof["installation_id"] != state.get("installation_id")
            or proof["restore_generation"] != state.get("restore_generation")
            or proof["scope_digest"] != binding.get("scope_digest")
            or proof["target_version"] != target
            or proof["target_build_identity"] != build):
        raise ValueError("the managed rollback proof does not match the pinned maintenance binding")
    if not hex64(proof["external_record_sha256"]) or not hex64(proof["dump_sha256"]):
        raise ValueError("the managed rollback proof has an invalid digest")
    original_oid = proof["original_database_oid"]
    if type(original_oid) is not int or original_oid <= 0 or original_oid > 4294967295:
        raise ValueError("the managed rollback proof original oid is invalid")
    boundary = proof["queue_boundary"]
    if not isinstance(boundary, dict) or set(boundary.keys()) != {"sha256", "tables"}:
        raise ValueError("the managed rollback queue proof is invalid")
    if not hex64(boundary["sha256"]) or not isinstance(boundary["tables"], list) or not boundary["tables"]:
        raise ValueError("the managed rollback queue proof is incomplete")
    allowed_tables = {name for name, _ in QUEUE_TABLES}
    seen = set()
    cleaned = []
    for row in boundary["tables"]:
        if not isinstance(row, dict) or set(row.keys()) != {"table", "rows", "sha256"}:
            raise ValueError("the managed rollback queue table proof is invalid")
        name = row["table"]
        if name not in allowed_tables or name in seen:
            raise ValueError("the managed rollback queue table name is invalid")
        if type(row["rows"]) is not int or row["rows"] < 0 or not hex64(row["sha256"]):
            raise ValueError("the managed rollback queue table proof is invalid")
        seen.add(name)
        cleaned.append({"table": name, "rows": row["rows"], "sha256": row["sha256"]})
    if seen != allowed_tables:
        raise ValueError("the managed rollback proof must cover every queue table")
    cleaned.sort(key=lambda item: item["table"])
    canonical = "".join("%s|%d|%s\n" % (item["table"], item["rows"], item["sha256"]) for item in cleaned)
    if __import__("hashlib").sha256(canonical.encode("utf-8")).hexdigest() != boundary["sha256"]:
        raise ValueError("the managed rollback queue proof digest does not match its tables")
    if args.out:
        parent = args.out.rsplit("/", 1)[0] or "."
        os.makedirs(parent, exist_ok=True)
        with open(args.out, "w", encoding="utf-8") as file:
            json.dump({"queue_boundary": {"sha256": boundary["sha256"], "tables": cleaned}},
                      file, separators=(",", ":"))
            file.write("\n")
    return {
        "rollback_record_sha256": record_hash(rec),
        "rollback_record_id": record_id,
        "rollback_record_target": target,
        "rollback_record_previous": previous,
        "rollback_record_result": "RolledBack",
        "rollback_record_phase": "done",
        "rollback_record_database_oid": oid,
        "rollback_record_system_identifier": identity["system_identifier"],
        "rollback_record_installation_id": identity["installation_id"],
        "rollback_record_restore_generation": identity["restore_generation"],
        "rollback_record_owner_id": identity["owner_id"],
        "rollback_record_dump": dump,
        "rollback_record_dump_sha256": proof["dump_sha256"],
        "rollback_record_queue_sha256": boundary["sha256"],
        "rollback_record_original_oid": original_oid,
        "rollback_record_external_sha256": proof["external_record_sha256"],
    }


def cmd_queue_boundary(args):
    import hashlib
    with open(args.proof, encoding="utf-8") as file:
        proof = json.load(file)
    expected = proof.get("queue_boundary") if isinstance(proof, dict) else None
    if not isinstance(expected, dict) or not hex64(expected.get("sha256")) or not isinstance(expected.get("tables"), list):
        raise ValueError("the stored queue proof is invalid")
    try:
        with open(args.file, encoding="utf-8") as file:
            lines = file.read().splitlines()
    except OSError as err:
        raise ValueError(f"cannot read the live queue boundary: {err}")
    allowed = {name for name, _ in QUEUE_TABLES}
    rows = {}
    for line in lines:
        text = line.strip()
        if not text:
            continue
        parts = text.split("|")
        if len(parts) != 3:
            raise ValueError("the live queue boundary line is malformed")
        table, count, digest = parts
        if table not in allowed or table in rows:
            raise ValueError("the live queue boundary names an unexpected or duplicate table")
        if not count.isdigit():
            raise ValueError("the live queue boundary row count is invalid")
        if not hex64(digest):
            raise ValueError("the live queue boundary digest is invalid")
        rows[table] = {"table": table, "rows": int(count), "sha256": digest}
    if not rows:
        raise ValueError("the live queue boundary is empty")
    want = {item["table"]: item for item in expected["tables"]}
    if set(rows) != allowed or set(rows) != set(want) or len(expected["tables"]) != len(allowed):
        raise ValueError("the live queue boundary tables differ from the recorded proof: %s" %
                         sorted(set(rows) ^ set(want)))
    for table in sorted(want):
        if rows[table] != want[table]:
            raise ValueError(
                "the live queue differs from the recorded proof in table %s (%d -> %d rows)" %
                (table, want[table]["rows"], rows[table]["rows"]))
    canonical = "".join(
        "%s|%d|%s\n" % (item["table"], item["rows"], item["sha256"])
        for item in sorted((rows[name] for name in rows), key=lambda item: item["table"])
    )
    digest = hashlib.sha256(canonical.encode("utf-8")).hexdigest()
    if digest != expected["sha256"]:
        raise ValueError("the live queue boundary digest differs from the recorded proof")
    return {"queue_sha256": digest, "queue_matches": "yes"}


def main(argv):
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    one = sub.add_parser("install")
    one.add_argument("--file", required=True)
    one.add_argument("--origin", required=True)
    one.set_defaults(func=cmd_install)

    one = sub.add_parser("manifest")
    one.add_argument("--file", required=True)
    one.set_defaults(func=cmd_manifest)

    one = sub.add_parser("ops-baseline")
    one.add_argument("--dir", required=True)
    one.add_argument("--out", required=True)
    one.add_argument("--role", choices=("hub", "worker"), default="hub")
    one.add_argument("--prefix", default="ops_")
    one.set_defaults(func=cmd_ops_baseline)

    one = sub.add_parser("ops-after")
    one.add_argument("--dir", required=True)
    one.add_argument("--baseline", required=True)
    one.add_argument("--target", required=True)
    one.add_argument("--role", choices=("hub", "worker"), required=True)
    one.add_argument("--expect-id", default="")
    one.add_argument("--previous", default="")
    one.add_argument("--outcome-only", action="store_true")
    one.set_defaults(func=cmd_ops_after)

    one = sub.add_parser("status")
    one.add_argument("--file", required=True)
    one.add_argument("--version", required=True)
    one.add_argument("--hub-version", default="")
    one.set_defaults(func=cmd_status)

    one = sub.add_parser("worker-snapshot")
    one.add_argument("--file", required=True)
    one.add_argument("--out", required=True)
    one.add_argument("--version", default="")
    one.add_argument("--hub-version", default="")
    one.add_argument("--max-age", type=int, default=0)
    one.set_defaults(func=cmd_worker_snapshot)

    one = sub.add_parser("worker-after")
    one.add_argument("--file", required=True)
    one.add_argument("--snapshot", required=True)
    one.add_argument("--version", required=True)
    one.add_argument("--hub-version", default="")
    one.set_defaults(func=cmd_worker_after)

    one = sub.add_parser("identity")
    one.add_argument("--dir", required=True)
    one.add_argument("--manifest", required=True)
    one.set_defaults(func=cmd_identity)

    one = sub.add_parser("ports")
    one.add_argument("--hub", required=True)
    one.add_argument("--caddy", required=True)
    one.add_argument("--install-toml", required=True)
    one.set_defaults(func=cmd_ports)

    one = sub.add_parser("mounts")
    one.add_argument("--file", required=True)
    one.add_argument("--source", required=True)
    one.add_argument("--dest", required=True)
    one.set_defaults(func=cmd_mounts)

    one = sub.add_parser("mount-guard")
    one.add_argument("--file", required=True)
    one.set_defaults(func=cmd_mount_guard)

    one = sub.add_parser("web-version")
    one.add_argument("--file", required=True)
    one.add_argument("--sha12", required=True)
    one.set_defaults(func=cmd_web_version)

    one = sub.add_parser("cargo-artifact")
    one.add_argument("--file", required=True)
    one.add_argument("--target", default="it")
    one.set_defaults(func=cmd_cargo_artifact)

    one = sub.add_parser("test-list")
    one.add_argument("--file", required=True)
    one.add_argument("--name", required=True)
    one.set_defaults(func=cmd_test_list)

    one = sub.add_parser("db-identity")
    one.add_argument("--row", required=True)
    one.set_defaults(func=cmd_db_identity)

    one = sub.add_parser("pbs-state")
    one.add_argument("--file", required=True)
    one.add_argument("--volid", default="")
    one.add_argument("--notes", default="")
    one.add_argument("--started", type=int, required=True)
    one.add_argument("--vmid", required=True)
    one.add_argument("--storage", required=True)
    one.set_defaults(func=cmd_pbs_state)

    one = sub.add_parser("worker-same")
    one.add_argument("--a", required=True)
    one.add_argument("--b", required=True)
    one.set_defaults(func=cmd_worker_same)

    one = sub.add_parser("worker-retained")
    one.add_argument("--a", required=True)
    one.add_argument("--b", required=True)
    one.set_defaults(func=cmd_worker_retained)

    one = sub.add_parser("old-chunks")
    one.add_argument("--current", required=True)
    one.add_argument("--previous", required=True)
    one.set_defaults(func=cmd_old_chunks)

    one = sub.add_parser("queue-sql")
    one.set_defaults(func=cmd_queue_sql)

    one = sub.add_parser("rollback-evidence")
    one.add_argument("--dir", required=True)
    one.add_argument("--baseline", required=True)
    one.add_argument("--state", required=True)
    one.add_argument("--target", required=True)
    one.add_argument("--previous", required=True)
    one.add_argument("--out", default="")
    one.set_defaults(func=cmd_rollback_evidence)

    one = sub.add_parser("queue-boundary")
    one.add_argument("--file", required=True)
    one.add_argument("--proof", required=True)
    one.set_defaults(func=cmd_queue_boundary)

    args = parser.parse_args(argv)
    if args.func is cmd_queue_sql:
        sys.stdout.write(queue_sql_text())
        return 0
    try:
        facts = args.func(args)
        for key, value in facts.items():
            print(f"{key}={value}")
        return 0
    except (ValueError, OSError, KeyError, TypeError) as err:
        return fail(str(err))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
