"""Проверка входов, подготовка одноразовой среды и запись описи опыта."""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import sysconfig
import tarfile
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SOURCES_SHA = "362e6598350b87e70785fce3b800ded123e272d993e13b206692b1530e3d8ed7"
BUSYBOX_SHA = "f324e52b70ae82c6745c98a0dcf471a0938711fddb1e7221323b9ca528c5fa51"
REGISTRY_MANIFEST = "46faa9a1ae6813194b53921a370f2f4f8c5e1aae228a89bceafef5847a6a3278"
CADDY_MANIFEST = "fc9cbc100585871d18d4e451cca7021785c90a7006087427ae5ceb3e4efe6424"
BUSYBOX_MANIFEST = "cbf412bcf1379481c80f65208703910fe543b3a948ae74a32a10ca3789dc13ab"
MANIFEST_TYPES = {
    "application/vnd.oci.image.manifest.v1+json",
    "application/vnd.docker.distribution.manifest.v2+json",
}


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def file_digest(stream):
    return hashlib.file_digest(stream, "sha256").hexdigest()


def hex_sha(value):
    if not re.fullmatch(r"[a-f0-9]{64}", value):
        raise ValueError("expected a full SHA-256")
    return value


def entry(archive, name):
    matches = [item for item in archive.getmembers() if item.name.removeprefix("./") == name]
    if len(matches) != 1 or not matches[0].isfile():
        raise ValueError(f"expected exactly one regular archive entry: {name}")
    return archive.extractfile(matches[0])


def read_image(archive, manifest_sha, layout=None):
    """Читаем только закреплённый манифест и указанные в нём объекты."""
    sha = hex_sha(manifest_sha)
    with entry(archive, f"blobs/sha256/{sha}") as stream:
        raw = stream.read()
    if digest(raw) != sha:
        raise ValueError("manifest checksum mismatch")
    manifest = json.loads(raw)
    if manifest["schemaVersion"] != 2 or manifest["mediaType"] not in MANIFEST_TYPES:
        raise ValueError("expected an OCI or Docker v2 image manifest")
    descriptors = [manifest["config"], *manifest["layers"]]
    for desc in descriptors:
        algorithm, value = desc["digest"].split(":", 1)
        if algorithm != "sha256":
            raise ValueError("expected sha256 OCI descriptor")
        blob = f"blobs/sha256/{hex_sha(value)}"
        with entry(archive, blob) as stream:
            if file_digest(stream) != value or stream.tell() != desc["size"]:
                raise ValueError(f"invalid OCI object {value}")
            if layout:
                stream.seek(0)
                with (layout / blob).open("wb") as target:
                    shutil.copyfileobj(stream, target)
    with entry(archive, f"blobs/sha256/{manifest['config']['digest'][7:]}") as stream:
        config = json.load(stream)
    if (config["os"], config["architecture"]) != ("linux", "amd64"):
        raise ValueError("expected linux/amd64 image")
    return raw, manifest


def registry_binary(archive, manifest, work):
    # Выбираем один штатный файл из уже проверенных слоёв без распаковки образа.
    binary = work / "registry"
    for layer in manifest["layers"]:
        with entry(archive, f"blobs/sha256/{layer['digest'][7:]}") as stream:
            with tarfile.open(fileobj=stream, mode="r:*") as filesystem:
                if any(member.name.removeprefix("./") == "bin/registry"
                       for member in filesystem.getmembers()):
                    with entry(filesystem, "bin/registry") as original, binary.open("xb") as target:
                        shutil.copyfileobj(original, target)
    binary.chmod(0o500)
    with binary.open("rb") as stream:
        return file_digest(stream)


def sealed(path, sha, work, name):
    # Копия закрепляет именно те байты, которые разбираются после проверки.
    staged = work / name
    with path.open("rb") as source, staged.open("xb+") as target:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            raise ValueError(f"{name} must be a regular file")
        shutil.copyfileobj(source, target)
        target.flush()
        target.seek(0)
        if file_digest(target) != hex_sha(sha):
            raise ValueError(f"{name} checksum mismatch")
    return staged


def prepare(args, work):
    layout = work / "oci"
    (layout / "blobs/sha256").mkdir(parents=True)
    sources = sealed(args.sources, SOURCES_SHA, work, "sources.tar")
    with tarfile.open(sources, "r:") as archive:
        _, registry = read_image(archive, REGISTRY_MANIFEST)
        read_image(archive, CADDY_MANIFEST)
        registry_sha = registry_binary(archive, registry, work)
    busybox = sealed(args.busybox, BUSYBOX_SHA, work, "busybox-oci.tar")
    artifact = (BUSYBOX_SHA, BUSYBOX_MANIFEST)
    if args.image:
        name, archive_sha, manifest_sha = args.image
        path = sealed(Path(name), archive_sha, work, "artifact.tar")
        artifact = (archive_sha, manifest_sha)
        with tarfile.open(busybox, "r:") as archive:
            read_image(archive, BUSYBOX_MANIFEST)
    else:
        path = busybox
    with tarfile.open(path, "r:") as archive:
        raw, manifest = read_image(archive, artifact[1], layout)
    sender = sealed(Path("/usr/local/bin/regctl"), args.regctl_sha, work, "regctl")
    sender.chmod(0o500)

    # Контроль расхождения меняет только аннотацию манифеста. Слои и конфиг прежние.
    altered = {**manifest, "annotations": {**manifest.get("annotations", {}),
                                          "lab.example.variant": "different"}}
    alternative = json.dumps(altered, sort_keys=True).encode()
    variants = []
    for tag, body in (("input", raw), ("different", alternative)):
        sha = digest(body)
        (layout / "blobs/sha256" / sha).write_bytes(body)
        variants.append({"mediaType": manifest["mediaType"], "digest": f"sha256:{sha}",
                         "size": len(body), "annotations": {"org.opencontainers.image.ref.name": tag}})
    (layout / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": variants}))
    (layout / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}\n')
    identity = {
        "archives": {"sources": SOURCES_SHA, "busybox": BUSYBOX_SHA, "artifact": artifact[0]},
        "manifests": {"registry": REGISTRY_MANIFEST, "caddy": CADDY_MANIFEST,
                      "busybox": BUSYBOX_MANIFEST, "artifact": artifact[1],
                      "different": digest(alternative)},
        "executables": {"registry": registry_sha, "regctl": args.regctl_sha},
        "objects": {"manifest": variants[0], "config": manifest["config"], "layers": manifest["layers"]},
    }
    (work / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")
    return identity


def sandbox(work):
    stdlib = sysconfig.get_path("stdlib")
    if platform.machine() != "x86_64" or not re.fullmatch(r"/usr/lib/python3\.\d+", stdlib):
        raise ValueError("expected x86_64 Linux system Python")
    command = [
        "bwrap", "--unshare-all", "--unshare-user", "--unshare-net", "--disable-userns",
        "--die-with-parent", "--new-session", "--clearenv", "--cap-drop", "ALL",
        "--setenv", "HOME", "/tmp/home", "--setenv", "LC_ALL", "C",
        "--setenv", "REGCTL_CONFIG", "/tmp/home/regctl.json",
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
        "--dir", "/tmp/home", "--dir", "/run", "--dir", "/etc", "--chdir", "/tmp",
        "--ro-bind", sys.executable, "/usr/bin/python3", "--ro-bind", stdlib, stdlib,
        "--ro-bind", "/lib64/ld-linux-x86-64.so.2", "/lib64/ld-linux-x86-64.so.2",
        "--ro-bind", str(HERE), "/checks", "--ro-bind", str(work / "oci"), "/oci",
    ]
    libs = Path("/lib/x86_64-linux-gnu")
    for lib in ("libc.so.6", "libm.so.6", "libz.so.1", "libexpat.so.1", "libffi.so.8",
                "libssl.so.3", "libcrypto.so.3", "libzstd.so.1"):
        command.extend(("--ro-bind", str(libs / lib), str(libs / lib)))
    for name in ("registry", "regctl", "identity.json"):
        command.extend(("--ro-bind", str(work / name), f"/sealed/{name}"))
    return command + ["--remount-ro", "/", "--", "/usr/bin/python3", "-sB", "-u",
                      "/checks/run.py", os.readlink("/proc/self/ns/net")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sources", type=Path)
    parser.add_argument("busybox", type=Path)
    parser.add_argument("--regctl-sha", required=True)
    parser.add_argument("--image", nargs=3, metavar=("OCI_TAR", "TAR_SHA256", "MANIFEST_SHA256"))
    args = parser.parse_args()
    evidence = ROOT / ".superpowers" / "calibration-registries"
    evidence.mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="run.", dir=evidence))
    print(f"Evidence: {run}", flush=True)
    status = 2
    try:
        # Используем команды Git только для описи испытаний, без чтения конфигурации выпуска.
        sha = subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip()
        paths = [HERE.with_suffix(".sh"), *sorted(HERE.glob("*.py")), HERE / "README.md"]
        files = {str(path.relative_to(ROOT)): digest(path.read_bytes()) for path in paths}
        versions = {"python": sys.version.split()[0], "bwrap": subprocess.check_output(
            ["bwrap", "--version"], text=True).strip()}
        (run / "test.json").write_text(json.dumps({"head": sha, "fixture_files": files,
                                                 "tools": versions}, indent=2) + "\n")
        with tempfile.TemporaryDirectory(prefix="staged.", dir=run) as staged:
            work = Path(staged)
            identity = prepare(args, work)
            (run / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")
            with (run / "events.jsonl").open("w") as out, (run / "stderr.log").open("w") as err:
                result = subprocess.run(sandbox(work), stdin=subprocess.DEVNULL, stdout=out, stderr=err)
            if result.returncode == 0:
                status = 0
            elif result.returncode == 41:
                status = 1
            else:
                print(f"Sandbox or fixture setup failed ({result.returncode})", file=sys.stderr)
    except (OSError, ValueError, KeyError, tarfile.TarError, subprocess.SubprocessError) as error:
        print(f"Fixture setup failed: {error}", file=sys.stderr)
        (run / "setup-error.log").write_text(f"{error}\n")
    finally:
        (run / "status").write_text(f"{status}\n")
        with (run / "trace.sha256").open("w") as sums:
            for path in sorted(run.iterdir()):
                if path.name != "trace.sha256" and path.is_file():
                    with path.open("rb") as stream:
                        sums.write(f"{file_digest(stream)}  {path.name}\n")
    return status


if __name__ == "__main__":
    sys.exit(main())
