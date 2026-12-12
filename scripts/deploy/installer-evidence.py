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


def identity_digest(ids):
    body = "".join(f"{item}\n" for item in sorted(ids))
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
    if not installation:
        raise ValueError(f"{args.file}: no installation_id")
    if text.get("restore_in_progress") not in (None, False):
        raise ValueError(f"{args.file}: restore_in_progress is set")
    return {"manifest_installation_id": installation}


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
        "digest": identity_digest(ids),
        "installation_id": identity.get("installation_id"),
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
            "digest": identity_digest(ids),
            "installation_id": "",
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
    found, facts = baseline_before_after(args.dir)
    ids = [rec["id"] for rec in found]
    unknown = set(base["ids"]) - set(ids)
    if unknown:
        raise ValueError(f"operation records disappeared: {sorted(unknown)}")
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
        if identity.get("installation_id") != base["installation_id"]:
            raise ValueError("the hub database identity changed")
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


def baseline_before_after(directory):
    found = records(directory)
    unresolved = [rec for rec in found if rec.get("result") is None]
    if unresolved:
        raise ValueError(f"unfinished operation {unresolved[-1]['id']}")
    last = found[-1] if found else None
    if last is not None and result_name(last) == "NeedsOwner":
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


def cmd_identity(args):
    _, facts = baseline(args.dir)
    manifest = load_toml(args.manifest)
    if manifest.get("installation_id") != facts["installation_id"]:
        raise ValueError("the installation manifest and the last operation name different installations")
    return {
        "installation_id": facts["installation_id"],
        "database_oid": facts["database_oid"],
        "system_identifier": facts["system_identifier"],
    }


def one_inspect(inspect):
    if isinstance(inspect, list):
        return inspect[0] if inspect else {}
    return inspect


def bindings(inspect, port):
    inspect = one_inspect(inspect)
    network = (inspect.get("NetworkSettings") or {}).get("Ports") or {}
    found = []
    for key, value in network.items():
        if not str(key).endswith(f"/{port.get('proto', 'tcp')}"):
            continue
        if not str(key).startswith(f"{port['container']}/"):
            continue
        for item in value or []:
            found.append((item.get("HostIp") or "", item.get("HostPort") or ""))
    return found


def cmd_ports(args):
    state = load_toml(args.install_toml)
    grpc = str(state.get("grpc_endpoint") or "")
    grpc_port = grpc.rsplit(":", 1)[1] if ":" in grpc else "7443"
    if not grpc_port.isdigit():
        raise ValueError(f"grpc_endpoint {grpc!r} has no port")
    checks = [
        ("hub", load_json(args.hub), {"host": state.get("grpc_publish_ip"), "container": int(grpc_port), "host_port": grpc_port}),
        ("caddy", load_json(args.caddy), {"host": state.get("http_publish_ip"), "container": 8080, "host_port": "8080"}),
    ]
    facts = {}
    for name, inspect, want in checks:
        found = bindings(inspect, want)
        if not found:
            raise ValueError(f"the {name} container publishes no port {want['container']}")
        matching = [
            item
            for item in found
            if item[1] == want["host_port"] and (not want["host"] or item[0] == want["host"])
        ]
        if not matching:
            raise ValueError(
                f"the {name} container publishes {found}, not {want['host_port']} on {want['host'] or 'any address'}"
            )
        facts[f"{name}_port"] = f"{matching[0][0]}:{matching[0][1]}"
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


def cmd_old_chunks(args):
    previous = tree(args.previous, "_app/immutable")
    current = tree(args.current, "_app/immutable")
    missing = [
        name
        for name, size in previous.items()
        if name not in current or current[name] != size
    ]
    if missing:
        raise ValueError(f"the new PWA tree lost {len(missing)} old chunk(s): {missing[:5]}")
    return {"merged_chunks": len(previous)}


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
    one.set_defaults(func=cmd_ops_after)

    one = sub.add_parser("status")
    one.add_argument("--file", required=True)
    one.add_argument("--version", required=True)
    one.add_argument("--hub-version", default="")
    one.set_defaults(func=cmd_status)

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

    one = sub.add_parser("web-version")
    one.add_argument("--file", required=True)
    one.add_argument("--sha12", required=True)
    one.set_defaults(func=cmd_web_version)

    one = sub.add_parser("old-chunks")
    one.add_argument("--current", required=True)
    one.add_argument("--previous", required=True)
    one.set_defaults(func=cmd_old_chunks)

    args = parser.parse_args(argv)
    try:
        facts = args.func(args)
        for key, value in facts.items():
            print(f"{key}={value}")
        return 0
    except (ValueError, OSError, KeyError, TypeError) as err:
        return fail(str(err))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
