// Геометрия значков Lucide (ISC) одной строкой `d` для локального реестра `src/lib/ui/icons.ts`.
// Ничего не рисуется от руки: фигуры набора (path, circle, ellipse, rect, line, polyline, polygon)
// механически переводятся в команды пути; любой другой элемент останавливает перевод.
//
// Источник истины — `scripts/lucide-icons.json` (имя в реестре → имя значка Lucide) и
// распакованные исходники `scripts/lucide/<имя>.svg`. Версия закреплена.
//
//   node scripts/lucide-icon.mjs --from <каталог lucide-static>  разложить исходники по `scripts/lucide/`
//                                                               и собрать `src/lib/ui/icons.ts`
//   node scripts/lucide-icon.mjs --write                         собрать `icons.ts` из `scripts/lucide/`
//   node scripts/lucide-icon.mjs --check                         сверить `icons.ts` с `scripts/lucide/`
//   node scripts/lucide-icon.mjs <каталог> <значок>…             напечатать строки реестра (старый режим)
//
// Сеть не нужна: `--check` читает только файлы репозитория. Лицензия набора (ISC) записана
// в docs/licenses/THIRD_PARTY.md, её ведёт scripts/gen-licenses.sh.
import { mkdirSync, readFileSync, readdirSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const LUCIDE_VERSION = '1.77.0';

const HERE = dirname(fileURLToPath(import.meta.url));
const REGISTRY = join(HERE, '..', 'src', 'lib', 'ui', 'icons.ts');
const MAPPING = join(HERE, 'lucide-icons.json');
const VENDORED = join(HERE, 'lucide');
const LICENSE = `<!-- @license lucide-static v${LUCIDE_VERSION} - ISC -->`;

const NUMBER = '-?(?:\\d+\\.?\\d*|\\.\\d+)';
const n = (value) => String(Number(Number(value).toFixed(3)));

/** Первая команда подпути в склейке обязана быть абсолютной: относительная `m` считалась бы от конца прошлого подпути. */
function absoluteStart(d) {
  const trimmed = d.trim();
  if (!trimmed.startsWith('m')) return trimmed;
  const head = new RegExp(`^m\\s*(${NUMBER})[\\s,]*(${NUMBER})`).exec(trimmed);
  if (!head) throw new Error(`не разобрать начало пути: ${trimmed}`);
  const rest = trimmed.slice(head[0].length);
  // Пары после `m` — неявные относительные линии.
  const implicit = /^[\s,]*[-.\d]/.test(rest);
  return `M${head[1]} ${head[2]}${implicit ? 'l' : ''}${rest.replace(/^[\s,]+/, '')}`;
}

const attrs = (tag) => Object.fromEntries([...tag.matchAll(/([\w-]+)="([^"]*)"/g)].map((m) => [m[1], m[2]]));

function shape(name, a) {
  switch (name) {
    case 'path':
      return absoluteStart(a.d);
    case 'circle': {
      const [cx, cy, r] = [a.cx, a.cy, a.r].map(Number);
      return `M${n(cx - r)} ${n(cy)}a${n(r)} ${n(r)} 0 1 0 ${n(2 * r)} 0a${n(r)} ${n(r)} 0 1 0 ${n(-2 * r)} 0`;
    }
    case 'ellipse': {
      const [cx, cy, rx, ry] = [a.cx, a.cy, a.rx, a.ry].map(Number);
      return `M${n(cx - rx)} ${n(cy)}a${n(rx)} ${n(ry)} 0 1 0 ${n(2 * rx)} 0a${n(rx)} ${n(ry)} 0 1 0 ${n(-2 * rx)} 0`;
    }
    case 'rect': {
      const [x, y, w, h] = [a.x ?? 0, a.y ?? 0, a.width, a.height].map(Number);
      const rx = Math.min(Number(a.rx ?? a.ry ?? 0), w / 2);
      const ry = Math.min(Number(a.ry ?? a.rx ?? 0), h / 2);
      if (!rx && !ry) return `M${n(x)} ${n(y)}h${n(w)}v${n(h)}h${n(-w)}Z`;
      const arc = (dx, dy) => `a${n(rx)} ${n(ry)} 0 0 1 ${n(dx)} ${n(dy)}`;
      return `M${n(x + rx)} ${n(y)}h${n(w - 2 * rx)}${arc(rx, ry)}v${n(h - 2 * ry)}${arc(-rx, ry)}h${n(2 * rx - w)}${arc(-rx, -ry)}v${n(2 * ry - h)}${arc(rx, -ry)}Z`;
    }
    case 'line':
      return `M${n(a.x1)} ${n(a.y1)}L${n(a.x2)} ${n(a.y2)}`;
    case 'polyline':
    case 'polygon': {
      const points = a.points.trim().split(/[\s,]+/).map(Number);
      const pairs = [];
      for (let i = 0; i < points.length; i += 2) pairs.push(`${n(points[i])} ${n(points[i + 1])}`);
      return `M${pairs.join('L')}${name === 'polygon' ? 'Z' : ''}`;
    }
    default:
      throw new Error(`неизвестная фигура: ${name}`);
  }
}

/** Все фигуры значка одной строкой пути. */
export function lucidePath(svg) {
  const body = svg.replace(/<!--[\s\S]*?-->/g, '').replace(/<svg[\s\S]*?>/, '').replace(/<\/svg>/, '');
  return [...body.matchAll(/<([a-zA-Z][\w-]*)\b([^>]*?)\/?>/g)].map((m) => shape(m[1], attrs(m[2]))).join('');
}

/** `wifi-off` → ключ реестра `wifiOff`. */
export function registryKey(name) {
  return name.replace(/-([a-z0-9])/g, (_, c) => c.toUpperCase());
}

/** Строка для `icons.ts`. */
export function registryLine(name, svg) {
  return `${registryKey(name)}: '${lucidePath(svg)}',`;
}

/** Проверка, что исходник действительно из закреплённой версии набора. */
function assertLicense(svg, name) {
  if (!svg.startsWith(LICENSE)) throw new Error(`scripts/lucide/${name}.svg: нет отметки «${LICENSE}»`);
}

function mapping() {
  return JSON.parse(readFileSync(MAPPING, 'utf8'));
}

function vendoredPath(name) {
  return join(VENDORED, `${name}.svg`);
}

/** Готовый текст `icons.ts` из сопоставления и исходников в `scripts/lucide/`. */
export function renderRegistry(map = mapping()) {
  const lines = Object.entries(map).map(([key, name]) => {
    const svg = readFileSync(vendoredPath(name), 'utf8');
    assertLicense(svg, name);
    return `  ${key}: '${lucidePath(svg)}',`;
  });
  return [
    `// Геометрия всех значков — из Lucide ${LUCIDE_VERSION} (ISC).`,
    '// Файл собирает `scripts/lucide-icon.mjs` из `scripts/lucide-icons.json` и `scripts/lucide/<имя>.svg`;',
    '// руками не правится.',
    'export const icons = {',
    ...lines,
    '} as const;',
    'export type IconName = keyof typeof icons;',
    ''
  ].join('\n');
}

/** Сверка реестра: каждый ключ обязан быть в сопоставлении, каждый путь — точным выводом генератора. */
function check() {
  const expected = renderRegistry();
  const actual = readFileSync(REGISTRY, 'utf8');
  if (actual === expected) {
    process.stdout.write(`icons.ts совпадает с Lucide ${LUCIDE_VERSION}: ${Object.keys(mapping()).length} значков\n`);
    return;
  }
  const map = mapping();
  const parse = (text) => new Map([...text.matchAll(/\b([A-Za-z0-9]+): '([^']*)'/g)].map((m) => [m[1], m[2]]));
  const want = parse(expected);
  const have = parse(actual);
  const problems = [];
  for (const [key, name] of Object.entries(map)) {
    if (!have.has(key)) problems.push(`${key}: нет в icons.ts (ожидается \`${name}\`)`);
    else if (have.get(key) !== want.get(key)) problems.push(`${key}: путь отличается от scripts/lucide/${name}.svg`);
  }
  for (const key of have.keys()) if (!(key in map)) problems.push(`${key}: нет в scripts/lucide-icons.json`);
  if (problems.length === 0) problems.push('отличается шапка или порядок строк');
  process.stderr.write(
    `ПРОВАЛ: icons.ts не совпадает с геометрией Lucide ${LUCIDE_VERSION}\n` +
      problems.map((line) => `  ${line}`).join('\n') +
      '\nпересобрать: node scripts/lucide-icon.mjs --write\n'
  );
  process.exitCode = 1;
}

function writeRegistry() {
  writeFileSync(REGISTRY, renderRegistry());
  process.stdout.write(`icons.ts собран из ${Object.keys(mapping()).length} значков Lucide ${LUCIDE_VERSION}\n`);
}

/** Разложить исходники из распакованного `lucide-static@LUCIDE_VERSION` и пересобрать реестр. */
function vendor(packageDir) {
  const version = JSON.parse(readFileSync(join(packageDir, 'package.json'), 'utf8')).version;
  if (version !== LUCIDE_VERSION) throw new Error(`нужен lucide-static ${LUCIDE_VERSION}, в каталоге ${version}`);
  const map = mapping();
  mkdirSync(VENDORED, { recursive: true });
  const wanted = new Set(Object.values(map));
  for (const name of wanted) {
    const svg = readFileSync(join(packageDir, 'icons', `${name}.svg`), 'utf8');
    assertLicense(svg, name);
    writeFileSync(vendoredPath(name), svg);
  }
  for (const file of readdirSync(VENDORED)) {
    if (file.endsWith('.svg') && !wanted.has(file.slice(0, -4))) unlinkSync(join(VENDORED, file));
  }
  writeRegistry();
}

function main(args) {
  if (args[0] === '--check') return check();
  if (args[0] === '--write') return writeRegistry();
  if (args[0] === '--from') {
    if (!args[1]) throw new Error('использование: node scripts/lucide-icon.mjs --from <каталог lucide-static>');
    return vendor(args[1]);
  }
  const [dir, ...names] = args;
  if (!dir || names.length === 0) {
    throw new Error(
      'использование: node scripts/lucide-icon.mjs --from <каталог> | --write | --check | <каталог> <значок>…'
    );
  }
  const version = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8')).version;
  if (version !== LUCIDE_VERSION) throw new Error(`нужен lucide-static ${LUCIDE_VERSION}, в каталоге ${version}`);
  for (const name of names) process.stdout.write(`${registryLine(name, readFileSync(join(dir, 'icons', `${name}.svg`), 'utf8'))}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) main(process.argv.slice(2));
