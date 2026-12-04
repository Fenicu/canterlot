// Скрипт Pi (`codemode`): строка о числе вызовов, сами вызовы стоят под ней своими карточками.
import { fmt } from '#lib/format/ru.js';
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
