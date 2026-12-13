import { getContext, setContext } from 'svelte';
import type { DilSession } from './dilSession.svelte.js';

const KEY = Symbol('dil-session');

/** Сеанс карточек DIL ставит только экран открытого чата: одна беседа — один сеанс. */
export function setDilSession(session: DilSession): void {
  setContext(KEY, session);
}

/** Вне основного экрана чата (боковая копия, экспорт, тесты) сеанса нет — карточка остаётся предпросмотром. */
export function dilSession(): DilSession | null {
  return getContext<DilSession | undefined>(KEY) ?? null;
}
