// Команда оболочки: Bash у Claude Code, bash у OpenCode, commandExecution у Codex.
import { list, str } from '../json';
import { clip, firstLine } from '../copy';
import { bareArgument, callOutcome, type Outcome } from '../outcome';
import { formatCommand } from '../shell';
import { layoutCommand, type ShellRow } from '../shellLayout';
import type { CardCall, CardLogic } from '../types';

export interface ShellData {
  /** Команда как её написал агент: её копирует кнопка. */
  command: string;
  /** Команда для показа: длинная строка разложена по операторам. */
  formatted: string;
  /** Строки для показа с языком каждой: обёртки раскрыты, тела интерпретаторов размечены. */
  rows: ShellRow[];
  /** Пояснение агента к команде (Claude Code). */
  description: string;
  cwd: string;
  /** Запущена в фоне: её вывод придёт позже отдельным инструментом. */
  background: boolean;
  /** Текст вызова пришёл целиком: команду можно копировать как полную. */
  complete: boolean;
  outcome: Outcome;
}

/**
 * Текст вызова известен целиком: история отдаёт только его начало, а поток — пришедшее.
 * По оборванному началу нельзя копировать команду как полную и нельзя связывать строку
 * с карточкой разрешения.
 */
export function callTextWhole(call: Pick<CardCall, 'partial' | 'block'>): boolean {
  return !call.partial && !call.block.truncated;
}

/** Codex старых версий передаёт команду списком: `["bash", "-lc", "…"]`. */
function commandOf(value: unknown): string {
  if (typeof value === 'string') return value;
  const parts = list(value as never).filter((part): part is string => typeof part === 'string');
  if (parts.length >= 3 && /(?:^|\/)(?:ba|z)?sh$/.test(parts[0]!) && /^-\w*c$/.test(parts[1]!)) return parts.slice(2).join(' ');
  return parts.join(' ');
}

/**
 * Codex и OpenCode кладут в текст вызова саму команду, Claude Code — вход JSON.
 * Пока вызов идёт, текста нет: команду даёт сводка воркера.
 */
export function shellCommand(call: CardCall): string {
  if (call.hasInput) return commandOf(call.input.command ?? call.input.cmd).trim();
  const final = call.block.state === 'final' || call.block.state === 'incomplete';
  const raw = final ? call.block.text.trim() : '';
  return raw || bareArgument(call.argument);
}

export const shell: CardLogic<ShellData> = {
  label: 'Команда',
  parse(call) {
    const command = shellCommand(call);
    if (!command) return null;
    const input = call.hasInput ? call.input : {};
    return {
      command,
      formatted: formatCommand(command),
      rows: layoutCommand(command) ?? formatCommand(command).split('\n').map((text) => ({ text, lang: 'bash' })),
      description: str(input.description).trim(),
      cwd: str(input.cwd) || str(input.workdir) || str(input.workingDirectory),
      background: input.run_in_background === true,
      complete: callTextWhole(call),
      outcome: callOutcome(call)
    };
  },
  summary: (_call, data) => (data.description ? clip(data.description, 90) : `Команда: ${clip(firstLine(data.command), 90)}`)
};
