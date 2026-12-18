// «Ветка отсюда»: где предлагается действие и как лист называет базу и историю.
import type { components } from '#lib/api/generated/openapi.js';
import { fmt } from '#lib/format/ru.js';
import type { InputView } from '#lib/stores/inputs.js';
import { goBindingOf } from '#lib/goBinding.js';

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
  if (goBindingOf(detail).account) return false;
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

export type BranchPreviewRequest = { harness: string; model: string };

export type BranchPreviewLoaderOptions<P> = {
  fetch: (request: BranchPreviewRequest) => Promise<P>;
  apply: (preview: P) => void;
  /** Новая пара принята в пересчёт: прежний ответ к ней уже не относится. */
  begin?: (request: BranchPreviewRequest) => void;
  fail?: (error: unknown, request: BranchPreviewRequest) => void;
  delayMs?: number;
};

/**
 * Пересчёт предпросмотра при смене агента или модели.
 * Пауза склеивает быстрые нажатия, а номер запроса не даёт старому ответу
 * переписать более новый: ответ применяется, только пока его запрос последний.
 */
export function branchPreviewLoader<P>({
  fetch,
  apply,
  begin,
  fail,
  delayMs = 250
}: BranchPreviewLoaderOptions<P>) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let latest = 0;
  let current = '';

  const key = (request: BranchPreviewRequest): string => `${request.harness}\u0000${request.model}`;

  return {
    /** Пара уже показана: начальная загрузка листа не вызывает новый запрос. */
    settle(request: BranchPreviewRequest): void {
      current = key(request);
    },
    request(next: BranchPreviewRequest): void {
      const nextKey = key(next);
      if (nextKey === current) return;
      current = nextKey;
      begin?.(next);
      const token = ++latest;
      if (timer !== undefined) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = undefined;
        void fetch(next).then(
          (value) => {
            if (token === latest) apply(value);
          },
          (error) => {
            if (token === latest) fail?.(error, next);
          }
        );
      }, delayMs);
    },
    dispose(): void {
      if (timer !== undefined) clearTimeout(timer);
      timer = undefined;
      latest += 1;
    }
  };
}
