"""Полная проверка версий из обоих lock-файлов по базе OSV."""

from datetime import date, datetime, timezone
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib


URL = "https://api.osv.dev/v1/querybatch"
BATCH = 500
KEY = ("ecosystem", "name", "version", "id")


def inventory(root):
    cargo = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    web = json.loads((root / "web/package-lock.json").read_text(encoding="utf-8"))
    if cargo["version"] != 4 or web["lockfileVersion"] != 3:
        raise ValueError("unsupported lockfile version")

    # Не отправляем в OSV сведения о локальных пакетах, пути, URL или сами файлы.
    rust = set()
    for package in cargo["package"]:
        if "source" not in package:
            continue
        if package["source"] != "registry+https://github.com/rust-lang/crates.io-index":
            raise ValueError("unsupported Cargo.lock registry")
        rust.add(("crates.io", package["name"], package["version"]))
    npm = set()
    for path, package in web["packages"].items():
        if not path:
            continue
        if not package["resolved"].startswith("https://registry.npmjs.org/"):
            raise ValueError("unsupported web/package-lock.json registry")
        name = path.rsplit("node_modules/", 1)[-1]
        npm.add(("npm", package.get("name", name), package["version"]))
    if not rust or not npm:
        raise ValueError("empty Cargo.lock or web/package-lock.json inventory")
    for _, name, version in rust | npm:
        if not re.fullmatch(r"(@[\w.-]+/)?[\w.-]+", name) or not re.fullmatch(r"[\w.+-]+", version):
            raise ValueError("invalid registry package or version")
    return sorted(rust | npm)


def query(queries):
    # curl поддерживает тот же прокси, что и остальные шаги на раннере.
    response = subprocess.run(
        ["curl", "-q", "--fail", "--silent", "--show-error", "--max-time", "60",
         "--header", "Content-Type: application/json", "--data-binary", "@-", URL],
        input=json.dumps({"queries": queries}).encode(), stdout=subprocess.PIPE, check=True,
    )
    return json.loads(response.stdout)


def scan(packages, request):
    for start in range(0, len(packages), BATCH):
        batch = packages[start:start + BATCH]
        queries = [{"package": {"ecosystem": eco, "name": name}, "version": version}
                   for eco, name, version in batch]
        response = request(queries)
        results = response["results"]
        if set(response) != {"results"} or not isinstance(results, list) or len(results) != len(batch):
            raise ValueError("incomplete OSV batch")
        for package, result in zip(batch, results):
            # Пустой объект означает отсутствие совпадений. Частичный ответ
            # с next_page_token не доказывает, что учтены все предупреждения.
            if not isinstance(result, dict) or result.keys() - {"vulns"}:
                raise ValueError(f"invalid or paginated OSV response for {package}")
            hits = result.get("vulns", [])
            if not isinstance(hits, list):
                raise ValueError(f"invalid OSV list for {package}")
            for hit in hits:
                if not re.fullmatch(r"[A-Za-z0-9._-]+", hit["id"]):
                    raise ValueError("invalid OSV advisory ID")
                datetime.fromisoformat(hit["modified"])
                yield (*package, hit["id"])


def exceptions(root, today):
    rules = json.loads((root / "scripts/gate/exceptions.json").read_text(encoding="utf-8"))
    if not isinstance(rules, list):
        raise ValueError("exceptions.json must be an array")
    accepted = {}
    for rule in rules:
        key = tuple(rule[field] for field in KEY)
        start = date.fromisoformat(rule["accepted"])
        end = date.fromisoformat(rule["review"])
        if (key in accepted or not all(isinstance(part, str) and part.strip() for part in key)
                or not rule["reason"].strip() or not 0 < (end - start).days <= 30):
            raise ValueError(f"invalid or duplicate exception for {key}")
        if not start <= today < end:
            print(f"OSV: exception outside {start}..{end} for {key}", file=sys.stderr)
            accepted[key] = None
        else:
            accepted[key] = rule
    return accepted


def main(root, today, request):
    try:
        packages = inventory(root)
        rules = exceptions(root, today)
        findings = set(scan(packages, request))
    except (OSError, ValueError, TypeError, KeyError, AttributeError, subprocess.CalledProcessError) as err:
        print(f"OSV: {err}. Check both lockfiles, scripts/gate/exceptions.json and access to {URL}.",
              file=sys.stderr)
        return 2

    print(f"OSV: {len(packages)} package versions, {len(findings)} advisories")
    failed = False
    for key in sorted(findings | rules.keys()):
        rule = rules.get(key)
        info = " ".join(key)
        if key not in findings:
            print(f"OSV: remove stale exception: {info}")
            failed = True
        elif rule is None:
            print(f"OSV: update or review {info} https://osv.dev/vulnerability/{key[-1]}")
            failed = True
        else:
            print(f"OSV: accepted until {rule['review']} {info}: {rule['reason']}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(Path(__file__).resolve().parents[2], datetime.now(timezone.utc).date(), query))
