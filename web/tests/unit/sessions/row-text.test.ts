import { describe, expect, it } from 'vitest';
import { catalogTitle, onlineMachines, rowLine } from '#lib/screens/sessions/rowText.js';
import type { ListRow } from '#lib/stores/list.svelte.js';
import type { MachineRecord } from '#lib/stores/machines.svelte.js';

const NOW = Date.parse('2026-11-12T12:00:00.000Z');

function row(patch: Partial<ListRow> = {}): ListRow {
  return {
    id: 'a', title: 'Сессия', title_source: 'user', color: null, pinned: false, archived: false, groups: [], group_pins: [],
    parent_id: null, spawn_depth: 0, machine: { id: 'm', name: 'mini' }, harness: { id: 'claude_code', title: 'Claude Code', provider: 'claude' },
    workdir: '/w', created_at: '2026-11-12T10:00:00.000Z', model: 'opus[1m]', effort: 'high', permission_mode: 'owner',
    activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z' } }, unread_count: 0,
    queue: { queued: 0, pause_reasons: [], hold_reasons: [] }, crunch: { enabled: false }, last_activity_at: null, preview: 'Готово: тесты зелёные',
    ...patch
  };
}

describe('rowLine', () => {
  it('shows the answer preview when the session is calm', () => {
    expect(rowLine(row(), NOW)).toEqual({ who: 'Opus', text: 'Готово: тесты зелёные', tone: 'default', live: false, preview: true });
  });

  it('shows the live status in its tone while something is going on', () => {
    const working = rowLine(row({ activity: { state: 'working', evidence: { phase: 'generating' } } }), NOW);
    expect(working).toMatchObject({ text: 'Генерирует', tone: 'accent', preview: false });
    const waiting = rowLine(row({ activity: { state: 'waiting_for_user', evidence: { question: '2 варианта' } } }), NOW);
    expect(waiting).toMatchObject({ text: 'Ждёт ответа · 2 варианта', tone: 'warning', preview: false });
    const failed = rowLine(row({ activity: { state: 'failed', evidence: { reason: 'process_exited' } } }), NOW);
    expect(failed).toMatchObject({ tone: 'danger', preview: false });
  });

  it('keeps the old status without a preview and for stopped sessions', () => {
    expect(rowLine(row({ preview: null }), NOW)).toMatchObject({ text: 'Ожидает сообщения', preview: false });
    expect(rowLine(row({ activity: { state: 'stopped', evidence: { outcome: 'user_stop' } } }), NOW)).toMatchObject({ text: 'Остановлена вами', preview: false });
  });

  it('says there is no process instead of the preview when the CLI is gone', () => {
    const gone = row({ activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z', process_alive: false } } });
    expect(rowLine(gone, NOW)).toMatchObject({ text: 'Процесс не запущен', tone: 'default', preview: false });
    const fresh = row({ preview: null, activity: { state: 'idle', evidence: { last_turn_at: null, process_alive: false } } });
    expect(rowLine(fresh, NOW)).toMatchObject({ text: 'Новая сессия', preview: false });
    const live = row({ activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z', process_alive: true } } });
    expect(rowLine(live, NOW)).toMatchObject({ text: 'Готово: тесты зелёные', preview: true });
  });

  it('puts the stopped queue and its reason into the row line', () => {
    const held = row({ queue: { queued: 2, pause_reasons: [{ reason: 'repeated_failure' }], hold_reasons: [] } });
    expect(rowLine(held, NOW)).toMatchObject({
      text: 'Ждут 2 сообщения · одна и та же ошибка повторилась три раза подряд',
      tone: 'warning',
      preview: false
    });
    const billing = row({
      activity: { state: 'failed', evidence: { reason: 'provider_billing' } },
      queue: { queued: 1, pause_reasons: [{ reason: 'limit_reached' }, { reason: 'fatal_error' }], hold_reasons: [] }
    });
    expect(rowLine(billing, NOW)).toMatchObject({
      text: 'Ждёт 1 сообщение · оплата или баланс провайдера: проверьте баланс API или подписку',
      tone: 'warning',
      preview: false
    });
    const failed = row({ activity: { state: 'failed', evidence: { reason: 'provider_billing' } } });
    expect(rowLine(failed, NOW)).toMatchObject({
      text: 'Сбой: оплата или баланс провайдера: проверьте баланс API или подписку',
      tone: 'danger',
      preview: false
    });
  });

  it('names the machine only when several are online', () => {    expect(rowLine(row(), NOW, { machines: 2 }).who).toBe('Opus · mini');
    const machines = [{ availability: 'ready' }, { availability: 'unavailable' }, { availability: 'degraded' }] as MachineRecord[];
    expect(onlineMachines(machines)).toBe(2);
  });

  it('takes the model title from the machine catalog', () => {
    const machine = { harnesses: [{ id: 'opencode', models: [{ id: 'deepseek/deepseek-v4.1', title: 'DeepSeek V4.1' }] }] } as unknown as MachineRecord;
    const item = row({ harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' }, model: 'deepseek/deepseek-v4.1' });
    expect(catalogTitle(item, machine)).toBe('DeepSeek V4.1');
    expect(rowLine(item, NOW, { title: catalogTitle(item, machine) }).who).toBe('DeepSeek V4.1');
  });
});


describe('rowLine with session jobs', () => {
  const jobs = (patch: Partial<NonNullable<ListRow['jobs']>> = {}) => ({
    waiting: 0,
    preparing: 0,
    running: 0,
    collecting: 0,
    ...patch
  });

  it('shows one running job by its display title instead of the idle preview', () => {
    const line = rowLine(row({ jobs: jobs({ running: 1, title: 'сборка' }) }), NOW);
    expect(line).toEqual({ who: 'Opus', text: 'В фоне: сборка', tone: 'accent', live: false, preview: false });
    // Задача переживает конец процесса: «процесс не запущен» её не прячет.
    const gone = rowLine(
      row({ jobs: jobs({ running: 1 }), activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z', process_alive: false } } }),
      NOW
    );
    expect(gone.text).toBe('Выполняется задание');
  });

  it('summarizes mixed jobs by state and does not call waiting work running', () => {
    expect(rowLine(row({ jobs: jobs({ running: 1, waiting: 2 }) }), NOW).text).toBe('Выполняется: 1 · В очереди: 2');
    expect(rowLine(row({ jobs: jobs({ waiting: 1, preparing: 1, collecting: 1 }) }), NOW).text).toBe('В очереди: 1 · Готовится: 1 · Завершается: 1');
    expect(rowLine(row({ jobs: jobs({ title: 'сборка' }) }), NOW).text).toBe('Готово: тесты зелёные');
  });

  it('keeps a higher-priority state first and appends the job summary', () => {
    const waiting = rowLine(
      row({ jobs: jobs({ running: 1, title: 'сборка' }), activity: { state: 'waiting_for_user', evidence: { question: '2 варианта' } } }),
      NOW
    );
    expect(waiting).toMatchObject({ text: 'Ждёт ответа · 2 варианта · В фоне: сборка', tone: 'warning', preview: false });
    const failed = rowLine(row({ jobs: jobs({ waiting: 1 }), activity: { state: 'failed', evidence: { reason: 'process_exited' } } }), NOW);
    expect(failed.text).toMatch(/^Сбой: .* · В очереди: 1$/);
    expect(failed.tone).toBe('danger');
  });

  it('keeps the harness background count next to the job line', () => {
    const line = rowLine(
      row({ jobs: jobs({ running: 1, title: 'сборка' }), activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z', background_work: 2 } } }),
      NOW
    );
    expect(line.text).toBe('В фоне: сборка · 2 фоновые');
    // Без задач на месте прежняя строка фоновой работы харнесса не меняется.
    expect(rowLine(row({ activity: { state: 'idle', evidence: { last_turn_at: '2026-11-12T11:00:00.000Z', background_work: 2 } } }), NOW).text).toBe('Ожидает сообщения · 2 фоновые');
  });
});
