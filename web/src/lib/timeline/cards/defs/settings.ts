// Настройки владельца: чтение политики, белого списка и видов настроек и предложения об их изменении.
// Ответы хаба: `session_tools/routing.rs`, `whitelist.rs` и `settings_change.rs`.
import { fmt } from '#lib/format/ru.js';
import { isObject, list, num, str, type Json } from '../json';
import { hubError, type Tone } from '../copy';
import type { CardCall, CardLogic } from '../types';

export interface SettingsLineData {
  text: string;
  /** Слово справа: «ждёт решения» у предложения, «принято» и «отклонено» у решения. */
  word: string;
  tone: Tone;
}

function line(text: string, word = '', tone: Tone = 'muted'): SettingsLineData {
  return { text, word, tone };
}

function kinds(count: number): string {
  return `${count} ${fmt.plural(count, ['вид', 'вида', 'видов'])}`;
}

function notes(count: number): string {
  return `${count} ${fmt.plural(count, ['запись', 'записи', 'записей'])}`;
}

/** Сколько типов задач в политике: `task_types` — объект с ключами. */
function taskTypes(policy: Json | undefined): number {
  if (!isObject(policy) || !isObject(policy.task_types)) return 0;
  return Object.keys(policy.task_types).length;
}

export const routingPolicy: CardLogic<SettingsLineData> = {
  label: 'Настройки',
  parse(call) {
    if (call.state === 'error') return line(`Политика маршрутизации: ${hubError(call.output) || 'ошибка'}`);
    if (call.state === 'running' || !call.output) return line('Политика маршрутизации');
    const answer = call.answer;
    if (!answer || (!('policy' in answer) && !('builtin' in answer))) return null;
    const stored = answer.policy;
    const builtin = stored === null || stored === undefined;
    const count = taskTypes(builtin ? answer.builtin : stored);
    const types = `${count} ${fmt.plural(count, ['тип задачи', 'типа задач', 'типов задач'])}`;
    if (builtin) return line(`Политика маршрутизации: встроенная · ${types}`);
    const revision = num(answer.revision);
    return line(`Политика маршрутизации: ${types}${revision !== null ? ` · ревизия ${revision}` : ''}`);
  },
  summary: (_call, data) => data.text
};

export const spawnWhitelist: CardLogic<SettingsLineData> = {
  label: 'Настройки',
  parse(call) {
    if (call.state === 'error') return line(`Белый список делегирования: ${hubError(call.output) || 'ошибка'}`);
    if (call.state === 'running' || !call.output) return line('Белый список делегирования');
    const answer = call.answer;
    if (!answer || !Array.isArray(answer.entries)) return null;
    const entries = notes(list(answer.entries).length);
    if (answer.is_default === true) return line(`Белый список делегирования: ${entries} · по умолчанию`);
    const revision = num(answer.revision);
    return line(`Белый список делегирования: ${entries}${revision !== null ? ` · ревизия ${revision}` : ''}`);
  },
  summary: (_call, data) => data.text
};

export const settingsRead: CardLogic<SettingsLineData> = {
  label: 'Настройки',
  parse(call) {
    if (call.state === 'error') return line(`Настройки: ${hubError(call.output) || 'ошибка'}`);
    if (call.state === 'running' || !call.output) return line('Настройки');
    const answer = call.answer;
    if (!answer) return null;
    if (Array.isArray(answer.settings)) return line(`Настройки: ${kinds(list(answer.settings).length)}`);
    const setting = str(answer.setting);
    if (!setting) return null;
    // Настройки хаба нет вовсе: ревизия 0 и `null` — не значение, а его отсутствие.
    if (answer.configured === false) return line(`Настройка ${setting}: не настроена на этом хабе`);
    const revision = num(answer.revision);
    return line(`Настройка ${setting}${revision !== null ? ` · ревизия ${revision}` : ''}`);
  },
  summary: (_call, data) => data.text
};

/** Почему воркер не рассказал о каталоге: те же причины, что на карточке машины. */
const CATALOG_REASON: Record<string, string> = {
  machine_unavailable: 'машина не на связи',
  capability_missing: 'воркер не умеет настройку',
  not_configured: 'OpenCode не настроен',
  catalog_unavailable: 'каталог недоступен'
};

export const opencodeCatalog: CardLogic<SettingsLineData> = {
  label: 'Настройки',
  parse(call) {
    if (call.state === 'error') return line(`Модели OpenCode: ${hubError(call.output) || 'ошибка'}`);
    if (call.state === 'running' || !call.output) return line('Модели OpenCode');
    const answer = call.answer;
    if (!answer || !str(answer.machine_name)) return null;
    const machine = str(answer.machine_name);
    const reason = str(answer.unavailable_reason);
    if (reason) return line(`Модели OpenCode на ${machine}: ${CATALOG_REASON[reason] ?? CATALOG_REASON.catalog_unavailable}`);
    const count = num(answer.models);
    const models = count === null ? '' : `: ${count} ${fmt.plural(count, ['модель', 'модели', 'моделей'])}`;
    return line(`Модели OpenCode на ${machine}${models}`);
  },
  summary: (_call, data) => data.text
};

/* ------------------------------------------------------------------ предложения */

const PROPOSAL_WORD: Record<string, { word: string; tone: Tone }> = {
  pending_approval: { word: 'ждёт решения', tone: 'warning' },
  requested: { word: 'ждёт решения', tone: 'warning' },
  proposed: { word: 'ждёт решения', tone: 'warning' },
  accepted: { word: 'принято', tone: 'success' },
  approved: { word: 'принято', tone: 'success' },
  declined: { word: 'отклонено', tone: 'danger' },
  denied: { word: 'отклонено', tone: 'danger' }
};

/** Отказ предложения словами: одинаковое значение и устаревшая ревизия — частые случаи. */
export function proposalError(output: string): string {
  const message = hubError(output) || 'ошибка';
  if (/identical to the current value/i.test(message)) return 'Предложение не отправлено: значение не изменилось';
  if (/changed; read .* again/i.test(message) || /revision conflict/i.test(message)) return 'Предложение не отправлено: настройку уже изменили';
  return `Предложение не отправлено: ${message}`;
}

/** Что именно предложено: имя зависит от инструмента, а не от общего поля. */
function proposalText(call: CardCall): string {
  const op = call.id.slice('canterlot.'.length);
  const input = call.input;
  switch (op) {
    case 'settings_propose_routing':
      return input.policy === null || input.policy === undefined ? 'Предложение: встроенная политика маршрутизации' : 'Предложение: политика маршрутизации';
    case 'settings_propose_whitelist':
      return input.entries === null || input.entries === undefined ? 'Предложение: встроенный белый список делегирования' : 'Предложение: белый список делегирования';
    case 'settings_propose_preset':
      return `Предложение: пресет «${str(input.id)}»`;
    case 'settings_propose_opencode':
      return input.setting === null || input.setting === undefined ? 'Предложение: модели OpenCode из worker.toml' : 'Предложение: модели OpenCode';
    default:
      return `Предложение: настройка ${str(input.setting)}`.trimEnd();
  }
}

export const settingsProposal: CardLogic<SettingsLineData> = {
  label: 'Настройки',
  parse(call) {
    if (call.state === 'error') return line(proposalError(call.output));
    const text = proposalText(call);
    if (call.state === 'running' || !call.output) return line(text);
    const answer = call.answer;
    if (!answer || (!answer.status && !answer.request_id)) return null;
    const known = PROPOSAL_WORD[str(answer.status)];
    return line(text, known?.word ?? '', known?.tone ?? 'muted');
  },
  summary: (_call, data) => data.text,
  word(call, data) {
    if (call.state === 'error') return { word: 'ошибка', tone: 'danger' as const };
    if (call.state === 'running' || !call.output) return { word: 'идёт', tone: 'accent' as const, live: true };
    return data.word ? { word: data.word, tone: data.tone } : null;
  }
};
