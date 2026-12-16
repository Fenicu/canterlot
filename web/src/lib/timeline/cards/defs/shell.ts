// Команда оболочки: Bash у Claude Code, bash у OpenCode, commandExecution у Codex.
import { stripAnsi } from '#lib/render/ansi.js';
import { cleanToolOutput, isLaunchResult } from '#lib/timeline/present.js';
import { list, str, type JsonObject } from '../json';
import { clip, firstLine } from '../copy';
import { nativeEvidenceIncomplete, parseExecutionSummaries, type ExecutionSummary } from '../executionSummary';
import { bareArgument, callOutcome, type Outcome } from '../outcome';
import { formatCommand } from '../shell';
import { layoutCommand, type ShellRow } from '../shellLayout';
import type { CardCall, CardLogic } from '../types';

export interface ShellData {
  /** Команда для показа и сводки: края обрезаны. */
  command: string;
  /** Точная команда из текста вызова для копирования; `null` — команда известна только сводкой воркера. */
  copy: string | null;
  /** Команда для показа: длинная строка разложена по операторам. */
  formatted: string;
  /** Строки для показа с языком каждой: обёртки раскрыты, тела интерпретаторов размечены. */
  rows: ShellRow[];
  /** Пояснение агента к команде (Claude Code). */
  description: string;
  cwd: string;
  /** Запущена в фоне: её вывод придёт позже отдельным инструментом. */
  background: boolean;
  outcome: Outcome;
  /** Компактная сводка настоящего вывода команды; пусто, если доказательств результата нет. */
  summaries: ExecutionSummary[];
}

/**
 * Текст вызова известен целиком: блок завершён, история не оборвала и не обрезала текст,
 * и в нём есть сама команда строкой. Сводка воркера и список argv — не исходный текст
 * оболочки: по ним нельзя ни копировать, ни связывать строку с карточкой разрешения.
 */
export function callTextWhole(
  call: Pick<CardCall, 'partial' | 'block' | 'hasInput' | 'input'>
): boolean {
  if (call.block.state !== 'final' || call.partial || call.block.truncated) return false;
  if (call.block.text.trim().length === 0) return false;
  return !call.hasInput || stringCommand(call.input) !== null;
}

/** Команда пришла из вызова одной строкой. */
function stringCommand(input: JsonObject): string | null {
  const value = input.command ?? input.cmd;
  return typeof value === 'string' ? value : null;
}

/** Codex старых версий передаёт команду списком: `["bash", "-lc", "…"]`. */
function commandOf(value: unknown): string {
  if (typeof value === 'string') return value;
  const parts = list(value as never).filter((part): part is string => typeof part === 'string');
  if (parts.length >= 3 && /(?:^|\/)(?:ba|z)?sh$/.test(parts[0]!) && /^-\w*c$/.test(parts[1]!)) return parts.slice(2).join(' ');
  return parts.join(' ');
}

/**
 * Команда для показа (обрезанная по краям) и её точный исходный текст для копирования:
 * ведущий пробел и хвостовой перевод строки в команде значат, поэтому копия их сохраняет.
 * Список argv границы аргументов теряет при склейке: показываем его как раньше, но не копируем.
 */
function commandSource(call: CardCall): { command: string; copy: string | null } {
  const whole = callTextWhole(call);
  if (call.hasInput) {
    const exact = stringCommand(call.input);
    const command = (exact ?? commandOf(call.input.command ?? call.input.cmd)).trim();
    return { command, copy: whole && exact !== null && command ? exact : null };
  }
  const final = call.block.state === 'final' || call.block.state === 'incomplete';
  const raw = final ? call.block.text : '';
  if (raw.trim()) return { command: raw.trim(), copy: whole ? raw : null };
  return { command: bareArgument(call.argument), copy: null };
}

/**
 * Codex и OpenCode кладут в текст вызова саму команду, Claude Code — вход JSON.
 * Пока вызов идёт, текста нет: команду даёт сводка воркера.
 */
export function shellCommand(call: CardCall): string {
  return commandSource(call).command;
}

/**
 * Вывод для разбора сводки: берём завершённый блок результата без внешнего trim,
 * чтобы не потерять значимые ведущие пробелы строк (например, первую колонку git status).
 * Незавершённый, обрезанный или с дырами ревизий блок помечает сводку как фрагмент.
 */
function summaryOutput(call: CardCall): { text: string; incomplete: boolean } {
  const result = call.result;
  if (!result || result.state === 'streaming' || isLaunchResult(result)) return { text: '', incomplete: true };
  const text = cleanToolOutput(stripAnsi(result.text));
  const incomplete = nativeEvidenceIncomplete({
    block: call.block,
    result,
    partial: call.partial,
    interrupted: call.state === 'interrupted'
  });
  return { text, incomplete };
}

export const shell: CardLogic<ShellData> = {
  label: 'Команда',
  parse(call) {
    const { command, copy } = commandSource(call);
    if (!command) return null;
    const input = call.hasInput ? call.input : {};
    const outcome = callOutcome(call);
    const failed = outcome.denied || outcome.failed || (outcome.exit !== null && outcome.exit !== 0) || call.state === 'error';
    const succeeded = call.state === 'done' && !failed && (outcome.exit === 0 || outcome.exit === null);
    const parsed = summaryOutput(call);
    return {
      command,
      copy,
      formatted: formatCommand(command),
      rows: layoutCommand(command) ?? formatCommand(command).split('\n').map((text) => ({ text, lang: 'bash' })),
      description: str(input.description).trim(),
      cwd: str(input.cwd) || str(input.workdir) || str(input.workingDirectory),
      background: input.run_in_background === true,
      outcome,
      summaries: parseExecutionSummaries(parsed.text, { command, failed, succeeded, incomplete: parsed.incomplete })
    };
  },
  summary: (_call, data) => (data.description ? clip(data.description, 90) : `Команда: ${clip(firstLine(data.command), 90)}`)
};
