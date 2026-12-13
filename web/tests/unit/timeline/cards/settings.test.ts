import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { SettingsLineData } from '../../../../src/lib/timeline/cards/defs/settings';
import { hub, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: SettingsLineData }) | null;
}

const POLICY = {
  task_types: {
    bugfix: { title: 'Починка', candidates: [], expected_minutes: 30 },
    docs: { title: 'Документация', candidates: [], expected_minutes: 20 }
  }
};

describe('settings tool ids', () => {
  it('reads_and_proposals_are_canterlot_tools', () => {
    for (const name of ['canterlot_routing_policy', 'canterlot_spawn_whitelist', 'canterlot_settings', 'settings_propose', 'settings_propose_routing', 'settings_propose_whitelist', 'settings_propose_preset', 'canterlot_opencode_catalog', 'settings_propose_opencode']) {
      expect(toolId(`mcp__canterlot__${name}`)).toBe(`canterlot.${name.replace(/^canterlot_/, '')}`);
    }
  });
});

describe('settings reads', () => {
  it('routing_policy_names_the_types_and_the_revision', () => {
    const resolved = card(made('mcp__canterlot__canterlot_routing_policy', {}, hub({ policy: POLICY, revision: 4, builtin: POLICY })))!;
    expect(resolved.line).toBe('Политика маршрутизации: 2 типа задач · ревизия 4');
  });

  it('a_builtin_routing_policy_says_so', () => {
    const resolved = card(made('canterlot_routing_policy', {}, hub({ policy: null, revision: 0, builtin: POLICY })))!;
    expect(resolved.line).toBe('Политика маршрутизации: встроенная · 2 типа задач');
  });

  it('spawn_whitelist_counts_the_entries', () => {
    const entries = [{ harness: 'claude', model: 'opus' }, { harness: 'codex', model: 'gpt' }];
    const resolved = card(made('mcp__canterlot__canterlot_spawn_whitelist', {}, hub({ entries, is_default: false, revision: 3 })))!;
    expect(resolved.line).toBe('Белый список делегирования: 2 записи · ревизия 3');
    const builtin = card(made('canterlot_spawn_whitelist', {}, hub({ entries, is_default: true, revision: 0 })))!;
    expect(builtin.line).toBe('Белый список делегирования: 2 записи · по умолчанию');
  });

  it('settings_lists_or_reads_one_value', () => {
    const list = card(made('mcp__canterlot__canterlot_settings', {}, hub({ settings: [{ id: 'hibernate', title: 'Сон' }, { id: 'snippet', title: 'Заготовки' }, { id: 'schedule', title: 'Расписания' }] })))!;
    expect(list.line).toBe('Настройки: 3 вида');
    const one = card(made('canterlot_settings', { setting: 'hibernate' }, hub({ setting: 'hibernate', value: { enabled: true }, revision: 2 })))!;
    expect(one.line).toBe('Настройка hibernate · ревизия 2');
  });

  it('the_opencode_catalog_names_the_machine_and_the_model_count', () => {
    const answer = { machine_id: 'm1', machine_name: 'workstation', setting: null, revision: 7, models: 214 };
    const resolved = card(made('mcp__canterlot__canterlot_opencode_catalog', {}, hub(answer)))!;
    expect(resolved.line).toBe('Модели OpenCode на workstation: 214 моделей');
    const unknown = card(made('canterlot_opencode_catalog', {}, hub({ ...answer, models: null })))!;
    expect(unknown.line).toBe('Модели OpenCode на workstation');
  });

  it('an_unavailable_catalog_names_the_reason_instead_of_a_plain_machine_line', () => {
    const answer = { machine_id: 'm1', machine_name: 'machine-b', revision: 0, providers: [], local: null, models: null };
    const reasons: [string, string][] = [
      ['machine_unavailable', 'Модели OpenCode на machine-b: машина не на связи'],
      ['capability_missing', 'Модели OpenCode на machine-b: воркер не умеет настройку'],
      ['not_configured', 'Модели OpenCode на machine-b: OpenCode не настроен'],
      ['catalog_unavailable', 'Модели OpenCode на machine-b: каталог недоступен']
    ];
    for (const [reason, line] of reasons) {
      const resolved = card(made('mcp__canterlot__canterlot_opencode_catalog', {}, hub({ ...answer, unavailable_reason: reason })))!;
      expect(resolved.line, reason).toBe(line);
    }
    const unknown = card(made('canterlot_opencode_catalog', {}, hub({ ...answer, unavailable_reason: 'worker_hung_up' })))!;
    expect(unknown.line).toBe('Модели OpenCode на machine-b: каталог недоступен');
  });

  it('a_setting_the_hub_does_not_have_is_not_named_with_a_zero_revision', () => {
    const answer = { configured: false, hint: 'the cloud is not configured on this hub', revision: 0, setting: 'cloud_budget', value: null };
    const resolved = card(made('canterlot_settings', { setting: 'cloud_budget' }, hub(answer)))!;
    expect(resolved.line).toBe('Настройка cloud_budget: не настроена на этом хабе');
    expect(resolved.line).not.toContain('ревизия');
    expect(resolved.line).not.toContain('null');
  });

  it('an_unreadable_answer_falls_back', () => {
    expect(card(made('mcp__canterlot__canterlot_routing_policy', {}, 'not json'))).toBeNull();
  });
});

describe('settings proposals', () => {
  const pending = hub({ request_id: 'req-1', status: 'pending_approval', hint: 'The owner decides in the app.' });

  it('each_proposal_names_what_it_proposes_and_waits_for_the_owner', () => {
    const setting = card(made('mcp__canterlot__settings_propose', { setting: 'hibernate', after: {}, reason: 'x', base_revision: 2 }, pending))!;
    expect(setting.line).toBe('Предложение: настройка hibernate');
    expect(setting.word).toEqual({ word: 'ждёт решения', tone: 'warning' });
    const routing = card(made('mcp__Canterlot__settings_propose_routing', { policy: POLICY, reason: 'x', base_revision: 4 }, pending))!;
    expect(routing.line).toBe('Предложение: политика маршрутизации');
    const builtin = card(made('settings_propose_routing', { policy: null, reason: 'x', base_revision: 4 }, pending))!;
    expect(builtin.line).toBe('Предложение: встроенная политика маршрутизации');
    const whitelist = card(made('settings_propose_whitelist', { entries: [], reason: 'x', base_revision: 1 }, pending))!;
    expect(whitelist.line).toBe('Предложение: белый список делегирования');
    const preset = card(made('settings_propose_preset', { id: 'clean', text: 'x', reason: 'x', base_revision: 1 }, pending))!;
    expect(preset.line).toBe('Предложение: пресет «clean»');
  });

  it('the_opencode_proposal_says_whether_it_sets_or_resets', () => {
    const set = card(made('mcp__canterlot__settings_propose_opencode', { setting: { providers: ['openrouter'], only_free: true }, reason: 'x', base_revision: 1 }, pending))!;
    expect(set.line).toBe('Предложение: модели OpenCode');
    expect(set.word).toEqual({ word: 'ждёт решения', tone: 'warning' });
    const reset = card(made('settings_propose_opencode', { setting: null, reason: 'x', base_revision: 1 }, pending))!;
    expect(reset.line).toBe('Предложение: модели OpenCode из worker.toml');
  });

  it('an_accepted_or_declined_result_says_its_word', () => {
    const input = { setting: 'hibernate', after: {}, reason: 'x', base_revision: 2 };
    expect(card(made('settings_propose', input, hub({ status: 'accepted' })))!.word).toEqual({ word: 'принято', tone: 'success' });
    expect(card(made('settings_propose', input, hub({ status: 'declined' })))!.word).toEqual({ word: 'отклонено', tone: 'danger' });
  });

  it('refusals_read_in_russian_and_garbage_falls_back', () => {
    const identical = made('mcp__canterlot__settings_propose', { setting: 'hibernate', after: {}, reason: 'x', base_revision: 2 }, 'invalid_arguments: the proposed value is identical to the current value; nothing to propose');
    identical.state = 'error';
    expect(card(identical)!.line).toBe('Предложение не отправлено: значение не изменилось');
    const stale = made('mcp__canterlot__settings_propose_routing', { policy: POLICY, reason: 'x', base_revision: 1 }, 'invalid_arguments: the routing policy changed; read settings.routing again');
    stale.state = 'error';
    expect(card(stale)!.line).toBe('Предложение не отправлено: настройку уже изменили');
    expect(card(made('settings_propose', { setting: 'hibernate', after: {}, reason: 'x', base_revision: 2 }, 'done'))).toBeNull();
  });
});
