import { afterEach, describe, expect, it, vi } from 'vitest';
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
  const model = new BlockModel(`sc-${serial}`, kind);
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
  const contents = new Map(entries.flatMap((entry) => (entry.kind === 'block' ? [[entry.block.id, entry.block.text] as const] : [])));
  const load = async (blockId: string, offset: number): Promise<BlockPage> => {
    const content = contents.get(blockId) ?? '';
    const totalBytes = new TextEncoder().encode(content).length;
    return { content, offset, next_offset: null, rev: 0, state: 'final', total_bytes: totalBytes };
  };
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
      load,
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

const SOLIDCRAFT_CARDS: [string, string, Record<string, unknown>][] = [
  ['find_commands', 'Поиск команд', { query: 'фаска' }],
  ['call_command', 'Вызов команды', { id: 'fillet_edge', params: { radius: 2 } }],
  ['batch', 'Пакет команд', { commands: [{ id: 'create_box' }, { id: 'fillet_edge' }] }],
  ['inspect_design', 'Осмотр модели', { document: '/srv/models/part_a' }],
  ['measure', 'Измерение', { body: 'body_1', items: ['radius'] }],
  ['body_topology', 'Топология тела', { body: 'body_1', faces: true }],
  ['screenshot', 'Снимок SolidCraft', { document: 'part_a', view: 'iso' }],
  ['pending', 'Ожидающие операции', {}],
  ['skill_reference', 'Справка SolidCraft', { skill: 'fillet', file: 'fillet.md' }]
];

describe('SolidCraft card registry', () => {
  it.each(SOLIDCRAFT_CARDS)('%s has a localized label, icon and a running summary', (op, label, input) => {
    const tool = `mcp__solidcraft__${op}`;
    const id = `solidcraft.${op}`;
    expect(toolId(tool)).toBe(id);
    const def = cardDef(id);
    expect(def, id).not.toBeNull();
    expect(def?.label).toBe(label);
    expect(def?.icon, id).not.toBeNull();
    expect(Object.keys(icons)).toContain(def?.icon);
    const resolved = card(tool, input, null, { working: true });
    expect(resolved, id).not.toBeNull();
    expect(resolved!.line.length).toBeGreaterThan(3);
    expect(resolved!.line).not.toContain('mcp__');
    expect(resolved!.line).not.toContain('solidcraft.');
    expect(resolved!.word).toMatchObject({ word: 'идёт', live: true });
  });

  it('read-only support calls are noise in their own fold while meaningful actions stay visible', () => {
    for (const op of ['find_commands', 'pending', 'skill_reference']) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__solidcraft__${op}` };
      expect(cardNoise(block), op).toBe(true);
      expect(cardFold(block), op).toBe('solidcraft');
    }
    for (const op of ['call_command', 'batch', 'inspect_design', 'measure', 'body_topology', 'screenshot']) {
      const block = { kind: 'tool_call' as const, toolName: `mcp__solidcraft__${op}` };
      expect(cardNoise(block), op).toBe(false);
      expect(cardFold(block), op).toBeNull();
    }
    expect(cardLabel({ kind: 'tool_call', toolName: 'mcp__solidcraft__find_commands' })).toBe('Поиск команд');
  });

  it('keeps unknown actions, bare names and lookalike servers generic', () => {
    for (const raw of [
      'mcp__solidcraft__launch_rocket',
      'mcp__solidcraft__live_find_commands',
      'solidcraft.launch_rocket',
      'solidcraft_live_live_find_commands',
      'mcp__solidcraft_live_extra__find_commands',
      'mcp__solidcraftx__find_commands',
      'solid_craft.find_commands',
      'find_commands',
      'mcp__other__find_commands'
    ]) {
      expect(resolveCard(made(raw, { query: 'фаска' }, '{}'), NOW), raw).toBeNull();
    }
    const target = renderTimeline(step('mcp__solidcraft__launch_rocket', {}, '{}').entries);
    expect(target.querySelector('[data-card^="solidcraft."]')).toBeNull();
    expect(target.querySelector('.tool')).not.toBeNull();
  });

  it('screenshot card owns call and result media', () => {
    const def = cardDef('solidcraft.screenshot');
    expect(def?.media ?? def?.resultMedia).toBe(true);
  });
});

describe('SolidCraft find_commands', () => {
  it('names the query and the real result count without turning input into a result', () => {
    const running = card('mcp__solidcraft__find_commands', { query: 'фаска' }, null, { working: true })!;
    expect(running.line).toBe('Поиск команд SolidCraft · фаска');
    expect(running.word).toMatchObject({ word: 'идёт', live: true });

    const done = card(
      'mcp__solidcraft__find_commands',
      { query: 'фаска' },
      JSON.stringify({
        commands: [
          { id: 'fillet_edge', name: 'Скругление ребра' },
          { id: 'chamfer_edge', name: 'Фаска' },
          { id: 'fillet_face', name: 'Скругление грани' }
        ]
      })
    )!;
    expect(done.line).toBe('Поиск команд SolidCraft · фаска · 3');

    const empty = card('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ commands: [] }))!;
    expect(empty.line).toBe('Поиск команд SolidCraft · фаска · 0');

    const unknown = card('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ unexpected: 'RAW_FIND_MARKER' }))!;
    expect(unknown.line).toBe('Поиск команд SolidCraft · фаска');
  });

  it('mounts a compact row with readable commands and exact raw output on expansion', () => {
    const result = JSON.stringify({
      commands: [
        { id: 'fillet_edge', name: 'Скругление ребра' },
        { id: 'chamfer_edge', name: 'Фаска' }
      ],
      raw_note: 'RAW_FIND_MARKER'
    });
    const target = renderTimeline(step('mcp__solidcraft__find_commands', { query: 'фаска' }, result).entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.find_commands"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('Поиск команд SolidCraft · фаска · 2');
    expect(row.textContent).not.toContain('RAW_FIND_MARKER');

    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('Скругление ребра');
    expect(row.textContent).toContain('Фаска');
    expect(row.textContent).toContain('RAW_FIND_MARKER');
  });
});

describe('SolidCraft call_command', () => {
  it('shows the command id and key typed parameters while pending, without claiming completion', () => {
    const resolved = card(
      'mcp__solidcraft__call_command',
      { id: 'fillet_edge', params: { radius: 2, edges: [1, 2], preview: false }, document: 'part_a' },
      null,
      { working: true }
    )!;
    expect(resolved.line).toMatch(/^Вызов команды SolidCraft · fillet_edge · /);
    expect(resolved.line).toContain('radius 2');
    expect(resolved.line).toContain('edges [1, 2]');
    expect(resolved.line).not.toContain('выполнено');
    expect(resolved.word).toMatchObject({ word: 'идёт', live: true });
  });

  it('does not invent completion from input when the result shape is unknown', () => {
    const resolved = card(
      'mcp__solidcraft__call_command',
      { id: 'fillet_edge', params: { radius: 2 } },
      JSON.stringify({ unexpected: 'RAW_CALL_MARKER' })
    )!;
    expect(resolved.line).toContain('fillet_edge');
    expect(resolved.line).not.toContain('выполнено');
    expect(resolved.word).toBeNull();

    const target = renderTimeline(
      step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, JSON.stringify({ unexpected: 'RAW_CALL_MARKER' })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).not.toContain('выполнено');
    expect(row.textContent).not.toContain('RAW_CALL_MARKER');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('RAW_CALL_MARKER');
  });

  it('reports an explicit successful result with the operation name and bodies', () => {
    const resolved = card(
      'mcp__solidcraft__call_command',
      { id: 'fillet_edge', params: { radius: 2 } },
      JSON.stringify({ ok: true, name: 'Скругление ребра', bodies: 2 })
    )!;
    expect(resolved.line).toBe('Вызов команды SolidCraft · fillet_edge · выполнено');
    expect(resolved.word).toBeNull();

    const target = renderTimeline(
      step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, JSON.stringify({ ok: true, name: 'Скругление ребра', bodies: 2 })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('выполнено');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('Скругление ребра');
    expect(row.textContent).toContain('2 тела');
  });

  it('keeps an operation failure visible even when the transport call succeeded', () => {
    const resolved = card(
      'mcp__solidcraft__call_command',
      { id: 'fillet_edge', params: { radius: 2 } },
      JSON.stringify({ ok: false, error: 'edge not found' })
    )!;
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(resolved.line).toContain('fillet_edge');
    expect(resolved.line).not.toContain('выполнено');

    const target = renderTimeline(
      step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, JSON.stringify({ ok: false, error: 'edge not found' })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(row).not.toBeNull();
    expect(row.dataset.state).toBe('done');
    expect(row.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(row.textContent).toContain('edge not found');
  });

  it('keeps isError results, interrupted calls and truncated history flags visible', () => {
    const failedCallBlock = callBlock('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } });
    const failedResultBlock = resultBlock('solidcraft failed: RAW_ERROR_MARKER', { summary: 'error', parentId: failedCallBlock.id });
    const failedCall = cardCall(failedCallBlock, failedResultBlock, { root: true });
    const failed = resolveCard(failedCall, NOW);
    expect(failed).not.toBeNull();
    expect(failed?.word).toEqual({ word: 'ошибка', tone: 'danger' });
    expect(failed?.line).not.toContain('выполнено');
    const failedTarget = renderTimeline([entry(failedCallBlock), entry(failedResultBlock)]);
    const failedRow = failedTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(failedRow).not.toBeNull();
    expect(failedRow.dataset.state).toBe('error');
    expect(failedRow.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(failedRow.textContent).toContain('RAW_ERROR_MARKER');

    const stopped = cardCall(callBlock('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, { state: 'incomplete' }), null, { root: true });
    const stoppedResolved = resolveCard(stopped, NOW);
    expect(stoppedResolved).not.toBeNull();
    expect(stoppedResolved?.word).toMatchObject({ word: 'прервано', tone: 'warning' });
    expect(stoppedResolved?.line).not.toContain('выполнено');

    const partialInput = '{"id":"fillet_edge","params":{"radius":2';
    const partial = step('mcp__solidcraft__call_command', partialInput, JSON.stringify({ ok: true, name: 'Скругление ребра' }), { truncated: true });
    const partialTarget = renderTimeline(partial.entries);
    const partialRow = partialTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(partialRow).not.toBeNull();
    expect(partialRow.textContent).toContain('fillet_edge');
    expect(partialRow.textContent).not.toContain('выполнено');
    expect(partialRow.textContent).toMatch(/оборван/i);
    partialRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(partialRow.textContent).toContain('"radius"');
    expect(partialRow.textContent).toContain('Скругление ребра');
    expect(partialRow.textContent).toContain('Видимая часть');
    expect(partialRow.textContent).not.toContain('Точный вызов');
  });

  it('handles an empty output without fabricating success', () => {
    const target = renderTimeline(step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, '').entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('fillet_edge');
    expect(row.textContent).not.toContain('выполнено');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('Вывода нет');
  });
});

describe('SolidCraft batch', () => {
  const commands = [
    { id: 'create_box', params: { size: [40, 30, 10] } },
    { id: 'fillet_edge', params: { radius: 2 } },
    { id: 'export', params: { path: '/srv/out/demo.stl' } }
  ];

  it('shows the real command count and dry-run state without reporting input as completed work', () => {
    const pending = card('mcp__solidcraft__batch', { commands }, null, { working: true })!;
    expect(pending.line).toBe('Пакет команд SolidCraft · 3 команды');
    expect(pending.line).not.toContain('выполнено');
    expect(pending.word).toMatchObject({ word: 'идёт', live: true });

    const dryRun = card(
      'mcp__solidcraft__batch',
      { commands, dry_run: true },
      JSON.stringify({
        dry_run: true,
        steps: commands.map((command) => ({ id: command.id, name: command.id, status: 'ok' }))
      })
    )!;
    expect(dryRun.line).toBe('Пакет команд SolidCraft · 3 команды · проверка без изменений');
    expect(dryRun.line).not.toContain('выполнено');
    expect(dryRun.word).toBeNull();
  });

  it('shows real counts, ordered steps and a confirmed rollback on partial failure', () => {
    const output = {
      completed: 1,
      failed: 1,
      rollback_requested: true,
      rolled_back: true,
      steps: [
        { id: 'create_box', name: 'Создание коробки', status: 'ok' },
        { id: 'fillet_edge', name: 'Скругление ребра', status: 'error', error: 'ребро не найдено' }
      ]
    };
    const resolved = card('mcp__solidcraft__batch', { commands: commands.slice(0, 2), rollback: true }, JSON.stringify(output))!;
    expect(resolved.line).toContain('1 из 2');
    expect(resolved.line).toContain('ошибок 1');
    expect(resolved.line).toContain('откат выполнен');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });

    const target = renderTimeline(step('mcp__solidcraft__batch', { commands: commands.slice(0, 2), rollback: true }, JSON.stringify(output)).entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.batch"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('ребро не найдено');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    const text = row.textContent ?? '';
    expect(text.indexOf('Создание коробки')).toBeGreaterThan(-1);
    expect(text.indexOf('Скругление ребра')).toBeGreaterThan(text.indexOf('Создание коробки'));
    expect(text).toContain('ребро не найдено');
  });

  it('distinguishes a requested rollback from a confirmed one', () => {
    const output = {
      completed: 1,
      failed: 1,
      rollback_requested: true,
      steps: [
        { id: 'create_box', name: 'Создание коробки', status: 'ok' },
        { id: 'fillet_edge', name: 'Скругление ребра', status: 'error', error: 'ребро не найдено' }
      ]
    };
    const resolved = card('mcp__solidcraft__batch', { commands: commands.slice(0, 2), rollback: true }, JSON.stringify(output))!;
    expect(resolved.line).toContain('откат запрошен');
    expect(resolved.line).not.toContain('откат выполнен');
    expect(resolved.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });

  it('shows success only from a complete successful result', () => {
    const output = {
      completed: 2,
      failed: 0,
      steps: [
        { id: 'create_box', name: 'Создание коробки', status: 'ok' },
        { id: 'fillet_edge', name: 'Скругление ребра', status: 'ok' }
      ]
    };
    const resolved = card('mcp__solidcraft__batch', { commands: commands.slice(0, 2) }, JSON.stringify(output))!;
    expect(resolved.line).toBe('Пакет команд SolidCraft · выполнено 2 из 2');
    expect(resolved.word).toBeNull();
  });

  it('honors explicit total and rejects contradictory or skipped batch results', () => {
    const partial = card(
      'mcp__solidcraft__batch',
      { commands: [{ id: 'one' }, { id: 'two' }, { id: 'three' }] },
      JSON.stringify({ completed: 1, failed: 0, total: 3 })
    )!;
    expect(partial.line).not.toContain('1 из 1');
    expect(partial.line).toContain('1 из 3');
    expect(partial.line).not.toContain('выполнено');
    expect(partial.word).toBeNull();

    const conflict = card(
      'mcp__solidcraft__batch',
      { commands: commands.slice(0, 2) },
      JSON.stringify({
        completed: 2,
        failed: 1,
        total: 2,
        steps: [
          { name: 'Создание коробки', status: 'ok' },
          { name: 'Скругление ребра', status: 'ok' }
        ]
      })
    )!;
    expect(conflict.line).not.toContain('выполнено');
    expect(conflict.line).toContain('данные не сходятся');
    expect(conflict.word?.tone).toBe('danger');

    const skipped = card(
      'mcp__solidcraft__batch',
      { commands },
      JSON.stringify({
        completed: 2,
        failed: 0,
        total: 3,
        steps: [
          { name: 'Создание коробки', status: 'ok' },
          { name: 'Скругление ребра', status: 'ok' },
          { name: 'Экспорт', status: 'skipped' }
        ]
      })
    )!;
    expect(skipped.line).not.toContain('выполнено');
    expect(skipped.line).toContain('2 из 3');
    expect(skipped.line).toContain('пропущено 1');

    const explicit = card(
      'mcp__solidcraft__batch',
      { commands: commands.slice(0, 2) },
      JSON.stringify({ completed: 2, failed: 0, total: 2 })
    )!;
    expect(explicit.line).toBe('Пакет команд SolidCraft · выполнено 2 из 2');
    expect(explicit.word).toBeNull();
  });

  it('keeps batch errors and raw details reachable', async () => {
    const target = renderTimeline(
      step('mcp__solidcraft__batch', { commands, rollback: true }, 'solidcraft batch failed: RAW_BATCH_ERROR', { failed: true }).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.batch"]')!;
    expect(row).not.toBeNull();
    expect(row.dataset.state).toBe('error');
    expect(row.textContent).toContain('RAW_BATCH_ERROR');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('RAW_BATCH_ERROR');
    expect(row.textContent).not.toContain('"commands"');
    const more = [...row.querySelectorAll<HTMLButtonElement>('button')].find((button) => button.textContent?.includes('Показать полностью'));
    expect(more).toBeDefined();
    more!.click();
    await vi.waitFor(() => expect(row.textContent).toContain('"commands"'));
    expect(row.textContent).toContain('RAW_BATCH_ERROR');
  });
});

describe('SolidCraft evidence boundaries', () => {
  it('keeps outer MCP errors and contradictory results above inner success', () => {
    const failed = card(
      'mcp__solidcraft__call_command',
      { id: 'demo' },
      JSON.stringify({ isError: true, structuredContent: { ok: true, name: 'demo' } })
    )!;
    expect(failed.line).not.toContain('выполнено');
    expect(failed.word).toEqual({ word: 'ошибка', tone: 'danger' });

    const ok = card(
      'mcp__solidcraft__call_command',
      { id: 'demo' },
      JSON.stringify({ isError: false, structuredContent: { ok: true, name: 'demo' } })
    )!;
    expect(ok.line).toContain('выполнено');
    expect(ok.word).toBeNull();

    const contradictory = card(
      'mcp__solidcraft__call_command',
      { id: 'demo' },
      JSON.stringify({ ok: true, error: 'typed failure' })
    )!;
    expect(contradictory.line).not.toContain('выполнено');
    expect(contradictory.word?.tone).toBe('danger');
  });

  it('shows only allowlisted typed command parameters in the heading', () => {
    const action = card(
      'mcp__solidcraft__call_command',
      {
        id: 'export',
        params: { radius: 2, edges: [1, 2], path: '/srv/SYNTH_PRIVATE/demo.stl', token: 'SYNTH_MARKER' }
      },
      null,
      { working: true }
    )!;
    expect(action.line).toContain('radius 2');
    expect(action.line).toContain('edges [1, 2]');
    expect(action.line).not.toContain('SYNTH_PRIVATE');
    expect(action.line).not.toContain('SYNTH_MARKER');
    expect(action.line).not.toMatch(/path|token/i);
  });

  it('does not surface raw JSON fragments as error preview and labels incomplete fragments honestly', () => {
    const call = callBlock('mcp__solidcraft__call_command', { id: 'demo' });
    const result = resultBlock(JSON.stringify({ ok: true, fragment: 'RAW_JSON_FRAGMENT' }), { parentId: call.id, summary: 'error' });
    const failed = resolveCard(cardCall(call, result, { root: true }), NOW)!;
    expect(failed.line).not.toContain('выполнено');
    expect(failed.word).toEqual({ word: 'ошибка', tone: 'danger' });
    const failedTarget = renderTimeline([entry(call), entry(result)]);
    const failedRow = failedTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(failedRow).not.toBeNull();
    expect(failedRow.textContent).not.toContain('RAW_JSON_FRAGMENT');
    failedRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(failedRow.textContent).toContain('RAW_JSON_FRAGMENT');

    const truncatedCall = callBlock('mcp__solidcraft__call_command', { id: 'demo' });
    const truncatedResult = resultBlock(JSON.stringify({ ok: true, name: 'demo' }), { parentId: truncatedCall.id, truncated: true });
    const partial = resolveCard(cardCall(truncatedCall, truncatedResult, { root: true }), NOW)!;
    expect(partial.line).not.toContain('выполнено');
    expect(partial.data).toMatchObject({ partial: true });
    const partialTarget = renderTimeline([entry(truncatedCall), entry(truncatedResult)]);
    const partialRow = partialTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(partialRow).not.toBeNull();
    expect(partialRow.textContent).toContain('demo');
    expect(partialRow.textContent).not.toContain('выполнено');
    expect(partialRow.textContent).toMatch(/оборван/i);
    partialRow.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(partialRow.textContent).toContain('Видимая часть ответа');
    expect(partialRow.textContent).not.toContain('Точный ответ');
  });
});

describe('SolidCraft design, measurement and topology', () => {
  it('shows dimensions, volume, bodies and explicit units only when they are known', () => {
    const output = {
      units: 'mm',
      bodies: [{ name: 'Корпус', bbox: { min: [0, 0, 0], max: [80, 40, 12] } }],
      volume_mm3: 38400,
      joints: 4
    };
    const resolved = card('mcp__solidcraft__inspect_design', { document: '/srv/projects/very/long/part_a.stl', measure: true }, JSON.stringify(output))!;
    expect(resolved.line).toContain('Осмотр модели SolidCraft');
    expect(resolved.line).toContain('1 тело');
    expect(resolved.line).toContain('80 × 40 × 12 мм');
    expect(resolved.line).toContain('38 400 мм³');
    expect(resolved.line).not.toContain('/srv/');

    const target = renderTimeline(
      step('mcp__solidcraft__inspect_design', { document: '/srv/projects/very/long/part_a.stl', measure: true }, JSON.stringify(output)).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.inspect_design"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('Корпус');
    expect(row.textContent).toContain('4 соединения');
    expect(target.querySelector('canvas')).toBeNull();
    expect(target.querySelector('[data-role="solidcraft-model"]')).toBeNull();
  });

  it('does not guess dimension units when the result omits them', () => {
    const output = {
      bodies: [{ name: 'Тело', bbox: { min: [0, 0, 0], max: [80, 40, 12] } }],
      volume_mm3: 38400
    };
    const resolved = card('mcp__solidcraft__inspect_design', { document: 'part_a' }, JSON.stringify(output))!;
    expect(resolved.line).toContain('80 × 40 × 12');
    expect(resolved.line).not.toContain('12 мм');
    expect(resolved.line).toContain('38 400 мм³');
  });

  it('keeps unknown design output free of invented numbers and exposes raw data', () => {
    const resolved = card('mcp__solidcraft__inspect_design', { document: 'part_a' }, JSON.stringify({ unexpected: 'RAW_DESIGN_MARKER', weird: 12345 }))!;
    expect(resolved.line).toBe('Осмотр модели SolidCraft · part_a');
    expect(resolved.line).not.toContain('12345');

    const target = renderTimeline(
      step('mcp__solidcraft__inspect_design', { document: 'part_a' }, JSON.stringify({ unexpected: 'RAW_DESIGN_MARKER', weird: 12345 })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.inspect_design"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).not.toContain('RAW_DESIGN_MARKER');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('RAW_DESIGN_MARKER');
  });

  it('shows measurements with known units and omits unknown units', () => {
    const measured = card(
      'mcp__solidcraft__measure',
      { body: 'body_1', items: ['radius', 'volume'] },
      JSON.stringify({
        items: [
          { label: 'Радиус', value: 2.5, unit: 'mm' },
          { label: 'Объём', value: 12, unit: 'cm3' }
        ]
      })
    )!;
    expect(measured.line).toContain('Измерение SolidCraft');
    expect(measured.line).toContain('Радиус 2,5 мм');
    expect(measured.line).toContain('Объём 12 см³');

    const unitless = card(
      'mcp__solidcraft__measure',
      { body: 'body_1', items: ['radius'] },
      JSON.stringify({ items: [{ label: 'Радиус', value: 2.5 }] })
    )!;
    expect(unitless.line).toContain('Радиус 2,5');
    expect(unitless.line).not.toContain('мм');
  });

  it('shows topology counts only from complete fields and no generated diagram', () => {
    const ok = card(
      'mcp__solidcraft__body_topology',
      { body: 'body_1', faces: true, edges: true },
      JSON.stringify({ body: 'body_1', faces: 6, edges: 12, vertices: 8 })
    )!;
    expect(ok.line).toContain('Топология тела SolidCraft');
    expect(ok.line).toContain('граней 6');
    expect(ok.line).toContain('рёбер 12');
    expect(ok.line).toContain('вершин 8');

    const unknown = card('mcp__solidcraft__body_topology', { body: 'body_1' }, JSON.stringify({ body: 'body_1', odd: 99 }))!;
    expect(unknown.line).toBe('Топология тела SolidCraft · body_1');
    expect(unknown.line).not.toContain('99');

    const target = renderTimeline(step('mcp__solidcraft__body_topology', { body: 'body_1' }, JSON.stringify({ body: 'body_1', faces: 6, edges: 12, vertices: 8 })).entries);
    expect(target.querySelector('[data-card="solidcraft.body_topology"]')).not.toBeNull();
    expect(target.querySelector('canvas')).toBeNull();
    expect(target.querySelector('[data-role="solidcraft-model"]')).toBeNull();
  });

  it('keeps design and measurement errors visible with the exact raw output', () => {
    const target = renderTimeline(
      step('mcp__solidcraft__measure', { body: 'body_1' }, 'solidcraft measure failed: RAW_MEASURE_ERROR', { failed: true }).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.measure"]')!;
    expect(row).not.toBeNull();
    expect(row.dataset.state).toBe('error');
    expect(row.textContent).toContain('RAW_MEASURE_ERROR');
  });
});

describe('SolidCraft screenshot, pending and skill_reference', () => {
  it('shows a real screenshot preview once from call and result media, but none while pending', () => {
    const pending = renderTimeline(step('mcp__solidcraft__screenshot', { view: 'iso', width: 800, height: 600 }, null, { callState: 'streaming' }).entries);
    const pendingCard = pending.querySelector<HTMLElement>('[data-card="solidcraft.screenshot"]')!;
    expect(pendingCard).not.toBeNull();
    expect(pendingCard.textContent).toContain('Снимок SolidCraft · iso');
    expect(pendingCard.dataset.state).toBe('running');
    expect(pending.querySelector('[data-viewer-thumb]')).toBeNull();
    expect(pending.querySelector('img')).toBeNull();

    const both = step('mcp__solidcraft__screenshot', { view: 'iso' }, JSON.stringify({ ok: true }), {
      callMedia: [shot('m-shot')],
      resultMedia: [shot('m-shot')]
    });
    const target = renderTimeline(both.entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.screenshot"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('Снимок SolidCraft · iso');
    expect(row.querySelectorAll('[data-viewer-thumb="m-shot"]')).toHaveLength(1);
    expect(row.querySelector('a[aria-label="Открыть картинку"]')?.getAttribute('href')).toBe('/api/v1/media/m-shot');
  });

  it('shows result-only Pi media on the screenshot card once', () => {
    const resultOnly = step('mcp__solidcraft__screenshot', { view: 'front' }, JSON.stringify({ ok: true }), {
      resultMedia: [shot('m-result-shot')]
    });
    const target = renderTimeline(resultOnly.entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.screenshot"]')!;
    expect(row).not.toBeNull();
    expect(row.querySelectorAll('[data-viewer-thumb="m-result-shot"]')).toHaveLength(1);
  });

  it('shows pending operations from a real result and never invents a count', () => {
    const output = {
      pending: [
        { id: 'op-1', name: 'Скругление ребра', status: 'running' },
        { id: 'op-2', name: 'Сборка', status: 'queued' }
      ]
    };
    const resolved = card('mcp__solidcraft__pending', {}, JSON.stringify(output))!;
    expect(resolved.line).toBe('Ожидающие операции SolidCraft · 2');

    const empty = card('mcp__solidcraft__pending', {}, JSON.stringify({ pending: [] }))!;
    expect(empty.line).toBe('Ожидающие операции SolidCraft · 0');

    const unknown = card('mcp__solidcraft__pending', {}, JSON.stringify({ unexpected: 'RAW_PENDING_MARKER' }))!;
    expect(unknown.line).toBe('Ожидающие операции SolidCraft');

    const target = renderTimeline(step('mcp__solidcraft__pending', {}, JSON.stringify(output)).entries);
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.pending"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    const text = row.textContent ?? '';
    expect(text.indexOf('Скругление ребра')).toBeGreaterThan(-1);
    expect(text.indexOf('Сборка')).toBeGreaterThan(text.indexOf('Скругление ребра'));
  });

  it('renders a reference as a readable reference rather than a new operation', () => {
    const resolved = card('mcp__solidcraft__skill_reference', { skill: 'fillet', file: '/srv/skills/fillet/reference.md' }, '{}')!;
    expect(resolved.line).toBe('Справка SolidCraft · fillet');
    expect(resolved.line).not.toContain('/srv');
    expect(resolved.line).not.toContain('Вызов');

    const target = renderTimeline(
      step('mcp__solidcraft__skill_reference', { skill: 'fillet', file: '/srv/skills/fillet/reference.md' }, JSON.stringify({ text: 'RAW_REFERENCE_MARKER' })).entries
    );
    const row = target.querySelector<HTMLElement>('[data-card="solidcraft.skill_reference"]')!;
    expect(row).not.toBeNull();
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain('reference.md');
    expect(row.textContent).toContain('RAW_REFERENCE_MARKER');
  });
});

describe('SolidCraft in the mounted timeline', () => {
  it('renders Pi nested calls as separate real cards and keeps script errors visible', () => {
    const script = block('tool_call', {
      tool: 'codemode',
      text: JSON.stringify({ code: 'const r = await tools.mcp__solidcraft__find_commands({ query: "фаска" });\ntext(r);' })
    });
    const find = step('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ commands: [{ id: 'chamfer_edge', name: 'Фаска' }] }), { parentId: script.id });
    const measure = step(
      'mcp__solidcraft_live__measure',
      { body: 'body_1', items: ['radius'] },
      JSON.stringify({ items: [{ label: 'Радиус', value: 2, unit: 'mm' }] }),
      { parentId: script.id }
    );
    const target = renderTimeline([entry(script), ...find.entries, ...measure.entries]);
    const cards = [...target.querySelectorAll<HTMLElement>('[data-card]')].map((row) => row.dataset.card);
    expect(cards).toEqual(['solidcraft.find_commands', 'solidcraft.measure']);
    expect(target.textContent).toContain('Поиск команд SolidCraft · фаска · 1');
    expect(target.textContent).toContain('Радиус 2 мм');
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();
    expect(target.querySelector('.tool')).toBeNull();

    const failedScript = step('codemode', { code: 'throw new Error("boom")' }, 'script failed: RAW_SCRIPT_ERROR', { failed: true });
    const failedFind = step('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ commands: [] }), { parentId: failedScript.call.id });
    const failedTarget = renderTimeline([...failedScript.entries.slice(0, 1), ...failedFind.entries, failedScript.entries[1]!]);
    const failedCards = [...failedTarget.querySelectorAll<HTMLElement>('[data-card]')].map((row) => row.dataset.card);
    expect(failedCards).toEqual(['solidcraft.find_commands', 'script.run']);
    const scriptCard = failedTarget.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(scriptCard).not.toBeNull();
    expect(scriptCard.dataset.state).toBe('error');
    expect(scriptCard.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    scriptCard.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(scriptCard.textContent).toContain('RAW_SCRIPT_ERROR');
  });

  it('folds consecutive supporting reads into one line and reveals their cards in order', () => {
    const textBefore = block('text', { text: 'Сначала посмотрю команды.' });
    const first = step('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ commands: [] }));
    const second = step('mcp__solidcraft_live__find_commands', { query: 'скругление' }, JSON.stringify({ commands: [] }));
    const textAfter = block('text', { text: 'Команды найдены.' });
    const target = renderTimeline([entry(textBefore), ...first.entries, ...second.entries, entry(textAfter)]);
    const group = target.querySelector<HTMLElement>('[data-role="step-group"]')!;
    expect(group).not.toBeNull();
    expect(group.textContent).toContain('2 шага');
    expect(target.querySelectorAll('[data-card="solidcraft.find_commands"]')).toHaveLength(0);
    group.querySelector<HTMLButtonElement>('button.head')!.click();
    flushSync();
    const rows = [...group.querySelectorAll<HTMLElement>('[data-card="solidcraft.find_commands"]')];
    expect(rows).toHaveLength(2);
    expect(rows[0]!.textContent).toContain('фаска');
    expect(rows[1]!.textContent).toContain('скругление');
  });

  it('stages a running call, settles it with a result and replays the same history', () => {
    const live = step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, null, { callState: 'streaming' });
    const liveTarget = renderTimeline(live.entries);
    const liveCard = liveTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(liveCard).not.toBeNull();
    expect(liveCard.dataset.state).toBe('running');
    expect(liveCard.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('идёт');
    expect(liveCard.textContent).not.toContain('выполнено');

    const settled = step('mcp__solidcraft__call_command', { id: 'fillet_edge', params: { radius: 2 } }, JSON.stringify({ ok: true, name: 'Скругление ребра' }));
    const doneTarget = renderTimeline(settled.entries);
    const doneCard = doneTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(doneCard).not.toBeNull();
    expect(doneCard.dataset.state).toBe('done');
    expect(doneCard.textContent).toContain('выполнено');
    expect(doneCard.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent ?? '').toBe('');

    const replayTarget = renderTimeline(settled.entries);
    const replayCard = replayTarget.querySelector<HTMLElement>('[data-card="solidcraft.call_command"]')!;
    expect(replayCard).not.toBeNull();
    expect(replayCard.textContent).toBe(doneCard.textContent);
    expect(replayCard.dataset.state).toBe('done');
  });
});

describe('CAD completion requires consistent final facts', () => {
  it('does not present a rolled-back batch as successfully applied', () => {
    const rolled = card(
      'mcp__solidcraft__batch',
      { commands: [{ id: 'one' }] },
      JSON.stringify({ completed: 1, failed: 0, total: 1, rolled_back: true })
    )!;
    expect(rolled.line).not.toContain('выполнено 1 из 1');
    expect(rolled.line).toContain('откат выполнен');

    const requested = card(
      'mcp__solidcraft__batch',
      { commands: [{ id: 'one' }] },
      JSON.stringify({ completed: 1, failed: 0, total: 1, rollback_requested: true })
    )!;
    expect(requested.line).not.toContain('выполнено 1 из 1');
    expect(requested.line).toContain('откат запрошен');

    const clean = card(
      'mcp__solidcraft__batch',
      { commands: [{ id: 'one' }] },
      JSON.stringify({ completed: 1, failed: 0, total: 1, rolled_back: false })
    )!;
    expect(clean.line).toContain('выполнено 1 из 1');
  });

  it('respects an outer failed operation even with an inner ok result', () => {
    const result = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ success: false, structuredContent: { ok: true } })
    )!;
    expect(result.line).not.toContain('выполнено');
    expect(result.word?.tone).toBe('danger');

    const ok = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ success: true, structuredContent: { ok: true } })
    )!;
    expect(ok.line).toContain('выполнено');
    expect(ok.word).toBeNull();
  });

  it('does not accept an unfinished JSON document inside an MCP text part', () => {
    const result = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ content: [{ type: 'text', text: '{"ok":true,"name":"test","error":' }] })
    )!;
    expect(result.line).not.toContain('выполнено');

    const complete = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ content: [{ type: 'text', text: '{"ok":true,"name":"test"}' }] })
    )!;
    expect(complete.line).toContain('выполнено');
  });
});

describe('CAD outer status failure', () => {
  it('does not claim completion over outer failed status', () => {
    const result = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ status: 'failed', structuredContent: { ok: true } })
    )!;
    expect(result.line).not.toContain('выполнено');
    expect(result.word?.tone).toBe('danger');

    const stateFailed = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ state: 'failed', structuredContent: { ok: true } })
    )!;
    expect(stateFailed.line).not.toContain('выполнено');
    expect(stateFailed.word?.tone).toBe('danger');

    const ok = card(
      'mcp__solidcraft__call_command',
      { id: 'one' },
      JSON.stringify({ status: 'completed', structuredContent: { ok: true } })
    )!;
    expect(ok.line).toContain('выполнено');
    expect(ok.word).toBeNull();
  });
});
