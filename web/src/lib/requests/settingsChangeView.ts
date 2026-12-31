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
  | 'go_native_pair'
  | 'go_permissions'
  | 'go_registration'
  | 'go_legacy_conversion'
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
  detail?: string;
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

// --- Карточки решений Go --------------------------------------------------
// Публичные проекции предложений Go читаются только по разрешённым полям:
// служебные идентификаторы, хеши и доказательства остаются на хабе.

function optionalText(value: unknown): string | undefined {
  if (typeof value !== 'string') return undefined;
  const compact = value.replace(/\s+/g, ' ').trim();
  return compact || undefined;
}

function optionalBool(value: unknown): boolean | undefined {
  return typeof value === 'boolean' ? value : undefined;
}

function optionalCount(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function optionalRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function optionalArray(value: unknown): unknown[] | undefined {
  return Array.isArray(value) ? value : undefined;
}

function optionalStringList(value: unknown): string[] | undefined {
  const list = optionalArray(value);
  return list ? list.filter((item): item is string => typeof item === 'string') : undefined;
}

function countText(value: number | undefined): string {
  return value === undefined ? 'неизвестно' : String(value);
}

function boolText(value: boolean | undefined, yes: string, no: string): string {
  return value === true ? yes : value === false ? no : 'неизвестно';
}

function transitionLine(
  label: string,
  beforeValue: unknown,
  afterValue: unknown,
  yes: string,
  no: string
): DiffLine {
  const before = optionalBool(beforeValue);
  const after = optionalBool(afterValue);
  const beforeWord = boolText(before, yes, no);
  const afterWord = boolText(after, yes, no);
  if (before !== undefined && after !== undefined) {
    if (before === after) return { mark: 'context', text: `${label}: без изменений — ${afterWord}` };
    return {
      mark: 'changed',
      text: `${label}: сейчас — ${beforeWord}; предлагается — ${afterWord}`
    };
  }
  return {
    mark: 'warning',
    text: `${label}: сейчас — ${beforeWord}; предлагается — ${afterWord}`
  };
}

function lookupLabel(table: Record<string, string>, value: string | undefined): string | undefined {
  if (!value) return undefined;
  return Object.prototype.hasOwnProperty.call(table, value) ? table[value] : undefined;
}

function enumTransition(
  label: string,
  beforeValue: string | undefined,
  afterValue: string | undefined,
  table: Record<string, string>
): DiffLine {
  const beforeLabel = lookupLabel(table, beforeValue);
  const afterLabel = lookupLabel(table, afterValue);
  if (beforeValue && afterValue && beforeLabel && afterLabel) {
    if (beforeValue === afterValue) {
      return { mark: 'context', text: `${label}: без изменений — ${afterLabel}` };
    }
    return {
      mark: 'changed',
      text: `${label}: сейчас — ${beforeLabel}; предлагается — ${afterLabel}`
    };
  }
  return {
    mark: 'warning',
    text: `${label}: сейчас — ${beforeLabel ?? 'неизвестно'}; предлагается — ${afterLabel ?? 'неизвестно'}`
  };
}

function harnessLabel(value: string | undefined): string {
  if (!value) return 'харнесс не указан';
  if (value === 'opencode') return 'OpenCode';
  if (value === 'pi') return 'Pi';
  return value;
}

interface GoScopeFlags {
  conversations?: string;
  routes?: string;
  pendingWork?: string;
  schedules?: string;
}

function parseScopeFlags(value: unknown): GoScopeFlags | undefined {
  const raw = optionalRecord(value);
  if (!raw) return undefined;
  return {
    conversations: optionalText(raw.conversations),
    routes: optionalText(raw.routes),
    pendingWork: optionalText(raw.pending_work),
    schedules: optionalText(raw.schedules)
  };
}

function unaffectedScopeLines(scope: GoScopeFlags | undefined): DiffLine[] {
  if (!scope) {
    return [
      {
        mark: 'warning',
        text: 'Охват не указан: в предложении нет данных о чатах, маршрутах, очереди и расписаниях'
      }
    ];
  }
  const entries: Array<[keyof GoScopeFlags, string]> = [
    ['conversations', 'чаты'],
    ['routes', 'маршруты'],
    ['pendingWork', 'очередь'],
    ['schedules', 'расписания']
  ];
  const parts: string[] = [];
  const missing: string[] = [];
  for (const [key, label] of entries) {
    const value = scope[key];
    if (value === undefined) {
      missing.push(label);
    } else if (value === 'unchanged') {
      parts.push(`${label} — без изменений`);
    } else {
      parts.push(`${label} — состояние не распознано`);
    }
  }
  const lines: DiffLine[] = [];
  if (parts.length) lines.push({ mark: 'context', text: `Охват: ${parts.join('; ')}` });
  if (missing.length) {
    lines.push({ mark: 'warning', text: `В предложении не указан охват: ${missing.join(', ')}` });
  }
  return lines;
}

interface GoPairView {
  machineName?: string;
  harness?: string;
  profile?: string;
  usageSource?: string;
  actionPresent: boolean;
  action?: string;
  linked?: boolean;
  ownerChats?: boolean;
  delegatesAllowed?: boolean;
  ownerAutoAllowed?: boolean;
  delegateAutoAllowed?: boolean;
  delegateAutoWithoutDelegateAccess?: boolean;
  paidReadiness?: string;
  affected?: GoScopeFlags;
}

function parseGoPair(value: unknown): GoPairView {
  const raw = optionalRecord(value) ?? {};
  const effect = optionalRecord(raw.effect);
  return {
    machineName: optionalText(raw.machine_name),
    harness: optionalText(raw.harness),
    profile: optionalText(raw.profile),
    usageSource: optionalText(raw.usage_source),
    actionPresent: Object.prototype.hasOwnProperty.call(raw, 'action'),
    action: optionalText(raw.action),
    linked: optionalBool(raw.linked),
    ownerChats: optionalBool(raw.owner_chats),
    delegatesAllowed: optionalBool(raw.delegates_allowed),
    ownerAutoAllowed: optionalBool(raw.owner_auto_allowed),
    delegateAutoAllowed: optionalBool(raw.delegate_auto_allowed),
    delegateAutoWithoutDelegateAccess: optionalBool(effect?.delegate_auto_without_delegate_access),
    paidReadiness: optionalText(raw.paid_readiness),
    affected: parseScopeFlags(raw.affected)
  };
}

const GO_PAIR_ACTIONS: Record<string, string> = {
  grant: 'разрешить доступ делегатам',
  revoke: 'запретить доступ делегатам',
  grant_owner_auto: 'включить Авто для чатов владельца',
  revoke_owner_auto: 'выключить Авто для чатов владельца',
  grant_delegate_auto: 'включить Авто для делегатов',
  revoke_delegate_auto: 'выключить Авто для делегатов'
};

function goNativePairDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = parseGoPair(beforeValue);
  const after = parseGoPair(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;

  const machine = after.machineName ?? before.machineName;
  lines.push(
    machine
      ? { mark: 'context', text: `Машина: ${machine}` }
      : { mark: 'warning', text: 'Машина не указана в предложении' }
  );
  const profile = after.profile ?? before.profile;
  const harness = after.harness ?? before.harness;
  const usage = after.usageSource ?? before.usageSource;
  if (profile || harness || usage) {
    const parts: string[] = [];
    if (profile) parts.push(`профиль ${profile}`);
    if (harness) parts.push(`харнесс ${harnessLabel(harness)}`);
    if (usage) parts.push(`источник ${usage}`);
    lines.push({ mark: 'context', text: `Пара Go: ${parts.join(' · ')}` });
  } else {
    lines.push({ mark: 'warning', text: 'Пара Go не указана в предложении' });
  }

  const actionLabel = lookupLabel(GO_PAIR_ACTIONS, after.action);
  if (actionLabel) {
    lines.push({ mark: 'changed', text: `Действие: ${actionLabel}` });
  } else if (!after.actionPresent && before.linked === false && after.linked === true) {
    lines.push({ mark: 'changed', text: 'Действие: подтвердить связку пары с чатами владельца' });
  } else if (after.actionPresent) {
    lines.push({
      mark: 'warning',
      text: 'Предлагаемое действие не распознано; показаны только сохранённые и предлагаемые права'
    });
  } else {
    lines.push({ mark: 'warning', text: 'Предлагаемое действие не указано' });
  }

  const pushToggle = (
    label: string,
    beforeFlag: boolean | undefined,
    afterFlag: boolean | undefined,
    yes: string,
    no: string
  ) => {
    const line = transitionLine(label, beforeFlag, afterFlag, yes, no);
    if (line.mark === 'context') unchanged += 1;
    lines.push(line);
  };
  pushToggle('Связка пары', before.linked, after.linked, 'связана', 'не связана');
  pushToggle(
    'Чаты владельца',
    before.ownerChats,
    after.ownerChats,
    'доступ разрешён',
    'доступа нет'
  );
  pushToggle(
    'Доступ делегатов',
    before.delegatesAllowed,
    after.delegatesAllowed,
    'разрешён',
    'запрещён'
  );
  pushToggle(
    'Авто владельца',
    before.ownerAutoAllowed,
    after.ownerAutoAllowed,
    'включено',
    'выключено'
  );
  pushToggle(
    'Авто делегатов',
    before.delegateAutoAllowed,
    after.delegateAutoAllowed,
    'включено',
    'выключено'
  );

  const noDelegateAccess =
    after.delegateAutoWithoutDelegateAccess === true ||
    (after.delegateAutoAllowed === true && after.delegatesAllowed === false);
  if (noDelegateAccess) {
    lines.push({ mark: 'warning', text: 'Авто делегатов не даёт ручного доступа делегатам' });
  }

  const paid = after.paidReadiness ?? before.paidReadiness;
  if (paid === 'not_established') {
    lines.push({
      mark: 'warning',
      text: 'Платная готовность не установлена: до платных ходов нужен свежий именованный замер'
    });
  } else if (!paid) {
    lines.push({ mark: 'context', text: 'Платная готовность: неизвестно' });
  } else {
    lines.push({ mark: 'context', text: 'Платная готовность: состояние не распознано' });
  }

  lines.push(...unaffectedScopeLines(after.affected ?? before.affected));
  return { lines, unchanged };
}

interface GoPermissionsAffected {
  complete?: boolean;
  reason?: string;
  incomplete?: string[];
  unissued?: {
    auto?: number;
    delegate?: number;
    total?: number;
  };
  conversations?: {
    bound?: number;
    withUnissued?: number;
  };
  approvals?: {
    pending?: number;
    granted?: number;
  };
  schedules?: {
    total?: number;
    enabled?: number;
  };
  rules?: {
    total?: number;
  };
  claimedOrRunning?: string;
  chatsCount?: number;
  rulesCount?: number;
  schedulesCount?: number;
  enabledSchedulesCount?: number;
}

function parsePermissionsAffected(value: unknown): GoPermissionsAffected | undefined {
  const raw = optionalRecord(value);
  if (!raw) return undefined;
  const unissued = optionalRecord(raw.unissued_operations);
  const conversations = optionalRecord(raw.conversations);
  const approvals = optionalRecord(raw.explicit_approvals);
  const schedules = optionalRecord(raw.schedules);
  const rules = optionalRecord(raw.rules);
  return {
    complete: optionalBool(raw.complete),
    reason: optionalText(raw.reason),
    incomplete: optionalStringList(raw.incomplete),
    unissued: unissued
      ? {
          auto: optionalCount(unissued.auto),
          delegate: optionalCount(unissued.delegate),
          total: optionalCount(unissued.total)
        }
      : undefined,
    conversations: conversations
      ? {
          bound: optionalCount(conversations.bound),
          withUnissued: optionalCount(conversations.with_unissued_operations)
        }
      : undefined,
    approvals: approvals
      ? {
          pending: optionalCount(approvals.pending),
          granted: optionalCount(approvals.granted)
        }
      : undefined,
    schedules: schedules
      ? {
          total: optionalCount(schedules.total),
          enabled: optionalCount(schedules.enabled)
        }
      : undefined,
    rules: rules ? { total: optionalCount(rules.total) } : undefined,
    claimedOrRunning: optionalText(raw.claimed_or_running),
    chatsCount: optionalCount(raw.chats_count),
    rulesCount: optionalCount(raw.rules_count),
    schedulesCount: optionalCount(raw.schedules_count),
    enabledSchedulesCount: optionalCount(raw.enabled_schedules_count)
  };
}

interface GoPermissionsView {
  account?: string;
  autoEnabled?: boolean;
  delegatesAllowed?: boolean;
  lifecycleMode?: string;
  lifecycleOrigin?: string;
  effectiveNativeProfileRights?: string;
  affected?: GoPermissionsAffected;
  incomplete: string[];
  incompleteCount: number;
  paidReadiness?: string;
  effectNativeProfileRights?: string;
  effectPaidReadiness?: string;
}

function parseGoPermissions(value: unknown): GoPermissionsView {
  const raw = optionalRecord(value) ?? {};
  const lifecycle = optionalRecord(raw.lifecycle);
  const effective = optionalRecord(raw.effective);
  const effect = optionalRecord(raw.effect);
  return {
    account: optionalText(raw.account),
    autoEnabled: optionalBool(raw.auto_enabled),
    delegatesAllowed: optionalBool(raw.delegates_allowed),
    lifecycleMode: optionalText(lifecycle?.mode),
    lifecycleOrigin: optionalText(lifecycle?.origin),
    effectiveNativeProfileRights: optionalText(effective?.native_profile_rights),
    affected: parsePermissionsAffected(raw.affected),
    incomplete: optionalStringList(raw.incomplete) ?? [],
    incompleteCount: optionalArray(raw.incomplete)?.length ?? 0,
    paidReadiness: optionalText(raw.paid_readiness),
    effectNativeProfileRights: optionalText(effect?.native_profile_rights),
    effectPaidReadiness: optionalText(effect?.paid_readiness)
  };
}

const GO_PAIR_LIFECYCLES: Record<string, string> = {
  legacy: 'прежний вход Go',
  named: 'именованная пара',
  none: 'не зарегистрирована'
};

function incompleteScopeWarning(codes: string[]): string {
  if (codes.includes('hidden_chat')) {
    return 'Охват неполный: часть чатов, правил или расписаний скрыта; точные счётчики не переданы';
  }
  if (codes.some((code) => code.startsWith('hidden_'))) {
    return 'Охват неполный: часть данных охвата скрыта; точные счётчики не переданы';
  }
  return 'Охват неполный: полный охват не подтверждён; точные счётчики не переданы';
}

function goPermissionsDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = parseGoPermissions(beforeValue);
  const after = parseGoPermissions(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;

  const account = after.account ?? before.account;
  lines.push(
    account
      ? { mark: 'context', text: `Аккаунт Go: ${account}` }
      : { mark: 'warning', text: 'Аккаунт Go не указан в предложении' }
  );

  const lifecycleMode = after.lifecycleMode ?? before.lifecycleMode;
  const lifecycleOrigin = after.lifecycleOrigin ?? before.lifecycleOrigin;
  const modeLabel = lookupLabel(GO_PAIR_LIFECYCLES, lifecycleMode);
  if (modeLabel) {
    const originLabel =
      lifecycleMode !== 'named'
        ? ''
        : lifecycleOrigin === 'fresh'
          ? ', без перевода прежнего входа'
          : lifecycleOrigin === 'converted'
            ? ', переведена с прежнего входа'
            : '';
    lines.push({ mark: 'context', text: `Пара Go: ${modeLabel}${originLabel}` });
  } else {
    lines.push({ mark: 'warning', text: 'Пара Go: состояние не указано в предложении' });
  }

  const autoLine = transitionLine(
    'Авто',
    before.autoEnabled,
    after.autoEnabled,
    'включено',
    'выключено'
  );
  if (autoLine.mark === 'context') unchanged += 1;
  lines.push(autoLine);
  const delegatesLine = transitionLine(
    'Доступ делегатов',
    before.delegatesAllowed,
    after.delegatesAllowed,
    'разрешён',
    'запрещён'
  );
  if (delegatesLine.mark === 'context') unchanged += 1;
  lines.push(delegatesLine);

  const autoRevoked = before.autoEnabled === true && after.autoEnabled === false;
  const autoEnabled = before.autoEnabled === false && after.autoEnabled === true;
  const delegatesRevoked =
    before.delegatesAllowed === true && after.delegatesAllowed === false;
  const delegatesEnabled =
    before.delegatesAllowed === false && after.delegatesAllowed === true;

  const beforeIncomplete =
    before.affected?.complete === false || before.incompleteCount > 0;
  const afterIncomplete =
    after.affected?.complete === false || after.incompleteCount > 0;
  const incompleteCodes = [
    ...(before.affected?.incomplete ?? []),
    ...(after.affected?.incomplete ?? []),
    ...before.incomplete,
    ...after.incomplete
  ];
  const incomplete =
    beforeIncomplete || afterIncomplete || incompleteCodes.length > 0;
  const affected = after.affected ?? before.affected;
  if (incomplete) {
    lines.push({ mark: 'warning', text: incompleteScopeWarning(incompleteCodes) });
  } else if (!affected) {
    lines.push({
      mark: 'warning',
      text: 'Охват не указан: в предложении нет данных о неисполненных операциях, чатах, расписаниях и правилах'
    });
  } else if (affected.complete !== true) {
    lines.push({ mark: 'warning', text: 'Полнота охвата не указана в предложении' });
  } else {
    if (!affected.unissued) {
      lines.push({
        mark: 'warning',
        text: 'Неисполненные операции: счётчики не указаны в предложении'
      });
    } else {
      lines.push({
        mark: 'context',
        text: `Неисполненные операции: всего ${countText(affected.unissued.total)} (Авто — ${countText(affected.unissued.auto)}, делегаты — ${countText(affected.unissued.delegate)})`
      });
      if (autoRevoked) {
        lines.push(
          affected.unissued.auto === 0
            ? { mark: 'context', text: 'Неисполненных операций Авто для отмены нет' }
            : {
                mark: 'warning',
                text: `Неисполненные операции Авто будут отменены: ${countText(affected.unissued.auto)}`
              }
        );
      }
      if (delegatesRevoked) {
        lines.push(
          affected.unissued.delegate === 0
            ? { mark: 'context', text: 'Неисполненных операций делегатов для отмены нет' }
            : {
                mark: 'warning',
                text: `Неисполненные операции делегатов будут отменены: ${countText(affected.unissued.delegate)}`
              }
        );
      }
      if (autoEnabled || delegatesEnabled) {
        lines.push({
          mark: 'context',
          text: 'Существующие неисполненные операции не отменяются'
        });
      }
    }

    if (!affected.approvals) {
      lines.push({
        mark: 'warning',
        text: 'Разовые одобрения: счётчики не указаны в предложении'
      });
    } else {
      const pending = affected.approvals.pending;
      const granted = affected.approvals.granted;
      lines.push({
        mark: 'context',
        text: `Разовые одобрения: ожидают ${countText(pending)}, выдано ${countText(granted)}`
      });
      if (delegatesRevoked) {
        if (pending !== undefined && granted !== undefined) {
          const total = pending + granted;
          lines.push(
            total === 0
              ? { mark: 'context', text: 'Ожидающих и выданных разовых одобрений нет' }
              : { mark: 'warning', text: `Разовые одобрения будут отозваны: ${total}` }
          );
        } else {
          lines.push({
            mark: 'warning',
            text: 'Разовые одобрения будут отозваны: количество неизвестно'
          });
        }
      } else if (delegatesEnabled) {
        lines.push({ mark: 'context', text: 'Разовые одобрения не меняются' });
      }
    }

    if (!affected.conversations) {
      lines.push({
        mark: 'warning',
        text: 'Чаты и очереди: счётчики не указаны в предложении'
      });
    } else {
      lines.push({
        mark: 'context',
        text: `Чаты и очереди: привязано ${countText(affected.conversations.bound)}, с неисполненными операциями ${countText(affected.conversations.withUnissued)}; чаты и привязки не удаляются`
      });
    }

    if (!affected.schedules || !affected.rules) {
      lines.push({
        mark: 'warning',
        text: 'Расписания и правила: счётчики не указаны в предложении'
      });
    } else {
      lines.push({
        mark: 'context',
        text: `Расписания и правила: расписаний ${countText(affected.schedules.total)} (включено ${countText(affected.schedules.enabled)}), правил ${countText(affected.rules.total)}; они не переписываются`
      });
    }

    if (affected.claimedOrRunning === 'not_stopped') {
      lines.push({
        mark: 'context',
        text: 'Уже захваченная или выполняющаяся работа не останавливается'
      });
    } else {
      lines.push({
        mark: 'warning',
        text: 'Не указано, останавливается ли уже выполняющаяся работа'
      });
    }
  }
  const nativeUnchanged =
    after.effectNativeProfileRights === 'Права нативного профиля не меняются.' ||
    after.effectiveNativeProfileRights === 'separate' ||
    before.effectiveNativeProfileRights === 'separate';
  lines.push(
    nativeUnchanged
      ? { mark: 'context', text: 'Права нативного профиля не меняются' }
      : { mark: 'warning', text: 'Права нативного профиля: не указано, меняются ли они' }
  );
  const paidKnown =
    after.paidReadiness === 'not_established' ||
    before.paidReadiness === 'not_established' ||
    after.effectPaidReadiness === 'Платная готовность не устанавливается.';
  lines.push(
    paidKnown
      ? {
          mark: 'warning',
          text: 'Платная готовность не устанавливается: управляемые права её не подтверждают'
        }
      : { mark: 'context', text: 'Платная готовность: неизвестно' }
  );

  return { lines, unchanged };
}

interface GoRegistrationEffect {
  registration?: string;
  transitionReading?: string;
  limitAlarms?: string;
  auto?: string;
  delegates?: string;
  nativeApproval?: string;
  nativeExecution?: string;
  routes?: string;
  queuedWork?: string;
  paidReadiness?: string;
}

interface GoRegistrationView {
  account?: string;
  machineId?: string;
  machineName?: string;
  status?: string;
  lifecycle?: string;
  savedPollingMachine?: string | null;
  blockers?: unknown[];
  nextSteps?: string[];
  affected?: GoScopeFlags;
  effect?: GoRegistrationEffect;
  paidReadiness?: string;
}

function parseRegistrationEffect(value: unknown): GoRegistrationEffect | undefined {
  const raw = optionalRecord(value);
  if (!raw) return undefined;
  return {
    registration: optionalText(raw.registration),
    transitionReading: optionalText(raw.transition_reading),
    limitAlarms: optionalText(raw.limit_alarms),
    auto: optionalText(raw.auto),
    delegates: optionalText(raw.delegates),
    nativeApproval: optionalText(raw.native_approval),
    nativeExecution: optionalText(raw.native_execution),
    routes: optionalText(raw.routes),
    queuedWork: optionalText(raw.queued_work),
    paidReadiness: optionalText(raw.paid_readiness)
  };
}

function savedMachineRef(value: unknown): string | null | undefined {
  if (value === null) return null;
  return optionalText(value);
}

function parseGoRegistration(value: unknown): GoRegistrationView {
  const raw = optionalRecord(value) ?? {};
  return {
    account: optionalText(raw.account),
    machineId: optionalText(raw.machine_id),
    machineName: optionalText(raw.machine_name),
    status: optionalText(raw.status),
    lifecycle: optionalText(raw.lifecycle),
    savedPollingMachine: savedMachineRef(raw.saved_polling_machine_id),
    blockers: optionalArray(raw.blockers),
    nextSteps: optionalArray(raw.next_steps)?.filter(
      (item): item is string => typeof item === 'string'
    ),
    affected: parseScopeFlags(raw.affected),
    effect: parseRegistrationEffect(raw.effect),
    paidReadiness: optionalText(raw.paid_readiness)
  };
}

function pollingMachineLabel(view: {
  machineId?: string;
  machineName?: string;
  savedPollingMachine?: string | null;
}): { label: string; known: boolean } {
  const saved = view.savedPollingMachine;
  if (saved === null) return { label: 'не задана', known: true };
  if (typeof saved !== 'string') return { label: 'неизвестно', known: false };
  if (!view.machineId) return { label: 'неизвестно', known: false };
  if (saved === view.machineId) {
    return { label: view.machineName ?? 'эта машина', known: true };
  }
  return { label: 'другая машина', known: true };
}

function pollingTransitionLine(
  label: string,
  beforeView: { machineId?: string; machineName?: string; savedPollingMachine?: string | null },
  afterView: { machineId?: string; machineName?: string; savedPollingMachine?: string | null }
): DiffLine {
  const before = pollingMachineLabel(beforeView);
  const after = pollingMachineLabel(afterView);
  if (before.known && after.known) {
    if (before.label === after.label) {
      return { mark: 'context', text: `${label}: без изменений — ${after.label}` };
    }
    return {
      mark: 'changed',
      text: `${label}: сейчас — ${before.label}; предлагается — ${after.label}`
    };
  }
  return {
    mark: 'warning',
    text: `${label}: сейчас — ${before.label}; предлагается — ${after.label}`
  };
}

const GO_LIFECYCLES: Record<string, string> = {
  none: 'не зарегистрирована',
  legacy: 'прежний вход Go',
  named: 'именованная пара'
};

const GO_REGISTRATION_EFFECTS: Record<string, string> = {
  not_registered: 'не зарегистрирована',
  legacy_pair_not_registered: 'прежний вход не зарегистрирован',
  registered_named_pair: 'зарегистрирована именованная пара',
  registered_named_fresh_pair: 'зарегистрирована новая именованная пара'
};

const GO_TRANSITION_READINGS: Record<string, string> = {
  not_published: 'не опубликован',
  published: 'опубликован',
  unknown: 'неизвестно'
};

const GO_LIMIT_ALARMS: Record<string, string> = {
  not_evaluated: 'не проверяются',
  may_evaluate: 'могут проверяться',
  unknown: 'неизвестно'
};

const GO_STATUSES: Record<string, string> = {
  ready: 'готова',
  conflicted: 'конфликт',
  missing: 'нет данных',
  stale: 'устарела'
};

function goEffectLines(
  before: GoRegistrationView['effect'],
  after: GoRegistrationView['effect']
): DiffLine[] {
  if (!before && !after) {
    return [{ mark: 'warning', text: 'Эффект изменения не указан в предложении' }];
  }
  return [
    enumTransition('Переходный снимок', before?.transitionReading, after?.transitionReading, GO_TRANSITION_READINGS),
    enumTransition('Будильники лимитов', before?.limitAlarms, after?.limitAlarms, GO_LIMIT_ALARMS)
  ];
}

function goRegistrationDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = parseGoRegistration(beforeValue);
  const after = parseGoRegistration(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;

  const account = after.account ?? before.account;
  lines.push(
    account
      ? { mark: 'context', text: `Аккаунт Go: ${account}` }
      : { mark: 'warning', text: 'Аккаунт Go не указан в предложении' }
  );
  if (!(after.machineName ?? before.machineName)) {
    lines.push({ mark: 'warning', text: 'Имя машины не указано в предложении' });
  }
  lines.push(pollingTransitionLine('Машина опроса', before, after));

  const lifecycleLine = enumTransition(
    'Жизненный цикл пары',
    before.lifecycle,
    after.lifecycle,
    GO_LIFECYCLES
  );
  if (before.lifecycle === undefined && after.lifecycle === undefined) {
    lines.push({ mark: 'warning', text: 'Жизненный цикл пары не указан в предложении' });
  } else {
    if (lifecycleLine.mark === 'context') unchanged += 1;
    lines.push(lifecycleLine);
  }

  const statusRaw = after.status ?? before.status;
  if (statusRaw === undefined) {
    lines.push({ mark: 'warning', text: 'Состояние данных замера не указано в предложении' });
  } else {
    const statusLabel = lookupLabel(GO_STATUSES, statusRaw);
    lines.push(
      statusLabel
        ? { mark: 'context', text: `Состояние данных замера: ${statusLabel}` }
        : { mark: 'warning', text: 'Состояние данных замера: не распознано' }
    );
  }

  const blockers = after.blockers ?? before.blockers;
  if (blockers === undefined) {
    lines.push({ mark: 'warning', text: 'Блокировки не указаны в предложении' });
  } else if (blockers.length === 0) {
    lines.push({ mark: 'context', text: 'Блокировок нет' });
  } else {
    lines.push({ mark: 'warning', text: `Блокировки: ${blockers.length}` });
  }

  if (before.effect || after.effect) {
    lines.push(
      enumTransition(
        'Эффект регистрации',
        before.effect?.registration,
        after.effect?.registration,
        GO_REGISTRATION_EFFECTS
      )
    );
    lines.push(...goEffectLines(before.effect, after.effect));
    const effect = after.effect ?? before.effect;
    const keys: Array<[keyof GoRegistrationEffect, string]> = [
      ['auto', 'Авто'],
      ['delegates', 'делегаты'],
      ['nativeApproval', 'нативная привязка'],
      ['nativeExecution', 'нативный запуск'],
      ['routes', 'маршруты'],
      ['queuedWork', 'очередь']
    ];
    const kept: string[] = [];
    let unexpected = false;
    for (const [key, label] of keys) {
      const value = effect?.[key];
      if (value === 'unchanged') kept.push(label);
      else if (value !== undefined) unexpected = true;
    }
    if (kept.length) {
      lines.push({
        mark: unexpected ? 'warning' : 'context',
        text: `Не меняются: ${kept.join(', ')}`
      });
    }
    if (unexpected) {
      lines.push({
        mark: 'warning',
        text: 'В предложении есть иные изменения прав или маршрутов; проверьте чтение заново'
      });
    }
  } else {
    lines.push({ mark: 'warning', text: 'Эффект регистрации не указан в предложении' });
  }

  lines.push(...unaffectedScopeLines(after.affected ?? before.affected));

  const paid = after.paidReadiness ?? before.paidReadiness;
  const needsMeasure =
    after.nextSteps?.includes('fresh_named_measurement_before_paid_use') === true ||
    before.nextSteps?.includes('fresh_named_measurement_before_paid_use') === true;
  if (paid === 'not_established') {
    lines.push({
      mark: 'warning',
      text: needsMeasure
        ? 'Платная готовность не установлена: до платных ходов нужен свежий именованный замер'
        : 'Платная готовность не установлена'
    });
  } else if (!paid) {
    lines.push({ mark: 'context', text: 'Платная готовность: неизвестно' });
  } else {
    lines.push({ mark: 'context', text: 'Платная готовность: состояние не распознано' });
  }

  return { lines, unchanged };
}

interface GoLegacyScope {
  machineName?: string;
  harness?: string;
}

interface GoLegacyChat {
  machineName?: string;
  harness?: string;
}

interface GoLegacyRule {
  machineName?: string;
  harness?: string;
  groupKind?: string;
  providerGroup?: string;
  targetKind?: string;
  targetSubscription?: string;
  targetAccount?: string;
}

interface GoLegacySchedule {
  enabled?: boolean;
  willSuspend?: boolean;
}

interface GoLegacyAffected {
  complete?: boolean;
  chats?: GoLegacyChat[];
  rules?: GoLegacyRule[];
  schedules?: GoLegacySchedule[];
  chatsCount?: number;
  rulesCount?: number;
  schedulesCount?: number;
  enabledSchedulesCount?: number;
}

interface GoLegacyUnchanged {
  conversations?: boolean;
  routes?: boolean;
  queuedWork?: boolean;
  authorizations?: {
    ownerAuto?: string;
    delegateAccess?: string;
    delegateAuto?: string;
    nativeApproval?: string;
    nativeExecution?: string;
  };
}

interface GoLegacyView {
  account?: string;
  machineId?: string;
  machineName?: string;
  lifecycle?: string;
  savedPollingMachine?: string | null;
  status?: string;
  blockers?: unknown[];
  pendingWork?: string;
  workBlockers?: string[];
  legacyScopes?: GoLegacyScope[];
  affected?: GoLegacyAffected;
  freeBlocksTotal?: number;
  freeBlocksSpecified: boolean;
  effect?: GoRegistrationView['effect'];
  conversionEffect?: string;
  notPerformed?: unknown[];
  unchanged?: GoLegacyUnchanged;
  nextSteps?: string[];
  paidReadiness?: string;
  incomplete: string[];
  incompleteCount: number;
}

function parseLegacyScopes(value: unknown): GoLegacyScope[] | undefined {
  const list = optionalArray(value);
  if (!list) return undefined;
  return list.map((item) => {
    const raw = optionalRecord(item);
    return {
      machineName: optionalText(raw?.machine_name),
      harness: optionalText(raw?.harness)
    };
  });
}

function parseLegacyChats(value: unknown): GoLegacyChat[] | undefined {
  const list = optionalArray(value);
  if (!list) return undefined;
  return list.map((item) => {
    const raw = optionalRecord(item);
    return {
      machineName: optionalText(raw?.machine_name),
      harness: optionalText(raw?.harness)
    };
  });
}

function parseLegacyRules(value: unknown): GoLegacyRule[] | undefined {
  const list = optionalArray(value);
  if (!list) return undefined;
  return list.map((item) => {
    const raw = optionalRecord(item);
    return {
      machineName: optionalText(raw?.machine_name),
      harness: optionalText(raw?.harness),
      groupKind: optionalText(raw?.group_kind),
      providerGroup: optionalText(raw?.provider_group),
      targetKind: optionalText(raw?.target_kind),
      targetSubscription: optionalText(raw?.target_subscription),
      targetAccount: optionalText(raw?.target_account)
    };
  });
}

function parseLegacySchedules(value: unknown): GoLegacySchedule[] | undefined {
  const list = optionalArray(value);
  if (!list) return undefined;
  return list.map((item) => {
    const raw = optionalRecord(item);
    return {
      enabled: optionalBool(raw?.enabled),
      willSuspend: optionalBool(raw?.will_suspend)
    };
  });
}

function parseLegacyAffected(value: unknown): GoLegacyAffected | undefined {
  const raw = optionalRecord(value);
  if (!raw) return undefined;
  return {
    complete: optionalBool(raw.complete),
    chats: parseLegacyChats(raw.chats),
    rules: parseLegacyRules(raw.rules),
    schedules: parseLegacySchedules(raw.schedules),
    chatsCount: optionalCount(raw.chats_count),
    rulesCount: optionalCount(raw.rules_count),
    schedulesCount: optionalCount(raw.schedules_count),
    enabledSchedulesCount: optionalCount(raw.enabled_schedules_count)
  };
}

function parseLegacyUnchanged(value: unknown): GoLegacyUnchanged | undefined {
  const raw = optionalRecord(value);
  if (!raw) return undefined;
  const auth = optionalRecord(raw.authorizations);
  return {
    conversations: optionalBool(raw.conversations),
    routes: optionalBool(raw.routes),
    queuedWork: optionalBool(raw.queued_work),
    authorizations: auth
      ? {
          ownerAuto: optionalText(auth.owner_auto),
          delegateAccess: optionalText(auth.delegate_access),
          delegateAuto: optionalText(auth.delegate_auto),
          nativeApproval: optionalText(auth.native_approval),
          nativeExecution: optionalText(auth.native_execution)
        }
      : undefined
  };
}

function parseGoLegacyConversion(value: unknown): GoLegacyView {
  const raw = optionalRecord(value) ?? {};
  const carry = optionalRecord(raw.carry_over);
  const freeBlocks = optionalRecord(carry?.free_blocks);
  const effect = parseRegistrationEffect(raw.effect);
  return {
    account: optionalText(raw.account),
    machineId: optionalText(raw.machine_id),
    machineName: optionalText(raw.machine_name),
    lifecycle: optionalText(raw.lifecycle),
    savedPollingMachine: savedMachineRef(raw.saved_polling_machine_id),
    status: optionalText(raw.status),
    blockers: optionalArray(raw.blockers),
    pendingWork: optionalText(raw.pending_work),
    workBlockers: optionalArray(raw.work_blockers)?.filter(
      (item): item is string => typeof item === 'string'
    ),
    legacyScopes: parseLegacyScopes(raw.legacy_scopes),
    affected: parseLegacyAffected(raw.affected),
    freeBlocksTotal: optionalCount(freeBlocks?.total),
    freeBlocksSpecified: Boolean(
      freeBlocks && Object.prototype.hasOwnProperty.call(freeBlocks, 'total')
    ),
    effect,
    conversionEffect: optionalText(optionalRecord(raw.effect)?.conversion),
    notPerformed: optionalArray(raw.not_performed),
    unchanged: parseLegacyUnchanged(raw.unchanged),
    nextSteps: optionalArray(raw.next_steps)?.filter(
      (item): item is string => typeof item === 'string'
    ),
    paidReadiness: optionalText(raw.paid_readiness),
    incomplete: optionalStringList(raw.incomplete) ?? [],
    incompleteCount: optionalArray(raw.incomplete)?.length ?? 0
  };
}

const GO_LEGACY_CONVERSIONS: Record<string, string> = {
  not_converted: 'не переведена',
  converted_named_pair: 'переведена в именованную пару',
  already_named: 'уже именованная пара'
};

const GO_PENDING_WORK: Record<string, string> = {
  not_detected: 'не обнаружена',
  present: 'обнаружена',
  unknown: 'неизвестно'
};

const GO_WORK_BLOCKERS: Record<string, string> = {
  poll_in_flight: 'идёт опрос',
  turn_in_flight: 'идёт ход',
  command_in_flight: 'идёт команда',
  input_in_flight: 'идёт ввод',
  schedule_in_flight: 'идёт запуск расписания'
};

const GO_NOT_PERFORMED: Record<string, string> = {
  recovery: 'восстановление',
  legacy_poller_shutdown: 'прекращение старого опроса',
  measurement_start: 'запуск замеров',
  native_pair_grant: 'нативная привязка',
  auto_or_delegate_grant: 'Авто и доступ делегатов',
  subscription_continuity_confirmation: 'подтверждение непрерывности подписки'
};

function legacyRuleText(rule: GoLegacyRule): string {
  const group =
    rule.groupKind === 'prefix'
      ? 'группа по префиксу'
      : rule.groupKind === 'native'
        ? 'родная группа'
        : 'группа';
  const provider = rule.providerGroup ? ` ${rule.providerGroup}` : '';
  const target =
    rule.targetKind === 'pair' ? 'пара' : rule.targetKind === 'outside' ? 'вне пары' : 'цель';
  const extras: string[] = [];
  if (rule.targetSubscription) extras.push(`подписка ${rule.targetSubscription}`);
  if (rule.targetAccount) extras.push(`аккаунт ${rule.targetAccount}`);
  return `${rule.machineName ?? 'машина не указана'} · ${harnessLabel(rule.harness)} · ${group}${provider} → ${target}${
    extras.length ? ` (${extras.join(', ')})` : ''
  }`;
}

function legacyAffectedLines(affected: GoLegacyAffected | undefined): DiffLine[] {
  if (!affected) {
    return [
      {
        mark: 'warning',
        text: 'Охват не указан: в предложении нет данных о чатах, правилах и расписаниях'
      }
    ];
  }
  const lines: DiffLine[] = [];
  if (affected.complete === false) {
    lines.push({
      mark: 'warning',
      text: 'Охват неполный: полный состав чатов, правил и расписаний скрыт или не передан; ниже только видимые счётчики'
    });
    const hasCounts = [
      affected.chatsCount,
      affected.rulesCount,
      affected.schedulesCount,
      affected.enabledSchedulesCount
    ].some((value) => value !== undefined);
    lines.push(
      hasCounts
        ? {
            mark: 'context',
            text: `Видимая часть охвата: чаты — ${countText(affected.chatsCount)}, правила — ${countText(affected.rulesCount)}, расписания — ${countText(affected.schedulesCount)} (включено ${countText(affected.enabledSchedulesCount)})`
          }
        : { mark: 'warning', text: 'Видимые счётчики охвата не переданы' }
    );
    return lines;
  }
  if (affected.complete !== true) {
    lines.push({ mark: 'warning', text: 'Полнота охвата не указана в предложении' });
  }

  if (!affected.chats) {
    lines.push({ mark: 'warning', text: 'Список затронутых чатов не передан в предложении' });
  } else if (affected.chats.length === 0) {
    lines.push({ mark: 'context', text: 'Затронутые чаты: нет' });
  } else {
    lines.push({ mark: 'context', text: `Затронутые чаты: ${affected.chats.length}` });
    for (const chat of affected.chats) {
      if (chat.machineName || chat.harness) {
        lines.push({
          mark: 'context',
          text: `Чат: ${chat.machineName ?? 'машина не указана'} · ${harnessLabel(chat.harness)}`
        });
      } else {
        lines.push({ mark: 'warning', text: 'Один из затронутых чатов не распознан' });
      }
    }
  }

  if (!affected.rules) {
    lines.push({ mark: 'warning', text: 'Список затронутых правил не передан в предложении' });
  } else if (affected.rules.length === 0) {
    lines.push({ mark: 'context', text: 'Затронутые правила: нет' });
  } else {
    lines.push({ mark: 'context', text: `Затронутые правила: ${affected.rules.length}` });
    for (const rule of affected.rules) {
      if (
        !rule.machineName &&
        !rule.harness &&
        !rule.groupKind &&
        !rule.targetKind &&
        !rule.providerGroup
      ) {
        lines.push({ mark: 'warning', text: 'Одно из затронутых правил не распознано' });
      } else {
        lines.push({ mark: 'context', text: `Правило: ${legacyRuleText(rule)}` });
      }
    }
  }

  if (!affected.schedules) {
    lines.push({ mark: 'warning', text: 'Список затронутых расписаний не передан в предложении' });
  } else if (affected.schedules.length === 0) {
    lines.push({ mark: 'context', text: 'Затронутые расписания: нет' });
  } else {
    let enabled = 0;
    let enabledKnown = true;
    let suspended = 0;
    let suspendedKnown = true;
    for (const schedule of affected.schedules) {
      if (schedule.enabled === undefined) enabledKnown = false;
      else if (schedule.enabled) enabled += 1;
      if (schedule.willSuspend === undefined) suspendedKnown = false;
      else if (schedule.willSuspend) suspended += 1;
    }
    const enabledText = enabledKnown ? String(enabled) : 'неизвестно';
    const suspendedText = suspendedKnown ? String(suspended) : 'неизвестно';
    lines.push({
      mark: suspended > 0 ? 'warning' : 'context',
      text: `Затронутые расписания: всего ${affected.schedules.length}; включённых — ${enabledText}; будут приостановлены — ${suspendedText}`
    });
  }
  return lines;
}

function goLegacyConversionDiff(beforeValue: unknown, afterValue: unknown): DiffResult {
  const before = parseGoLegacyConversion(beforeValue);
  const after = parseGoLegacyConversion(afterValue);
  const lines: DiffLine[] = [];
  let unchanged = 0;

  const account = after.account ?? before.account;
  lines.push(
    account
      ? { mark: 'context', text: `Аккаунт Go: ${account}` }
      : { mark: 'warning', text: 'Аккаунт Go не указан в предложении' }
  );
  if (!(after.machineName ?? before.machineName)) {
    lines.push({ mark: 'warning', text: 'Имя машины не указано в предложении' });
  }
  lines.push(pollingTransitionLine('Машина опроса', before, after));
  const lifecycleLine = enumTransition(
    'Жизненный цикл пары',
    before.lifecycle,
    after.lifecycle,
    GO_LIFECYCLES
  );
  if (before.lifecycle === undefined && after.lifecycle === undefined) {
    lines.push({ mark: 'warning', text: 'Жизненный цикл пары не указан в предложении' });
  } else {
    if (lifecycleLine.mark === 'context') unchanged += 1;
    lines.push(lifecycleLine);
  }

  const scopes = before.legacyScopes ?? after.legacyScopes;
  if (scopes === undefined) {
    lines.push({ mark: 'warning', text: 'Прежние области учёта не указаны в предложении' });
  } else if (scopes.length === 0) {
    lines.push({ mark: 'context', text: 'Прежние области учёта: нет' });
  } else {
    lines.push({ mark: 'context', text: `Прежние области учёта: ${scopes.length}` });
    for (const scope of scopes) {
      if (scope.machineName || scope.harness) {
        lines.push({
          mark: 'context',
          text: `Прежняя область: ${scope.machineName ?? 'машина не указана'} · ${harnessLabel(scope.harness)}`
        });
      } else {
        lines.push({ mark: 'warning', text: 'Одна из прежних областей учёта не распознана' });
      }
    }
  }

  const beforeIncomplete =
    before.affected?.complete === false || before.incompleteCount > 0;
  const afterIncomplete =
    after.affected?.complete === false || after.incompleteCount > 0;
  let affectedForDisplay: GoLegacyAffected | undefined;
  if (beforeIncomplete || afterIncomplete) {
    const incompleteCandidate =
      after.affected?.complete === false
        ? after.affected
        : before.affected?.complete === false
          ? before.affected
          : afterIncomplete
            ? after.affected
            : before.affected;
    affectedForDisplay = incompleteCandidate
      ? { ...incompleteCandidate, complete: false }
      : { complete: false };
  } else {
    affectedForDisplay = after.affected ?? before.affected;
  }
  lines.push(...legacyAffectedLines(affectedForDisplay));

  const pendingRaw = after.pendingWork ?? before.pendingWork;
  const pendingLabel = lookupLabel(GO_PENDING_WORK, pendingRaw);
  if (!pendingRaw) {
    lines.push({ mark: 'warning', text: 'Незавершённая работа: не указана в предложении' });
  } else if (!pendingLabel) {
    lines.push({ mark: 'warning', text: 'Незавершённая работа: состояние не распознано' });
  } else if (pendingRaw === 'present') {
    const blockers = after.workBlockers ?? before.workBlockers;
    const labels = (blockers ?? [])
      .map((code) => lookupLabel(GO_WORK_BLOCKERS, code))
      .filter((label): label is string => Boolean(label));
    lines.push({
      mark: 'warning',
      text: `Незавершённая работа: обнаружена${labels.length ? ` (${labels.join(', ')})` : ''}`
    });
    if (blockers !== undefined && labels.length < blockers.length) {
      lines.push({ mark: 'warning', text: 'Часть причин незавершённой работы не распознана' });
    }
  } else {
    lines.push({ mark: 'context', text: `Незавершённая работа: ${pendingLabel}` });
  }

  const freeTotal = after.freeBlocksSpecified
    ? after.freeBlocksTotal
    : before.freeBlocksTotal;
  lines.push(
    freeTotal === undefined
      ? { mark: 'warning', text: 'Перенос бесплатных запретов не указан в предложении' }
      : { mark: 'context', text: `Перенос бесплатных запретов: ${countText(freeTotal)}` }
  );

  if (before.effect || after.effect) {
    lines.push(
      enumTransition(
        'Перевод пары',
        before.conversionEffect,
        after.conversionEffect,
        GO_LEGACY_CONVERSIONS
      )
    );
    lines.push(...goEffectLines(before.effect, after.effect));
  } else {
    lines.push({ mark: 'warning', text: 'Эффект перевода не указан в предложении' });
  }

  let paidListed = false;
  const notPerformed = after.notPerformed ?? before.notPerformed;
  if (!notPerformed) {
    lines.push({ mark: 'warning', text: 'Список невыполняемых действий не указан в предложении' });
  } else {
    const labels: string[] = [];
    let unknown = 0;
    for (const raw of notPerformed) {
      if (raw === 'paid_readiness') {
        paidListed = true;
        continue;
      }
      const label = typeof raw === 'string' ? lookupLabel(GO_NOT_PERFORMED, raw) : undefined;
      if (label) labels.push(label);
      else unknown += 1;
    }
    if (labels.length) {
      lines.push({ mark: 'context', text: `Не выполняется: ${labels.join(', ')}` });
    }
    if (unknown > 0) {
      lines.push({ mark: 'warning', text: 'В списке невыполняемых действий есть нераспознанные пункты' });
    }
    if (!labels.length && unknown === 0 && !paidListed) {
      lines.push({ mark: 'context', text: 'Невыполняемые действия: список пуст' });
    }
  }

  const unchangedValue = after.unchanged ?? before.unchanged;
  if (!unchangedValue) {
    lines.push({
      mark: 'warning',
      text: 'Неизменность чатов, маршрутов, очереди и прав доступа не указана в предложении'
    });
  } else {
    const flagEntries: Array<[keyof GoLegacyUnchanged, string]> = [
      ['conversations', 'чаты'],
      ['routes', 'маршруты'],
      ['queuedWork', 'очередь']
    ];
    const parts: string[] = [];
    let allSame = true;
    for (const [key, label] of flagEntries) {
      const value = unchangedValue[key];
      if (value === undefined) {
        allSame = false;
        parts.push(`${label} — не указано`);
      } else {
        if (!value) allSame = false;
        parts.push(`${label} — ${value ? 'без изменений' : 'меняются'}`);
      }
    }
    lines.push({
      mark: allSame ? 'context' : 'warning',
      text: `Сохранение: ${parts.join('; ')}`
    });

    const auth = unchangedValue.authorizations;
    if (!auth) {
      lines.push({ mark: 'warning', text: 'Изменение прав доступа не указано в предложении' });
    } else {
      const authEntries: Array<[keyof NonNullable<GoLegacyUnchanged['authorizations']>, string]> = [
        ['ownerAuto', 'Авто владельца'],
        ['delegateAccess', 'доступ делегатов'],
        ['delegateAuto', 'Авто делегатов'],
        ['nativeApproval', 'нативная привязка'],
        ['nativeExecution', 'нативный запуск']
      ];
      const authParts: string[] = [];
      let authSame = true;
      for (const [key, label] of authEntries) {
        const value = auth[key];
        if (value === undefined) {
          authSame = false;
          authParts.push(`${label} — не указано`);
        } else if (value === 'unchanged') {
          authParts.push(`${label} — без изменений`);
        } else {
          authSame = false;
          authParts.push(`${label} — состояние не распознано`);
        }
      }
      lines.push({
        mark: authSame ? 'context' : 'warning',
        text: `Права доступа: ${authParts.join('; ')}`
      });
    }
  }

  const paid = after.paidReadiness ?? before.paidReadiness;
  const needsMeasure = after.nextSteps?.includes('fresh_named_measurement_before_paid_use') === true;
  if (paid === 'not_established' || paidListed) {
    lines.push({
      mark: 'warning',
      text: needsMeasure
        ? 'Платная готовность не устанавливается: до платных ходов нужен свежий именованный замер'
        : 'Платная готовность не устанавливается'
    });
  } else if (!paid) {
    lines.push({ mark: 'context', text: 'Платная готовность: неизвестно' });
  } else {
    lines.push({ mark: 'context', text: 'Платная готовность: состояние не распознано' });
  }

  return { lines, unchanged };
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
  go_native_pair: 'Связка профиля Go',
  go_permissions: 'Права аккаунта Go',
  go_registration: 'Регистрация именованной пары Go',
  go_legacy_conversion: 'Перевод прежнего входа Go',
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
  'opencode_catalog',
  'go_native_pair',
  'go_permissions',
  'go_registration',
  'go_legacy_conversion'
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
    case 'go_native_pair':
      diff = goNativePairDiff(top.before, top.after);
      break;
    case 'go_permissions':
      diff = goPermissionsDiff(top.before, top.after);
      break;
    case 'go_registration':
      diff = goRegistrationDiff(top.before, top.after);
      break;
    case 'go_legacy_conversion':
      diff = goLegacyConversionDiff(top.before, top.after);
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
      return { word: 'отклонено', tone: 'danger', detail: 'Решение отклонено; ничего не изменено.' };
    case 'setting_changed':
      return {
        word: 'настройка изменилась',
        tone: 'warning',
        detail: 'Нужны свежие данные: прочитайте настройку заново и предложите изменение снова.'
      };
    case 'expired':
      return {
        word: 'истекло',
        tone: 'quiet',
        detail: 'Срок истёк, ничего не изменено; для новой попытки нужны свежие данные.'
      };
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
