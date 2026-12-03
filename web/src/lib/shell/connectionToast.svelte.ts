import type { ConnectionPhase } from '#lib/sync/connection.js';

/** Переподключение короче этого проходит молча: оно успевает закрыться само. */
export const DOWN_AFTER_MS = 3_000;
export const DOWN_SHOWN_MS = 5_000;
export const RESTORED_SHOWN_MS = 2_000;

export interface LinkToast {
  kind: 'down' | 'restored';
  tone: 'warning' | 'success';
  text: string;
}

export interface ToastDeps {
  /** Возвращает отмену запланированного вызова. */
  schedule(run: () => void, ms: number): () => void;
}

/**
 * Тост связи сообщает о смене состояния и уходит сам. Состояний два: связи нет и связь вернулась.
 * Пока хаб не отвечает, фаза соединения скачет между `reconnecting` и `offline`, и `since` каждый раз
 * переставляется: это один обрыв, он объявляется один раз, а срок считается от его начала.
 */
export class ConnectionToast {
  toast = $state.raw<LinkToast | null>(null);
  #lostAt: number | null = null;
  #announced = false;
  #cancel: (() => void) | null = null;

  constructor(private deps: ToastDeps) {}

  update(phase: ConnectionPhase, since: number, now: number): void {
    if (phase === 'offline' || phase === 'reconnecting') {
      this.#lostAt ??= since;
      if (this.#announced || (phase === 'reconnecting' && now - this.#lostAt < DOWN_AFTER_MS)) return;
      this.#announced = true;
      const text = phase === 'offline' ? 'Нет связи с сервером. Переподключаюсь…' : 'Нет связи. Переподключаюсь…';
      this.#show({ kind: 'down', tone: 'warning', text }, DOWN_SHOWN_MS);
      return;
    }
    const lost = this.#lostAt !== null;
    this.#lostAt = null;
    this.#announced = false;
    if (phase === 'live') {
      if (lost) this.#show({ kind: 'restored', tone: 'success', text: 'Связь восстановлена' }, RESTORED_SHOWN_MS);
      return;
    }
    // Вход истёк или нужна новая версия: переподключения нет, и обещать его нельзя.
    if (lost) this.dismiss();
  }

  /** Убирает тост раньше срока; то же состояние его не вернёт. */
  dismiss(): void {
    this.#cancel?.();
    this.#cancel = null;
    this.toast = null;
  }

  dispose(): void {
    this.dismiss();
  }

  #show(next: LinkToast, ms: number): void {
    this.#cancel?.();
    this.toast = next;
    this.#cancel = this.deps.schedule(() => {
      this.#cancel = null;
      this.toast = null;
    }, ms);
  }
}
