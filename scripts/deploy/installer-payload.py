#!/usr/bin/env python3
"""Точный payload установщика: 12 файлов публикации, внутренние и внешние суммы, архивы.

Проверки только читают dist; пишет `pin` один манифест в каталог сеанса выпуска.
Ничего не распаковывает на диск и не ходит в сеть.
"""
import argparse
import hashlib
import json
import os
import sys
import tarfile
import tempfile

HEX = "0123456789abcdef"


def fail(message):
    print(f"error: {message}", file=sys.stderr)
    return 2


def expected_files(version):
    return {
        "install.sh",
        f"canterlot-{version}-x86_64-linux.tar.gz",
        f"canterlot-hub-{version}-x86_64-linux-gnu.tar.gz",
        f"canterlot-worker-{version}-x86_64-linux-gnu.tar.gz",
        f"canterlot-web-{version}.tar.gz",
        f"canterlot-csp-{version}.txt",
        "compose.yaml",
        "compose.grpc.yaml",
        "compose.sandbox.yaml",
        "compose.updater.yaml",
        "env.example",
        "SHA256SUMS",
    }


def archive_names(version):
    return {
        "hub": f"canterlot-hub-{version}-x86_64-linux-gnu.tar.gz",
        "worker": f"canterlot-worker-{version}-x86_64-linux-gnu.tar.gz",
        "ctl": f"canterlot-{version}-x86_64-linux.tar.gz",
        "web": f"canterlot-web-{version}.tar.gz",
    }


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def safe_name(name):
    return bool(name) and name not in (".", "..") and "/" not in name and "\\" not in name


def read_sums(path):
    found = {}
    with open(path, encoding="utf-8") as file:
        for number, line in enumerate(file, 1):
            line = line.strip()
            if not line:
                continue
            parts = line.split(None, 1)
            if len(parts) != 2:
                raise ValueError(f"{path}:{number}: not a checksum line")
            checksum, name = parts[0], parts[1].strip()
            if name.startswith("*"):
                name = name[1:]
            name = name.removeprefix("./")
            if len(checksum) != 64 or any(c not in HEX for c in checksum.lower()):
                raise ValueError(f"{path}:{number}: bad checksum")
            if name in found:
                raise ValueError(f"{path}:{number}: duplicate line for {name}")
            found[name] = checksum.lower()
    return found


def regular_file(path):
    try:
        meta = os.lstat(path)
    except OSError as err:
        raise ValueError(f"{path}: {err}") from err
    import stat

    if not stat.S_ISREG(meta.st_mode):
        raise ValueError(f"{path}: not a regular file")
    if meta.st_nlink != 1:
        raise ValueError(f"{path}: has {meta.st_nlink} hard links")
    if meta.st_mode & 0o7002:
        raise ValueError(f"{path}: set-id, sticky or world writable")
    return meta


def check_dist(dist, version):
    publish = os.path.join(dist, "publish")
    if not os.path.isdir(publish) or os.path.islink(publish):
        raise ValueError(f"{publish}: not a plain directory")
    names = set(os.listdir(publish))
    expected = expected_files(version)
    if names != expected:
        extra = sorted(names - expected)
        missing = sorted(expected - names)
        raise ValueError(f"{publish}: inventory differs (extra {extra}, missing {missing})")
    digests = {}
    for name in sorted(expected):
        path = os.path.join(publish, name)
        regular_file(path)
        digests[name] = sha256_file(path)

    sums = read_sums(os.path.join(publish, "SHA256SUMS"))
    if set(sums) != expected - {"SHA256SUMS"}:
        raise ValueError("publish/SHA256SUMS does not cover exactly the published files")
    for name, checksum in sums.items():
        if digests[name] != checksum:
            raise ValueError(f"publish/{name}: does not match SHA256SUMS")

    inventory_path = os.path.join(dist, "assets.inventory")
    regular_file(inventory_path)
    with open(inventory_path, encoding="utf-8") as file:
        inventory = [line.strip() for line in file if line.strip()]
    if inventory != sorted(expected):
        raise ValueError(f"{inventory_path}: does not list exactly the 12 published files")

    outer_path = os.path.join(dist, "SHA256SUMS")
    regular_file(outer_path)
    outer = read_sums(outer_path)
    publish_entries = {
        name[len("publish/"):]: checksum
        for name, checksum in outer.items()
        if name.startswith("publish/")
    }
    if set(publish_entries) != expected:
        raise ValueError(f"{outer_path}: publish entries differ from the 12 published files")
    for name, checksum in publish_entries.items():
        if digests[name] != checksum:
            raise ValueError(f"publish/{name}: does not match the outer SHA256SUMS")
    if outer.get("assets.inventory") != sha256_file(inventory_path):
        raise ValueError(f"{outer_path}: assets.inventory does not match the outer SHA256SUMS")
    return publish, digests


def archive_member(archive, wanted):
    """Хеш требуемого обычного файла архива; пути-выходы и дубли — отказ."""
    digest = None
    seen = set()
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar:
            name = member.name
            parts = name.rstrip("/").split("/")
            if name.startswith("/") or any(part in ("..", ".", "") for part in parts):
                raise ValueError(f"{archive}: unsafe path {name}")
            if not (member.isdir() or member.isfile()):
                raise ValueError(f"{archive}: {name} is not a regular file or directory")
            if name in seen:
                raise ValueError(f"{archive}: entry {name} repeats")
            seen.add(name)
            if name == wanted:
                if not member.isfile() or member.size == 0:
                    raise ValueError(f"{archive}: {name} is not a non-empty regular file")
                handle = tar.extractfile(member)
                if handle is None:
                    raise ValueError(f"{archive}: cannot read {name}")
                hasher = hashlib.sha256()
                for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                    hasher.update(chunk)
                digest = hasher.hexdigest()
    if digest is None:
        raise ValueError(f"{archive}: no {wanted}")
    return digest


def web_version(archive):
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar:
            if member.name == "_app/version.json" and member.isfile():
                handle = tar.extractfile(member)
                if handle is None:
                    raise ValueError(f"{archive}: cannot read _app/version.json")
                try:
                    return json.loads(handle.read().decode("utf-8")).get("version")
                except (ValueError, UnicodeDecodeError) as err:
                    raise ValueError(f"{archive}: _app/version.json is unreadable: {err}") from err
    raise ValueError(f"{archive}: no _app/version.json")


def check_archives(dist, version, sha12):
    publish = os.path.join(dist, "publish")
    names = archive_names(version)
    facts = {
        "hub_bin_sha256": archive_member(os.path.join(publish, names["hub"]), "canterlot-hub"),
        "worker_bin_sha256": archive_member(
            os.path.join(publish, names["worker"]), "canterlot-worker"
        ),
        "ctl_bin_sha256": archive_member(os.path.join(publish, names["ctl"]), "canterlot"),
    }
    web = os.path.join(publish, names["web"])
    archive_member(web, "200.html")
    got = web_version(web)
    if got != sha12:
        raise ValueError(f"{web}: _app/version.json names {got}, not {sha12}")
    facts["web_version"] = got
    csp = os.path.join(publish, f"canterlot-csp-{version}.txt")
    with open(csp, encoding="utf-8") as file:
        text = file.read()
    if not text.strip() or "\n" in text.strip():
        raise ValueError(f"{csp}: the CSP is empty or spans lines")
    return facts


def manifest_path(session):
    return os.path.join(session, "payload.manifest")


def write_manifest(session, digests):
    os.makedirs(session, mode=0o700, exist_ok=True)
    body = "".join(f"{digests[name]}  {name}\n" for name in sorted(digests))
    path = manifest_path(session)
    fd, tmp = tempfile.mkstemp(prefix=".payload.", dir=session)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as file:
            file.write(body)
            file.flush()
            os.fsync(file.fileno())
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)
    return path


def verify_manifest(dist, version, session):
    path = manifest_path(session)
    sums = read_sums(path)
    expected = expected_files(version)
    if set(sums) != expected:
        raise ValueError(f"{path}: pinned manifest does not name the 12 files")
    publish, digests = check_dist(dist, version)
    for name, checksum in sums.items():
        if digests[name] != checksum:
            raise ValueError(f"{publish}/{name}: differs from the pinned manifest")
    return path, digests


def facts(version, sha12, session, dist):
    publish, digests = check_dist(dist, version)
    archives = check_archives(dist, version, sha12)
    manifest = manifest_path(session)
    result = {
        "ok": "yes",
        "payload_files": str(len(digests)),
        "payload_manifest_sha256": sha256_file(manifest),
        "payload_outer_sha256": sha256_file(os.path.join(dist, "SHA256SUMS")),
        "payload_inventory_sha256": sha256_file(os.path.join(dist, "assets.inventory")),
        **archives,
        "payload_dir": publish,
    }
    return result


def main(argv):
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("pin", "verify"):
        one = sub.add_parser(name)
        one.add_argument("--dist", required=True)
        one.add_argument("--version", required=True)
        one.add_argument("--sha12", required=True)
        one.add_argument("--session", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "pin":
            if os.path.exists(manifest_path(args.session)):
                # Существующий пин не перезаписывается: изменившийся dist — отказ.
                verify_manifest(args.dist, args.version, args.session)
            else:
                _, digests = check_dist(args.dist, args.version)
                check_archives(args.dist, args.version, args.sha12)
                write_manifest(args.session, digests)
        else:
            verify_manifest(args.dist, args.version, args.session)
        for key, value in facts(args.version, args.sha12, args.session, args.dist).items():
            print(f"{key}={value}")
        return 0
    except (ValueError, OSError, tarfile.TarError) as err:
        return fail(str(err))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
