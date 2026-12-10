import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import ToolCard from '#lib/timeline/cards/ToolCard.svelte';
import { BlockModel, type BlockMedia } from '#lib/stores/blocks.js';
import type { TimelineEntry } from '#lib/stores/timeline.js';
import { FeedFolds } from '#lib/timeline/folds.js';
import { blockLinks } from '#lib/timeline/rows.js';

let serial = 0;

function media(id: string): BlockMedia {
  return { media_id: id, mime: 'image/jpeg', width: 320, height: 200, ready: true };
}

function entry(block: BlockModel): TimelineEntry {
  serial += 1;
  return { kind: 'block', key: `block:${block.id}`, seq: String(serial), block };
}

function call(tool: string, input: unknown): BlockModel {
  serial += 1;
  const block = new BlockModel(`call-${serial}`, 'tool_call');
  block.toolName = tool;
  block.agent = 'orchestrator';
  block.state = 'final';
  block.text = JSON.stringify(input);
  block.createdAt = Date.parse('2026-12-10T10:00:00.000Z');
  block.finishedAt = block.createdAt;
  return block;
}

function result(parent: BlockModel): BlockModel {
  serial += 1;
  const block = new BlockModel(`result-${serial}`, 'tool_result');
  block.agent = 'orchestrator';
  block.parentId = parent.id;
  block.state = 'final';
  block.text = 'Read image file [image/jpeg]';
  block.createdAt = Date.parse('2026-12-10T10:00:01.000Z');
  block.finishedAt = block.createdAt;
  return block;
}

function render(callBlock: BlockModel, resultBlock: BlockModel | null) {
  const entries = resultBlock ? [entry(callBlock), entry(resultBlock)] : [entry(callBlock)];
  const links = blockLinks(entries);
  const target = document.createElement('div');
  document.body.appendChild(target);
  const instance = mount(ToolCard, {
    target,
    props: {
      block: callBlock,
      result: resultBlock,
      background: null,
      working: false,
      now: Date.parse('2026-12-10T10:05:00.000Z'),
      open: false,
      onToggle: () => undefined,
      load: async () => ({ text: '', offset: 0, total: 0 }) as never,
      links,
      folds: new FeedFolds(),
      conversationId: 'c1'
    }
  });
  flushSync();
  return { target, instance };
}

beforeEach(() => {
  vi.stubGlobal('matchMedia', (query: string) => ({
    media: query,
    matches: false,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    onchange: null,
    dispatchEvent: vi.fn(),
    addListener: vi.fn(),
    removeListener: vi.fn()
  }));
});

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.textContent = '';
});

describe('result media on a paired tool call', () => {
  it('history_shows_a_result_only_image_on_the_call_row', () => {
    const owner = call('read', { path: '/w/photo.jpg' });
    const answer = result(owner);
    answer.media = [media('m-result')];
    const { target, instance } = render(owner, answer);

    expect(target.querySelector('[data-viewer-thumb="m-result"]')).not.toBeNull();
    expect(target.querySelector('a[aria-label="Открыть картинку"]')?.getAttribute('href')).toBe('/api/v1/media/m-result');
    unmount(instance);
  });

  it('a_late_result_media_attachment_appears_live', () => {
    const owner = call('read', { path: '/w/photo.jpg' });
    const answer = result(owner);
    const { target, instance } = render(owner, answer);
    expect(target.querySelector('[data-viewer-thumb]')).toBeNull();

    answer.media = [media('m-live')];
    flushSync();

    expect(target.querySelector('[data-viewer-thumb="m-live"]')).not.toBeNull();
    unmount(instance);
  });

  it('call_attached_media_of_other_adapters_still_renders', () => {
    const owner = call('Read', { file_path: '/w/photo.png' });
    owner.media = [media('m-call')];
    const { target, instance } = render(owner, result(owner));

    expect(target.querySelector('[data-viewer-thumb="m-call"]')).not.toBeNull();
    unmount(instance);
  });

  it('the_same_image_on_the_call_and_its_result_is_shown_once', () => {
    const owner = call('Read', { file_path: '/w/photo.png' });
    owner.media = [media('m-both')];
    const answer = result(owner);
    answer.media = [media('m-both')];
    const { target, instance } = render(owner, answer);

    expect(target.querySelectorAll('[data-viewer-thumb="m-both"]')).toHaveLength(1);
    unmount(instance);
  });

  it('an_ordinary_text_read_keeps_its_plain_card_without_a_picture', () => {
    const owner = call('read', { path: '/w/readme.md' });
    const answer = result(owner);
    answer.text = '1\t# Заголовок';
    const { target, instance } = render(owner, answer);

    expect(target.querySelector('[data-viewer-thumb]')).toBeNull();
    expect(target.querySelector('[data-role="read-name"]')).not.toBeNull();
    unmount(instance);
  });

  it('a_browser_card_keeps_showing_its_own_result_image', () => {
    const owner = call('mcp__agent-f__read_page', { url: 'https://example.test/' });
    const answer = result(owner);
    answer.media = [media('m-browser')];
    const { target, instance } = render(owner, answer);

    expect(target.querySelector('[data-role="browser-shots"] [data-viewer-thumb="m-browser"]')).not.toBeNull();
    unmount(instance);
  });
});
