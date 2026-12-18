// Человекочитаемая разница для карточки предложения изменить настройку.
// Хаб присылает полные значения «до» и «после»; здесь из них собирается только то,
// что реально изменилось, и считается число неизменённых частей.
import { effortLabel, permissionLabel } from '#lib/format/labels.js';
import { OVERLAP_OPTIONS, cronHuman, fireTime } from '#lib/screens/settings/schedules.js';
import { rubles } from '#lib/format/money.js';
import { goChoiceText } from '#lib/routing/goText.js';

export type DiffMark = 'added' | 'removed' | 'changed' | 'context' | 'warning';

export interface DiffLine {
  mark: DiffMark;
  text: string;
}

export interface DiffResult {
  lines: DiffLine[];
  unchanged: number;
}

export type SettingKind =
  | 'routing'
  | 'whitelist'
  | 'preset'
  | 'provider_billing'
  | 'limit_display'
  | 'limit_thresholds'
  | 'owner_reserve'
  | 'hibernate'
  | 'prompt_suggestions'
  | 'agent_reminders'
  | 'claude_auto_memory'
  | 'dictation_terms'
  | 'snippet'
  | 'schedule'
  | 'cloud_budget'
  | 'cloud_block'
  | 'opencode_catalog'
  | 'unknown';

export interface SettingsChangeView extends DiffResult {
  setting: SettingKind;
  title: string;
  reason: string;
  baseRevision: number;
  /** Название пресета показываем отдельно от разницы текста. */
  presetName?: string;
}

export type OutcomeTone = 'done' | 'danger' | 'warning' | 'quiet';

export interface SettingsOutcome {
  word: string;
  tone: OutcomeTone;
}

export interface Policy {
  task_types?: Record<string, TaskType>;
  providers?: Record<string, Record<string, unknown>>;
  max_parallel?: Record<string, number>;
  unlimited_models?: string[];
  unknown_limits?: string;
}

interface TaskType {
  title?: string;
  candidates?: Record<string, unknown>[];
  preset?: string | null;
  isolated?: boolean | null;
  expected_minutes?: number | null;
}

export type WhitelistEntry = { harness?: string; model?: string };

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function list(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [];
}

function same(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function shown(value: unknown): string {
  if (value === null || value === undefined || value === '') return 'нет';
  if (Array.isArray(value)) return value.length ? value.map(shown).join(', ') : 'нет';
  return String(value);
}

function lowerEffort(value: unknown): string {
  const label = effortLabel(text(value));
  return label === 'Другое усилие' ? text(value) : label.toLocaleLowerCase('ru-RU');
}

function nudgeLabel(value: unknown): string {
  if (value === true) return 'включён';
  if (value && typeof value === 'object') {
    const item = record(value);
    if (item.enabled === false) return 'выключен';
    if (typeof item.max_nudges === 'number') return `до ${item.max_nudges}`;
    return 'включён';
  }
  return 'выключен';
}

function minutes(value: unknown): string {
  return typeof value === 'number' && Number.isFinite(value) ? `${value} мин` : 'нет';
}

function pairKey(value: unknown): string {
  const item = record(value);
  const harness = text(item.harness) || '?';
  const model = text(item.model) || '?';
  return `${harness}/${model}`;
}

function changed(label: string, before: unknown, after: unknown): DiffLine {
  return { mark: 'changed', text: `${label}: ${shown(before)} → ${shown(after)}` };
}

function canonical(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonical);
  if (value && typeof value === 'object') {
    return Object.fromEntries(
      Object.entries(value as Record<string, unknown>)
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([key, item]) => [key, canonical(item)])
    );
  }
  return value;
}

function exactSame(a: unknown, b: unknown): boolean {
  return JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));
}

function goSummary(item: unknown): string {
  const value = record(item).go_intent;
  if (value === undefined || value === null) return '';
  return `Подписка Go: ${goChoiceText(value, 'прежний путь')}`;
}

function candidateSummary(item: unknown): string {
  const go = goSummary(item);
  return go ? `${pairKey(item)} · ${go}` : pairKey(item);
}

function describeCandidate(item: unknown): string {
  const go = goSummary(item);
  return go ? `${pairKey(item)} (${go})` : pairKey(item);
}

function hasGoDetail(items: unknown[]): boolean {
  return items.some((item) => goSummary(item) !== '');
}

function prefixCandidate(lines: DiffLine[], prefix: string): DiffLine[] {
  return lines.map((line) => ({ ...line, text: `${prefix} · ${line.text}` }));
}

function candidateDiff(before: unknown, after: unknown): { lines: DiffLine[]; unchanged: number } {
  const a = record(before);
  const b = record(after);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const compare = (label: string, key: string, render: (value: unknown) => string = shown) => {
    if (same(a[key], b[key])) {
      if (a[key] !== undefined || b[key] !== undefined) unchanged += 1;
    } else {
      lines.push(changed(label, render(a[key]), render(b[key])));
    }
  };
  compare('Усилие', 'effort', lowerEffort);
  const goBefore = a.go_intent === undefined || a.go_intent === null ? null : a.go_intent;
  const goAfter = b.go_intent === undefined || b.go_intent === null ? null : b.go_intent;
  if (same(goBefore, goAfter)) {
    if (goBefore !== null || goAfter !== null) unchanged += 1;
  } else {
    lines.push({
      mark: 'changed',
      text: `Подписка Go: ${goChoiceText(goBefore, 'прежний путь')} → ${goChoiceText(goAfter, 'прежний путь')}`,
    });
  }
  compare('Автопинг', 'nudge', nudgeLabel);
  compare('Сторож', 'watchdog_minutes', minutes);
  compare('Уровни', 'levels');
  compare('Исключённые каталоги', 'exclude_workdirs');
  compare('Пресет', 'preset');
  return { lines, unchanged };
}

function orderLine(oldList: unknown[], newList: unknown[]): DiffLine {
  const keysAfter = newList.map(pairKey);
  if (!hasGoDetail([...oldList, ...newList])) {
    return { mark: 'changed', text: `Порядок кандидатов: ${keysAfter.join(' → ')}` };
  }
  return {
    mark: 'changed',
    text: `Порядок кандидатов: было ${oldList.map(describeCandidate).join(' → ')}; стало ${newList.map(describeCandidate).join(' → ')}`
  };
}

function sameStringMultiset(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  const left = [...a].sort();
  const right = [...b].sort();
  return left.every((item, index) => item === right[index]);
}

function taskDiff(before: TaskType, after: TaskType): DiffResult {
  const lines: DiffLine[] = [];
  let unchanged = 0;
  if (before.title !== after.title) lines.push(changed('Название', before.title, after.title));
  else unchanged += 1;
  if (!same(before.preset, after.preset)) lines.push(changed('Пресет задачи', before.preset, after.preset));
  if (!same(before.isolated, after.isolated)) lines.push(changed('Отдельная рабочая копия', before.isolated, after.isolated));
  if (!same(before.expected_minutes, after.expected_minutes)) {
    lines.push(changed('Ожидаемая длительность', minutes(before.expected_minutes), minutes(after.expected_minutes)));
  }

  const oldList = list(before.candidates);
  const newList = list(after.candidates);
  const keysBefore = oldList.map(pairKey);
  const keysAfter = newList.map(pairKey);

  const exactBefore = oldList.map((item) => JSON.stringify(canonical(item)));
  const exactAfter = newList.map((item) => JSON.stringify(canonical(item)));
  const pureReorder =
    oldList.length === newList.length &&
    oldList.length > 0 &&
    sameStringMultiset(exactBefore, exactAfter) &&
    !exactBefore.every((item, index) => item === exactAfter[index]);
  if (pureReorder) {
    lines.push(orderLine(oldList, newList));
    unchanged += oldList.length;
    return { lines, unchanged };
  }

  if (oldList.length === newList.length && keysBefore.every((key, index) => key === keysAfter[index])) {
    for (let index = 0; index < oldList.length; index += 1) {
      const oldItem = oldList[index];
      const newItem = newList[index];
      const diff = candidateDiff(oldItem, newItem);
      const prefixed =
        oldList.length > 1
          ? prefixCandidate(diff.lines, `Кандидат ${index + 1} ${pairKey(newItem)}`)
          : diff.lines;
      lines.push(...prefixed);
      unchanged += diff.unchanged;
    }
    return { lines, unchanged };
  }

  const pairOrder = [...new Set([...keysBefore, ...keysAfter])];
  const removed: { item: unknown; index: number }[] = [];
  const added: { item: unknown; index: number }[] = [];
  const changedCandidates: { oldItem: unknown; newItem: unknown; newIndex: number }[] = [];
  for (const key of pairOrder) {
    const oldEntries = oldList
      .map((item, index) => ({ item, index }))
      .filter((entry) => pairKey(entry.item) === key);
    const newEntries = newList
      .map((item, index) => ({ item, index }))
      .filter((entry) => pairKey(entry.item) === key);
    const oldUsed = new Set<number>();
    const newUsed = new Set<number>();
    for (let newPos = 0; newPos < newEntries.length; newPos += 1) {
      const newEntry = newEntries[newPos]!;
      const match = oldEntries.findIndex(
        (entry, oldPos) => !oldUsed.has(oldPos) && exactSame(entry.item, newEntry.item)
      );
      if (match >= 0) {
        oldUsed.add(match);
        newUsed.add(newPos);
        unchanged += candidateDiff(oldEntries[match]!.item, newEntry.item).unchanged;
      }
    }
    const oldRemain = oldEntries.filter((_, index) => !oldUsed.has(index));
    const newRemain = newEntries.filter((_, index) => !newUsed.has(index));
    const paired = Math.min(oldRemain.length, newRemain.length);
    for (let index = 0; index < paired; index += 1) {
      changedCandidates.push({
        oldItem: oldRemain[index]!.item,
        newItem: newRemain[index]!.item,
        newIndex: newRemain[index]!.index
      });
    }
    for (let index = paired; index < oldRemain.length; index += 1) removed.push(oldRemain[index]!);
    for (let index = paired; index < newRemain.length; index += 1) added.push(newRemain[index]!);
  }

  removed.sort((a, b) => a.index - b.index);
  added.sort((a, b) => a.index - b.index);
  for (const entry of removed) {
    lines.push({ mark: 'removed', text: `Удалён кандидат ${candidateSummary(entry.item)}` });
  }
  for (const entry of added) {
    lines.push({ mark: 'added', text: `Добавлен кандидат ${candidateSummary(entry.item)}` });
  }
  if (sameStringMultiset(keysBefore, keysAfter) && !same(keysBefore, keysAfter)) {
    lines.push(orderLine(oldList, newList));
  }
  const multiple = oldList.length > 1 || newList.length > 1;
  for (const entry of changedCandidates) {
    const diff = candidateDiff(entry.oldItem, entry.newItem);
    lines.push(
      ...(multiple
        ? prefixCandidate(diff.lines, `Кандидат ${entry.newIndex + 1} ${pairKey(entry.newItem)}`)
        : diff.lines)
    );
    unchanged += diff.unchanged;
  }
  return { lines, unchanged };
}

const THRESHOLDS: { key: string; label: string }[] = [
  { key: 'max_weekly_percent', label: 'неделя' },
  { key: 'max_five_hour_percent', label: '5ч' },
  { key: 'max_monthly_percent', label: 'месяц' },
  { key: 'max_weekly_fable_percent', label: 'неделя Fable' }
];

function policyDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue) as Policy;
  const after = record(afterValue) as Policy;
  const lines: DiffLine[] = [];
  let unchanged = 0;

  const oldTasks = before.task_types ?? {};
  const newTasks = after.task_types ?? {};
  const taskKeys = [...new Set([...Object.keys(oldTasks), ...Object.keys(newTasks)])];
  for (const key of taskKeys) {
    const oldTask = oldTasks[key];
    const newTask = newTasks[key];
    if (!oldTask) {
      lines.push({ mark: 'added', text: `Тип задачи «${text(newTask?.title) || key}» добавлен` });
      for (const item of list(newTask?.candidates)) {
        lines.push({ mark: 'added', text: `Добавлен кандидат ${candidateSummary(item)}` });
      }
    } else if (!newTask) {
      lines.push({ mark: 'removed', text: `Тип задачи «${text(oldTask.title) || key}» удалён` });
      for (const item of list(oldTask.candidates)) {
        lines.push({ mark: 'removed', text: `Удалён кандидат ${candidateSummary(item)}` });
      }
    } else {
      const diff = taskDiff(oldTask, newTask);
      if (diff.lines.length) {
        lines.push({ mark: 'context', text: `Тип задачи «${text(newTask.title) || key}»` });
      }
      lines.push(...diff.lines);
      unchanged += diff.unchanged;
    }
  }

  const oldProviders = before.providers ?? {};
  const newProviders = after.providers ?? {};
  for (const name of [...new Set([...Object.keys(oldProviders), ...Object.keys(newProviders)])]) {
    const oldProvider = record(oldProviders[name]);
    const newProvider = record(newProviders[name]);
    if (!oldProviders[name]) {
      lines.push({ mark: 'added', text: `Порог провайдера ${name} добавлен` });
      continue;
    }
    if (!newProviders[name]) {
      lines.push({ mark: 'removed', text: `Порог провайдера ${name} удалён` });
      continue;
    }
    let providerChanged = false;
    for (const { key, label } of THRESHOLDS) {
      if (!same(oldProvider[key], newProvider[key])) {
        lines.push(changed(`Порог ${name} (${label})`, oldProvider[key], newProvider[key]));
        providerChanged = true;
      }
    }
    if (!providerChanged) unchanged += 1;
  }

  const oldParallel = before.max_parallel ?? {};
  const newParallel = after.max_parallel ?? {};
  for (const pair of [...new Set([...Object.keys(oldParallel), ...Object.keys(newParallel)])]) {
    if (!same(oldParallel[pair], newParallel[pair])) {
      lines.push(changed(`Пара ${pair}`, oldParallel[pair], newParallel[pair]));
    } else {
      unchanged += 1;
    }
  }

  const oldUnlimited = list(before.unlimited_models);
  const newUnlimited = list(after.unlimited_models);
  if (!same(oldUnlimited, newUnlimited)) {
    lines.push(changed('Неограниченные модели', oldUnlimited, newUnlimited));
  } else if (oldUnlimited.length) {
    unchanged += 1;
  }
  const beforeUnknown = before.unknown_limits ?? 'allow';
  const afterUnknown = after.unknown_limits ?? 'allow';
  if (beforeUnknown !== afterUnknown) {
    lines.push(
      changed(
        'Неизвестные лимиты',
        beforeUnknown === 'skip' ? 'пропускать' : 'разрешать',
        afterUnknown === 'skip' ? 'пропускать' : 'разрешать'
      )
    );
  } else {
    unchanged += 1;
  }

  return { lines, unchanged };
}

export function routingDiff(before: unknown, after: unknown): DiffResult {
  return policyDiff(before, after);
}

function entryKey(entry: WhitelistEntry): string {
  const harness = text(entry.harness) || '?';
  const model = text(entry.model);
  return `${harness}/${model === 'default' ? 'модель по умолчанию' : model || '?'}`;
}

export function whitelistDiff(before: unknown, after: unknown): DiffResult {
  const oldEntries = list(before) as WhitelistEntry[];
  const newEntries = list(after) as WhitelistEntry[];
  const keysOf = (entries: WhitelistEntry[]) => entries.map(entryKey);
  const oldKeys = keysOf(oldEntries);
  const newKeys = keysOf(newEntries);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  for (const key of new Set([...oldKeys, ...newKeys])) {
    const was = oldKeys.filter((item) => item === key).length;
    const now = newKeys.filter((item) => item === key).length;
    for (let n = 0; n < Math.min(was, now); n += 1) unchanged += 1;
    for (let n = now; n < was; n += 1) lines.push({ mark: 'removed', text: `Удалена запись ${key}` });
    for (let n = was; n < now; n += 1) lines.push({ mark: 'added', text: `Добавлена запись ${key}` });
  }
  return { lines, unchanged };
}

const MAX_LCS_CELLS = 250_000;

function lcsDiff(before: string[], after: string[]): DiffLine[] {
  const n = before.length;
  const m = after.length;
  const width = m + 1;
  const table = new Uint32Array((n + 1) * width);
  for (let i = n - 1; i >= 0; i -= 1) {
    for (let j = m - 1; j >= 0; j -= 1) {
      table[i * width + j] =
        before[i] === after[j]
          ? table[(i + 1) * width + j + 1]! + 1
          : Math.max(table[(i + 1) * width + j]!, table[i * width + j + 1]!);
    }
  }
  const out: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (before[i] === after[j]) {
      out.push({ mark: 'context', text: `  ${before[i]}` });
      i += 1;
      j += 1;
    } else if (table[(i + 1) * width + j]! >= table[i * width + j + 1]!) {
      out.push({ mark: 'removed', text: `− ${before[i]}` });
      i += 1;
    } else {
      out.push({ mark: 'added', text: `+ ${after[j]}` });
      j += 1;
    }
  }
  while (i < n) {
    out.push({ mark: 'removed', text: `− ${before[i]}` });
    i += 1;
  }
  while (j < m) {
    out.push({ mark: 'added', text: `+ ${after[j]}` });
    j += 1;
  }
  return out;
}

function plainDiff(before: string[], after: string[]): DiffLine[] {
  return [
    ...before.map((line): DiffLine => ({ mark: 'removed', text: `− ${line}` })),
    ...after.map((line): DiffLine => ({ mark: 'added', text: `+ ${line}` }))
  ];
}

/** Общий префикс и суффикс выносятся за скобки: длинный текст не даёт квадратичной таблицы. */
export function presetDiff(beforeText: unknown, afterText: unknown): DiffResult {
  const before = text(beforeText).length ? text(beforeText).split('\n') : [];
  const after = text(afterText).length ? text(afterText).split('\n') : [];
  let start = 0;
  while (start < before.length && start < after.length && before[start] === after[start]) start += 1;
  let endBefore = before.length;
  let endAfter = after.length;
  while (endBefore > start && endAfter > start && before[endBefore - 1] === after[endAfter - 1]) {
    endBefore -= 1;
    endAfter -= 1;
  }
  const middleBefore = before.slice(start, endBefore);
  const middleAfter = after.slice(start, endAfter);
  const middle =
    middleBefore.length * middleAfter.length > MAX_LCS_CELLS
      ? plainDiff(middleBefore, middleAfter)
      : lcsDiff(middleBefore, middleAfter);
  const lines: DiffLine[] = [
    ...before.slice(0, start).map((line): DiffLine => ({ mark: 'context', text: `  ${line}` })),
    ...middle,
    ...before.slice(endBefore).map((line): DiffLine => ({ mark: 'context', text: `  ${line}` }))
  ];
  return { lines, unchanged: lines.filter((line) => line.mark === 'context').length };
}

const SUBSCRIPTION_NAMES: Record<string, string> = {
  claude: 'Claude Max',
  codex: 'ChatGPT',
  opencode: 'OpenCode Go',
  kimi: 'Kimi'
};

function subscriptionName(id: string, names: unknown = {}): string {
  return text(record(names)[id]) || SUBSCRIPTION_NAMES[id] || id;
}

function onOff(value: unknown, on: string, off: string): string {
  return value === true ? on : value === false ? off : shown(value);
}

function payDay(value: unknown): string {
  return typeof value === 'number' ? `день ${value}` : 'не задан';
}

function minutesLabel(value: unknown): string {
  if (value === null || value === undefined) return 'выключено';
  return typeof value === 'number' ? `${value} мин` : shown(value);
}

function percent(value: unknown): string {
  return typeof value === 'number' ? `${value} %` : shown(value);
}

function ids(value: unknown): string[] {
  return list(value).map(text).filter((id) => id !== '');
}

function providerBillingDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  for (const provider of [...new Set([...Object.keys(before), ...Object.keys(after)])]) {
    if (same(before[provider], after[provider])) {
      unchanged += 1;
    } else {
      lines.push(
        changed(
          `Оплата ${subscriptionName(provider)}`,
          payDay(before[provider]),
          payDay(after[provider])
        )
      );
    }
  }
  return { lines, unchanged };
}

const DISPLAY_VIEWS: Record<string, string> = {
  icons: 'значки',
  line: 'строка',
  cards: 'карточки',
  hidden: 'скрыть'
};

function noteLabel(note: unknown): string {
  const item = record(note);
  if (item.enabled === false) return 'выключена';
  const days = typeof item.days === 'number' ? `, за ${item.days} дн.` : '';
  return `включена${days}`;
}

function limitDisplayDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const compare = (label: string, render: (value: unknown) => string, key: string) => {
    if (same(before[key], after[key])) {
      unchanged += 1;
    } else {
      lines.push(changed(label, render(before[key]), render(after[key])));
    }
  };
  compare('Вид на главном', (value) => DISPLAY_VIEWS[text(value)] ?? shown(value), 'view');
  compare(
    'Порядок подписок',
    (value) => ids(value).map((id) => subscriptionName(id, after.names)).join(' → '),
    'order'
  );
  compare(
    'Скрыты подписки',
    (value) => ids(value).map((id) => subscriptionName(id)).join(', '),
    'hidden'
  );

  const oldNotes = record(before.notes);
  const newNotes = record(after.notes);
  for (const [key, label] of [
    ['payment', 'Пометка об оплате'],
    ['login', 'Пометка о входе'],
    ['credits', 'Пометка о сбросах Codex']
  ] as const) {
    if (same(oldNotes[key], newNotes[key])) {
      unchanged += 1;
    } else {
      lines.push(changed(label, noteLabel(oldNotes[key]), noteLabel(newNotes[key])));
    }
  }

  const oldNames = record(before.names);
  const newNames = record(after.names);
  for (const id of [...new Set([...Object.keys(oldNames), ...Object.keys(newNames)])]) {
    const oldName = text(oldNames[id]);
    const newName = text(newNames[id]);
    if (oldName === newName) {
      unchanged += 1;
    } else {
      lines.push(changed(`Название ${subscriptionName(id)}`, oldName || 'нет', newName || 'нет'));
    }
  }
  return { lines, unchanged };
}

function limitThresholdsDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const compare = (label: string, key: string) => {
    if (same(before[key], after[key])) {
      unchanged += 1;
    } else {
      lines.push(changed(label, percent(before[key]), percent(after[key])));
    }
  };
  compare('Жёлтый порог', 'warn_remaining_pct');
  compare('Красный порог', 'danger_remaining_pct');
  return { lines, unchanged };
}

function ownerReserveDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue).reserve_remaining_pct;
  const after = record(afterValue).reserve_remaining_pct;
  if (same(before, after)) return { lines: [], unchanged: 1 };
  const lines: DiffLine[] = [changed('Резерв владельца', percent(before), percent(after))];
  if (typeof before === 'number' && typeof after === 'number' && after < before) {
    lines.push({ mark: 'warning', text: `Резерв уменьшится на ${before - after} п. п.` });
  }
  return { lines, unchanged: 0 };
}

function hibernateDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue).idle_minutes;
  const after = record(afterValue).idle_minutes;
  if (same(before, after)) return { lines: [], unchanged: 1 };
  return { lines: [changed('Усыпление', minutesLabel(before), minutesLabel(after))], unchanged: 0 };
}

function enabledDiff(
  beforeValue: unknown,
  afterValue: unknown,
  label: string,
  key = 'enabled'
): DiffResult {
  const before = record(beforeValue)[key];
  const after = record(afterValue)[key];
  if (same(before, after)) return { lines: [], unchanged: 1 };
  return {
    lines: [changed(label, onOff(before, 'включено', 'выключено'), onOff(after, 'включено', 'выключено'))],
    unchanged: 0
  };
}

function agentRemindersDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  for (const [key, label] of [
    ['plan_enabled', 'Напоминание о задачах плана'],
    ['todo_enabled', 'Напоминание о списке задач']
  ] as const) {
    if (same(before[key], after[key])) {
      unchanged += 1;
    } else {
      lines.push(
        changed(
          label,
          onOff(before[key], 'включено', 'выключено'),
          onOff(after[key], 'включено', 'выключено')
        )
      );
    }
  }
  return { lines, unchanged };
}

function claudeAutoMemoryDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue).claude_auto_memory;
  const after = record(afterValue).claude_auto_memory;
  if (same(before, after)) return { lines: [], unchanged: 1 };
  const word = (value: unknown) =>
    value === 'on' ? 'включена' : value === 'off' ? 'выключена' : shown(value);
  return { lines: [changed('Встроенная память Claude', word(before), word(after))], unchanged: 0 };
}

function terms(value: unknown): string[] {
  return list(value).map((term) => {
    const item = record(term);
    return `${text(item.pattern)} → ${text(item.replacement)}`;
  });
}

function dictationTermsDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = terms(record(beforeValue).terms);
  const after = terms(record(afterValue).terms);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  for (const line of new Set([...before, ...after])) {
    const was = before.filter((item) => item === line).length;
    const now = after.filter((item) => item === line).length;
    unchanged += Math.min(was, now);
    for (let n = now; n < was; n += 1) lines.push({ mark: 'removed', text: `Удалена пара ${line}` });
    for (let n = was; n < now; n += 1) lines.push({ mark: 'added', text: `Добавлена пара ${line}` });
  }
  return { lines, unchanged };
}

function snippetDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const oldTitle = text(before.title);
  const newTitle = text(after.title);
  if (oldTitle === newTitle) {
    if (oldTitle) unchanged += 1;
  } else if (!oldTitle) {
    lines.push({ mark: 'added', text: `Название: ${newTitle}` });
  } else if (!newTitle) {
    lines.push({ mark: 'removed', text: `Название: ${oldTitle}` });
  } else {
    lines.push(changed('Название', oldTitle, newTitle));
  }
  const oldBody = text(before.body);
  const newBody = text(after.body);
  if (oldBody === newBody) {
    if (oldBody) unchanged += 1;
  } else {
    lines.push(...presetDiff(oldBody, newBody).lines);
  }
  return { lines, unchanged };
}

/** Неизвестный будущий вид: нейтральная разница сырых значений, карточка не ломается. */
function genericDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = beforeValue === undefined ? '' : JSON.stringify(beforeValue, null, 2);
  const after = afterValue === undefined ? '' : JSON.stringify(afterValue, null, 2);
  return presetDiff(before, after);
}

function scheduleTarget(target: unknown): Record<string, unknown> {
  return record(record(target).target);
}

function scheduleMachineKey(value: unknown): string {
  return text(scheduleTarget(value).machine_id);
}

function scheduleWorkdir(value: unknown): string {
  const top = record(value);
  return text(top.workdir) || text(scheduleTarget(value).workdir);
}

function schedulePermission(value: unknown): string {
  return text(scheduleTarget(value).permission_mode);
}

function scheduleParent(value: unknown): { title: string; id: string } {
  const target = scheduleTarget(value);
  const id = text(target.conversation_id);
  return { title: record(value).parent_title ? text(record(value).parent_title) : '', id };
}

function overlapLabel(value: unknown): string {
  const mode = text(value);
  return OVERLAP_OPTIONS.find((option) => option.value === mode)?.label ?? mode;
}

function machineRaw(value: unknown): Record<string, unknown> {
  return { id: scheduleMachineKey(value), name: text(record(value).machine_name) };
}

function renderMachine(raw: unknown): string {
  const item = record(raw);
  return text(item.name) || text(item.id) || 'нет';
}

function routeRaw(value: unknown): Record<string, unknown> {
  const target = scheduleTarget(value);
  const route = record(target.route);
  return {
    kind: text(target.kind),
    task_type: text(route.task_type),
    level: text(route.level),
    executor: record(target.executor)
  };
}

function renderRoute(raw: unknown): string {
  const item = record(raw);
  if (text(item.task_type)) {
    const level = text(item.level);
    return `маршрут: ${text(item.task_type)}${level ? ` · ${level}` : ''}`;
  }
  if (Object.keys(record(item.executor)).length > 0) return 'исполнитель задан вручную';
  if (text(item.kind) === 'session_report') return 'отчёт из сессии (только чтение)';
  if (text(item.kind) === 'existing_session') return 'сообщение в сессию';
  return 'без маршрута';
}

function groupRaw(value: unknown): Record<string, unknown> {
  return {
    id: text(scheduleTarget(value).group_id),
    name: text(record(value).group_name)
  };
}

function renderGroup(raw: unknown): string {
  const item = record(raw);
  const id = text(item.id);
  if (!id) return 'без группы';
  return text(item.name) || id;
}

function renderPreset(raw: unknown): string {
  const preset = text(raw);
  if (preset === 'clean') return 'Без инструкций';
  if (preset === 'owner') return 'Как у владельца';
  if (!preset) return 'по умолчанию';
  return preset;
}

function renderPermission(raw: unknown): string {
  const mode = text(raw);
  return mode ? permissionLabel(mode) : 'по умолчанию сессии';
}

function scheduleDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const creating = beforeValue === null || beforeValue === undefined || Object.keys(before).length === 0;
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const push = (
    label: string,
    oldRaw: unknown,
    newRaw: unknown,
    render: (value: unknown) => string = shown,
    always = false
  ) => {
    if (!creating && same(oldRaw, newRaw)) {
      if (always) lines.push({ mark: 'context', text: `${label}: ${render(newRaw)}` });
      else unchanged += 1;
      return;
    }
    if (creating) {
      lines.push({ mark: 'added', text: `${label}: ${render(newRaw)}` });
    } else {
      lines.push({
        mark: 'changed',
        text: `${label}: ${render(oldRaw)} → ${render(newRaw)}`
      });
    }
  };
  const pushPair = (
    label: string,
    oldRaw: unknown,
    newRaw: unknown,
    renderOld: () => string,
    renderNew: () => string,
    always = false
  ) => {
    if (!creating && same(oldRaw, newRaw)) {
      if (always) lines.push({ mark: 'context', text: `${label}: ${renderNew()}` });
      else unchanged += 1;
      return;
    }
    if (creating) lines.push({ mark: 'added', text: `${label}: ${renderNew()}` });
    else lines.push({ mark: 'changed', text: `${label}: ${renderOld()} → ${renderNew()}` });
  };
  const enabledText = (value: unknown) => (value === false ? 'на паузе' : 'включено');

  push('Название', text(before.name), text(after.name));
  push(
    'Когда',
    text(before.cron),
    text(after.cron),
    (value) => `${cronHuman(text(value))} (${text(value)})`
  );
  push('Пояс', text(before.timezone), text(after.timezone));
  pushPair(
    'Машина',
    scheduleMachineKey(before),
    scheduleMachineKey(after),
    () => renderMachine(machineRaw(before)),
    () => renderMachine(machineRaw(after)),
    true
  );
  push('Рабочий каталог', scheduleWorkdir(before), scheduleWorkdir(after), shown, true);
  push('Маршрут', routeRaw(before), routeRaw(after), renderRoute);
  push(
    'Режим разрешений',
    schedulePermission(before),
    schedulePermission(after),
    renderPermission,
    true
  );
  push('Пресет', text(scheduleTarget(before).preset), text(scheduleTarget(after).preset), renderPreset);
  push(
    'Подписка Go',
    before.go_intent,
    after.go_intent,
    (value) => goChoiceText(value, 'прежний путь'),
    true
  );
  pushPair(
    'Группа',
    text(scheduleTarget(before).group_id),
    text(scheduleTarget(after).group_id),
    () => renderGroup(groupRaw(before)),
    () => renderGroup(groupRaw(after))
  );
  push('Пересечения', before.overlap, after.overlap, overlapLabel);
  push(
    'Окно догона',
    before.catch_up_minutes,
    after.catch_up_minutes,
    (value) => `${shown(value)} мин`
  );
  push('Состояние', before.enabled, after.enabled, enabledText);
  push('Шаблон заголовка', text(before.title_template), text(after.title_template));

  if (text(scheduleTarget(after).kind) === 'session_report') {
    const parent = scheduleParent(after);
    lines.push({
      mark: 'context',
      text: `Отчёт: ${parent.title || 'сессия'}${parent.id ? ` (${parent.id})` : ''}, только чтение`
    });
  }

  const timezone = text(after.timezone);
  const fires = list(after.next_fires)
    .slice(0, 3)
    .map((iso) => fireTime(text(iso), timezone));
  if (fires.length > 0) {
    lines.push({ mark: 'context', text: `Ближайшие запуски: ${fires.join(', ')}` });
  }

  const oldPrompt = text(before.prompt);
  const newPrompt = text(after.prompt);
  lines.push({ mark: 'context', text: 'Подсказка' });
  if (creating || oldPrompt !== newPrompt) {
    lines.push(...presetDiff(creating ? '' : oldPrompt, newPrompt).lines);
  } else {
    lines.push(...newPrompt.split('\n').map((line): DiffLine => ({ mark: 'context', text: `  ${line}` })));
    if (newPrompt) unchanged += 1;
  }
  return { lines, unchanged };
}

function cloudBudgetDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const after = record(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;
  const oldBudget = before.monthly_budget_kopecks;
  const newBudget = after.monthly_budget_kopecks;
  if (same(oldBudget, newBudget)) {
    unchanged += 1;
  } else {
    lines.push(changed('Бюджет в месяц', rubles(Number(oldBudget)), rubles(Number(newBudget))));
    if (typeof oldBudget === 'number' && typeof newBudget === 'number' && newBudget > oldBudget) {
      lines.push({
        mark: 'warning',
        text: `Лимит расходов вырастет на ${rubles(newBudget - oldBudget)} в месяц`
      });
    }
  }
  const spent = after.spent_kopecks;
  if (typeof spent === 'number' && Number.isFinite(spent)) {
    lines.push({ mark: 'context', text: `Израсходовано в этом месяце: ${rubles(spent)}` });
    if (typeof newBudget === 'number' && newBudget < spent) {
      lines.push({
        mark: 'warning',
        text: `Новый лимит ниже уже израсходованного на ${rubles(spent - newBudget)}`
      });
    }
  }
  if (same(before.auto_mode, after.auto_mode)) {
    unchanged += 1;
  } else {
    lines.push(
      changed(
        'Автоматические окна',
        onOff(before.auto_mode, 'включены', 'выключены'),
        onOff(after.auto_mode, 'включены', 'выключены')
      )
    );
    if (after.auto_mode === true) {
      lines.push({ mark: 'warning', text: 'Облако будет само открывать окна в пределах бюджета' });
    }
  }
  return { lines, unchanged };
}

function cloudBlockDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = record(beforeValue);
  const lines: DiffLine[] = [];
  if (afterValue === null || afterValue === undefined) {
    const code = text(before.code);
    if (!code) return { lines: [], unchanged: 1 };
    lines.push({ mark: 'removed', text: `Блок провайдера: ${code}` });
    const at = text(before.at);
    if (at) lines.push({ mark: 'context', text: `Заблокировано ${fireTime(at)}` });
    lines.push({ mark: 'warning', text: 'Облако снова сможет открывать окна' });
    return { lines, unchanged: 0 };
  }
  const after = record(afterValue);
  if (same(before.code, after.code) && same(before.at, after.at)) {
    return { lines: [], unchanged: 1 };
  }
  lines.push(changed('Блок провайдера', text(before.code) || 'нет', text(after.code) || 'нет'));
  return { lines, unchanged: 0 };
}

function openCodeSide(value: unknown) {
  const item = record(value);
  return {
    providers: list(item.providers).map(String),
    patterns: record(item.provider_models),
    onlyFree: item.only_free === true,
    defaultModel: text(item.default_model)
  };
}

/** Модели OpenCode машины. «Было» и «станет» без настройки из приложения — это worker.toml. */
function openCodeDiff(payload: Record<string, unknown>): DiffResult {
  const lines: DiffLine[] = [{ mark: 'context', text: `Машина ${text(payload.machine_name)}` }];
  const was = payload.models_before;
  const will = payload.models_after;
  lines.push({
    mark: 'context',
    text:
      typeof was === 'number' && typeof will === 'number'
        ? `Моделей: ${was} → ${will}`
        : 'Моделей станет неизвестно: машина не на связи'
  });
  const reset = payload.after === null || payload.after === undefined;
  if (reset) {
    lines.push({ mark: 'warning', text: 'Настройка из приложения снимается: действуют значения worker.toml' });
    // Без значений worker.toml сравнивать не с чем.
    if (!payload.local) return { lines, unchanged: 0 };
  }
  const before = openCodeSide(payload.before ?? payload.local);
  const after = openCodeSide(payload.after ?? payload.local);
  for (const provider of before.providers) {
    if (!after.providers.includes(provider)) lines.push({ mark: 'removed', text: `Провайдер ${provider} убран` });
  }
  for (const provider of after.providers) {
    if (!before.providers.includes(provider)) lines.push({ mark: 'added', text: `Провайдер ${provider} добавлен` });
  }
  const yes = (value: boolean) => (value ? 'да' : 'нет');
  if (before.onlyFree !== after.onlyFree) {
    lines.push(changed('Только бесплатные', yes(before.onlyFree), yes(after.onlyFree)));
  }
  const filtered = new Set([...Object.keys(before.patterns), ...Object.keys(after.patterns)]);
  for (const provider of filtered) {
    // Фильтр убранного провайдера уже ничего не значит.
    if (provider !== 'opencode-go' && !after.providers.includes(provider)) continue;
    const patterns = (value: unknown) => (list(value).length ? list(value).join(', ') : 'все модели');
    if (!same(before.patterns[provider], after.patterns[provider])) {
      lines.push(changed(`Фильтр ${provider}`, patterns(before.patterns[provider]), patterns(after.patterns[provider])));
    }
  }
  if (before.defaultModel !== after.defaultModel) {
    const model = (value: string) => value || 'по выбору OpenCode';
    lines.push(changed('Модель по умолчанию', model(before.defaultModel), model(after.defaultModel)));
  }
  return { lines, unchanged: 0 };
}

const TITLES: Record<SettingKind, string> = {
  routing: 'Политика маршрутизации',
  whitelist: 'Белый список делегирования',
  preset: 'Пресет инструкций',
  provider_billing: 'Оплата подписок',
  limit_display: 'Главный экран',
  limit_thresholds: 'Пороги предупреждений',
  owner_reserve: 'Резерв владельца',
  hibernate: 'Усыпление сессий',
  prompt_suggestions: 'Подсказки следующего сообщения',
  agent_reminders: 'Напоминания агентам',
  claude_auto_memory: 'Встроенная память Claude',
  dictation_terms: 'Словарь диктовки',
  snippet: 'Заготовка сообщения',
  schedule: 'Расписание',
  cloud_budget: 'Облачный бюджет',
  cloud_block: 'Блок облака',
  opencode_catalog: 'Модели OpenCode',
  unknown: 'Изменение настройки'
};

const KINDS: SettingKind[] = [
  'routing',
  'whitelist',
  'preset',
  'provider_billing',
  'limit_display',
  'limit_thresholds',
  'owner_reserve',
  'hibernate',
  'prompt_suggestions',
  'agent_reminders',
  'claude_auto_memory',
  'dictation_terms',
  'snippet',
  'schedule',
  'cloud_budget',
  'cloud_block',
  'opencode_catalog'
];

export function settingsChangeView(payload: unknown): SettingsChangeView {
  const top = record(payload);
  const raw = text(top.setting);
  const setting: SettingKind = (KINDS as string[]).includes(raw) ? (raw as SettingKind) : 'unknown';
  let diff: DiffResult = { lines: [], unchanged: 0 };
  switch (setting) {
    case 'routing':
      diff = routingDiff(top.before, top.after);
      break;
    case 'whitelist':
      diff = whitelistDiff(top.before, top.after);
      break;
    case 'preset':
      diff = presetDiff(top.before, top.after);
      break;
    case 'provider_billing':
      diff = providerBillingDiff(top.before, top.after);
      break;
    case 'limit_display':
      diff = limitDisplayDiff(top.before, top.after);
      break;
    case 'limit_thresholds':
      diff = limitThresholdsDiff(top.before, top.after);
      break;
    case 'owner_reserve':
      diff = ownerReserveDiff(top.before, top.after);
      break;
    case 'hibernate':
      diff = hibernateDiff(top.before, top.after);
      break;
    case 'prompt_suggestions':
      diff = enabledDiff(top.before, top.after, 'Подсказки следующего сообщения');
      break;
    case 'agent_reminders':
      diff = agentRemindersDiff(top.before, top.after);
      break;
    case 'claude_auto_memory':
      diff = claudeAutoMemoryDiff(top.before, top.after);
      break;
    case 'dictation_terms':
      diff = dictationTermsDiff(top.before, top.after);
      break;
    case 'snippet':
      diff = snippetDiff(top.before, top.after);
      break;
    case 'schedule':
      diff = scheduleDiff(top.before, top.after);
      break;
    case 'cloud_budget':
      diff = cloudBudgetDiff(top.before, top.after);
      break;
    case 'cloud_block':
      diff = cloudBlockDiff(top.before, top.after);
      break;
    case 'opencode_catalog':
      diff = openCodeDiff(top);
      break;
    case 'unknown':
      diff = genericDiff(top.before, top.after);
      break;
  }
  const presetName = setting === 'preset' ? text(top.title) : '';
  return {
    setting,
    title: setting === 'preset' && presetName ? `Инструкции: ${presetName}` : TITLES[setting],
    reason: text(top.reason),
    baseRevision: typeof top.base_revision === 'number' ? top.base_revision : 0,
    presetName: presetName || undefined,
    lines: diff.lines,
    unchanged: diff.unchanged
  };
}

/** Все исходы, которые хаб может записать в `request_closed`. */
export function settingsOutcome(reason?: string): SettingsOutcome {
  switch (reason) {
    case 'allowed':
    case 'applied':
      return { word: 'применено', tone: 'done' };
    case 'declined':
      return { word: 'отклонено', tone: 'danger' };
    case 'setting_changed':
      return { word: 'настройка изменилась', tone: 'warning' };
    case 'expired':
      return { word: 'истекло', tone: 'quiet' };
    case 'invalid_value':
      return { word: 'не применено: некорректное значение', tone: 'danger' };
    case 'invalid_payload':
      return { word: 'не применено: неверные данные решения', tone: 'danger' };
    case 'job_failed':
      return { word: 'не применено: сбой хаба', tone: 'danger' };
    case 'conversation_trashed':
      return { word: 'сессия удалена', tone: 'quiet' };
    case 'not_applied':
      return { word: 'не применено', tone: 'danger' };
    default:
      return { word: 'решение закрыто', tone: 'quiet' };
  }
}
