import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import type { HubEvent } from '#lib/sync/wire.js';
import { unconfirmed, type Op, type OpJournal } from '#lib/ops/journal.js';
import type { DecisionBody } from '#lib/api/client.js';
import { ApiError } from '#lib/api/http.js';
import { describeError } from '#lib/api/errors.js';

export type RequestClientState =
  | 'open'
  | 'sending'
  | 'saved'
  | 'transmitting'
  | 'unconfirmed'
  | 'applied'
  | 'not_applied'
  | 'closed';

export type RequestKind = 'permission' | 'question' | 'spawn_approval' | 'settings_change' | 'cloud_window' | 'release_change';

/** Почему решение повторяется: нет связи или хаб не ответил на запрос. */
export type RequestRetryReason = 'network' | 'hub';

/** Неизвестный вид запроса остаётся вопросом, одобрение запуска, настройки и облако имеют свои карточки. */
export function requestKind(raw: unknown): RequestKind {
  return raw === 'permission' || raw === 'spawn_approval' || raw === 'settings_change' || raw === 'cloud_window' || raw === 'release_change' ? raw : 'question';
}

export interface RequestItem {
  id: string;
  conversationId: string;
  kind: RequestKind;
  state: RequestClientState;
  payload: unknown;
  /** Время создания запроса на хабе: «12 мин назад» считается от него, а не от прихода в браузер. */
  createdAt?: string;
  winnerDecision?: unknown;
  closedReason?: string;
  error?: string;
  /** Ключ операции решения: «Повторить сейчас» будит её в журнале. */
  opKey?: string;
  /** Решение отправлено, но не подтверждено и повторяется; причина видна словами на карточке. */
  retry?: RequestRetryReason;
  /** Откат, скрывший запрос; пусто у видимого. */
  rewoundBy?: string | null;
}

function asRecord(val: unknown): Record<string, unknown> {
  return val && typeof val === 'object' ? (val as Record<string, unknown>) : {};
}

export function createRequestItem(init: RequestItem): RequestItem {
  const item = $state<RequestItem>({
    id: init.id,
    conversationId: init.conversationId,
    kind: init.kind,
    state: init.state,
    payload: init.payload,
    createdAt: init.createdAt,
    winnerDecision: init.winnerDecision,
    closedReason: init.closedReason,
    error: init.error,
    opKey: init.opKey,
    retry: init.retry
  });
  return item;
}

/** Открытый запрос стоит у поля ввода, чтобы его не пропустили; решённый остаётся в ленте на своём месте. */
export function isDocked(request: Pick<RequestItem, 'state'>): boolean {
  return request.state === 'open' || request.state === 'sending';
}

/** Состояния после `request_closed`: поздний HTTP-ответ их не откатывает. */
function closedByHub(item: RequestItem): boolean {
  return item.state === 'applied' || item.state === 'unconfirmed' || item.state === 'not_applied' || item.state === 'closed';
}

/** Секретный вопрос: ответ живёт только в памяти, на устройство не пишется. */
export function hasSecretQuestion(payload: unknown): boolean {
  const record = asRecord(payload);
  const nested = asRecord(record.payload);
  const list = Array.isArray(record.questions)
    ? record.questions
    : Array.isArray(nested.questions)
      ? nested.questions
      : [];
  return (
    Boolean(record.is_secret ?? record.isSecret) ||
    list.some((q) => {
      const question = asRecord(q);
      return Boolean(question.is_secret ?? question.isSecret);
    })
  );
}

export class RequestsModel {
  readonly items = new SvelteMap<string, RequestItem>();
  readonly conversationId?: string;

  constructor(conversationId?: string) {
    this.conversationId = conversationId;
  }

  ingestSnapshot(requests: unknown[]): void {
    if (!Array.isArray(requests)) return;
    for (const raw of requests) {
      if (!raw || typeof raw !== 'object') continue;
      const r = raw as Record<string, unknown>;
      const id = String(r.id ?? r.request_id ?? '');
      if (!id) continue;
      const conversationId = String(r.conversation_id ?? r.conversationId ?? this.conversationId ?? '');
      const kind = requestKind(r.kind);
      const payload = r.request_payload ?? r.payload ?? {};
      const rawState = String(r.state ?? 'open');
      let state: RequestClientState = 'open';
      if (rawState === 'decision_saved' || rawState === 'saved') {
        state = 'saved';
      } else if (rawState === 'decision_transmitting' || rawState === 'transmitting') {
        state = 'transmitting';
      } else if (rawState === 'decision_unconfirmed' || rawState === 'unconfirmed') {
        state = 'unconfirmed';
      } else if (rawState === 'decision_applied' || rawState === 'applied' || rawState === 'allowed') {
        state = 'applied';
      } else if (rawState === 'decision_not_applied' || rawState === 'not_applied') {
        state = 'not_applied';
      } else if (
        rawState === 'closed_without_decision' ||
        rawState === 'closed' ||
        rawState === 'setting_changed' ||
        rawState === 'expired' ||
        rawState === 'declined' ||
        rawState === 'conversation_trashed'
      ) {
        state = 'closed';
      } else if (rawState === 'sending') {
        state = 'sending';
      }
      const winnerDecision = r.decision_payload ?? r.winner_decision ?? r.winnerDecision;
      const createdAt = typeof r.created_at === 'string' ? r.created_at : typeof r.createdAt === 'string' ? r.createdAt : undefined;
      const stateReasons: Record<string, string> = {
        allowed: 'allowed',
        applied: 'applied',
        decision_applied: 'applied',
        declined: 'declined',
        setting_changed: 'setting_changed',
        expired: 'expired',
        not_applied: 'not_applied',
        decision_not_applied: 'not_applied',
        closed_without_decision: 'closed',
        conversation_trashed: 'conversation_trashed'
      };
      const closedReason = typeof r.reason === 'string'
        ? r.reason
        : typeof r.closed_reason === 'string'
          ? r.closed_reason
          : stateReasons[rawState];

      const existing = this.items.get(id);
      if (existing) {
        if (existing.state === 'sending' && state === 'open') {
          continue;
        }
        existing.conversationId = conversationId;
        existing.kind = kind;
        existing.state = state;
        existing.payload = payload;
        if (state !== 'sending') {
          existing.retry = undefined;
          existing.opKey = undefined;
        }
        if (createdAt !== undefined) existing.createdAt = createdAt;
        if (winnerDecision !== undefined) existing.winnerDecision = winnerDecision;
        if (closedReason !== undefined) existing.closedReason = closedReason;
      } else {
        this.items.set(id, createRequestItem({
          id,
          conversationId,
          kind,
          state,
          payload,
          createdAt,
          winnerDecision,
          closedReason
        }));
      }
    }
  }

  /**
   * В снимке только открытые и ещё не доставленные запросы: открытый здесь, но пропавший оттуда,
   * закрыли, пока чат не слушал. Ответ, который владелец сейчас отправляет, решит его запрос сам.
   */
  reconcileSnapshot(requests: unknown[]): void {
    if (!Array.isArray(requests)) return;
    this.ingestSnapshot(requests);
    const present = new SvelteSet(
      requests.map((raw) => {
        const r = asRecord(raw);
        return String(r.id ?? r.request_id ?? '');
      })
    );
    for (const item of this.items.values()) {
      if (item.state === 'open' && !present.has(item.id)) item.state = 'closed';
    }
  }

  /**
   * После перезагрузки журнал ещё держит решение, а снимок показывает запрос открытым:
   * карточка должна оставаться в «отправляю», иначе второй ответ обгонит первый.
   */
  restoreQueued(journal: Pick<OpJournal, 'ops'>): void {
    for (const op of journal.ops.values()) {
      if (op.kind !== 'other' || op.state === 'committed' || op.state === 'refused') continue;
      const body = asRecord(op.body);
      const id = typeof body.requestId === 'string' ? body.requestId : '';
      if (!id || body.decision === undefined) continue;
      const item = this.items.get(id);
      if (!item || item.state !== 'open') continue;
      item.state = 'sending';
      item.opKey = op.key;
      item.retry = unconfirmed(op) ? op.lastFailure : undefined;
    }
  }

  /** Строка истории: та же запись запроса, что и в снимке, только с местом в ленте. */
  ingestHistory(row: { id: string; request_kind: string; state: string; request_payload: unknown; created_at?: string; decision_payload?: unknown }): RequestItem {
    this.ingestSnapshot([{ ...row, kind: row.request_kind }]);
    return this.items.get(row.id)!;
  }

  applyOpened(event: HubEvent): void {
    const ev = asRecord(event);
    const payload = asRecord(event.payload);
    const id = String(payload.request_id ?? payload.id ?? '');
    if (!id) return;
    const conversationId = String(ev.conversation_id ?? payload.conversation_id ?? this.conversationId ?? '');
    const kind = requestKind(payload.kind);
    const requestPayload = payload.payload ?? payload;
    const createdAt = typeof ev.committed_at === 'string' ? ev.committed_at : undefined;

    const existing = this.items.get(id);
    if (existing) {
      existing.conversationId = conversationId;
      existing.kind = kind;
      existing.payload = requestPayload;
      if (!existing.createdAt && createdAt) existing.createdAt = createdAt;
      if (existing.state !== 'sending' && existing.state !== 'saved') {
        existing.state = 'open';
      }
    } else {
      this.items.set(id, createRequestItem({
        id,
        conversationId,
        kind,
        state: 'open',
        payload: requestPayload,
        createdAt
      }));
    }
  }

  applyDecided(event: HubEvent): void {
    const ev = asRecord(event);
    const payload = asRecord(event.payload);
    const id = String(payload.request_id ?? payload.id ?? '');
    if (!id) return;
    const decision = payload.decision ?? payload.winner_decision;
    const item = this.items.get(id);
    if (item) {
      item.state = 'saved';
      item.winnerDecision = decision;
      item.retry = undefined;
      item.opKey = undefined;
    } else {
      const conversationId = String(ev.conversation_id ?? payload.conversation_id ?? this.conversationId ?? '');
      this.items.set(id, createRequestItem({
        id,
        conversationId,
        kind: 'question',
        state: 'saved',
        payload: {},
        winnerDecision: decision
      }));
    }
  }

  applyTransmitting(event: HubEvent): void {
    const payload = asRecord(event.payload);
    const id = String(payload.request_id ?? payload.id ?? '');
    if (!id) return;
    const item = this.items.get(id);
    if (item) {
      if (item.state === 'saved' || item.state === 'sending' || item.state === 'open') {
        item.state = 'transmitting';
        item.retry = undefined;
        item.opKey = undefined;
      }
    }
  }

  applyClosed(event: HubEvent): void {
    const payload = asRecord(event.payload);
    const id = String(payload.request_id ?? payload.id ?? '');
    if (!id) return;
    const item = this.items.get(id);
    const reason = typeof payload.reason === 'string' ? payload.reason : undefined;
    if (item) {
      item.retry = undefined;
      item.opKey = undefined;
      // У решения, не дошедшего до агента, хаб передаёт причину работника, а не `not_applied`.
      const decided = item.state === 'saved' || item.state === 'transmitting';
      item.closedReason = reason;
      if (item.kind === 'settings_change') {
        if (reason === 'allowed' || reason === 'applied') item.state = 'applied';
        else if (reason === 'setting_changed' || reason === 'expired' || reason === 'declined' || reason === 'conversation_trashed') item.state = 'closed';
        else item.state = 'not_applied';
        return;
      }
      // Облачная карточка: отказ хаба — это итог, а не потеря решения; «сверх бюджета» и
      // «выпущена новая карточка» показываются словами на самой карточке.
      if (item.kind === 'cloud_window') {
        if (reason === 'allowed' || reason === 'applied') item.state = 'applied';
        else if (reason === 'unconfirmed') item.state = 'unconfirmed';
        else if (reason === 'expired' || reason === 'declined' || reason === 'card_outdated' || reason === 'conversation_trashed' || reason === 'interrupted') item.state = 'closed';
        else item.state = 'not_applied';
        return;
      }
      if (item.kind === 'release_change') {
        if (reason === 'allowed' || reason === 'applied') item.state = 'applied';
        else if (
          reason === 'release_changed' ||
          reason === 'setting_changed' ||
          reason === 'release_closed' ||
          reason === 'release_authority_lost' ||
          reason === 'release_not_found' ||
          reason === 'declined' ||
          reason === 'expired' ||
          reason === 'conversation_trashed'
        ) {
          item.state = 'closed';
        } else {
          item.state = 'not_applied';
        }
        return;
      }
      if (reason === 'applied') {
        item.state = 'applied';
      } else if (reason === 'unconfirmed') {
        item.state = 'unconfirmed';
      } else if (reason === 'not_applied' || decided) {
        item.state = 'not_applied';
      } else {
        item.state = 'closed';
      }
    }
  }

  async submitDecision(
    requestId: string,
    decision: DecisionBody,
    journal: OpJournal
  ): Promise<void> {
    const item = this.items.get(requestId);
    const conversationId = item?.conversationId ?? this.conversationId ?? '';

    // No Fake Progress: card state transitions to 'sending' locally upon clicking submit.
    // It ONLY transitions to 'saved' when the hub commits (200 OK or request_decided).
    if (item) {
      item.state = 'sending';
      item.error = undefined;
    }

    let op: Op;
    try {
      op = await journal.begin(
        'other',
        { requestId, conversationId, decision },
        { conversationId, persist: !hasSecretQuestion(item?.payload) }
      );
    } catch {
      if (item && item.state === 'sending') {
        item.state = 'open';
        item.error = 'Не удалось сохранить решение на устройстве';
      }
      return;
    }

    if (item && item.state === 'sending') item.opKey = op.key;

    // Пока операция повторяется после неудачи, карточка называет причину и не теряет ответ.
    const progress = (current: Op): void => {
      if (!item) return;
      // Закрытие по WS уже сняло маркеры повтора; поздний progress их не возвращает.
      if (item.state !== 'sending' || item.opKey !== current.key) return;
      item.retry = unconfirmed(current) ? current.lastFailure : undefined;
    };

    try {
      await journal.run(op, progress);
      if (item && item.state === 'sending' && op.state === 'committed') {
        item.state = 'saved';
        if (op.result && typeof op.result === 'object') {
          const res = op.result as Record<string, unknown>;
          if ('decision' in res) {
            item.winnerDecision = res.decision;
          } else if ('winner_decision' in res) {
            item.winnerDecision = res.winner_decision;
          }
        }
      }
    } catch (err) {
      if (err instanceof ApiError) {
        if (err.code === 'decision_conflict') {
          if (item) {
            const details = err.details as Record<string, unknown> | undefined;
            // WS-закрытие авторитетнее позднего HTTP: статус не откатываем,
            // но победителя из ответа не теряем, если WS его ещё не дал.
            const closed = closedByHub(item);
            if (!closed) {
              item.state = 'saved';
              item.error = 'decision_conflict';
            }
            if (details?.winner_decision && (!closed || item.winnerDecision === undefined)) {
              item.winnerDecision = details.winner_decision;
            }
          }
          return;
        }
        if (err.code === 'request_not_open') {
          if (item && !closedByHub(item)) {
            item.state = 'closed';
            const details = err.details as Record<string, unknown> | undefined;
            if (typeof details?.reason === 'string') {
              item.closedReason = details.reason;
            } else {
              item.closedReason = 'closed';
            }
          }
          return;
        }
      }
      // Отказ хаба или сбой клиента: карточка снова доступна, причина видна, ответ можно исправить.
      if (item && item.state === 'sending') {
        item.state = 'open';
        item.error = describeError(err).message;
      }
    } finally {
      // Решение доставлено или отклонено: строка журнала с ответом больше не нужна.
      // Чужую операцию не трогаем: её opKey мог прийти после этой.
      if (item && item.opKey === op.key) {
        item.retry = undefined;
        item.opKey = undefined;
      }
      journal.settle(op.key);
    }
  }
}
