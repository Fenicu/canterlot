import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { BlockModel, type BlockPage } from '#lib/stores/blocks.js';
import type { TimelineEntry } from '#lib/stores/timeline.js';
import AnswerCard from '#lib/timeline/AnswerCard.svelte';
import { cardCall } from '#lib/timeline/cards/call.js';
import type { ScriptData } from '#lib/timeline/cards/defs/script.js';
import { cardNoise, resolveCard } from '#lib/timeline/cards/registry.js';
import { FeedFolds } from '#lib/timeline/folds.js';
import { RowsCache } from '#lib/timeline/rows.js';
import { callBlock, made, resultBlock } from './helpers';

const NOW = Date.parse('2026-12-14T10:05:00Z');
const EXAMPLE =
  'text(load("sample").slice(4)[2]);text(load("sample").slice(4)[1]);text(load("sample").slice(4)[0].params.feature.name)';
let seq = 0;

const LOAD: (blockId: string, offset: number) => Promise<BlockPage> = async () => ({
  content: '',
  offset: 0,
  next_offset: null,
  rev: 0,
  state: 'final',
  total_bytes: 0
});

function block(
  kind: BlockModel['kind'],
  opts: {
    tool?: string;
    text?: string;
    summary?: string;
    parentId?: string | null;
    state?: BlockModel['state'];
    truncated?: boolean;
  } = {}
): BlockModel {
  seq += 1;
  const model = new BlockModel(`pr-${seq}`, kind);
  model.toolName = opts.tool ?? null;
  model.agent = 'orchestrator';
  model.text = opts.text ?? '';
  model.summary = opts.summary ?? null;
  model.parentId = opts.parentId ?? null;
  model.state = opts.state ?? 'final';
  model.inputCommandId = 'run';
  model.createdSeq = String(seq);
  model.createdAt = NOW - 60_000 + seq * 100;
  model.startedAt = model.createdAt;
  model.finishedAt = model.state === 'streaming' ? null : model.createdAt;
  if (opts.truncated) model.truncated = true;
  return model;
}

function entry(model: BlockModel): TimelineEntry {
  return { kind: 'block', key: `block:${model.id}`, seq: String(seq), block: model };
}

function step(
  tool: string,
  input: unknown,
  output: string,
  opts: { failed?: boolean; parentId?: string | null; truncated?: boolean } = {}
): { call: BlockModel; result: BlockModel; entries: TimelineEntry[] } {
  const call = block('tool_call', {
    tool,
    text: typeof input === 'string' ? input : JSON.stringify(input),
    parentId: opts.parentId,
    truncated: opts.truncated
  });
  const result = block('tool_result', {
    parentId: call.id,
    text: output,
    summary: opts.failed ? 'error' : 'completed'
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

function card(code: string, output = 'STORED_OUTPUT', facts: Parameters<typeof made>[3] = {}) {
  return resolveCard(made('codemode', { code }, output, facts), NOW) as
    | (NonNullable<ReturnType<typeof resolveCard>> & { data: ScriptData })
    | null;
}

function requiredCard(code: string, output = 'STORED_OUTPUT', facts: Parameters<typeof made>[3] = {}) {
  const resolved = card(code, output, facts);
  expect(resolved, code.slice(0, 80)).not.toBeNull();
  if (!resolved) throw new Error('missing script card');
  return resolved;
}

describe('Pi codemode stored-data reads', () => {
  it('recognizes the representative pure stored-read script as a neutral compact line', () => {
    const resolved = requiredCard(EXAMPLE);
    expect(resolved.line).toBe('Чтение сохранённых данных · 3 фрагмента');
    expect(resolved.line).not.toContain('SolidCraft');
    expect(resolved.line).not.toContain('OrcaSlicer');
    expect(resolved.line).not.toContain('MCP');
    expect(resolved.line).not.toContain('Нарез');
    expect(resolved.line).not.toContain('Поиск');
    expect(resolved.word).toBeNull();
    expect(resolved.def.noise).toBe(true);
  });

  it('stays neutral in both voices and uses Russian plurals for the real fragment count', () => {
    for (const root of [true, false]) {
      expect(requiredCard('text(load("sample")[0]);', 'out', { root }).line).toBe('Чтение сохранённых данных · 1 фрагмент');
      expect(requiredCard('text(load("sample")[0]);text(load("sample")[1]);', 'out', { root }).line).toBe(
        'Чтение сохранённых данных · 2 фрагмента'
      );
      expect(requiredCard('text(load("sample")[0]);text(load("sample")[1]);text(load("sample")[2]);', 'out', { root }).line).toBe(
        'Чтение сохранённых данных · 3 фрагмента'
      );
    }
    const five = 'text(load("sample")[0]);'.repeat(5);
    expect(requiredCard(five).line).toBe('Чтение сохранённых данных · 5 фрагментов');
  });

  it('accepts only literal keys, simple selectors, indices and literal slice on reads', () => {
    const accepted = [
      'text(load("sample"));',
      'text(load("sample")[0]);',
      'text(load("sample")[12]);',
      'text(load("sample")[0].params.feature.name);',
      'text(load("sample")["params"]["feature"].name);',
      "text(load('sample')['params'][0]);",
      'text(load("sample").slice(4)[2]);',
      'text(load("sample").slice(4, 6)[0]);',
      ' text( load( "sample" ).slice( 4 )[ 2 ] );\n text(load(\'sample\')["params"].feature.name) '
    ];
    for (const code of accepted) {
      const resolved = card(code);
      expect(resolved, code).not.toBeNull();
      expect(resolved!.line, code).toMatch(/^Чтение сохранённых данных · \d+ фрагмент/);
    }
  });

  it('rejects nonmatching, mixed, dynamic, commented, truncated and oversized scripts', () => {
    const rejected = [
      '',
      '   ',
      'load("sample")[0];',
      'text(load(name)[0]);',
      'text(load("")[0]);',
      'text(load("sample", 2)[0]);',
      'text(load("sample")[0], "extra");',
      'text(load("sample")[0],);',
      'text(load("sample")[0]) text(load("sample")[1]);',
      'text(load("sample")[0]);;',
      'text(load("sample")[0]); console.log(1);',
      'const value = load("sample")[0];\ntext(value);',
      'text(await load("sample")[0]);',
      'text(load("sample")[0] + 1);',
      'text(load("sample").map((value) => value));',
      'text(load("sample")[index]);',
      'text(load("sample")[0.5]);',
      'text(load("sample")[-1]);',
      'text(load("sample")[1e2]);',
      'text(load("sample")["pa" + "rams"][0]);',
      'text(load(`sample`)[0]);',
      'text(load("sample")["unterminated]);',
      'text(load("sample").slice(start)[0]);',
      'text(load("sample").slice(4, end)[0]);',
      'text(load("sample").slice(-1)[0]);',
      'text(load("sample").slice(1.5)[0]);',
      'text(load("sample").slice()[0]);',
      'text(load("sample")[0]); // comment',
      '// text(load("sample")[0]);',
      '/* note */ text(load("sample")[0]);',
      'text(load("sample")[0]); return await api("mcp__taiga__taiga_task_list")',
      'text(load("sample")[0]); await tools.mcp__solidcraft__find_commands({ query: "фаска" });',
      'text(load("sample")[0]); load("sample").push(1);',
      'text(load("sample")[0]);' + ' '.repeat(9000)
    ];
    for (const code of rejected) expect(card(code), code.slice(0, 100)).toBeNull();

    const tooMany = 'text(load("sample")[0]);'.repeat(65);
    expect(card(tooMany)).toBeNull();
  });

  it('rejects partial and truncated history without guessing', () => {
    const partial = cardCall(callBlock('codemode', { code: EXAMPLE }), null, { root: true });
    partial.partial = true;
    expect(resolveCard(partial, NOW)).toBeNull();

    const truncated = cardCall(callBlock('codemode', { code: EXAMPLE }, { truncated: true }), null, { root: true });
    expect(resolveCard(truncated, NOW)).toBeNull();

    const stored = card(EXAMPLE, 'out', {});
    expect(stored).not.toBeNull();
    expect(stored?.line).toBe('Чтение сохранённых данных · 3 фрагмента');
    expect(resolveCard(made('codemode', { code: EXAMPLE, extra: 1 }, 'out'), NOW)).toBeNull();
  });

  it('keeps nested calls and mixed real actions as they are today', () => {
    const nested = resolveCard(made('codemode', { code: EXAMPLE }, 'out', { nested: 1 }), NOW) as
      | (NonNullable<ReturnType<typeof resolveCard>> & { data: ScriptData })
      | null;
    expect(nested).not.toBeNull();
    expect(nested!.line).toBe('Скрипт: 1 вызов');
    expect(nested!.line).not.toContain('Чтение сохранённых данных');
  });

  it('does not classify output JSON or tool names in output as new operations', () => {
    const output = JSON.stringify({ commands: [{ id: 'fillet_edge' }], orcaslicer: { state: 'completed' }, gcode: 'G1 X0' });
    const resolved = requiredCard('text(load("sample").slice(4)[2]);', output);
    expect(resolved.line).toBe('Чтение сохранённых данных · 1 фрагмент');
    expect(resolved.line).not.toContain('SolidCraft');
    expect(resolved.line).not.toContain('OrcaSlicer');
    expect(resolved.line).not.toContain('G1');
  });

  it('keeps script errors visible on the neutral stored-read card', () => {
    const call = cardCall(callBlock('codemode', { code: EXAMPLE }), resultBlock('boom: RAW_STORED_ERROR', { summary: 'error' }), {
      root: true
    });
    const resolved = resolveCard(call, NOW);
    expect(resolved).not.toBeNull();
    expect(resolved?.line).toBe('Чтение сохранённых данных · 3 фрагмента');
    expect(resolved?.word).toEqual({ word: 'ошибка', tone: 'danger' });
  });

  it('preserves #347 api lookup and gives SolidCraft and OrcaSlicer meaningful provider names', () => {
    const taiga = card('return await api("mcp__taiga__taiga_project_schema","mcp__taiga__taiga_task_list","mcp__taiga__taiga_epic_list","mcp__taiga__taiga_comment_list")');
    expect(taiga).not.toBeNull();
    expect(taiga?.line).toBe('Изучила инструменты Taiga · 4');

    const singleTaiga = card('return await api("mcp__taiga__taiga_task_list")');
    expect(singleTaiga).not.toBeNull();
    expect(singleTaiga?.line).toBe('Изучила инструменты Taiga · 1');

    const solidcraft = card('return await api("mcp__solidcraft__find_commands")');
    expect(solidcraft).not.toBeNull();
    expect(solidcraft?.line).toBe('Изучила инструменты SolidCraft · 1');
    expect(solidcraft?.data.lookup?.provider).toBe('SolidCraft');
    expect(solidcraft?.data.lookup?.names).toEqual(['Поиск команд']);

    const orca = card('return await api("mcp__orcaslicer__slice")');
    expect(orca).not.toBeNull();
    expect(orca?.line).toBe('Изучила инструменты OrcaSlicer · 1');
    expect(orca?.data.lookup?.provider).toBe('OrcaSlicer');
    expect(orca?.data.lookup?.names[0]).toContain('Запуск слайсинга');
  });
});

describe('Pi stored-data read in the mounted timeline', () => {
  it('renders a compact neutral row and keeps raw script and output on expansion', () => {
    const target = renderTimeline(step('codemode', { code: EXAMPLE }, 'STORED_OUTPUT_MARKER').entries);
    const row = target.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('Чтение сохранённых данных · 3 фрагмента');
    expect(row.textContent).not.toContain('SolidCraft');
    expect(row.textContent).not.toContain('OrcaSlicer');
    expect(row.textContent).not.toContain('load(');
    expect(row.textContent).not.toContain('STORED_OUTPUT_MARKER');

    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain(EXAMPLE);
    expect(row.textContent).toContain('STORED_OUTPUT_MARKER');
    expect(row.textContent).not.toContain('SolidCraft');
    expect(row.textContent).not.toContain('OrcaSlicer');
  });

  it('keeps raw output reachable when the stored-read script fails', () => {
    const failed = step('codemode', { code: EXAMPLE }, 'boom: RAW_STORED_ERROR', { failed: true });
    const target = renderTimeline(failed.entries);
    const row = target.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(row).not.toBeNull();
    expect(row.dataset.state).toBe('error');
    expect(row.querySelector<HTMLElement>('[data-role="card-state"]')?.textContent).toBe('ошибка');
    expect(row.textContent).toContain('Чтение сохранённых данных · 3 фрагмента');
    row.querySelector<HTMLButtonElement>('button.hit')!.click();
    flushSync();
    expect(row.textContent).toContain(EXAMPLE);
    expect(row.textContent).toContain('RAW_STORED_ERROR');
  });

  it('keeps nested real calls separate without a parent stored-read row', () => {
    const script = block('tool_call', {
      tool: 'codemode',
      text: JSON.stringify({ code: 'const r = await tools.mcp__solidcraft__find_commands({ query: "фаска" });\ntext(r);' })
    });
    const child = step('mcp__solidcraft__find_commands', { query: 'фаска' }, JSON.stringify({ commands: [{ id: 'chamfer_edge', name: 'Фаска' }] }), {
      parentId: script.id
    });
    const scriptResult = block('tool_result', { parentId: script.id, text: 'SCRIPT_OUTPUT' });
    const target = renderTimeline([entry(script), ...child.entries, entry(scriptResult)]);
    const cards = [...target.querySelectorAll<HTMLElement>('[data-card]')].map((row) => row.dataset.card);
    expect(cards).toEqual(['solidcraft.find_commands']);
    expect(target.textContent).toContain('Поиск команд SolidCraft · фаска · 1');
    expect(target.textContent).not.toContain('Чтение сохранённых данных');
    expect(target.querySelector('[data-card="script.run"]')).toBeNull();
  });

  it('falls back to the generic tool block for partial or nonmatching scripts', () => {
    const nonmatching = step('codemode', { code: 'text(load("sample")[index]);' }, 'STORED_OUTPUT');
    const fallback = renderTimeline(nonmatching.entries);
    expect(fallback.querySelector('[data-card="script.run"]')).toBeNull();
    expect(fallback.querySelector('.tool')).not.toBeNull();

    const truncated = step('codemode', { code: EXAMPLE }, 'STORED_OUTPUT', { truncated: true });
    const truncatedTarget = renderTimeline(truncated.entries);
    expect(truncatedTarget.querySelector('[data-card="script.run"]')).toBeNull();
    expect(truncatedTarget.querySelector('.tool')).not.toBeNull();
  });

  it('mounts pure api documentation with SolidCraft and OrcaSlicer names, not stored reads', () => {
    const target = renderTimeline(step('codemode', { code: 'return await api("mcp__solidcraft__find_commands")' }, 'docs').entries);
    const row = target.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(row).not.toBeNull();
    expect(row.textContent).toContain('Изучение инструментов SolidCraft · 1');
    expect(row.textContent).not.toContain('Изучила инструменты SolidCraft');
    expect(row.querySelector<HTMLElement>('[data-role="script-lookups"]')?.textContent).toContain('Поиск команд');
    expect(row.textContent).not.toContain('Чтение сохранённых данных');

    const orcaTarget = renderTimeline(step('codemode', { code: 'return await api("mcp__orcaslicer__slice")' }, 'docs').entries);
    const orcaRow = orcaTarget.querySelector<HTMLElement>('[data-card="script.run"]')!;
    expect(orcaRow).not.toBeNull();
    expect(orcaRow.textContent).toContain('Изучение инструментов OrcaSlicer · 1');
    expect(orcaRow.textContent).not.toContain('Изучила инструменты OrcaSlicer');
    expect(orcaRow.querySelector<HTMLElement>('[data-role="script-lookups"]')?.textContent).toContain('Запуск слайсинга');
  });

  it('keeps the stored-read script row noisy like other script cards', () => {
    expect(cardNoise({ kind: 'tool_call', toolName: 'codemode' })).toBe(true);
  });
});
