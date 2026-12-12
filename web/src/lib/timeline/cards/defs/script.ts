// Скрипт: Pi (`codemode`) показывает вложенные вызовы отдельными строками ленты, а свою строку
// оставляет только на ошибку самого скрипта; OpenCode (`execute`) перечисляет вызовы под строкой
// и показывает код по шеврону. Общего у них — строка «Скрипт».
import { fmt } from '#lib/format/ru.js';
import { str } from '../json';
import type { CardLogic } from '../types';

export interface ScriptData {
  calls: number;
}

export const script: CardLogic<ScriptData> = {
  // Скрипт без вызовов остаётся обычным блоком инструмента и сворачивается вместе с соседним шумом.
  noise: true,
  parse: (call) => (call.nested > 0 ? { calls: call.nested } : null),
  summary: (_call, data) => `Скрипт: ${data.calls} ${fmt.plural(data.calls, ['вызов', 'вызова', 'вызовов'])}`
};

export interface ExecuteData {
  /** Код из входа вызова; история может оборвать его хвост. */
  code: string;
  /** Код пришёл не целиком. */
  cut: boolean;
  /** Сколько вызовов сделал скрипт; у OpenCode они видны карточками под строкой. */
  calls: number;
}

export const execute: CardLogic<ExecuteData> = {
  noise: true,
  label: 'Скрипт',
  parse(call) {
    const code = str(call.input.code);
    if (!code.trim()) return null;
    return { code, cut: call.partial, calls: call.nested };
  },
  summary: (_call, data) =>
    data.calls > 0
      ? `Скрипт: ${data.calls} ${fmt.plural(data.calls, ['вызов', 'вызова', 'вызовов'])}`
      : 'Скрипт'
};
