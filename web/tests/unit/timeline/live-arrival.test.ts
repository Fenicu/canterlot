import { createHash } from 'node:crypto';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { FakeHub, FakeHubApi, seedConversation } from '../../../testing/fake-hub';
import { ChatStore, type HistoryBlock, type HistoryItem } from '#lib/stores/chat.svelte.js';
import type { OpJournal } from '#lib/ops/journal.js';
import type { DraftStore } from '#lib/drafts/store.js';
import type { ConnectionManager } from '#lib/sync/connection.js';
import { sha256Hex } from '#lib/stores/blocks.js';
import Timeline from '#lib/timeline/Timeline.svelte';
import { frame, motionTokens, setReducedMotion, ticker } from './support/live-motion';

class Quiet {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

const NOW = Date.parse('2026-12-18T10:00:00.000Z');
const RUN = '00000000-0000-4000-8000-0000000000c1';

function checksum(text: string): string {
  return createHash('sha256').update(text).digest('hex');
}

function historyBlock(
  api: FakeHubApi,
  id: string,
  seq: number,
  text: string,
  opts: Partial<HistoryBlock> & { content?: string } = {}
): HistoryBlock {
  const content = opts.content ?? text;
  const rev = opts.rev ?? ((opts.state as 'streaming' | 'final' | undefined) === 'streaming' ? 0 : 1);
  api.blocks.set(id, { text: content, rev, state: (opts.state as 'streaming' | 'final') ?? 'final' });
  return {
    kind: 'block',
    id,
    block_kind: 'text',
    content,
    content_bytes: content.length,
    content_truncated: false,
    created_seq: String(seq),
    created_at: new Date(NOW).toISOString(),
    started_at: new Date(NOW).toISOString(),
    finished_at: opts.state === 'streaming' ? null : new Date(NOW).toISOString(),
    rev,
    state: 'final',
    agent: 'orchestrator',
    model: 'sample',
    tool_name: null,
    summary: null,
    parent_block_id: null,
    input_command_id: `00000000-0000-4000-8000-00000000c${String(seq).padStart(3, '0')}`,
    line_count: content.split('\n').length,
    ...opts
  } as HistoryBlock;
}

interface Opened {
  api: FakeHubApi;
  hub: FakeHub;
  store: ChatStore;
  id: string;
  scope: string;
  target: HTMLElement;
  emit: (kind: string, payload: Record<string, unknown>) => void;
  pull: () => void;
  grant: () => HTMLElement;
  views: Array<ReturnType<typeof mount>>;
  mountTimeline: () => void;
  unmountTimeline: () => void;
}

async function opened(items: (api: FakeHubApi) => HistoryItem[] = () => []): Promise<Opened> {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  const id = seedConversation(api, {
    title: 'Живая сессия',
    harness: { id: 'opencode', title: 'OpenCode', provider: 'opencode' },
    model: 'sample'
  });
  api.histories.set(id, items(api));
  api.bindConversation(id);
  const scope = `conversation:${id}`;
  const store = new ChatStore(id, {
    api: {
      conversationSnapshot: (conversation) => api.conversationSnapshot(conversation),
      history: (conversation, query) => api.history(conversation, query),
      events: async (name, after, limit) => hub.range(name, after, limit),
      markRead: async () => undefined
    },
    ops: { ops: new Map(), settle() {}, onOrphanRefused: () => () => undefined } as unknown as OpJournal,
    drafts: {} as DraftStore,
    connection: { subscribe: () => ({ release() {}, resync() {}, status: 'idle', cursor: '0' }) } as unknown as ConnectionManager,
    blockIO: { fetchContent: async () => Promise.reject(new Error('not used')), sha256Hex },
    clock: { now: () => Date.now() },
    probe: {}
  });
  const snapshot = await api.conversationSnapshot(id);
  store.applier.applySnapshot({ ...snapshot.data, history: await api.history(id) }, snapshot.cursor);
  let cursor = hub.head(scope);
  const pull = (): void => {
    const events = hub.log(scope).filter((event) => BigInt(event.scope_seq) > BigInt(cursor));
    cursor = hub.head(scope);
    if (events.length > 0) store.applier.applyEvents(events.map((event) => ({ event, overlap: false })));
  };
  const target = document.createElement('div');
  document.body.appendChild(target);
  const views: Array<ReturnType<typeof mount>> = [];
  const mountTimeline = (): void => {
    views.push(mount(Timeline, { target, props: { chat: store, now: NOW } }));
    flushSync();
  };
  const unmountTimeline = (): void => {
    for (const view of views.splice(0)) void unmount(view);
    target.textContent = '';
    flushSync();
  };
  return {
    api,
    hub,
    store,
    id,
    scope,
    target,
    emit(kind, payload) {
      hub.append(scope, { kind, conversation_id: id, payload });
      hub.flush();
    },
    pull,
    grant: () => target,
    views,
    mountTimeline,
    unmountTimeline
  };
}

function started(
  kind: 'text' | 'reasoning' | 'tool_call' | 'tool_result' = 'text',
  blockId = '',
  run = RUN,
  extra: Record<string, unknown> = {}
): Record<string, unknown> {
  return {
    block_id: blockId,
    rev: 0,
    kind,
    input_command_id: run,
    parent_block_id: null,
    agent: 'orchestrator',
    model: 'sample',
    tool_name: null,
    summary: null,
    approved_by: null,
    ...extra
  };
}

function delta(blockId: string, rev: number, append: string): Record<string, unknown> {
  return { block_id: blockId, base_rev: rev - 1, rev, append };
}

function final(blockId: string, rev: number, text: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return { block_id: blockId, rev, text, checksum: checksum(text), text_omitted: false, summary: null, ...extra };
}

describe('живое появление ленты', () => {
  let frames: ReturnType<typeof ticker>;
  let current: Opened | undefined;

  beforeEach(() => {
    document.documentElement.style.setProperty('--motion-scale', '1');
    document.documentElement.removeAttribute('data-motion');
    setReducedMotion(false);
    localStorage.clear();
    motionTokens();
    frames = ticker();
    vi.stubGlobal('ResizeObserver', Quiet);
    vi.stubGlobal('IntersectionObserver', Quiet);
    vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(4000);
    vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(4000);
  });

  afterEach(() => {
    current?.unmountTimeline();
    current = undefined;
    frames.dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.textContent = '';
    document.documentElement.removeAttribute('style');
    document.documentElement.removeAttribute('data-motion');
    localStorage.clear();
    setReducedMotion(false);
  });

  async function boot(items?: (api: FakeHubApi) => HistoryItem[]): Promise<Opened> {
    current = await opened(items);
    current.mountTimeline();
    await frame(frames);
    await frame(frames);
    return current;
  }

  function wordCount(text: string | null | undefined, prefix: string): number {
    return text?.match(new RegExp(`${prefix}\\d+`, 'g'))?.length ?? 0;
  }

  async function drainIdle(max = 160): Promise<void> {
    for (let step = 0; step < max && frames.pending() > 0; step++) await frame(frames);
    expect(frames.pending()).toBe(0);
  }

  it('recent_history_and_midstream_opening_are_immediate_and_resume_only_new_appends', async () => {
    const historyId = '00000000-0000-4000-8000-00000000a101';
    const streamId = '00000000-0000-4000-8000-00000000a102';
    const live = await boot((api) => [
      historyBlock(api, historyId, 1, 'Совсем недавний готовый ответ без движения.'),
      historyBlock(api, streamId, 2, 'Уже пришло из потока', { state: 'streaming', content: 'Уже пришло из потока' })
    ]);
    const history = live.target.querySelector<HTMLElement>(`.prose[data-block="${historyId}"]`)!;
    const stream = live.target.querySelector<HTMLElement>(`.prose[data-block="${streamId}"]`)!;
    expect(history.textContent).toContain('Совсем недавний готовый ответ');
    expect(history.querySelector('.reveal-word')).toBeNull();
    expect(stream.textContent).toContain('Уже пришло из потока');
    expect(frames.pending()).toBe(0);

    const suffix = Array.from({ length: 16 }, (_, index) => `хвост${index}`).join(' ');
    live.emit('block_delta', delta(streamId, 1, ` и свежий ${suffix}`));
    live.pull();
    flushSync();
    // Старый текст не переигрывается, новые слова проявляются постепенно.
    expect(stream.textContent).toContain('Уже пришло из потока');
    expect(wordCount(stream.textContent, 'хвост')).toBe(0);
    const counts: number[] = [];
    for (let step = 0; step < 140; step++) {
      await frame(frames);
      counts.push(wordCount(stream.textContent, 'хвост'));
      if (counts.at(-1) === 16) break;
    }
    expect(new Set(counts.filter((count) => count > 0 && count < 16)).size).toBeGreaterThan(0);
    expect((stream.textContent ?? '').trim()).toBe(`Уже пришло из потока и свежий ${suffix}`);
  });

  it('first_live_batch_with_text_reveals_from_the_first_word_without_losing_content', async () => {
    const live = await boot();
    const blockId = live.api.id();
    const text = Array.from({ length: 10 }, (_, index) => `слово${index}`).join(' ');
    live.emit('block_started', started('text', blockId));
    live.emit('block_delta', delta(blockId, 1, text));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect(target.textContent).toContain('слово0');
    expect(target.querySelector('.reveal-word')?.textContent).toBe('слово0');
    expect(wordCount(target.textContent, 'слово')).toBe(1);
    const seen = [1];
    for (let step = 0; step < 120 && seen.at(-1)! < 10; step++) {
      await frame(frames);
      const count = wordCount(target.textContent, 'слово');
      expect(count).toBeGreaterThanOrEqual(seen.at(-1)!);
      seen.push(count);
    }
    expect(seen.at(-1)).toBe(10);
    expect(new Set(seen.filter((count) => count > 1 && count < 10)).size).toBeGreaterThan(0);
    expect((target.textContent ?? '').trim()).toBe(text);
  });

  it('short_final_response_delivered_whole_reveals_once_and_remounts_immediately', async () => {
    const live = await boot();
    const blockId = live.api.id();
    const text = 'Готово. Короткий ответ целиком.';
    live.emit('block_started', started('text', blockId));
    live.emit('block_final', final(blockId, 1, text));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect((target.textContent ?? '').trim()).toBe('Готово.');
    expect(target.querySelector('.reveal-word')?.textContent).toBe('Готово.');
    const counts: number[] = [];
    for (let step = 0; step < 80 && counts.at(-1)! !== 4; step++) {
      await frame(frames);
      counts.push(target.textContent?.match(/[А-Яа-я]+/g)?.length ?? 0);
    }
    expect((target.textContent ?? '').trim()).toBe(text);
    expect(new Set(counts.filter((count) => count > 1 && count < 4)).size).toBeGreaterThan(0);

    live.unmountTimeline();
    live.mountTimeline();
    flushSync();
    const again = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect((again.textContent ?? '').trim()).toBe(text);
    expect(again.querySelector('.reveal-word')).toBeNull();
    await drainIdle();
    expect((again.textContent ?? '').trim()).toBe(text);
  });

  it('markdown_delivered_whole_reveals_from_the_first_word_and_keeps_links', async () => {
    const live = await boot();
    const blockId = live.api.id();
    const text = 'Привет, **мир** и [ссылка](https://example.com).';
    live.emit('block_started', started('text', blockId));
    live.emit('block_final', final(blockId, 1, text));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect(target.textContent).toContain('Привет,');
    expect(target.textContent).not.toContain('ссылка');
    for (let step = 0; step < 80 && target.textContent !== 'Привет, мир и ссылка.'; step++) await frame(frames);
    expect((target.textContent ?? '').trim()).toBe('Привет, мир и ссылка.');
    expect(target.querySelector('strong')?.textContent).toBe('мир');
    expect(target.querySelector('a')?.getAttribute('href')).toBe('https://example.com');
  });

  it('fresh_tool_cards_fallback_and_group_enter_once_and_do_not_replay_on_status_change', async () => {
    const live = await boot();
    const fallbackId = live.api.id();
    const shellId = live.api.id();
    const readId = live.api.id();
    const secondReadId = live.api.id();
    live.emit('block_started', started('tool_call', fallbackId, RUN, { tool_name: 'CustomUnknown', summary: 'неизвестный вызов' }));
    live.emit('block_final', final(fallbackId, 1, '{"x":1}'));
    live.emit('block_started', started('tool_call', shellId, RUN, { tool_name: 'Bash', summary: 'Проверка' }));
    live.emit('block_final', final(shellId, 1, '{"command":"echo hi","description":"Проверка"}'));
    live.emit('block_started', started('tool_call', readId, RUN, { tool_name: 'Read', summary: '/srv/a.ts' }));
    live.emit('block_started', started('tool_call', secondReadId, RUN, { tool_name: 'Read', summary: '/srv/b.ts' }));
    live.pull();
    flushSync();
    const fallback = live.target.querySelector<HTMLElement>('.tool')!;
    const shell = live.target.querySelector<HTMLElement>('.feed-card')!;
    const group = live.target.querySelector<HTMLElement>('.steps')!;
    expect(fallback).not.toBeNull();
    expect(shell).not.toBeNull();
    expect(group).not.toBeNull();
    for (const node of [fallback, shell, group]) {
      expect(node.style.opacity).toBe('0');
      expect(node.style.transform).toContain('translateY(8px)');
    }
    await frame(frames, 80);
    for (const node of [fallback, shell, group]) {
      expect(Number(node.style.opacity)).toBeGreaterThan(0);
      expect(Number(node.style.opacity)).toBeLessThan(1);
    }
    await frame(frames, 120);
    await frame(frames, 100);
    for (const node of [fallback, shell, group]) {
      expect(node.style.opacity).toBe('');
      expect(node.style.transform).toBe('');
    }
    // Финал вызова не переигрывает появление той же карточки.
    live.emit('block_final', final(readId, 1, '{"file_path":"/srv/a.ts"}'));
    live.pull();
    flushSync();
    const after = live.target.querySelector<HTMLElement>('.feed-card')!;
    expect(after.style.opacity).toBe('');
    expect(after.style.transform).toBe('');
  });

  it('custom_animated_cards_keep_their_own_effect_without_a_second_fade', async () => {
    const live = await boot();
    const todoId = live.api.id();
    const agentId = live.api.id();
    live.emit('block_started', started('tool_call', todoId, RUN, { tool_name: 'todowrite', summary: 'Список' }));
    live.emit('block_final', final(todoId, 1, '{"todos":[{"content":"Пункт","status":"completed"}]}'));
    live.emit('block_started', started('tool_call', agentId, RUN, { tool_name: 'Agent', summary: 'Субагент' }));
    live.emit('block_final', final(agentId, 1, '{"description":"Дело"}'));
    live.pull();
    flushSync();
    const todoCard = live.target.querySelector<HTMLElement>('.feed-card')!;
    expect(todoCard.style.opacity).toBe('');
    expect(todoCard.style.transform).toBe('');
    expect(todoCard.querySelector('.items[data-arriving]')).not.toBeNull();
    const sub = live.target.querySelector<HTMLElement>('.sub')!;
    expect(sub.style.opacity).toBe('');
    expect(sub.style.transform).toBe('');
    expect(sub.hasAttribute('data-grows')).toBe(true);
  });

  it('fresh_rich_dil_answer_card_fades_and_rises_once_and_history_is_immediate', async () => {
    const live = await boot();
    const blockId = live.api.id();
    const source = 'Обычный текст.\n\n<box border padding={3}><title>Схема</title><text>Да</text></box>';
    live.emit('block_started', started('text', blockId, RUN, { main_assistant_text: true }));
    live.emit('block_final', final(blockId, 1, source));
    live.pull();
    flushSync();
    const card = live.target.querySelector<HTMLElement>('.dil-card')!;
    expect(card).not.toBeNull();
    expect(card.style.opacity).toBe('0');
    expect(card.style.transform).toContain('translateY(8px)');
    await frame(frames, 80);
    expect(Number(card.style.opacity)).toBeGreaterThan(0);
    expect(Number(card.style.opacity)).toBeLessThan(1);
    await frame(frames, 200);
    expect(card.style.opacity).toBe('');
    expect(card.style.transform).toBe('');
    expect(card.textContent).toContain('Схема');

    // История с той же разметкой входит сразу.
    const oldId = '00000000-0000-4000-8000-00000000b201';
    live.unmountTimeline();
    const second = await opened((api) => [
      historyBlock(api, oldId, 1, source, { main_assistant_text: true })
    ]);
    current = second;
    second.mountTimeline();
    flushSync();
    const old = second.target.querySelector<HTMLElement>('.dil-card')!;
    expect(old).not.toBeNull();
    expect(old.style.opacity).toBe('');
    expect(old.style.transform).toBe('');
  });

  it('hidden_background_catch_up_is_immediate_then_new_appends_animate_after_visibility', async () => {
    const live = await boot();
    const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
    const blockId = live.api.id();
    live.emit('block_started', started('text', blockId));
    live.emit('block_delta', delta(blockId, 1, 'скрыто1 скрыто2 скрыто3 скрыто4'));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect((target.textContent ?? '').trim()).toBe('скрыто1 скрыто2 скрыто3 скрыто4');
    for (let step = 0; step < 4; step++) await frame(frames);
    expect((target.textContent ?? '').trim()).toBe('скрыто1 скрыто2 скрыто3 скрыто4');

    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event('visibilitychange'));
    flushSync();
    expect((target.textContent ?? '').trim()).toBe('скрыто1 скрыто2 скрыто3 скрыто4');
    await frame(frames);
    expect(wordCount(target.textContent, 'скрыто')).toBe(4);

    live.emit('block_delta', delta(blockId, 2, ' видно1 видно2 видно3 видно4'));
    live.pull();
    flushSync();
    expect(target.textContent).toContain('скрыто1 скрыто2 скрыто3 скрыто4');
    expect(wordCount(target.textContent, 'видно')).toBe(0);
    for (let step = 0; step < 100 && wordCount(target.textContent, 'видно') < 4; step++) await frame(frames);
    expect((target.textContent ?? '').trim()).toBe('скрыто1 скрыто2 скрыто3 скрыто4 видно1 видно2 видно3 видно4');
  });

  it('reduced_motion_shows_text_and_cards_immediately_without_pending_frames', async () => {
    setReducedMotion(true);
    const live = await boot();
    const textId = live.api.id();
    const toolId = live.api.id();
    live.emit('block_started', started('text', textId));
    live.emit('block_final', final(textId, 1, 'Первое второе третье.'));
    live.emit('block_started', started('tool_call', toolId, RUN, { tool_name: 'Bash', summary: 'Проверка' }));
    live.emit('block_final', final(toolId, 1, '{"command":"echo hi","description":"Проверка"}'));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${textId}"]`)!;
    const card = live.target.querySelector<HTMLElement>('.feed-card')!;
    expect((target.textContent ?? '').trim()).toBe('Первое второе третье.');
    expect(target.querySelector('.reveal-word')).toBeNull();
    expect(card.style.opacity).toBe('');
    expect(card.style.transform).toBe('');
    await drainIdle();
    expect((target.textContent ?? '').trim()).toBe('Первое второе третье.');
    expect(card.style.opacity).toBe('');
    expect(card.style.transform).toBe('');
  });

  it('off_and_reduced_motion_show_text_and_cards_immediately_and_turning_off_snaps_mid_flight', async () => {
    document.documentElement.style.setProperty('--motion-scale', '0');
    const live = await boot();
    const blockId = live.api.id();
    live.emit('block_started', started('text', blockId));
    live.emit('block_final', final(blockId, 1, 'Первое второе третье.'));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect((target.textContent ?? '').trim()).toBe('Первое второе третье.');
    expect(target.querySelector('.reveal-word')).toBeNull();
    await drainIdle();
    expect((target.textContent ?? '').trim()).toBe('Первое второе третье.');

    // Обычный режим и выключение посреди появления.
    document.documentElement.style.setProperty('--motion-scale', '1');
    document.documentElement.dataset.motion = 'on';
    live.unmountTimeline();
    const live2 = await boot();
    const id2 = live2.api.id();
    live2.emit('block_started', started('text', id2));
    live2.emit('block_delta', delta(id2, 1, Array.from({ length: 16 }, (_, index) => `раз${index}`).join(' ')));
    live2.pull();
    flushSync();
    const target2 = live2.target.querySelector<HTMLElement>(`.prose[data-block="${id2}"]`)!;
    expect(wordCount(target2.textContent, 'раз')).toBe(1);
    await frame(frames, 16);
    expect(wordCount(target2.textContent, 'раз')).toBeLessThan(16);
    document.documentElement.style.setProperty('--motion-scale', '0');
    document.documentElement.dataset.motion = 'off';
    await frame(frames, 16);
    expect(wordCount(target2.textContent, 'раз')).toBe(16);
    await drainIdle();
    expect((target2.textContent ?? '').trim()).toBe(Array.from({ length: 16 }, (_, index) => `раз${index}`).join(' '));
  });

  it('one_word_final_answer_fades_the_first_word_and_reaches_idle', async () => {
    const live = await boot();
    const blockId = live.api.id();
    const text = 'Один';
    live.emit('block_started', started('text', blockId));
    live.emit('block_final', final(blockId, 1, text));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    expect((target.textContent ?? '').trim()).toBe(text);
    const word = target.querySelector<HTMLElement>('.reveal-word');
    expect(word?.textContent).toBe(text);
    await drainIdle();
    expect((target.textContent ?? '').trim()).toBe(text);
  });

  it('fresh_word_is_animated_once_and_old_text_is_not_faded_on_later_updates', async () => {
    const live = await boot();
    const blockId = live.api.id();
    live.emit('block_started', started('text', blockId));
    live.emit('block_delta', delta(blockId, 1, 'старое'));
    live.pull();
    flushSync();
    const target = live.target.querySelector<HTMLElement>(`.prose[data-block="${blockId}"]`)!;
    const first = target.querySelector<HTMLElement>('.reveal-word');
    expect(first?.textContent).toBe('старое');
    first!.dispatchEvent(new Event('animationend'));
    await frame(frames);
    expect(target.querySelector('.reveal-word')).toBeNull();
    expect((target.textContent ?? '').trim()).toBe('старое');

    live.emit('block_delta', delta(blockId, 2, ' свежее'));
    live.pull();
    flushSync();
    for (let step = 0; step < 80 && !(target.textContent ?? '').includes('свежее'); step++) await frame(frames);
    expect((target.textContent ?? '').trim()).toBe('старое свежее');
    const animated = [...target.querySelectorAll<HTMLElement>('.reveal-word')].map((node) => node.textContent ?? '');
    expect(animated).not.toContain('старое');
    await drainIdle();
  });

  it('fresh_event_input_from_other_session_inks_and_recent_history_stays_dry', async () => {
    const live = await boot();
    const other = live.api.id();
    const inputId = live.api.id();
    const text = '[canterlot] Session context is 88% full.';
    const origin = {
      kind: 'event',
      chain_depth: 0,
      event: { kind: 'context_high', session_id: other, detail: '88%' }
    };
    live.emit('input_queued', {
      input_id: inputId,
      input_seq: '1',
      idempotency_key: 'other-session-event',
      state: 'queued',
      content: [{ type: 'text', text }],
      origin
    });
    live.emit('input_state_changed', { input_id: inputId, state: 'accepted', cause: 'accepted', attempt: 1 });
    live.pull();
    flushSync();
    const bubble = live.target.querySelector<HTMLElement>('.system')!;
    expect(bubble).not.toBeNull();
    const icon = bubble.querySelector<HTMLElement>('[data-role="system-icon"] svg')!;
    expect(icon.getAttribute('data-state')).toBe('ink');
    await drainIdle();

    live.unmountTimeline();
    const recent = await opened((api) => [
      {
        kind: 'input',
        id: api.id(),
        idempotency_key: 'recent-event',
        state: 'accepted',
        content: [{ type: 'text', text }],
        attachments: [],
        created_seq: '1',
        feed_seq: '1',
        created_at: new Date().toISOString(),
        origin
      } as HistoryItem
    ]);
    current = recent;
    recent.mountTimeline();
    flushSync();
    const oldBubble = recent.target.querySelector<HTMLElement>('.system')!;
    expect(oldBubble).not.toBeNull();
    expect(oldBubble.querySelector<HTMLElement>('[data-role="system-icon"] svg')!.getAttribute('data-state')).toBe('dry');
    await drainIdle();
  });

  it('late_group_expansion_does_not_replay_live_card_entry', async () => {
    const live = await boot();
    const readA = live.api.id();
    const readB = live.api.id();
    live.emit('block_started', started('tool_call', readA, RUN, { tool_name: 'Read', summary: '/srv/a.ts' }));
    live.emit('block_started', started('tool_call', readB, RUN, { tool_name: 'Read', summary: '/srv/b.ts' }));
    live.pull();
    flushSync();
    const group = live.target.querySelector<HTMLElement>('.steps')!;
    expect(group).not.toBeNull();
    await drainIdle();
    group.querySelector<HTMLButtonElement>('button.head')!.click();
    flushSync();
    const inner = [...group.querySelectorAll<HTMLElement>('.feed-card, .tool')];
    expect(inner.length).toBeGreaterThan(0);
    for (const node of inner) {
      expect(node.style.opacity).toBe('');
      expect(node.style.transform).toBe('');
    }
  });
});
