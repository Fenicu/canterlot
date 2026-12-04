// «Ветка отсюда»: где предлагается действие и как лист называет базу и историю.
import type { components } from '#lib/api/generated/openapi.js';
import { fmt } from '#lib/format/ru.js';
import type { InputView } from '#lib/stores/inputs.js';

export const BRANCH_LABEL = 'Ветка отсюда';

/** Только доставленное сообщение самого владельца: у ожидающего нет места в ленте. */
export function branchableInput(input: InputView): boolean {
  return !input.origin && input.id !== null && input.state === 'accepted' && input.feedSeq !== null;
}

/** Боковой чат ветвить нельзя, а в служебном разговоре облачных карточек ходов нет. */
export function branchingAllowed(
  detail: { side_of?: unknown; harness?: unknown } | null | undefined
): boolean {
  if (!detail || detail.side_of) return false;
  return (detail.harness as { id?: string } | undefined)?.id !== 'cloud';
}

export function shortCommit(commit: string): string {
  return commit.slice(0, 7);
}

export function baseLine(base: components['schemas']['BranchBase']): string {
  // Каталог не под git: ветка остаётся в нём же, поэтому и коммита нет.
  if (base.source === 'no_git') return 'Каталог не под git: ветка будет работать в том же каталоге, что и исходная сессия';
  const sha = base.commit ? shortCommit(base.commit) : '';
  if (base.source === 'message') return `Код на момент этого сообщения · ${sha}`;
  // Копию источника убрали вместе с веткой: хаб берёт последний известный коммит сессии.
  if (sha) return `Последнее известное состояние сессии · ${sha}`;
  return base.branch ? `Текущее состояние ветки ${base.branch}` : 'Текущее состояние репозитория';
}

export function excerptTitle(preview: { excerpt_bytes: number; truncated: boolean }): string {
  const parts = ['История до сообщения', fmt.bytes(preview.excerpt_bytes)];
  if (preview.truncated) parts.push('начало опущено');
  return parts.join(' · ');
}
