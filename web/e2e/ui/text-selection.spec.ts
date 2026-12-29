import { createHash } from 'node:crypto';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

const code = 'const sample = "' + 'x'.repeat(320) + '";';
const common = ['Начало **важной** строки.', '', '```ts', code, '```'].join('\n');
const draft = common + '\n\nСм. [пример][ref].';
const final = draft + '\n\n[ref]: https://example.com/';

async function stream(page: Page, content = draft) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Выделение' });
  const feed = new Feed(api, Date.UTC(2025, 0, 1));
  feed.input('Покажи пример.');
  const block = feed.block({ state: 'streaming', input_command_id: api.id(), content });
  api.blocks.set(block.id, { state: 'streaming', rev: 1, text: content });
  api.histories.set(id, feed.items);
  api.bindConversation(id);
  const scope = `conversation:${id}`;
  hub.reach(scope, String(feed.seq));
  await installChatRoutes(page, hub, api, '00000000-0000-4000-8000-0000000000d1');
  // После загрузки страницы клиент ещё открывает чат и получает исходный снимок.
  const [snapshot] = await Promise.all([
    page.waitForResponse(`**/api/v1/conversations/${id}/snapshot`),
    page.goto(`/c/${id}`)
  ]);
  expect(snapshot.ok()).toBe(true);
  await expect.poll(() => hub.subscribed(scope)).toBe(true);
  const root = page.locator(`.feed .text[data-block="${block.id}"]`);
  await expect(root.locator('.caret')).toBeAttached();
  return {
    root,
    append(text: string) {
      hub.append(scope, {
        kind: 'block_delta', conversation_id: id,
        payload: { block_id: block.id, base_rev: 1, rev: 2, append: text }
      });
      hub.flush();
    },
    finish(text = final, rev = 2) {
      api.blocks.set(block.id, { state: 'final', rev, text });
      hub.append(scope, {
        kind: 'block_final', conversation_id: id,
        payload: {
          block_id: block.id, rev, text, checksum: createHash('sha256').update(text).digest('hex'),
          text_omitted: false, summary: null
        }
      });
      hub.flush();
    }
  };
}

// Проверяем вставкой в одноразовое поле. За пределы страницы возвращаем только знакомый образец.
async function copySelection(page: Page, expected: string) {
  if (!await page.evaluate(() => getSelection()?.toString())) return '';
  await page.keyboard.press('Control+c');
  return paste(page, expected);
}

async function paste(page: Page, expected: string) {
  const field = await page.evaluateHandle(() => {
    const input = document.createElement('textarea');
    document.body.append(input);
    input.focus();
    return input;
  });
  await page.keyboard.press('Control+v');
  const copied = await field.evaluate((input, value) => {
    const matches = input.value === value;
    // Следующей вставке не должен достаться образец от предыдущей проверки.
    input.value = '---';
    input.select();
    return matches ? value : null;
  }, expected);
  await page.keyboard.press('Control+c');
  await field.evaluate(input => input.remove());
  await field.dispose();
  return copied;
}

for (const part of ['prose', 'code', 'equal-count shift'] as const) {
  test(`selection survives final markdown and highlighting in ${part}`, async ({ page, browserName }, info) => {
    const shift = part === 'equal-count shift';
    const { root, finish } = await stream(page, shift ? common + '\n\n**Черновик**' : draft);
    if (shift) {
      await expect(root.locator('p:last-child .caret')).toHaveCount(1);
      await root.getByRole('button', { name: 'Скопировать код' }).press('Enter');
      await expect(root.locator('.copy-status')).not.toBeEmpty();
    }
    const expected = part !== 'prose' ? code.slice(2, 28) : 'ало важной стр';
    const original = await root.evaluateHandle(node => {
      const p = node.querySelector('p')!;
      const pre = node.querySelector('pre')!;
      const code = pre.querySelector('code')!;
      pre.scrollLeft = 180;
      return { p, strong: p.querySelector('strong')!, pre, code };
    });
    const select = () => original.evaluate(({ p, code }, part) => {
      const selection = getSelection()!;
      if (part !== 'prose') selection.setBaseAndExtent(code.firstChild!, 28, code.firstChild!, 2);
      else selection.setBaseAndExtent(p.firstChild!, 3, p.lastChild!, 4);
    }, part);
    const read = () => root.evaluate((node, old) => ({
      selected: getSelection()!.toString(),
      offset: node.querySelector('pre')!.scrollLeft,
      same: Object.entries(old).every(([tag, el]) => node.querySelector(tag) === el),
      highlighted: !!node.querySelector('code.hljs .hljs-keyword'),
      link: node.querySelector('a')?.getAttribute('href') ?? null
    }), original);
    await select();
    const before = { ...await read(), copied: await copySelection(page, expected) };
    expect(before).toEqual({ selected: expected, copied: expected, offset: 180, same: true, highlighted: false, link: null });
    await select();
    if (shift) {
      finish('# Заголовок\n\n' + common);
      await expect(root.locator('h1')).toHaveText('Заголовок');
      await expect(root.locator('p')).toHaveCount(1);
      await expect(root).not.toContainText('Черновик');
    } else {
      finish();
      await expect(root.locator('a')).toHaveText('пример');
    }
    await expect.soft(root.locator('code.hljs .hljs-keyword')).toHaveText('const');
    await expect.soft(root.locator('.caret, .reveal-word')).toHaveCount(0);
    const after = { ...await read(), copied: await copySelection(page, expected) };
    await info.attach('selection', { body: JSON.stringify({ part, before, after }), contentType: 'application/json' });
    await original.dispose();
    expect(after).toEqual({ ...before, highlighted: true, link: shift ? null : 'https://example.com/' });
    await expect(root.getByRole('region', { name: 'Код' })).toHaveAttribute('tabindex', '0');
    await expect(root.locator('pre code')).toHaveJSProperty('textContent', code + '\n');
    const button = root.getByRole('button', { name: 'Скопировать код' });
    await expect(button).toHaveCount(1);
    if (browserName === 'chromium') {
      await page.context().grantPermissions(['clipboard-write'], { origin: new URL(page.url()).origin });
      await button.click();
    } else {
      await button.press('Enter');
    }
    await expect(button).toHaveAttribute('data-copied', 'done');
    expect(await paste(page, code + '\n')).toBe(code + '\n');
  });
}

test('selection inside a revealing word survives animation cleanup and finalization', async ({ page }) => {
  const { root, append, finish } = await stream(page, 'первая');
  // Останавливаем именно анимацию слова, чтобы выделить его до снятия обёртки.
  await root.evaluate(node => {
    node.addEventListener('animationstart', event => {
      const word = event.target;
      if (word instanceof HTMLElement && word.classList.contains('reveal-word')) {
        for (const animation of word.getAnimations()) animation.pause();
      }
    });
  });
  append(' вторая');
  const word = root.locator('.reveal-word');
  await expect(word).toHaveText('вторая');
  await word.evaluate(node => {
    getSelection()!.setBaseAndExtent(node.parentNode!.firstChild!, 3, node.firstChild!, 4);
    for (const animation of node.getAnimations()) animation.finish();
  });
  const selected = () => page.evaluate(() => getSelection()?.toString());
  await expect(word).toHaveCount(0);
  expect(await selected()).toBe('вая втор');
  finish('первая вторая', 3);
  await expect(root.locator('.caret')).toHaveCount(0);
  expect(await selected()).toBe('вая втор');
  expect(await copySelection(page, 'вая втор')).toBe('вая втор');
});

for (const phase of ['last', 'final', 'delta'] as const) {
  for (const backwards of [false, true]) {
    const direction = backwards ? 'backwards' : 'forward';
    test(`plain paragraph keeps ${direction} selection after whitespace removal (${phase})`, async ({ page }) => {
      const text = 'Alpha beta\n\nAlpha beta ';
      const { root, append, finish } = await stream(page, text);
      const paragraph = root.locator('p').nth(1);
      await expect(paragraph).toHaveJSProperty('textContent', 'Alpha beta ');
      const original = await paragraph.evaluateHandle((p, backwards) => {
        const node = p.firstChild!;
        getSelection()!.setBaseAndExtent(node, backwards ? 5 : 0, node, backwards ? 0 : 5);
        return node;
      }, backwards);
      expect(await page.evaluate(() => getSelection()?.toString())).toBe('Alpha');
      const suffix = phase === 'last' ? '' : '\n\nGamma';
      if (phase === 'delta') append(suffix);
      else finish(text + suffix);
      await expect(root.locator('p')).toHaveCount(suffix ? 3 : 2);
      if (suffix) await expect(root.locator('p').last()).toHaveText('Gamma');
      if (phase === 'delta') await expect(root.locator('.caret')).toHaveCount(1);
      else await expect(root.locator('.caret, .reveal-word')).toHaveCount(0);
      await expect(paragraph).toHaveJSProperty('textContent', 'Alpha beta');
      const after = await paragraph.evaluate((p, node) => {
        const selection = getSelection()!;
        return {
          same: p.firstChild === node && selection.anchorNode === node && selection.focusNode === node,
          selected: selection.toString(),
          offsets: [selection.anchorOffset, selection.focusOffset]
        };
      }, original);
      await original.dispose();
      expect(after).toEqual({ same: true, selected: 'Alpha', offsets: backwards ? [5, 0] : [0, 5] });
      expect(await copySelection(page, 'Alpha')).toBe('Alpha');
    });
  }
}
