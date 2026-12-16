import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { BlockModel, type BlockMedia, type BlockPage } from '#lib/stores/blocks.js';
import type { TimelineEntry } from '#lib/stores/timeline.js';
import AnswerCard from '#lib/timeline/AnswerCard.svelte';
import { cardCall } from '#lib/timeline/cards/call.js';
import { cardDef, cardFold, cardLabel, cardNoise, resolveCard } from '#lib/timeline/cards/registry.js';
import { toolId } from '#lib/timeline/cards/toolId.js';
import { icons } from '#lib/ui/icons.js';
import { FeedFolds } from '#lib/timeline/folds.js';
import { RowsCache } from '#lib/timeline/rows.js';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-12-14T10:05:00Z');
let serial = 0;
let seq = 0;

const LOAD: (blockId: string, offset: number) => Promise<BlockPage> = async () => ({
  content: '',
  offset: 0,
  next_offset: null,
  rev: 0,
  state: 'final',
  total_bytes: 0
});

function shot(id: string): BlockMedia {
  return { media_id: id, mime: 'image/png', width: 320, height: 200, ready: true };
}

function block(
  kind: BlockModel['kind'],
  opts: {
    tool?: string;
    text?: string;
    summary?: string;
    parentId?: string | null;
    state?: BlockModel['state'];
    media?: BlockMedia[];
    truncated?: boolean;
  } = {}
): BlockModel {
  serial += 1;
  const model = new BlockModel(`os-${serial}`, kind);
  model.toolName = opts.tool ?? null;
  model.agent = 'orchestrator';
  model.text = opts.text ?? '';
  model.summary = opts.summary ?? null;
  model.parentId = opts.parentId ?? null;
  model.state = opts.state ?? 'final';
  model.inputCommandId = 'run';
  model.createdSeq = String(serial);
  model.createdAt = NOW - 60_000 + serial * 100;
  model.startedAt = model.createdAt;
  model.finishedAt = model.state === 'streaming' ? null : model.createdAt;
  if (opts.media) model.media = opts.media;
  if (opts.truncated) model.truncated = true;
  return model;
}

function entry(model: BlockModel): TimelineEntry {
  seq += 1;
  return { kind: 'block', key: `block:${model.id}`, seq: String(seq), block: model };
}

function step(
  tool: string,
  input: unknown,
  output: string | null,
  opts: {
    failed?: boolean;
    callState?: BlockModel['state'];
    callMedia?: BlockMedia[];
    resultMedia?: BlockMedia[];
    truncated?: boolean;
    parentId?: string | null;
  } = {}
): { call: BlockModel; result: BlockModel | null; entries: TimelineEntry[] } {
  const call = block('tool_call', {
    tool,
    text: typeof input === 'string' ? input : JSON.stringify(input),
    parentId: opts.parentId,
    state: opts.callState ?? 'final',
    media: opts.callMedia,
    truncated: opts.truncated
  });
  if (output === null) return { call, result: null, entries: [entry(call)] };
  const result = block('tool_result', {
    parentId: call.id,
    text: output,
    summary: opts.failed ? 'error' : 'completed',
    media: opts.resultMedia
  });
  return { call, result, entries: [entry(call), entry(result)] };
}

let mounted: ReturnType<typeof mount> | undefined;

function reset() {
  if (mounted) void unmount(mounted);
  mounted = undefined;
  document.body.textContent = '';
}

afterEach(() => {
  reset();
});

function renderTimeline(entries: TimelineEntry[]): HTMLElement {
  reset();
  const { links, rows } = new RowsCache().build(entries, { now: NOW });
  const answer = rows.find((row) => row.kind === 'answer')!;
  const target = document.createElement('div');
  document.body.appendChild(target);
  mounted = mount(AnswerCard, {
    target,
    props: {
      cardKey: 'answer:run',
      entries: answer.entries,
      folds: new FeedFolds(),
      links,
      conversationId: 'c',
      now: NOW,
      load: LOAD,
      markable: false
    }
  });
  flushSync();
  return target;
}

function card(tool: string, input: unknown, output: string | null, facts: Parameters<typeof made>[3] = {}) {
  const resolved = resolveCard(made(tool, input, output, facts), NOW);
  expect(resolved, tool).not.toBeNull();
  if (!resolved) throw new Error(`missing card ${tool}`);
  return resolved;
}

const ORCA_CARDS: [string, string, Record<string, unknown>, string][] = [
  ['get_status', 'Состояние OrcaSlicer', {}, 'Состояние OrcaSlicer'],
  ['get_config', 'Конфигурация OrcaSlicer', { keys: ['layer_height', 'wall_loops'] }, 'Конфигурация OrcaSlicer · layer_height, wall_loops'],
  ['set_config', 'Изменение конфигурации OrcaSlicer', { changes: { layer_height: 0.2 }, filament_slot: 0 }, 'Изменение конфигурации OrcaSlicer · 1 параметр'],
  ['slice', 'Запуск слайсинга OrcaSlicer', {}, 'Запуск слайсинга OrcaSlicer'],
  ['get_slice_status', 'Статус слайсинга OrcaSlicer', {}, 'Статус слайсинга OrcaSlicer'],
  ['get_slice_warnings', 'Предупреждения слайсинга OrcaSlicer', {}, 'Предупреждения слайсинга OrcaSlicer'],
  ['get_slice_breakdown', 'Разбор слайсинга OrcaSlicer', {}, 'Разбор слайсинга OrcaSlicer'],
  ['cancel_slice', 'Отмена слайсинга OrcaSlicer', {}, 'Отмена слайсинга OrcaSlicer'],
  ['slice_and_wait', 'Нарезка OrcaSlicer', { timeout: 120 }, 'Нарезка OrcaSlicer'],
  ['apply_and_slice', 'Правка и нарезка OrcaSlicer', { changes: { layer_height: 0.2 } }, 'Правка и нарезка OrcaSlicer · 1 параметр'],
  ['compare_settings', 'Сравнение настроек OrcaSlicer', { key: 'layer_height', values: [0.2, 0.3] }, 'Сравнение настроек OrcaSlicer · layer_height · 2 значения'],
  ['compare_slices', 'Сравнение вариантов OrcaSlicer', { variants: [{ name: 'fast' }, { name: 'fine' }], baseline: 'fast' }, 'Сравнение вариантов OrcaSlicer · 2 · база fast'],
  ['list_objects', 'Объекты на столе OrcaSlicer', {}, 'Объекты на столе OrcaSlicer'],
  ['set_object_config', 'Настройки объекта OrcaSlicer', { object_id: 'obj-1', changes: { wall_loops: 3 } }, 'Настройки объекта OrcaSlicer · obj-1 · 1 параметр'],
  ['duplicate_object', 'Дублирование объекта OrcaSlicer', { object_id: 'obj-1' }, 'Дублирование объекта OrcaSlicer · obj-1'],
  ['delete_object', 'Удаление объекта OrcaSlicer', { object_id: 'obj-1' }, 'Удаление объекта OrcaSlicer · obj-1'],
  ['transform_object', 'Преобразование объекта OrcaSlicer', { object_id: 'obj-1', translate: [10, 0, 0], rotate: [0, 0, 90], scale: [1, 1, 1] }, 'Преобразование объекта OrcaSlicer · obj-1 · перенос, поворот, масштаб'],
  ['arrange_plate', 'Расстановка объектов на столе OrcaSlicer', {}, 'Расстановка объектов на столе OrcaSlicer'],
  ['auto_orient', 'Автоориентация объектов OrcaSlicer', {}, 'Автоориентация объектов OrcaSlicer'],
  ['list_plates', 'Столы OrcaSlicer', {}, 'Столы OrcaSlicer'],
  ['get_printer_slots', 'Слоты принтера OrcaSlicer', {}, 'Слоты принтера OrcaSlicer'],
  ['get_filament_slot_mapping', 'Сопоставление филамента OrcaSlicer', {}, 'Сопоставление филамента OrcaSlicer'],
  ['set_filament_slot_mapping', 'Изменение сопоставления филамента OrcaSlicer', { mapping: { 0: 1, 1: 2 } }, 'Изменение сопоставления филамента OrcaSlicer · 2 слота'],
  ['list_printers', 'Принтеры OrcaSlicer', {}, 'Принтеры OrcaSlicer'],
  ['select_printer', 'Выбор принтера OrcaSlicer', { printer: 'printer-a', wait_s: 10 }, 'Выбор принтера OrcaSlicer · printer-a'],
  ['add_plate', 'Добавление стола OrcaSlicer', { select: true }, 'Добавление стола OrcaSlicer'],
  ['select_plate', 'Выбор стола OrcaSlicer', { index: 1 }, 'Выбор стола OrcaSlicer · 1'],
  ['delete_plate', 'Удаление стола OrcaSlicer', { index: 1 }, 'Удаление стола OrcaSlicer · 1'],
  ['move_object_to_plate', 'Перенос объекта на стол OrcaSlicer', { object_id: 'obj-1', plate: 2, instance: 0 }, 'Перенос объекта на стол OrcaSlicer · obj-1 → 2'],
  ['get_project', 'Проект OrcaSlicer', {}, 'Проект OrcaSlicer'],
  ['save_project', 'Сохранение проекта OrcaSlicer', { path: '/srv/projects/demo.3mf', overwrite: true }, 'Сохранение проекта OrcaSlicer · demo.3mf'],
  ['open_project', 'Открытие проекта OrcaSlicer', { path: '/srv/projects/demo.3mf' }, 'Открытие проекта OrcaSlicer · demo.3mf'],
  ['open_recent_project', 'Открытие недавнего проекта OrcaSlicer', { index: 0 }, 'Открытие недавнего проекта OrcaSlicer · 0'],
  ['new_project', 'Новый проект OrcaSlicer', { name: 'demo' }, 'Новый проект OrcaSlicer · demo'],
  ['list_recent_projects', 'Недавние проекты OrcaSlicer', {}, 'Недавние проекты OrcaSlicer'],
  ['forget_recent_project', 'Удаление из недавних OrcaSlicer', { index: 1 }, 'Удаление из недавних OrcaSlicer · 1'],
  ['browse_projects', 'Просмотр проектов OrcaSlicer', { dir: '/srv/projects' }, 'Просмотр проектов OrcaSlicer · projects'],
  ['move_project_file', 'Перемещение файла проекта OrcaSlicer', { path: '/srv/projects/a.3mf', to: '/srv/archive', overwrite: false }, 'Перемещение файла проекта OrcaSlicer · a.3mf'],
  ['delete_project_file', 'Удаление файла проекта OrcaSlicer', { path: '/srv/projects/a.3mf' }, 'Удаление файла проекта OrcaSlicer · a.3mf'],
  ['get_job_status', 'Статус задания OrcaSlicer', {}, 'Статус задания OrcaSlicer'],
  ['watch_events', 'Наблюдение за событиями OrcaSlicer', { seconds: 5 }, 'Наблюдение за событиями OrcaSlicer'],
  ['find_config_keys', 'Поиск ключей настроек OrcaSlicer', { substring: 'layer' }, 'Поиск ключей настроек OrcaSlicer · layer'],
  ['diagnose_plate', 'Диагностика стола OrcaSlicer', {}, 'Диагностика стола OrcaSlicer'],
  ['check_placement', 'Проверка размещения OrcaSlicer', {}, 'Проверка размещения OrcaSlicer'],
  ['consult', 'Консультация OrcaSlicer', { query: 'почему тонкие стенки' }, 'Консультация OrcaSlicer · почему тонкие стенки'],
  ['check_profile_physics', 'Проверка физики профиля OrcaSlicer', { changes: { layer_height: 0.2 } }, 'Проверка физики профиля OrcaSlicer · 1 параметр'],
  ['remember', 'Заметка OrcaSlicer', { note: 'не ставить поддержку', scope: 'project' }, 'Заметка OrcaSlicer · не ставить поддержку'],
  ['describe_setting', 'Описание настройки OrcaSlicer', { key: 'layer_height' }, 'Описание настройки OrcaSlicer · layer_height'],
  ['search_settings', 'Поиск настроек OrcaSlicer', { query: 'поддержка', limit: 5 }, 'Поиск настроек OrcaSlicer · поддержка'],
  ['load_model', 'Загрузка модели OrcaSlicer', { path: '/srv/models/bracket.stl' }, 'Загрузка модели OrcaSlicer · bracket.stl'],
  ['select_preset', 'Выбор пресета OrcaSlicer', { type: 'filament', name: 'PLA Basic', slot: 0 }, 'Выбор пресета OrcaSlicer · PLA Basic'],
  ['save_preset', 'Сохранение пресета OrcaSlicer', { type: 'print', name: 'quality', detach: false }, 'Сохранение пресета OrcaSlicer · quality'],
  ['get_filament_slots', 'Слоты филамента OrcaSlicer', {}, 'Слоты филамента OrcaSlicer'],
  ['set_filament_slot_preset', 'Пресет слота филамента OrcaSlicer', { slot: 0, name: 'PLA Basic', keep_colour: true }, 'Пресет слота филамента OrcaSlicer · 0 · PLA Basic'],
  ['list_presets', 'Пресеты OrcaSlicer', { type: 'print' }, 'Пресеты OrcaSlicer · print'],
  ['set_layer_height', 'Высота слоя OrcaSlicer', { object_id: 'obj-1', mode: 'variable', quality: 'fine' }, 'Высота слоя OrcaSlicer · obj-1 · fine'],
  ['set_height_range', 'Диапазон высоты OrcaSlicer', { object_id: 'obj-1', min_z: 0, max_z: 10, layer_height: 0.2 }, 'Диапазон высоты OrcaSlicer · obj-1 · 0–10 · 0,2'],
  ['get_preset_config', 'Конфигурация пресета OrcaSlicer', { type: 'print', name: 'quality' }, 'Конфигурация пресета OrcaSlicer · quality'],
  ['delete_preset', 'Удаление пресета OrcaSlicer', { type: 'print', name: 'quality' }, 'Удаление пресета OrcaSlicer · quality'],
  ['edit_preset', 'Правка пресета OrcaSlicer', { type: 'print', name: 'quality', changes: { layer_height: 0.2 } }, 'Правка пресета OrcaSlicer · quality · 1 параметр'],
  ['rename_preset', 'Переименование пресета OrcaSlicer', { type: 'print', old_name: 'quality', new_name: 'fine' }, 'Переименование пресета OrcaSlicer · quality → fine'],
  ['get_gcode', 'G-code OrcaSlicer', {}, 'G-code OrcaSlicer'],
  ['describe_plate', 'Описание стола OrcaSlicer', {}, 'Описание стола OrcaSlicer'],
  ['save_gcode', 'Сохранение G-code OrcaSlicer', { filename: 'demo.gcode' }, 'Сохранение G-code OrcaSlicer · demo.gcode'],
  ['recall_prints', 'История печати OrcaSlicer', { model_name: 'bracket', limit: 5 }, 'История печати OrcaSlicer · bracket'],
  ['render_plate', 'Снимок стола OrcaSlicer', { view: 'iso', width: 800, height: 600 }, 'Снимок стола OrcaSlicer'],
  ['get_printer_status', 'Состояние принтера OrcaSlicer', {}, 'Состояние принтера OrcaSlicer'],
  ['wait_for_printer', 'Ожидание принтера OrcaSlicer', { until: 'idle', timeout_s: 30 }, 'Ожидание принтера OrcaSlicer · idle'],
  ['list_print_history', 'История печати принтера OrcaSlicer', { limit: 5 }, 'История печати принтера OrcaSlicer'],
  ['check_printer_match', 'Проверка соответствия принтера OrcaSlicer', {}, 'Проверка соответствия принтера OrcaSlicer']
];

const RICH_SLICE_RESULT = {
  state: 'completed',
  estimate_seconds: 5400,
  actual_seconds: 5700,
  filament_weight_g: 12.4,
  layer_height_mm: 0.2,
  profile: 'quality',
  printer_state: 'ready'
};

describe('OrcaSlicer card registry', () => {
  it.each(ORCA_CARDS)('%s has a localized label, icon and readable unknown-result summary', (op, label, input, expectedLine) => {
    const tool = `mcp__orcaslicer__${op}`;
    const id = `orcaslicer.${op}`;
    expect(toolId(tool)).toBe(id);
    const def = cardDef(id);
    expect(def, id).not.toBeNull();
    expect(def?.label).toBe(label);
    expect(def?.icon, id).not.toBeNull();
    expect(Object.keys(icons)).toContain(def?.icon);
    const resolved = card(tool, input, '{}');
    expect(resolved, id).not.toBeNull();
    expect(resolved!.line).toBe(expectedLine);
    expect(resolved!.line).not.toContain('mcp__');
    expect(resolved!.line).not.toContain('orcaslicer.');
    expect(resolved!.word).toBeNull();
  });

  it('is visually distinct from SolidCraft using the existing icon system', () => {
    expect(cardDef('orcaslicer.get_status')?.icon).not.toBeNull();
    expect(cardDef('orcaslicer.get_status')?.icon).not.toBe(cardDef('solidcraft.find_commands')?.icon);
  });

  it('groups read-only support calls but keeps meaningful mutations and outputs visible', () => {
    for (const op of [
      'get_status',
      'get_config',
      'get_slice_status',
      'get_slice_warnings',
      'get_slice_breakdown',
      'list_objects',
      'list_plates',
      'list_printers',
      'get_project',
      'list_recent_projects',
      'browse_projects',
      'get_job_status',
      'find_config_keys',
      'consult',
      'search_settings',
      'list_presets',
      'get_preset_config',
      'recall_prints',
      'get_printer_status',
      'list_print_history',
      'check_printer_match'
    ]) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__orcaslicer__${op}` };
      expect(cardNoise(block), op).toBe(true);
      expect(cardFold(block), op).toBe('orcaslicer');
    }
    for (const op of [
      'set_config',
      'slice',
      'cancel_slice',
      'slice_and_wait',
      'apply_and_slice',
      'compare_slices',
      'set_object_config',
      'delete_object',
      'transform_object',
      'arrange_plate',
      'auto_orient',
      'save_project',
      'open_project',
      'delete_project_file',
      'render_plate',
      'save_gcode',
      'load_model',
      'select_preset',
      'edit_preset',
      'rename_preset',
      'delete_preset',
      'set_layer_height',
      'remember'
    ]) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__orcaslicer__${op}` };
      expect(cardNoise(block), op).toBe(false);
      expect(cardFold(block), op).toBeNull();
    }
    expect(cardLabel({ kind: 'tool_call', toolName: 'mcp__orcaslicer__get_status' })).toBe('Состояние OrcaSlicer');
    expect(cardLabel({ kind: 'tool_call', toolName: 'mcp__orcaslicer__slice' })).toBe('Запуск слайсинга OrcaSlicer');
  });

  it('keeps lookalikes and unknown OrcaSlicer actions generic', () => {
    for (const raw of [
      'mcp__orcaslicer__launch',
      'orcaslicer.launch',
      'mcp__orcaslicer_extra__slice',
      'mcp__orcaslicerx__slice',
      'orcaslicer-extra.slice',
      'slice'
    ]) {
      expect(resolveCard(made(raw, {}, '{}'), NOW), raw).toBeNull();
    }
    const target = renderTimeline(step('mcp__orcaslicer__launch', {}, '{}').entries);
    expect(target.querySelector('[data-card^="orcaslicer."]')).toBeNull();
    expect(target.querySelector('.tool')).not.toBeNull();
  });
});

describe('OrcaSlicer status, configuration and slicing truthfulness', () => {
  it('shows ready status only from explicit fields and leaves unknown state silent', () => {
    const ready = card('mcp__orcaslicer__get_status', {}, JSON.stringify({ ok: true, state: 'idle', ready: true, printer: 'printer-a' }))!;
    expect(ready.line).toBe('Состояние OrcaSlicer · готов · printer-a');
    expect(ready.word).toBeNull();

    const unknown = card('mcp__orcaslicer__get_status', {}, JSON.stringify({ odd: 42 }))!;
    expect(unknown.line).toBe('Состояние OrcaSlicer');
    expect(unknown.line).not.toContain('42');
    expect(unknown.line).not.toContain('готов');
  });

  it('distinguishes a config change request from an applied change and keeps failures visible', () => {
    const pending = card('mcp__orcaslicer__set_config', { changes: { layer_height: 0.2 } }, null, { working: true })!;
    expect(pending.line).toBe('Изменение конфигурации OrcaSlicer · 1 параметр');
    expect(pending.line).not.toContain('применено');
    expect(pending.word).toMatchObject({ word: 'идёт', live: true });

    const applied = card('mcp__orcaslicer__set_config', { changes: { layer_height: 0.2 } }, JSON.stringify({ ok: true, changed: ['layer_height'] }))!;
    expect(applied.line).toBe('Изменение конфигурации OrcaSlicer · 1 параметр · применено');

    const failed = card('mcp__orcaslicer__set_config', { changes: { layer_height: 0.2 } }, JSON.stringify({ ok: false, error: 'profile is locked' }))!;
    expect(failed.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(failed.line).not.toContain('применено');

    const target = renderTimeline(
      step('mcp__orcaslicer__set_config', { changes: { layer_height: 0.2 } }, JSON.stringify({ ok: false, error: 'profile is locked' })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.set_config"]')!;
    expect(row).not.toBeNull();
    expect(row.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(row.textContent).toContain('profile is locked');
  });

  it('distinguishes submitting a slice from a finished slice', () => {
    const pending = card('mcp__orcaslicer__slice', {}, null, { working: true })!;
    expect(pending.line).toBe('Запуск слайсинга OrcaSlicer');
    expect(pending.word).toMatchObject({ word: 'идёт', live: true });
    expect(pending.line).not.toMatch(/заверш|готов/i);

    const submitted = card('mcp__orcaslicer__slice', {}, JSON.stringify({ status: 'accepted', job_id: 'job-1' }))!;
    expect(submitted.line).toBe('Запуск слайсинга OrcaSlicer · задание job-1');
    expect(submitted.line).not.toMatch(/заверш|готов/i);
  });

  it('reports finishing and rich sliced fields with explicit estimate, actual, weight, layer and profile', () => {
    const resolved = card('mcp__orcaslicer__get_slice_status', {}, JSON.stringify(RICH_SLICE_RESULT))!;
    expect(resolved.line).toContain('Слайсинг завершён');
    expect(resolved.line).toContain('1 ч 35 мин');
    expect(resolved.line).toContain('12,4 г');

    const target = renderTimeline(step('mcp__orcaslicer__get_slice_status', {}, JSON.stringify(RICH_SLICE_RESULT)).entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.get_slice_status"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    const text = row.textContent ?? '';
    expect(text).toContain('оценка 1 ч 30 мин');
    expect(text).toContain('факт 1 ч 35 мин');
    expect(text).toContain('12,4 г');
    expect(text).toContain('0,2 мм');
    expect(text).toContain('quality');
    expect(text).toMatch(/толщина слоя|слой/i);
    const facts = row.querySelector<HTMLElement>('[data-role="orcaslicer-slice-facts"]')!;
    expect(facts).not.toBeNull();
    expect(facts.textContent).toContain(' · ');
    expect(facts.querySelector('[data-fact="estimate"]')?.textContent).toBe('оценка 1 ч 30 мин');
    expect(facts.querySelector('[data-fact="actual"]')?.textContent).toBe('факт 1 ч 35 мин');
    expect(facts.querySelector('[data-fact="weight"]')?.textContent).toBe('12,4 г');
    expect(facts.querySelector('[data-fact="layer"]')?.textContent).toBe('толщина слоя 0,2 мм');
    expect(facts.querySelector('[data-fact="profile"]')?.textContent).toBe('профиль quality');
  });

  it('shows progress only when the result supplies it and never guesses time', () => {
    const half = card('mcp__orcaslicer__get_slice_status', {}, JSON.stringify({ state: 'running', progress: 0.5 }))!;
    expect(half.line).toBe('Слайсинг идёт · 50%');

    const running = card('mcp__orcaslicer__get_slice_status', {}, JSON.stringify({ state: 'running', weird: 123 }))!;
    expect(running.line).toBe('Слайсинг идёт');
    expect(running.line).not.toContain('123');
    expect(running.line).not.toContain('%');
  });

  it('distinguishes a cancellation request from a cancelled slice', () => {
    const pending = card('mcp__orcaslicer__cancel_slice', {}, null, { working: true })!;
    expect(pending.line).toBe('Отмена слайсинга OrcaSlicer');
    expect(pending.line).not.toContain('отменён');

    const requested = card('mcp__orcaslicer__cancel_slice', {}, JSON.stringify({ status: 'cancelling' }))!;
    expect(requested.line).toBe('Отмена слайсинга запрошена');
    expect(requested.line).not.toContain('отменён');

    const cancelled = card('mcp__orcaslicer__cancel_slice', {}, JSON.stringify({ status: 'cancelled' }))!;
    expect(cancelled.line).toBe('Слайсинг отменён');
  });

  it('distinguishes slice_and_wait success from timeout and shows rich fields', () => {
    const pending = card('mcp__orcaslicer__slice_and_wait', { timeout: 120 }, null, { working: true })!;
    expect(pending.line).toBe('Нарезка OrcaSlicer');
    expect(pending.line).not.toContain('завершена');
    expect(pending.word).toMatchObject({ word: 'идёт', live: true });

    const done = card('mcp__orcaslicer__slice_and_wait', {}, JSON.stringify({ status: 'completed', ...RICH_SLICE_RESULT }))!;
    expect(done.line).toContain('Нарезка завершена');
    expect(done.line).toContain('12,4 г');

    const target = renderTimeline(step('mcp__orcaslicer__slice_and_wait', {}, JSON.stringify({ status: 'completed', ...RICH_SLICE_RESULT })).entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.slice_and_wait"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('оценка 1 ч 30 мин');
    expect(row.textContent).toContain('факт 1 ч 35 мин');
    expect(row.textContent).toContain('0,2 мм');
    expect(row.textContent).toContain('quality');
    const facts = row.querySelector<HTMLElement>('[data-role="orcaslicer-slice-facts"]')!;
    expect(facts).not.toBeNull();
    expect(facts.textContent).toContain(' · ');
    expect(facts.querySelector('[data-fact="estimate"]')?.textContent).toBe('оценка 1 ч 30 мин');
    expect(facts.querySelector('[data-fact="actual"]')?.textContent).toBe('факт 1 ч 35 мин');

    const timedOut = card('mcp__orcaslicer__slice_and_wait', {}, JSON.stringify({ status: 'timeout', elapsed_seconds: 60 }))!;
    expect(timedOut.line).toBe('Нарезка не завершена · время ожидания истекло');
    expect(timedOut.line).not.toContain('Нарезка завершена');
  });

  it('shows slices warnings and breakdown only from complete fields', () => {
    const pendingWarnings = card('mcp__orcaslicer__get_slice_warnings', {}, null, { working: true })!;
    expect(pendingWarnings.line).toBe('Предупреждения слайсинга OrcaSlicer');
    expect(pendingWarnings.line).not.toContain('нет');

    const warnings = card(
      'mcp__orcaslicer__get_slice_warnings',
      {},
      JSON.stringify({
        warnings: [
          { message: 'Тонкие стенки', severity: 'warning' },
          { message: 'Нет поддержки', severity: 'info' }
        ]
      })
    )!;
    expect(warnings.line).toBe('Предупреждения слайсинга OrcaSlicer · 2');
    const warningsTarget = renderTimeline(
      step(
        'mcp__orcaslicer__get_slice_warnings',
        {},
        JSON.stringify({ warnings: [{ message: 'Тонкие стенки', severity: 'warning' }, { message: 'Нет поддержки', severity: 'info' }] })
      ).entries
    );
    const warningsRow = warningsTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_slice_warnings"]')!;
    expect(warningsRow).not.toBeNull();
    warningsRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(warningsRow.textContent).toContain('Тонкие стенки');
    expect(warningsRow.textContent).toContain('Нет поддержки');

    const emptyWarnings = card('mcp__orcaslicer__get_slice_warnings', {}, JSON.stringify({ warnings: [] }))!;
    expect(emptyWarnings.line).toBe('Предупреждения слайсинга OrcaSlicer · нет');

    const breakdown = card(
      'mcp__orcaslicer__get_slice_breakdown',
      {},
      JSON.stringify({
        items: [
          { label: 'Модель', weight_g: 8, time_s: 1800 },
          { label: 'Поддержка', weight_g: 4.4, time_s: 3600 }
        ]
      })
    )!;
    expect(breakdown.line).toBe('Разбор слайсинга OrcaSlicer · 2 позиции · 12,4 г');
    const breakdownTarget = renderTimeline(
      step(
        'mcp__orcaslicer__get_slice_breakdown',
        {},
        JSON.stringify({
          items: [
            { label: 'Модель', weight_g: 8, time_s: 1800 },
            { label: 'Поддержка', weight_g: 4.4, time_s: 3600 }
          ]
        })
      ).entries
    );
    const breakdownRow = breakdownTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_slice_breakdown"]')!;
    expect(breakdownRow).not.toBeNull();
    breakdownRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    const breakdownText = breakdownRow.textContent ?? '';
    expect(breakdownText).toContain('Модель');
    expect(breakdownText).toContain('Поддержка');
    expect(breakdownText).toContain('8 г');
    expect(breakdownText).toContain('4,4 г');
    expect(breakdownText).toContain('30 мин');
    expect(breakdownText).not.toMatch(/лучше|победител|winner/i);
  });
});

describe('OrcaSlicer comparisons, media, G-code and printer state', () => {
  it('compares variants only with an explicit matching baseline and consistent deltas', () => {
    const input = { variants: [{ name: 'fast' }, { name: 'fine' }], baseline: 'fast' };
    const output = {
      baseline: 'fast',
      variants: [
        { name: 'fast', time_s: 3600, weight_g: 10, layer_height_mm: 0.3 },
        { name: 'fine', time_s: 5400, weight_g: 12, layer_height_mm: 0.2 }
      ]
    };
    const resolved = card('mcp__orcaslicer__compare_slices', input, JSON.stringify(output))!;
    expect(resolved.line).toBe('Сравнение вариантов OrcaSlicer · 2 · база fast');
    expect(resolved.word).toBeNull();

    const target = renderTimeline(step('mcp__orcaslicer__compare_slices', input, JSON.stringify(output)).entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.compare_slices"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    const text = row.textContent ?? '';
    expect(text).toContain('fast');
    expect(text).toContain('fine');
    expect(text).toContain('база');
    expect(text).toContain('+30 мин');
    expect(text).toContain('+2 г');
    expect(text).toContain('−0,1 мм');
    expect(text).not.toMatch(/лучше|победител|winner/i);
  });

  it('does not compute deltas when the explicit baseline is missing or ambiguous', () => {
    const input = { variants: [{ name: 'fast' }, { name: 'fine' }], baseline: 'fast' };
    const output = {
      baseline: 'missing',
      variants: [
        { name: 'fast', time_s: 3600, weight_g: 10, layer_height_mm: 0.3 },
        { name: 'fine', time_s: 5400, weight_g: 12, layer_height_mm: 0.2 }
      ]
    };
    const resolved = card('mcp__orcaslicer__compare_slices', input, JSON.stringify(output))!;
    expect(resolved.line).toContain('база не найдена');

    const target = renderTimeline(step('mcp__orcaslicer__compare_slices', input, JSON.stringify(output)).entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.compare_slices"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('база не найдена');
    expect(row.textContent).not.toContain('+30 мин');
    expect(row.textContent).not.toContain('−0,1 мм');
  });

  it('shows real render media once and keeps pending render free of fake previews', () => {
    const pending = renderTimeline(step('mcp__orcaslicer__render_plate', { view: 'iso' }, null, { callState: 'streaming' }).entries);
    const pendingCard = pending.querySelector<HTMLElement>('[data-card="orcaslicer.render_plate"]')!;
    expect(pendingCard).not.toBeNull();
    expect(pendingCard.dataset.state).toBe('running');
    expect(pendingCard.textContent).toContain('Снимок стола OrcaSlicer');
    expect(pending.querySelector('[data-viewer-thumb]')).toBeNull();
    expect(pending.querySelector('img')).toBeNull();

    const both = step('mcp__orcaslicer__render_plate', { view: 'iso' }, JSON.stringify({ ok: true }), {
      callMedia: [shot('m-plate')],
      resultMedia: [shot('m-plate')]
    });
    const target = renderTimeline(both.entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.render_plate"]')!;
    expect(row).not.toBeNull();
    expect(row.querySelectorAll('[data-viewer-thumb="m-plate"]')).toHaveLength(1);
    expect(row.querySelector('a[aria-label="Открыть картинку"]')?.getAttribute('href')).toBe('/api/v1/media/m-plate');

    const resultOnly = step('mcp__orcaslicer__render_plate', { view: 'front' }, JSON.stringify({ ok: true }), {
      resultMedia: [shot('m-plate-result')]
    });
    const second = renderTimeline(resultOnly.entries);
    const secondRow = second.querySelector<HTMLElement>('[data-card="orcaslicer.render_plate"]')!;
    expect(secondRow).not.toBeNull();
    expect(secondRow.querySelectorAll('[data-viewer-thumb="m-plate-result"]')).toHaveLength(1);
  });

  it('never shows raw G-code in the closed summary but keeps exact output on expansion', () => {
    const output = JSON.stringify({ gcode: 'G1 X0 Y0\nG1 X10 Y10\nRAW_GCODE_TAIL', lines: 1234, filename: 'demo.gcode' });
    const resolved = card('mcp__orcaslicer__get_gcode', {}, output)!;
    expect(resolved.line).toBe('G-code OrcaSlicer · 1234 строки');
    expect(resolved.line).not.toContain('G1 X');

    const target = renderTimeline(step('mcp__orcaslicer__get_gcode', {}, output).entries);
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.get_gcode"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).not.toContain('G1 X');
    expect(row.textContent).not.toContain('RAW_GCODE_TAIL');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('G1 X0 Y0');
    expect(row.textContent).toContain('RAW_GCODE_TAIL');
  });

  it('separates saving G-code from printing and shows success only from explicit completion', () => {
    const pending = card('mcp__orcaslicer__save_gcode', { filename: 'demo.gcode' }, null, { working: true })!;
    expect(pending.line).toBe('Сохранение G-code OrcaSlicer · demo.gcode');
    expect(pending.line).not.toMatch(/печат/i);
    expect(pending.line).not.toContain('сохранено');

    const pathOnly = card('mcp__orcaslicer__save_gcode', { filename: 'demo.gcode' }, JSON.stringify({ path: '/srv/out/demo.gcode' }))!;
    expect(pathOnly.line).toBe('Сохранение G-code OrcaSlicer · demo.gcode');
    expect(pathOnly.line).not.toContain('сохранено');
    expect(pathOnly.line).not.toMatch(/печат/i);

    const pendingPath = card('mcp__orcaslicer__save_gcode', { filename: 'demo.gcode' }, JSON.stringify({ status: 'pending', path: '/srv/out/demo.gcode' }))!;
    expect(pendingPath.line).not.toContain('сохранено');
    expect(pendingPath.line).not.toMatch(/печат/i);

    const saved = card('mcp__orcaslicer__save_gcode', { filename: 'demo.gcode' }, JSON.stringify({ status: 'completed', path: '/srv/out/demo.gcode' }))!;
    expect(saved.line).toBe('Сохранение G-code OrcaSlicer · demo.gcode · сохранено');
    expect(saved.line).not.toMatch(/печат/i);
  });

  it('shows truthful printer state and progress without inventing either', () => {
    const printing = card(
      'mcp__orcaslicer__get_printer_status',
      {},
      JSON.stringify({ state: 'printing', printer: 'printer-a', progress: 0.42, job_name: 'demo.3mf' })
    )!;
    expect(printing.line).toBe('Принтер OrcaSlicer · printer-a · печатает · 42%');

    const idle = card('mcp__orcaslicer__get_printer_status', {}, JSON.stringify({ state: 'idle', printer: 'printer-a' }))!;
    expect(idle.line).toBe('Принтер OrcaSlicer · printer-a · свободен');

    const paused = card('mcp__orcaslicer__get_printer_status', {}, JSON.stringify({ state: 'paused' }))!;
    expect(paused.line).toBe('Принтер OrcaSlicer · на паузе');

    const unknown = card('mcp__orcaslicer__get_printer_status', {}, JSON.stringify({ weird: 'RAW_STATUS_MARKER' }))!;
    expect(unknown.line).toBe('Состояние принтера OrcaSlicer');
    expect(unknown.line).not.toContain('%');
    expect(unknown.line).not.toContain('печатает');
  });

  it('keeps pending printer waits and slice errors honest', () => {
    const waiting = card('mcp__orcaslicer__wait_for_printer', { until: 'idle', timeout_s: 30 }, null, { working: true })!;
    expect(waiting.line).toBe('Ожидание принтера OrcaSlicer · idle');
    expect(waiting.line).not.toContain('свободен');
    expect(waiting.word).toMatchObject({ word: 'идёт', live: true });

    const failed = card('mcp__orcaslicer__get_slice_warnings', {}, JSON.stringify({ ok: false, error: 'slice state unavailable' }))!;
    expect(failed.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(failed.line).not.toContain('нет');
  });
});

describe('OrcaSlicer evidence boundaries', () => {
  it('uses grams only for explicit weight_g and totals only complete breakdown rows', () => {
    const unqualified = card('mcp__orcaslicer__get_slice_breakdown', {}, JSON.stringify({ items: [{ name: 'a', weight: 5 }] }))!;
    expect(unqualified.line).not.toContain('5 г');
    expect(JSON.stringify(unqualified.data)).not.toContain('5 г');

    const partial = card('mcp__orcaslicer__get_slice_breakdown', {}, JSON.stringify({ items: [{ name: 'a', weight_g: 5 }, { name: 'b' }] }))!;
    expect(partial.line).not.toContain('5 г');
    expect(partial.line).not.toMatch(/\d+(?:,\d+)? г/);
    expect(partial.line).toContain('2 позиции');

    const explicit = card('mcp__orcaslicer__get_slice_breakdown', {}, JSON.stringify({ items: [{ name: 'a', weight_g: 5 }] }))!;
    expect(explicit.line).toContain('5 г');
  });

  it('distinguishes an explicit empty warning list from unsupported and mixed warning rows', () => {
    const unsupported = card('mcp__orcaslicer__get_slice_warnings', {}, JSON.stringify({ warnings: [{ code: 'demo' }] }))!;
    expect(unsupported.line).not.toContain('· нет');
    expect(unsupported.line).toContain('без текста');

    const mixed = card(
      'mcp__orcaslicer__get_slice_warnings',
      {},
      JSON.stringify({ warnings: [{ message: 'Тонкие стенки' }, { code: 'demo' }] })
    )!;
    expect(mixed.line).not.toContain('· нет');
    expect(mixed.line).toContain('без текста');
    expect(mixed.line).toContain('1');

    const empty = card('mcp__orcaslicer__get_slice_warnings', {}, JSON.stringify({ warnings: [] }))!;
    expect(empty.line).toBe('Предупреждения слайсинга OrcaSlicer · нет');
  });

  it('rejects ambiguous, input-only, unnamed and partial comparisons while keeping an explicit matching one', () => {
    const ambiguous = card(
      'mcp__orcaslicer__compare_slices',
      {},
      JSON.stringify({
        baseline: 'a',
        variants: [
          { name: 'a', weight_g: 3 },
          { name: 'a', weight_g: 6 },
          { name: 'b', weight_g: 9 }
        ]
      })
    )!;
    expect(JSON.stringify(ambiguous.data)).not.toContain('+6 г');
    expect(JSON.stringify(ambiguous.data)).not.toContain('+3 г');

    const inputOnly = card(
      'mcp__orcaslicer__compare_slices',
      { variants: [{ name: 'a' }, { name: 'b' }], baseline: 'a' },
      JSON.stringify({ variants: [{ name: 'a', weight_g: 3 }, { name: 'b', weight_g: 6 }] })
    )!;
    expect(JSON.stringify(inputOnly.data)).not.toContain('+3 г');

    const unnamed = card(
      'mcp__orcaslicer__compare_slices',
      {},
      JSON.stringify({ baseline: 'a', variants: [{ weight_g: 3 }, { name: 'b', weight_g: 6 }] })
    )!;
    expect(JSON.stringify(unnamed.data)).not.toContain('Вариант 1');
    expect(JSON.stringify(unnamed.data)).not.toContain('+3 г');

    const call = callBlock('mcp__orcaslicer__compare_slices', { baseline: 'a', variants: [{ name: 'a' }, { name: 'b' }] });
    const truncated = resultBlock(
      JSON.stringify({ baseline: 'a', variants: [{ name: 'a', weight_g: 3 }, { name: 'b', weight_g: 6 }] }),
      { parentId: call.id, truncated: true }
    );
    const partialResolved = resolveCard(cardCall(call, truncated, { root: true }), NOW)!;
    expect(JSON.stringify(partialResolved.data)).not.toContain('+3 г');

    const unique = card(
      'mcp__orcaslicer__compare_slices',
      {},
      JSON.stringify({ baseline: 'a', variants: [{ name: 'a', weight_g: 3 }, { name: 'b', weight_g: 6 }] })
    )!;
    expect(JSON.stringify(unique.data)).toContain('+3 г');
  });

  it('keeps outer MCP errors and contradictory results above inner success across OrcaSlicer', () => {
    const failed = card(
      'mcp__orcaslicer__slice_and_wait',
      {},
      JSON.stringify({ isError: true, structuredContent: { ok: true, status: 'completed', filament_weight_g: 12.4 } })
    )!;
    expect(failed.line).not.toContain('завершена');
    expect(failed.line).not.toContain('12,4 г');
    expect(failed.word).toEqual({ word: 'ошибка', tone: 'danger' });

    const ok = card(
      'mcp__orcaslicer__slice_and_wait',
      {},
      JSON.stringify({ isError: false, structuredContent: { ok: true, status: 'completed', filament_weight_g: 12.4 } })
    )!;
    expect(ok.line).toContain('завершена');
    expect(ok.line).toContain('12,4 г');
    expect(ok.word).toBeNull();

    const contradictory = card(
      'mcp__orcaslicer__get_slice_status',
      {},
      JSON.stringify({ ok: true, status: 'failed', error: 'slice failed' })
    )!;
    expect(contradictory.line).not.toContain('завершён');
    expect(contradictory.word?.tone).toBe('danger');
  });

  it('does not claim completion from a truncated native result', () => {
    const call = callBlock('mcp__orcaslicer__slice_and_wait', {});
    const result = resultBlock(JSON.stringify({ status: 'completed', ...RICH_SLICE_RESULT }), { parentId: call.id, truncated: true });
    const resolved = resolveCard(cardCall(call, result, { root: true }), NOW)!;
    expect(resolved.line).not.toContain('завершена');
    expect(resolved.line).not.toContain('12,4 г');
    expect(resolved.data).toMatchObject({ partial: true });
  });
});

describe('OrcaSlicer mounted timeline, errors and async states', () => {
  it('mounts direct and Pi nested forms as real cards, keeping nested order and script errors', () => {
    const script = block('tool_call', {
      tool: 'codemode',
      text: JSON.stringify({ code: 'const a = await tools.mcp__orcaslicer__slice({});\ntext(a);' })
    });
    const slice = step('mcp__orcaslicer__slice', {}, JSON.stringify({ status: 'accepted', job_id: 'job-1' }), { parentId: script.id });
    const status = step(
      'mcp__orcaslicer__get_printer_status',
      {},
      JSON.stringify({ state: 'idle', printer: 'printer-a' }),
      { parentId: script.id }
    );
    const target = renderTimeline([entry(script), ...slice.entries, ...status.entries]);
    const cards = [...target.querySelectorAll<HTMLElement>('[data-card]')].map((row) => row.dataset.card);
    expect(cards).toEqual(['orcaslicer.slice', 'orcaslicer.get_printer_status']);
    expect(target.textContent).toContain('Запуск слайсинга OrcaSlicer · задание job-1');
    expect(target.textContent).toContain('Принтер OrcaSlicer · printer-a · свободен');
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();

    const failedScript = step('codemode', { code: 'throw new Error("boom")' }, 'script failed: RAW_SCRIPT_ERROR', { failed: true });
    const child = step('mcp__orcaslicer__slice', {}, JSON.stringify({ status: 'accepted', job_id: 'job-2' }), { parentId: failedScript.call.id });
    const failedTarget = renderTimeline([...failedScript.entries.slice(0, 1), ...child.entries, failedScript.entries[1]!]);
    const failedCards = [...failedTarget.querySelectorAll<HTMLElement>('[data-card]')].map((row) => row.dataset.card);
    expect(failedCards).toEqual(['orcaslicer.slice', 'script.run']);
    const scriptCard = failedTarget.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(scriptCard).not.toBeNull();
    expect(scriptCard.dataset.state).toBe('error');
    scriptCard.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(scriptCard.textContent).toContain('RAW_SCRIPT_ERROR');
  });

  it('keeps exact raw call and result reachable on expansion and preserves partial flags', () => {
    const target = renderTimeline(
      step('mcp__orcaslicer__save_project', { path: '/srv/projects/demo.3mf', overwrite: true }, JSON.stringify({ unexpected: 'RAW_ORCA_RESULT' })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="orcaslicer.save_project"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).not.toContain('RAW_ORCA_RESULT');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('demo.3mf');
    expect(row.textContent).toContain('RAW_ORCA_RESULT');
    expect(row.textContent).toContain('"overwrite"');

    const partial = step('mcp__orcaslicer__apply_and_slice', '{"changes":{"layer_height":0.2', JSON.stringify({ status: 'accepted', raw: 'RAW_PARTIAL_RESULT' }), {
      truncated: true
    });
    const partialTarget = renderTimeline(partial.entries);
    const partialRow = partialTarget.querySelector<HTMLElement>('[data-card="orcaslicer.apply_and_slice"]')!;
    expect(partialRow).not.toBeNull();
    expect(partialRow.textContent).toMatch(/оборван/i);
    expect(partialRow.textContent).not.toContain('RAW_PARTIAL_RESULT');
    partialRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(partialRow.textContent).toContain('"changes"');
    expect(partialRow.textContent).toContain('RAW_PARTIAL_RESULT');
  });

  it('keeps isError, operation errors, interrupted calls and empty outputs truthful', () => {
    const failedCallBlock = callBlock('mcp__orcaslicer__get_slice_warnings', {});
    const failedResultBlock = resultBlock('orca failed: RAW_ORCA_ERROR', { summary: 'error', parentId: failedCallBlock.id });
    const failedCall = cardCall(failedCallBlock, failedResultBlock, { root: true });
    const failed = resolveCard(failedCall, NOW);
    expect(failed).not.toBeNull();
    expect(failed?.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(failed?.line).not.toContain('нет');
    const failedTarget = renderTimeline([entry(failedCallBlock), entry(failedResultBlock)]);
    const failedRow = failedTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_slice_warnings"]')!;
    expect(failedRow).not.toBeNull();
    expect(failedRow.dataset.state).toBe('error');
    expect(failedRow.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(failedRow.textContent).toContain('RAW_ORCA_ERROR');

    const stopped = cardCall(callBlock('mcp__orcaslicer__slice', {}, { state: 'incomplete' }), null, { root: true });
    const stoppedResolved = resolveCard(stopped, NOW);
    expect(stoppedResolved).not.toBeNull();
    expect(stoppedResolved?.word).toMatchObject({ word: 'прервано', tone: 'warning' });
    expect(stoppedResolved?.line).not.toContain('завершён');

    const emptyTarget = renderTimeline(step('mcp__orcaslicer__get_status', {}, '').entries);
    const emptyRow = emptyTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_status"]')!;
    expect(emptyRow).not.toBeNull();
    expect(emptyRow.textContent).toContain('Состояние OrcaSlicer');
    expect(emptyRow.textContent).not.toContain('готов');
    emptyRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(emptyRow.textContent).toContain('Вывода нет');
  });

  it('folds consecutive read-only calls and reveals their rows in order', () => {
    const textBefore = block('text', { text: 'Проверю OrcaSlicer.' });
    const status = step('mcp__orcaslicer__get_status', {}, JSON.stringify({ state: 'idle', ready: true, printer: 'printer-a' }));
    const config = step('mcp__orcaslicer__get_config', { keys: ['layer_height'] }, JSON.stringify({ values: { layer_height: 0.2 } }));
    const textAfter = block('text', { text: 'Настройки прочитаны.' });
    const target = renderTimeline([entry(textBefore), ...status.entries, ...config.entries, entry(textAfter)]);
    const group = target.querySelector<HTMLElement>('[data-role="step-group"]')!;
    expect(group).not.toBeNull();
    expect(group.textContent).toContain('2 шага');
    expect(target.querySelectorAll('[data-card^="orcaslicer."]')).toHaveLength(0);
    group.querySelector<HTMLButtonElement>('button.head')!.click();
    flushSync();
    const rows = [...group.querySelectorAll<HTMLElement>('[data-card^="orcaslicer."]')];
    expect(rows.map((row) => row.dataset.card)).toEqual(['orcaslicer.get_status', 'orcaslicer.get_config']);
  });

  it('stages a running call, settles it with a result and replays the same history', () => {
    const live = step('mcp__orcaslicer__get_printer_status', {}, null, { callState: 'streaming' });
    const liveTarget = renderTimeline(live.entries);
    const liveCard = liveTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_printer_status"]')!;
    expect(liveCard).not.toBeNull();
    expect(liveCard.dataset.state).toBe('running');
    expect(liveCard.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('идёт');
    expect(liveCard.textContent).not.toContain('печатает');

    const settled = step('mcp__orcaslicer__get_printer_status', {}, JSON.stringify({ state: 'idle', printer: 'printer-a' }));
    const doneTarget = renderTimeline(settled.entries);
    const doneCard = doneTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_printer_status"]')!;
    expect(doneCard).not.toBeNull();
    expect(doneCard.dataset.state).toBe('done');
    expect(doneCard.textContent).toContain('Принтер OrcaSlicer · printer-a · свободен');
    expect(doneCard.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent ?? '').toBe('');

    const replayTarget = renderTimeline(settled.entries);
    const replayCard = replayTarget.querySelector<HTMLElement>('[data-card="orcaslicer.get_printer_status"]')!;
    expect(replayCard).not.toBeNull();
    expect(replayCard.textContent).toBe(doneCard.textContent);
    expect(replayCard.dataset.state).toBe('done');
  });
});

describe('CAD completion requires consistent final facts', () => {
  for (const [label, reply] of [
    ['explicit negative', { ok: true, saved: false }],
    ['pending', { status: 'pending', saved: true }]
  ] as const) {
    it(`does not confirm a contradictory save: ${label}`, () => {
      const result = card('mcp__orcaslicer__save_gcode', { filename: 'demo.gcode' }, JSON.stringify(reply))!;
      expect(result.line).not.toContain('сохранено');

      const saved = card(
        'mcp__orcaslicer__save_gcode',
        { filename: 'demo.gcode' },
        JSON.stringify({ saved: true, path: '/srv/out/demo.gcode' })
      )!;
      expect(saved.line).toContain('сохранено');
    });
  }

  it('does not turn conflicting state and status into finished slicing', () => {
    const result = card(
      'mcp__orcaslicer__get_slice_status',
      {},
      JSON.stringify({ state: 'completed', status: 'failed' })
    )!;
    expect(result.line).not.toContain('Слайсинг завершён');

    const consistent = card(
      'mcp__orcaslicer__get_slice_status',
      {},
      JSON.stringify({ state: 'completed', status: 'completed', weight_g: 5 })
    )!;
    expect(consistent.line).toContain('Слайсинг завершён');
  });

  for (const location of ['call', 'result'] as const) {
    it(`does not confirm completion with a provisional ${location}`, () => {
      const request = callBlock('mcp__orcaslicer__get_slice_status', {}, { provisional: location === 'call' });
      const reply = resultBlock(JSON.stringify({ state: 'completed', weight_g: 5 }), { provisional: location === 'result' });
      const result = resolveCard(cardCall(request, reply, { root: true }), NOW);
      expect(result).not.toBeNull();
      expect(result!.line).not.toContain('Слайсинг завершён');

      const cleanRequest = callBlock('mcp__orcaslicer__get_slice_status', {}, { provisional: false });
      const cleanReply = resultBlock(JSON.stringify({ state: 'completed', weight_g: 5 }), { provisional: false });
      const clean = resolveCard(cardCall(cleanRequest, cleanReply, { root: true }), NOW)!;
      expect(clean.line).toContain('Слайсинг завершён');
    });
  }
});

describe('CAD status query vs operation status', () => {
  it('distinguishes a successful status lookup from completed slicing', () => {
    const result = card(
      'mcp__orcaslicer__get_slice_status',
      {},
      JSON.stringify({ ok: true, state: 'running', progress: 0.5 })
    )!;
    expect(result.line).toBe('Слайсинг идёт · 50%');
    expect(result.word?.tone).not.toBe('danger');

    const accepted = card(
      'mcp__orcaslicer__slice',
      {},
      JSON.stringify({ ok: true, status: 'accepted', job_id: 'job-1' })
    )!;
    expect(accepted.line).toBe('Запуск слайсинга OrcaSlicer · задание job-1');
    expect(accepted.line).not.toMatch(/заверш/);
    expect(accepted.word?.tone).not.toBe('danger');

    const done = card(
      'mcp__orcaslicer__get_slice_status',
      {},
      JSON.stringify({ ok: true, state: 'completed', weight_g: 5 })
    )!;
    expect(done.line).toContain('Слайсинг завершён');
    expect(done.word).toBeNull();
  });

  it('distinguishes successful cancellation from an error', () => {
    const result = card(
      'mcp__orcaslicer__cancel_slice',
      {},
      JSON.stringify({ ok: true, status: 'cancelled' })
    )!;
    expect(result.line).toBe('Слайсинг отменён');
    expect(result.word?.tone).not.toBe('danger');

    const requested = card(
      'mcp__orcaslicer__cancel_slice',
      {},
      JSON.stringify({ ok: true, status: 'cancelling' })
    )!;
    expect(requested.line).toBe('Отмена слайсинга запрошена');
    expect(requested.word?.tone).not.toBe('danger');

    const failed = card(
      'mcp__orcaslicer__cancel_slice',
      {},
      JSON.stringify({ ok: false, status: 'cancelled' })
    )!;
    expect(failed.word?.tone).toBe('danger');
  });

  it('keeps explicit outer state and status failures above nested success', () => {
    for (const outer of [{ status: 'failed' }, { state: 'failed' }] as const) {
      const failed = card(
        'mcp__orcaslicer__slice_and_wait',
        {},
        JSON.stringify({ ...outer, structuredContent: { ok: true, status: 'completed', filament_weight_g: 12.4 } })
      )!;
      expect(failed.line).not.toContain('завершена');
      expect(failed.line).not.toContain('12,4 г');
      expect(failed.word?.tone).toBe('danger');
    }

    const ok = card(
      'mcp__orcaslicer__slice_and_wait',
      {},
      JSON.stringify({ status: 'completed', structuredContent: { ok: true, status: 'completed', filament_weight_g: 12.4 } })
    )!;
    expect(ok.line).toContain('завершена');
    expect(ok.line).toContain('12,4 г');
    expect(ok.word).toBeNull();
  });
});
