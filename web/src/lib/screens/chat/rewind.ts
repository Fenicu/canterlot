// «Откатить сюда»: где предлагается действие и как лист и строка отката называют то, что знают.
import type { components } from '#lib/api/generated/openapi.js';
import type { Returned } from '#lib/composer/returned.js';
import { fmt } from '#lib/format/ru.js';
import type { RewindState } from '#lib/stores/rewinds.svelte.js';
import type { InputView } from '#lib/stores/inputs.js';
import { branchableInput, branchingAllowed, shortCommit } from './branch.js';

export const REWIND_LABEL = 'Откатить сюда';

/** Те же сообщения, что и для ветки, кроме уже скрытых; остальное решает предпросмотр хаба. */
export function rewindableInput(input: InputView): boolean {
  return branchableInput(input) && !input.rewoundBy;
}

/** Боковой чат не откатывается, а в служебном разговоре облачных карточек ходов нет. */
export const rewindingAllowed = branchingAllowed;

export function hiddenLine(count: number): string {
  return `${fmt.plural(count, ['Скроется', 'Скроются', 'Скроется'])} ${count} ${fmt.plural(count, ['сообщение или ответ', 'сообщения и ответа', 'сообщений и ответов'])}`;
}

/** Факты git за ход сообщения и позже; без коммитов и файлов строка не нужна. */
export function gitLine(git: components['schemas']['GitSummary']): string {
  const parts: string[] = [];
  if (git.commits.length > 0)
    parts.push(`${git.commits.length} ${fmt.plural(git.commits.length, ['коммит', 'коммита', 'коммитов'])}`);
  if (git.files_count > 0)
    parts.push(`${git.files_count} ${fmt.plural(git.files_count, ['файл', 'файла', 'файлов'])}`);
  if (git.partial) parts.push(parts.length > 0 ? 'частично' : 'сведения есть только частично');
  return parts.length > 0 ? `Git: ${parts.join(' · ')}` : '';
}

export function commitLine(commit: components['schemas']['GitCommit']): string {
  return `${shortCommit(commit.sha)} ${commit.subject}`;
}

export function historyTitle(rewind: { excerptBytes: number; truncated: boolean }): string {
  const parts = ['История для агента', fmt.bytes(rewind.excerptBytes)];
  if (rewind.truncated) parts.push('начало опущено');
  return parts.join(' · ');
}

export function stateLine(state: RewindState): string {
  if (state === 'pending') return 'История ещё не отправлена агенту: откат можно вернуть';
  if (state === 'undone') return 'Откат отменён';
  return 'Откат вступил в силу';
}

const MARKER_TEXT_LIMIT = 80;

export function markerTitle(text: string | null): string {
  const flat = (text ?? '').replace(/\s+/g, ' ').trim();
  if (text === null) return 'Откат к сообщению';
  if (!flat) return 'Откат к сообщению без текста';
  const short = flat.length > MARKER_TEXT_LIMIT ? `${flat.slice(0, MARKER_TEXT_LIMIT).trimEnd()}…` : flat;
  return `Откат к сообщению «${short}»`;
}

type RestoreAttachment = components['schemas']['RestoreAttachment'];

/** Что вернуть в поле ввода: пересланные из другой сессии файлы приложить нельзя. */
export function returnedOf(text: string, attachments: readonly RestoreAttachment[]): Returned {
  return {
    text,
    attachments: attachments
      .filter((file) => file.owned)
      .map((file) => ({ id: file.attachment_id, name: file.name, size: file.size }))
  };
}

export function foreignNote(attachments: readonly RestoreAttachment[]): string {
  const names = attachments.filter((file) => !file.owned).map((file) => file.name);
  return names.length > 0 ? `Из другой сессии, не приложатся: ${names.join(', ')}` : '';
}
