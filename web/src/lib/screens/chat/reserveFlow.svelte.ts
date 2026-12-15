import { errorText } from '#lib/api/errors.js';
import { ApiError, NetworkError } from '#lib/api/http.js';
import type { ReserveHoldProof, ReserveHoldView, SpendOutcome } from './controls.js';

export type ReservePhase = 'idle' | 'loading' | 'confirm' | 'spending' | 'stale' | 'error' | 'unavailable';

export interface ReserveFlowDeps {
  chatId(): string;
  context(): string;
  disconnected(): boolean;
  load(chatId: string): Promise<ReserveHoldView>;
  prepare(chatId: string): Promise<ReserveHoldView>;
  spend(chatId: string, proof: ReserveHoldProof): Promise<{ outcome: SpendOutcome; message?: string }>;
}

const STALE_NOTICE =
  'Связь прерывалась или условия изменились. Обновите условия и подтвердите заново.';

function isStaleError(err: unknown): boolean {
  return (
    err instanceof ApiError &&
    (err.code === 'invalid_state' ||
      err.code === 'idempotency_conflict' ||
      err.code === 'not_found' ||
      err.code === 'limit_sources_conflict')
  );
}

function sameProof(a: ReserveHoldProof, b: ReserveHoldProof): boolean {
  return (
    a.conversation_id === b.conversation_id &&
    a.subscription === b.subscription &&
    a.account === b.account &&
    a.episode_id === b.episode_id &&
    a.conversation_generation === b.conversation_generation &&
    a.hold_generation === b.hold_generation &&
    a.effective_model === b.effective_model &&
    a.pending === b.pending
  );
}

/**
 * Одно подтверждение резерва с собственной идентичностью потока: ответы прежних
 * запросов, закрытия, смены разговора, переподключения и возврата контекста не
 * переводят экран в подтверждение и не подтверждают чужое доказательство.
 */
export class ReserveFlow {
  phase = $state<ReservePhase>('idle');
  view = $state<ReserveHoldView | null>(null);
  error = $state<string | null>(null);
  message = $state<string | null>(null);
  notice = $state<string | null>(null);

  #token = 0;
  #attempt = 0;
  #chatId: string | null = null;
  #signature: string | null = null;
  #shownProof: ReserveHoldProof | null = null;

  constructor(private deps: ReserveFlowDeps) {}

  get active(): boolean {
    return this.phase !== 'idle';
  }

  get proof(): ReserveHoldProof | null {
    return this.view?.proof ?? null;
  }

  private bump(): void {
    this.#token++;
    this.#attempt++;
  }

  private clearShown(): void {
    this.#shownProof = null;
    this.#signature = null;
    this.#chatId = null;
    this.view = null;
  }

  reset(): void {
    this.bump();
    this.phase = 'idle';
    this.error = null;
    this.message = null;
    this.notice = null;
    this.clearShown();
  }

  close(): void {
    this.bump();
    this.phase = 'idle';
    this.error = null;
    this.message = null;
    this.notice = null;
    this.clearShown();
  }

  invalidate(message = STALE_NOTICE): void {
    if (this.phase === 'idle' || this.phase === 'stale') return;
    this.bump();
    this.phase = 'stale';
    this.error = message;
    this.message = null;
    this.notice = null;
    this.clearShown();
  }

  /** Реактивная сверка с текущим разговором, контекстом и связью. */
  sync(): void {
    if (this.phase !== 'loading' && this.phase !== 'confirm') return;
    if (this.#chatId === null || this.#signature === null) return;
    if (
      this.deps.chatId() !== this.#chatId ||
      this.deps.disconnected() ||
      this.deps.context() !== this.#signature
    ) {
      this.invalidate();
    }
  }

  private live(token: number, chatId: string, signature: string): boolean {
    if (token !== this.#token) return false;
    if (
      this.deps.chatId() !== chatId ||
      this.deps.disconnected() ||
      this.deps.context() !== signature
    ) {
      this.invalidate();
      return false;
    }
    return true;
  }

  async open(): Promise<void> {
    if (this.phase === 'loading' || this.phase === 'spending') return;
    if (this.phase === 'confirm' && this.deps.context() === this.#signature) return;
    const chatId = this.deps.chatId();
    const signature = this.deps.context();
    const token = ++this.#token;
    this.#attempt++;
    this.#chatId = chatId;
    this.#signature = signature;
    this.#shownProof = null;
    this.phase = 'loading';
    this.view = null;
    this.error = null;
    this.message = null;
    this.notice = null;
    try {
      if (this.deps.disconnected() || this.deps.chatId() !== chatId || this.deps.context() !== signature) {
        this.invalidate();
        return;
      }
      let next = await this.deps.load(chatId);
      if (!this.live(token, chatId, signature)) return;
      if (next.state === 'prepare_required') {
        next = await this.deps.prepare(chatId);
        if (!this.live(token, chatId, signature)) return;
      }
      if (next.state !== 'ready' || !next.proof || !next.details) {
        this.phase = 'unavailable';
        this.clearShown();
        this.error = null;
        this.message = null;
        this.notice = 'Резерв сейчас недоступен. Проверьте лимиты и условия паузы.';
        return;
      }
      this.view = next;
      this.#shownProof = structuredClone(next.proof);
      this.#signature = signature;
      this.phase = 'confirm';
    } catch (err) {
      if (token !== this.#token) return;
      if (isStaleError(err)) {
        this.invalidate(
          err instanceof ApiError && err.code === 'idempotency_conflict'
            ? 'Это подтверждение уже использовано с другими условиями. Обновите условия резерва.'
            : STALE_NOTICE
        );
        return;
      }
      if (this.phase === 'loading') {
        this.phase = 'error';
        this.error = errorText(err, 'Не удалось проверить условия резерва');
      }
    }
  }

  async confirm(): Promise<void> {
    if (this.phase !== 'confirm' || !this.view?.proof || !this.#shownProof) return;
    if (this.deps.disconnected() || this.deps.context() !== this.#signature || this.#chatId === null || this.deps.chatId() !== this.#chatId) {
      this.invalidate();
      return;
    }
    if (!sameProof(this.#shownProof, this.view.proof)) {
      this.invalidate();
      return;
    }
    const token = this.#token;
    const attempt = ++this.#attempt;
    const chatId = this.#chatId;
    const proof = structuredClone(this.#shownProof);
    this.phase = 'spending';
    this.error = null;
    this.message = null;
    this.notice = null;
    try {
      const result = await this.deps.spend(chatId, proof);
      if (token !== this.#token || attempt !== this.#attempt || this.deps.chatId() !== chatId) return;
      this.bump();
      this.phase = 'idle';
      this.error = null;
      this.clearShown();
      if (result.message) this.message = result.message;
    } catch (err) {
      if (token !== this.#token || attempt !== this.#attempt || this.deps.chatId() !== chatId) return;
      if (isStaleError(err)) {
        this.bump();
        this.phase = 'stale';
        this.error =
          err instanceof ApiError && err.code === 'idempotency_conflict'
            ? 'Это подтверждение уже использовано с другими условиями. Обновите условия резерва.'
            : 'Условия резерва изменились. Обновите карточку и подтвердите заново.';
        this.clearShown();
      } else if (err instanceof NetworkError) {
        this.phase = 'confirm';
        this.error =
          'Связь прервалась. Нажмите «Подтвердить и продолжить» ещё раз — запрос повторится с тем же ключом.';
      } else {
        this.phase = 'confirm';
        this.error = errorText(err, 'Не удалось потратить резерв');
      }
    }
  }
}
