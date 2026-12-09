// @vitest-environment node
// Команду копируют в терминал как есть, поэтому она проверяется прогоном в bash: сеть и
// docker заменены заглушками в PATH.
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { execFileSync, spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { composeUpdateCommand } from '#lib/updates/compose.js';

const FILES = ['compose.yaml', 'compose.grpc.yaml', 'compose.sandbox.yaml', 'compose.updater.yaml'];

describe('settings/compose update command', () => {
  let root: string;
  let project: string;
  let release: string;
  let bin: string;

  const read = (path: string) => readFileSync(path, 'utf8');

  function stub(name: string, script: string): void {
    writeFileSync(join(bin, name), `#!/bin/sh\n${script}\n`);
    chmodSync(join(bin, name), 0o755);
  }

  /** `SHA256SUMS` выпуска с записями только о `listed`. */
  function sums(listed: string[]): void {
    writeFileSync(join(release, 'SHA256SUMS'), execFileSync('sha256sum', listed, { cwd: release }));
  }

  function run() {
    return spawnSync('bash', ['-c', composeUpdateCommand('1.2.2', '1.3.0')], {
      cwd: project,
      env: { PATH: `${bin}:${process.env.PATH}`, RELEASE_SRC: release, DOCKER_LOG: join(root, 'docker.log') },
      encoding: 'utf8'
    });
  }

  const docker = () => (existsSync(join(root, 'docker.log')) ? read(join(root, 'docker.log')) : '');
  const installed = () => FILES.map((name) => read(join(project, name)));

  beforeEach(() => {
    root = mkdtempSync(join(tmpdir(), 'compose-update-'));
    [project, release, bin] = ['project', 'release', 'bin'].map((name) => join(root, name)) as [string, string, string];
    for (const dir of [project, release, bin]) mkdirSync(dir);
    for (const name of FILES) {
      writeFileSync(join(project, name), `old ${name}\n`);
      writeFileSync(join(release, name), `new ${name}\n`);
    }
    sums(FILES);
    stub('curl', 'cp "$RELEASE_SRC"/* .');
    stub('docker', 'echo "$*" >>"$DOCKER_LOG"');
  });

  afterEach(() => rmSync(root, { recursive: true, force: true }));

  it('saves the previous files, stops the stack, installs the release and recreates it', () => {
    const result = run();
    expect(result.status, result.stderr).toBe(0);
    expect(installed()).toEqual(FILES.map((name) => `new ${name}\n`));
    for (const name of FILES) expect(read(join(project, `${name}.1.2.2.prev`))).toBe(`old ${name}\n`);
    // Старый хаб не должен работать, пока новый init снимает дамп и мигрирует базу.
    expect(docker()).toBe('compose pull\ncompose stop hub worker\ncompose up -d\n');
  });

  it('stops at the first backup that fails, and the retry still saves the old file', () => {
    // Первым по порядку идёт compose.grpc.yaml; копия обрывается, остальные удались бы.
    stub('cp', 'case "$2" in compose.grpc.yaml.*) printf half >"$2"; exit 1 ;; esac\nexec /bin/cp "$@"');
    expect(run().status).not.toBe(0);
    expect(installed()).toEqual(FILES.map((name) => `old ${name}\n`));
    expect(docker()).toBe('');

    rmSync(join(bin, 'cp'));
    expect(run().status).toBe(0);
    expect(read(join(project, 'compose.grpc.yaml.1.2.2.prev'))).toBe('old compose.grpc.yaml\n');
  });

  it('refuses a release whose checksum list misses a required file', () => {
    sums(['compose.yaml', 'compose.grpc.yaml']);
    expect(run().status).not.toBe(0);
    expect(installed()).toEqual(FILES.map((name) => `old ${name}\n`));
    expect(docker()).toBe('');
  });

  it('refuses a file that does not match its checksum', () => {
    writeFileSync(join(release, 'compose.sandbox.yaml'), 'tampered\n');
    expect(run().status).not.toBe(0);
    expect(installed()).toEqual(FILES.map((name) => `old ${name}\n`));
    expect(docker()).toBe('');
  });

  it('installs only the required files from a reused release directory', () => {
    mkdirSync(join(project, 'release-1.3.0'));
    writeFileSync(join(project, 'release-1.3.0', 'compose.override.yaml'), 'stale\n');
    expect(run().status).toBe(0);
    expect(existsSync(join(project, 'compose.override.yaml'))).toBe(false);
  });
});
