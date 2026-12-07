// Запрос секрета: имя, зачем он нужен и исход. Значение инструмент не возвращает и карточка его не ищет.
import { isObject, str, type Json, type JsonObject } from '../json';
import { clip } from '../copy';
import type { CardCall, CardLogic, StateWord } from '../types';

export interface SecretData {
  name: string;
  purpose: string;
  requestId: string;
  /** Состояние запроса: `requested` из ответа или последнее из события ленты. */
  state: string;
}

const STATE_WORD: Record<string, { word: string; tone: StateWord['tone'] }> = {
  requested: { word: 'ждёт ответа', tone: 'warning' },
  open: { word: 'ждёт ответа', tone: 'warning' },
  sending: { word: 'отправляется', tone: 'accent' },
  delivered: { word: 'выдан', tone: 'success' },
  declined: { word: 'отклонён', tone: 'danger' },
  revoking: { word: 'отзывается', tone: 'muted' },
  revoked: { word: 'отозван', tone: 'muted' },
  expired: { word: 'истёк', tone: 'muted' },
  lost: { word: 'потерян', tone: 'danger' },
  cancelled: { word: 'отменён', tone: 'muted' }
};

/** Последнее состояние запроса из события ленты: хаб шлёт его отдельным событием. */
function eventState(call: CardCall, id: string): string {
  if (!id) return '';
  let state = '';
  for (const event of call.events('')) {
    const item = event as unknown as { kind?: string; id?: string; payload?: unknown; state?: string };
    if (item.kind !== 'secret_request_changed') continue;
    const payload = isObject(item.payload as Json) ? (item.payload as JsonObject) : {};
    const request = str(payload.id) || str(payload.request_id) || str(item.id) || '';
    if (request !== id) continue;
    state = str(payload.state) || str(item.state) || state;
  }
  return state;
}

export const secretRequest: CardLogic<SecretData> = {
  label: 'Секрет',
  parse(call) {
    const name = str(call.input.name).trim();
    if (!name) return null;
    const answer = call.answer;
    if (call.state !== 'error' && call.state !== 'running' && !answer) return null;
    const requestId = str(answer?.request_id);
    return {
      name,
      purpose: str(call.input.purpose).trim(),
      requestId,
      state: eventState(call, requestId) || str(answer?.status) || (call.state === 'error' ? 'error' : 'requested')
    };
  },
  summary: (_call, data) => `Запрос секрета: «${data.name}»${data.purpose ? ` — ${clip(data.purpose, 80)}` : ''}`,
  word(call, data) {
    if (call.state === 'error') return { word: 'ошибка', tone: 'danger' };
    if (call.state === 'running') return { word: 'идёт', tone: 'accent', live: true };
    return STATE_WORD[data.state] ?? null;
  }
};
