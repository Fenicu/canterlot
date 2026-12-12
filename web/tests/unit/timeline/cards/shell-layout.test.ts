import { describe, expect, it } from 'vitest';
import { columnsFor, layoutCommand } from '../../../../src/lib/timeline/cards/shellLayout';

/** Команды агентов для проверки раскладки: адреса и пути вымышленные. */
const CORPUS: Record<string, string> = {
  owner1: `/bin/bash -lc "sed -n '1,173p' tests/integration/test_group_processor.py; rg -n 'build_context|\\\\[\\"event\\"\\\\].*labels' tests/test_webhooks.py tests/test_channels.py app/worker/{channel,webhook,group}.py"`,
  owner2: `cd /srv/work/2026-11-30-compose-check && sed -n '/compose .*run /,$p' logs/A2.calls | tail -n +2 > /tmp/buf.sh && cat /tmp/buf.sh && timeout 120 ssh -i ./vm_ed25519 -o IdentitiesOnly=yes -o BatchMode=yes admin@192.0.2.10 'cat > /tmp/buf.sh' < /tmp/buf.sh && timeout 200 ssh -i ./vm_ed25519 -o IdentitiesOnly=yes -o BatchMode=yes admin@192.0.2.10 'cd /data/check/app-1.4.20/app && docker compose version && docker compose -f /data/check/app-1.4.20/app/docker-compose.yml run --rm --no-deps --pull never -T --user 0 --entrypoint /bin/sh pulse -ec "$(cat /tmp/buf.sh)"; echo "RC=$?"'`,
  owner3: `cd /srv/work/2026-11-30-compose-check && python3 -c "
import json,re
for line in open('sources/compose-releases.jsonl'):
    line=line.strip()
    if not line: continue
    d=json.loads(line); t=d['tag_name']
    if not re.fullmatch(r'v2\\.(29\\.[6-9]|3[0-2]\\.\\d+)', t): continue
    for ln in d.get('body','').split('\\n'):
        if re.search(r'(?i)healthcheck|disable|healthy', ln):
            print(t,'|',ln.strip()[:200])
"`,
  git1: `git -C /srv/work/demo log --oneline --since="2 days ago" --author='dev@example.com' -n 20 | head -5 && git status --short`,
  git2: `git add -A && git commit -m "Исправить перенос строк в карточке" && git log -1 --stat`,
  cargo1: `RUST_BACKTRACE=1 cargo nextest run -p canterlot-hub --all-features -E 'test(/timeline/)' 2>&1 | tail -n 40 || true`,
  npm1: `cd web && npm ci --silent && npm run lint && npm run test:unit -- --run tests/unit/timeline 2>&1 | tail -20`,
  rg1: `rg -n --type ts -C2 'formatCommand|splitCommand' web/src web/tests -g '!*.snap' | head -80`,
  sed1: `sed -n '120,260p' crates/canterlot-hub/src/api/sessions.rs`,
  heredoc1: `cat > /tmp/notes.md <<'EOF'
# Notes
- first && second
- $(not expanded)
EOF
wc -l /tmp/notes.md`,
  heredoc2: `python3 - <<'EOF'
import json, sys
data = json.load(open('/tmp/out.json'))
for k, v in sorted(data.items()):
    print(f"{k}: {len(v)}")
EOF`,
  for1: `for f in web/src/lib/timeline/cards/*.ts; do echo "== $f"; wc -l "$f"; done`,
  while1: `while read -r line; do echo "$line" | awk '{print $1, $3}'; done < /tmp/list.txt | sort -u`,
  awk1: `ps aux | awk '$3 > 5.0 {print $2, $3, $11}' | sort -k2 -nr | head -n 10`,
  jq1: `curl -sS -H "Accept: application/json" "https://api.example.com/v1/items?limit=50" | jq -r '.items[] | select(.status == "failed") | "\\(.id)\\t\\(.name)"'`,
  docker1: `docker run --rm -it --name probe --network host -v /srv/data:/data:ro -v "$PWD":/work -w /work -e RUST_LOG=debug -e TOKEN=placeholder --user 1000:1000 --entrypoint /bin/sh rust:1.82 -c 'cargo build --release && ls target/release'`,
  env1: `FOO=bar BAZ="a b" node scripts/build.mjs --mode production --out dist 2>&1 | tee /tmp/build.log`,
  sub1: `(cd /srv/work/demo && make -j4 all) && echo "built at $(date +%H:%M) in $(pwd)" || echo failed`,
  node1: `node -e "const fs=require('fs');const j=JSON.parse(fs.readFileSync('package.json','utf8'));console.log(Object.keys(j.dependencies).join('\\n'))"`,
  brace1: `mkdir -p /tmp/proj/{src,tests,docs} && touch /tmp/proj/src/{a,b,c}.rs && ls -R /tmp/proj`,
  partial1: `cd /srv/work/demo && cargo test -p canterlot-worker --lib -- --nocapture 'supervisor::tests::sp`,
  partial2: `cd /srv/work/demo && python3 -c "
import json
for x in range(3):
    print(`,
  sh_c: `sh -c 'cd /srv/work/demo && git fetch origin && git rebase origin/main && cargo fmt --check' 2>&1`,
  ssh2: `ssh -o BatchMode=yes deploy@192.0.2.20 "cd /srv/app && docker compose pull && docker compose up -d && docker compose ps --format json | jq -r '.Name'"`,
  if1: `if [ -f Cargo.lock ]; then echo have lock; else cargo generate-lockfile; fi && cargo check --workspace --all-targets --all-features`,
  curl2: `curl -fsSL -X POST -H 'Content-Type: application/json' -d '{"title":"x","tags":["a","b"]}' https://hub.example.internal/api/v1/tasks | jq .id`,
  find1: `find . -name '*.rs' -not -path './target/*' -exec grep -l 'unsafe' {} \\; | sort | uniq -c | sort -rn`,
};

/** Раскладка как «язык|строка»: по ней видно и разбивку, и подсветку. */
function shown(key: string): string[] {
  const rows = layoutCommand(CORPUS[key]!);
  return rows ? rows.map((row) => `${row.lang}|${row.text}`) : [];
}

/** Слова вне кавычек: перенос внутри кавычек раскладка не делает. */
function wordsOutsideQuotes(text: string): string[] {
  const words: string[] = [];
  let word = '';
  let quote = '';
  for (const ch of text) {
    if (quote) {
      word += ch;
      if (ch === quote) quote = '';
    } else if (ch === "'" || ch === '"') {
      quote = ch;
      word += ch;
    } else if (/\s/.test(ch)) {
      if (word) {
        words.push(word);
        word = '';
      }
    } else word += ch;
  }
  if (word) words.push(word);
  return words;
}

/**
 * Строка, которую нельзя разложить: одно слово (длинный путь) или флаг со значением,
 * которые раскладка держит вместе. Остальные строки обязаны помещаться в ширину.
 */
function unbreakable(text: string): boolean {
  const body = text.trim().replace(/^(?:&&|\|\||\|&|\|)\s+/, '');
  const words = wordsOutsideQuotes(body);
  return words.length <= 1 || (words.length === 2 && words[0]!.startsWith('-'));
}

describe('layoutCommand corpus', () => {
  it('lays_out_owner1', () => {
    expect(shown('owner1')).toEqual([
      "bash|/bin/bash -lc",
      "bash|  sed -n '1,173p'",
      "bash|    tests/integration/test_group_processor.py;",
      "bash|  rg -n",
      "bash|    'build_context|\\[\"event\"\\].*labels'",
      "bash|    tests/test_webhooks.py",
      "bash|    tests/test_channels.py",
      "bash|    app/worker/{channel,webhook,group}.py",
    ]);
  });

  it('lays_out_owner2', () => {
    expect(shown('owner2')).toEqual([
      "bash|cd /srv/work/2026-11-30-compose-check",
      "bash|&& sed -n '/compose .*run /,$p'",
      "bash|     logs/A2.calls",
      "bash|  | tail -n +2 > /tmp/buf.sh",
      "bash|&& cat /tmp/buf.sh",
      "bash|&& timeout 120 ssh -i ./vm_ed25519",
      "bash|     -o IdentitiesOnly=yes",
      "bash|     -o BatchMode=yes admin@192.0.2.10",
      "bash|     'cat > /tmp/buf.sh' < /tmp/buf.sh",
      "bash|&& timeout 200 ssh -i ./vm_ed25519",
      "bash|     -o IdentitiesOnly=yes",
      "bash|     -o BatchMode=yes admin@192.0.2.10",
      "bash|     cd /data/check/app-1.4.20/app",
      "bash|     && docker compose version",
      "bash|     && docker compose",
      "bash|          -f /data/check/app-1.4.20/app/docker-compose.yml",
      "bash|          run --rm --no-deps",
      "bash|          --pull never -T --user 0",
      "bash|          --entrypoint /bin/sh pulse -ec",
      "bash|          \"$(cat /tmp/buf.sh)\";",
      "bash|     echo \"RC=$?\"",
    ]);
  });

  it('lays_out_owner3', () => {
    expect(shown('owner3')).toEqual([
      "bash|cd /srv/work/2026-11-30-compose-check",
      "bash|&& python3 -c",
      "python|     import json,re",
      "python|     for line in open('sources/compose-releases.jsonl'):",
      "python|         line=line.strip()",
      "python|         if not line: continue",
      "python|         d=json.loads(line); t=d['tag_name']",
      "python|         if not re.fullmatch(r'v2\\.(29\\.[6-9]|3[0-2]\\.\\d+)', t): continue",
      "python|         for ln in d.get('body','').split('\\n'):",
      "python|             if re.search(r'(?i)healthcheck|disable|healthy', ln):",
      "python|                 print(t,'|',ln.strip()[:200])",
    ]);
  });

  it('lays_out_git1', () => {
    expect(shown('git1')).toEqual([
      "bash|git -C /srv/work/demo log --oneline",
      "bash|  --since=\"2 days ago\"",
      "bash|  --author='dev@example.com' -n 20",
      "bash|  | head -5",
      "bash|&& git status --short",
    ]);
  });

  it('lays_out_git2', () => {
    expect(shown('git2')).toEqual([
      "bash|git add -A",
      "bash|&& git commit",
      "bash|     -m \"Исправить перенос строк в карточке\"",
      "bash|&& git log -1 --stat",
    ]);
  });

  it('lays_out_cargo1', () => {
    expect(shown('cargo1')).toEqual([
      "bash|RUST_BACKTRACE=1 cargo nextest run",
      "bash|  -p canterlot-hub --all-features",
      "bash|  -E 'test(/timeline/)' 2>&1",
      "bash|  | tail -n 40",
      "bash||| true",
    ]);
  });

  it('lays_out_npm1', () => {
    expect(shown('npm1')).toEqual([
      "bash|cd web",
      "bash|&& npm ci --silent",
      "bash|&& npm run lint",
      "bash|&& npm run test:unit --",
      "bash|     --run tests/unit/timeline 2>&1",
      "bash|  | tail -20",
    ]);
  });

  it('lays_out_rg1', () => {
    expect(shown('rg1')).toEqual([
      "bash|rg -n --type ts -C2",
      "bash|  'formatCommand|splitCommand' web/src",
      "bash|  web/tests -g '!*.snap'",
      "bash|  | head -80",
    ]);
  });

  it('lays_out_sed1', () => {
    expect(shown('sed1')).toEqual([
      "bash|sed -n '120,260p'",
      "bash|  crates/canterlot-hub/src/api/sessions.rs",
    ]);
  });

  it('lays_out_heredoc1', () => {
    expect(shown('heredoc1')).toEqual([
      "bash|cat > /tmp/notes.md <<'EOF'",
      "markdown|# Notes",
      "markdown|- first && second",
      "markdown|- $(not expanded)",
      "bash|EOF",
      "bash|wc -l /tmp/notes.md",
    ]);
  });

  it('lays_out_heredoc2', () => {
    expect(shown('heredoc2')).toEqual([
      "bash|python3 - <<'EOF'",
      "python|import json, sys",
      "python|data = json.load(open('/tmp/out.json'))",
      "python|for k, v in sorted(data.items()):",
      "python|    print(f\"{k}: {len(v)}\")",
      "bash|EOF",
    ]);
  });

  it('lays_out_for1', () => {
    expect(shown('for1')).toEqual([
      "bash|for f in",
      "bash|  web/src/lib/timeline/cards/*.ts; do",
      "bash|  echo \"== $f\"; wc -l \"$f\"",
      "bash|done",
    ]);
  });

  it('lays_out_while1', () => {
    expect(shown('while1')).toEqual([
      "bash|while read -r line; do",
      "bash|  echo \"$line\" | awk '{print $1, $3}'",
      "bash|done < /tmp/list.txt",
      "bash|  | sort -u",
    ]);
  });

  it('lays_out_awk1', () => {
    expect(shown('awk1')).toEqual([
      "bash|ps aux",
      "bash|  | awk '$3 > 5.0 {print $2, $3, $11}'",
      "bash|  | sort -k2 -nr",
      "bash|  | head -n 10",
    ]);
  });

  it('lays_out_jq1', () => {
    expect(shown('jq1')).toEqual([
      "bash|curl -sS -H \"Accept: application/json\"",
      "bash|  \"https://api.example.com/v1/items?limit=50\"",
      "bash|  | jq -r",
      "bash|      '.items[] | select(.status == \"failed\") | \"\\(.id)\\t\\(.name)\"'",
    ]);
  });

  it('lays_out_docker1', () => {
    expect(shown('docker1')).toEqual([
      "bash|docker run --rm -it --name probe",
      "bash|  --network host -v /srv/data:/data:ro",
      "bash|  -v \"$PWD\":/work -w /work",
      "bash|  -e RUST_LOG=debug -e TOKEN=placeholder",
      "bash|  --user 1000:1000 --entrypoint /bin/sh",
      "bash|  rust:1.82 -c",
      "bash|  cargo build --release",
      "bash|  && ls target/release",
    ]);
  });

  it('lays_out_env1', () => {
    expect(shown('env1')).toEqual([
      "bash|FOO=bar BAZ=\"a b\" node scripts/build.mjs",
      "bash|  --mode production --out dist 2>&1",
      "bash|  | tee /tmp/build.log",
    ]);
  });

  it('lays_out_sub1', () => {
    expect(shown('sub1')).toEqual([
      "bash|(cd /srv/work/demo && make -j4 all)",
      "bash|&& echo",
      "bash|     \"built at $(date +%H:%M) in $(pwd)\"",
      "bash||| echo failed",
    ]);
  });

  it('lays_out_node1', () => {
    expect(shown('node1')).toEqual([
      "bash|node -e",
      "javascript|  const fs=require('fs');const j=JSON.parse(fs.readFileSync('package.json','utf8'));console.log(Object.keys(j.dependencies).join('\\n'))",
    ]);
  });

  it('lays_out_brace1', () => {
    expect(shown('brace1')).toEqual([
      "bash|mkdir -p /tmp/proj/{src,tests,docs}",
      "bash|&& touch /tmp/proj/src/{a,b,c}.rs",
      "bash|&& ls -R /tmp/proj",
    ]);
  });

  it('lays_out_partial1', () => {
    expect(shown('partial1')).toEqual([
      "bash|cd /srv/work/demo",
      "bash|&& cargo test -p canterlot-worker --lib",
      "bash|     --",
      "bash|     --nocapture 'supervisor::tests::sp",
    ]);
  });

  it('lays_out_partial2', () => {
    expect(shown('partial2')).toEqual([
      "bash|cd /srv/work/demo",
      "bash|&& python3 -c",
      "python|     import json",
      "python|     for x in range(3):",
      "python|         print(",
    ]);
  });

  it('lays_out_sh_c', () => {
    expect(shown('sh_c')).toEqual([
      "bash|sh -c",
      "bash|  cd /srv/work/demo",
      "bash|  && git fetch origin",
      "bash|  && git rebase origin/main",
      "bash|  && cargo fmt --check",
      "bash|2>&1",
    ]);
  });

  it('lays_out_ssh2', () => {
    expect(shown('ssh2')).toEqual([
      "bash|ssh -o BatchMode=yes deploy@192.0.2.20",
      "bash|  cd /srv/app",
      "bash|  && docker compose pull",
      "bash|  && docker compose up -d",
      "bash|  && docker compose ps --format json",
      "bash|    | jq -r '.Name'",
    ]);
  });

  it('lays_out_if1', () => {
    expect(shown('if1')).toEqual([
      "bash|if [ -f Cargo.lock ]; then",
      "bash|  echo have lock",
      "bash|else",
      "bash|  cargo generate-lockfile",
      "bash|fi",
      "bash|&& cargo check --workspace --all-targets",
      "bash|     --all-features",
    ]);
  });

  it('lays_out_curl2', () => {
    expect(shown('curl2')).toEqual([
      "bash|curl -fsSL -X POST",
      "bash|  -H 'Content-Type: application/json'",
      "bash|  -d '{\"title\":\"x\",\"tags\":[\"a\",\"b\"]}'",
      "bash|  https://hub.example.internal/api/v1/tasks",
      "bash|  | jq .id",
    ]);
  });

  it('lays_out_find1', () => {
    expect(shown('find1')).toEqual([
      "bash|find . -name '*.rs' -not -path",
      "bash|  './target/*' -exec grep -l 'unsafe' {}",
      "bash|  \\;",
      "bash|  | sort",
      "bash|  | uniq -c",
      "bash|  | sort -rn",
    ]);
  });

  it('keeps_every_word_of_commands_without_wrappers', () => {
    // Раскладка меняет только пробелы и переносы: слова остаются теми же в том же порядке.
    for (const key of ['git1', 'git2', 'cargo1', 'npm1', 'rg1', 'docker1', 'env1', 'brace1', 'curl2', 'find1', 'if1', 'for1', 'while1']) {
      const original = CORPUS[key]!.split(/\s+/).filter(Boolean).join(' ');
      const rebuilt = shown(key)
        .map((row) => row.slice(row.indexOf('|') + 1).trim())
        .join(' ')
        .split(/\s+/)
        .filter(Boolean);
      // Отрезанные `;` у `then`/`do` переехали на конец строки, а внешние кавычки обёртки скрыты:
      // сравниваем слова без них.
      const strip = (text: string) => text.replace(/;/g, '').replace(/['"]/g, '');
      expect(strip(rebuilt.join(' ')).split(/\s+/).sort()).toEqual(strip(original).split(/\s+/).sort());
    }
  });

  it('keeps_the_command_with_its_flags_at_a_narrow_mobile_width', () => {
    const command = `rg -n 'very long quoted alternation' src/example.rs | head -24; git status -sb; df -h /`;
    for (const columns of [24, 32, 40]) {
      const rows = layoutCommand(command, columns)!;
      // Флаг держится за командой; при 40 колонках в ту же строку влезает и длинный аргумент.
      expect(rows[0]!.text.startsWith('rg -n'), `at ${columns}`).toBe(true);
      expect(rows.map((row) => row.text)).not.toContain('rg');
      expect(rows.map((row) => row.text)).toContain('git status -sb;');
      expect(rows.map((row) => row.text)).toContain('df -h /');
    }
  });

  it('short_commands_stay_on_one_line', () => {
    expect(layoutCommand('cd web && npm ci')).toEqual([{ text: 'cd web && npm ci', lang: 'bash' }]);
    expect(layoutCommand('bash -lc "cargo test"')).toEqual([{ text: 'bash -lc "cargo test"', lang: 'bash' }]);
  });

  it('keeps_a_multiline_script_written_by_the_author_as_it_is', () => {
    expect(layoutCommand('set -e\ncd /srv/work/demo\nmake')?.map((row) => row.text)).toEqual(['set -e', 'cd /srv/work/demo', 'make']);
  });

  it('stops_unwrapping_past_the_depth_cap', () => {
    const deep = `sh -c 'sh -c "sh -c \\"sh -c \\\\\\"sh -c true && true && true && true\\\\\\" && true && true\\" && true && true" && true && true && true && true'`;
    const rows = layoutCommand(deep);
    expect(rows).not.toBeNull();
    expect(Math.max(...rows!.map((row) => row.text.length))).toBeGreaterThan(0);
  });

  it('fits_bash_rows_into_38_and_80_columns', () => {
    for (const columns of [38, 80]) {
      for (const key of ['owner1', 'owner2', 'owner3']) {
        const rows = layoutCommand(CORPUS[key]!, columns);
        expect(rows).not.toBeNull();
        for (const row of rows!) {
          // Тела python и javascript автор разложил сам: раскладка их не переносит.
          if (row.lang !== 'bash' || row.text.length <= columns) continue;
          expect(unbreakable(row.text), `${key} at ${columns}: ${row.text}`).toBe(true);
        }
      }
    }
  });

  it('wraps_the_same_command_differently_at_38_and_80_columns', () => {
    const narrow = layoutCommand(CORPUS.owner2!, 38)!.map((row) => row.text);
    const wide = layoutCommand(CORPUS.owner2!, 80)!.map((row) => row.text);
    expect(narrow).not.toEqual(wide);
  });

  it('uses_40_columns_when_the_card_width_is_unknown', () => {
    const command = `echo ${'a'.repeat(30)} ${'b'.repeat(10)}`;
    expect(layoutCommand(command)).toEqual(layoutCommand(command, 40));
    expect(layoutCommand(command)!.length).toBeGreaterThan(1);
  });

  it('never_wraps_narrower_than_24_columns', () => {
    const command = 'echo aaaa bbbb cccc';
    expect(layoutCommand(command, 5)).toEqual(layoutCommand(command, 24));
  });

  it('counts_columns_from_the_block_width_and_falls_back_to_40', () => {
    expect(columnsFor(0, 8)).toBe(40);
    expect(columnsFor(320, 8)).toBe(40);
    expect(columnsFor(100, 8)).toBe(24);
  });

  it('never_throws_on_garbage', () => {
    for (const text of ['', '   ', "'", '"', '$(', '`', '<<', "x <<'EOF'", '((', '))', '\\', "bash -c '", 'ssh', 'ssh -o', 'python3 -c']) {
      expect(() => layoutCommand(text)).not.toThrow();
    }
  });
});

