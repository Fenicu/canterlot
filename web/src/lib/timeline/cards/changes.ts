// Сводка изменений запроса на слияние и разбора разницы: только по фактическим полям ответа.
import { fmt } from '#lib/format/ru.js';
import { clip } from './copy';

export interface ChangesSummary {
  additions: number | null;
  deletions: number | null;
  files: number | null;
  /** Число файлов — нижняя граница из `5+`. */
  filesPlus: boolean;
  /** Сколько файлов реально пришло в списке или разборе. */
  shown: number | null;
  /** Всего файлов больше показанных либо список оборван. */
  partial: boolean;
  /** Статистика строк неполная: часть файлов без неё. */
  statsPartial: boolean;
  notes: string[];
}

const MAX_DIFF_CHARS = 200_000;
const MAX_DIFF_LINES = 20_000;

export function emptyChanges(): ChangesSummary {
  return { additions: null, deletions: null, files: null, filesPlus: false, shown: null, partial: false, statsPartial: false, notes: [] };
}

export function parseChangesCount(value: unknown): { files: number | null; plus: boolean } {
  if (typeof value === 'number' && Number.isFinite(value) && value >= 0) return { files: Math.trunc(value), plus: false };
  if (typeof value !== 'string') return { files: null, plus: false };
  const match = /^(\d+)(\+)?$/.exec(value.trim());
  if (!match) return { files: null, plus: false };
  return { files: Number.parseInt(match[1]!, 10), plus: Boolean(match[2]) };
}

export function diffCounts(text: string): { files: number; additions: number; deletions: number; partial: boolean } {
  const bounded = text.length > MAX_DIFF_CHARS ? text.slice(0, MAX_DIFF_CHARS) : text;
  const lines = bounded.split('\n');
  const partial = text.length > MAX_DIFF_CHARS || lines.length > MAX_DIFF_LINES;
  const kept = lines.slice(0, MAX_DIFF_LINES);
  let files = 0;
  let plusHeaders = 0;
  let additions = 0;
  let deletions = 0;
  for (const line of kept) {
    if (line.startsWith('diff --git ')) files += 1;
    else if (line.startsWith('+++ ') && line.trim() !== '+++ /dev/null') plusHeaders += 1;
    if (line.startsWith('+') && !line.startsWith('+++ ')) additions += 1;
    else if (line.startsWith('-') && !line.startsWith('--- ')) deletions += 1;
  }
  return { files: files > 0 ? files : plusHeaders, additions, deletions, partial };
}

export function changesText(changes: ChangesSummary): string {
  const parts: string[] = [];
  if (changes.additions !== null) parts.push(`+${fmt.number(changes.additions)}`);
  if (changes.deletions !== null) parts.push(`−${fmt.number(changes.deletions)}`);
  if (changes.files !== null) {
    parts.push(`${fmt.number(changes.files)}${changes.filesPlus ? '+' : ''} ${fmt.plural(changes.files, ['файл', 'файла', 'файлов'])}`);
  }
  return parts.join(' · ');
}

export function changesNotes(changes: ChangesSummary): string[] {
  const notes = [...changes.notes];
  if (changes.partial && changes.shown !== null) {
    if (changes.filesPlus && changes.files !== null) notes.unshift(`показаны не все файлы: ${changes.shown} из ${fmt.number(changes.files)}+`);
    else if (changes.files !== null) notes.unshift(`показаны ${changes.shown} из ${fmt.number(changes.files)}`);
    else notes.unshift(`показаны ${changes.shown}, всего неизвестно`);
  }
  if (changes.statsPartial) notes.push('часть файлов без статистики');
  return notes;
}

export function changesPresent(changes: ChangesSummary): boolean {
  return changes.additions !== null || changes.deletions !== null || changes.files !== null;
}

/** Общий хвост сводки списков: известное всего или честное «всего неизвестно». */
export function partialListNote(shown: number, total: number | null): string {
  return total !== null ? `показаны ${shown} из ${fmt.number(total)}` : `показаны ${shown}, всего неизвестно`;
}

/** Безопасная короткая строка из ответа: без переводов строк, query-строк URL и явных секретов. */
export function cleanDetail(raw: string, max = 60): string {
  let text = raw.replace(/\s+/g, ' ').trim().slice(0, 256);
  text = text.replace(/([a-z][a-z0-9+.-]*:\/\/)[^\s/@:]+(?::[^\s/@]*)?@/gi, '$1');
  text = text.replace(/([a-z][a-z0-9+.-]*:\/\/[^\s?#]*)(?:[?#][^\s]*)?/gi, '$1');
  const credentials = /\b(password|passwd|secret|token|api[_-]?key|authorization)\b\s*[:=]/i.exec(text);
  if (credentials) text = `${text.slice(0, credentials.index)}${credentials[1]}: …`;
  return clip(text, max);
}
