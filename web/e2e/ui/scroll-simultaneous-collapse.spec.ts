import type { Locator, Page } from '@playwright/test';
import { answerTurn } from './answer-turn';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

async function expanded(page: Page) {
  const turn = await answerTurn(page);
  turn.working('reasoning');
  const blocks = Array.from({ length: 3 }, () => turn.start('reasoning'));
  for (const block of blocks) block.write('Проверяю.  \n'.repeat(9));
  const answer = turn.start('text');
  answer.write(Array.from({ length: 60 }, (_, i) => `Строка итога ${i}.`).join('\n\n'));
  answer.finish();
  const feed = page.locator('.feed');
  const toggles = turn.card.locator('.reasoning > button');
  await expect(toggles).toHaveCount(3);
  const toggleAll = () => toggles.evaluateAll(nodes => {
    for (const button of nodes) (button as HTMLButtonElement).click();
  });
  await toggleAll();
  await expect(turn.card.locator('.reasoning .body')).toHaveCount(3);
  for (const block of blocks) block.finish();
  await expect(toggles.filter({ hasText: 'Рассуждение' })).toHaveCount(3);
  const box = (await feed.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  const gap = () => feed.evaluate(el => el.scrollHeight - el.clientHeight - el.scrollTop);
  await page.mouse.wheel(0, 3000);
  await expect.poll(gap).toBeLessThanOrEqual(1);
  return { feed, toggles, toggleAll, gap };
}

function trackReading(feed: Locator) {
  return feed.evaluateHandle(el => {
    const middle = el.getBoundingClientRect().top + el.clientHeight / 2;
    const marker = Array.from(el.querySelectorAll('.flow .text.prose p'))
      .find(p => p.getBoundingClientRect().top >= middle);
    if (!marker) throw new Error('No reading line in the middle of the feed');
    const sample = () => {
      const bounds = el.getBoundingClientRect();
      const line = marker.getBoundingClientRect();
      return {
        top: el.scrollTop, max: el.scrollHeight - el.clientHeight, y: line.top,
        visible: marker.isConnected && line.top >= bounds.top && line.bottom <= bounds.bottom,
        pinned: el.hasAttribute('data-pinned')
      };
    };
    return {
      sample,
      async frames() {
        const samples = [];
        for (let i = 0; i < 35; i++) {
          await new Promise(requestAnimationFrame);
          samples.push(sample());
        }
        return samples;
      }
    };
  });
}

test('одновременное схлопывание выше строки превышает расстояние до низа', async ({ page }, info) => {
  const { feed, toggleAll, gap } = await expanded(page);
  await page.mouse.wheel(0, -200);
  await expect.poll(gap).toBeGreaterThan(150);
  await expect(feed).not.toHaveAttribute('data-pinned');
  // Без движения между замерами видно собственную поправку ленты. Обрезку
  // scrollTop по новому низу нельзя засчитать за движение колеса.
  const reading = await trackReading(feed);
  const before = await reading.evaluate(r => r.sample());
  await toggleAll();
  await expect(feed.locator('.reasoning .body')).toHaveCount(0);
  const closed = await reading.evaluate(r => r.frames());
  const after = closed.at(-1)!;
  expect(after.pinned).toBe(false);
  await page.mouse.wheel(0, -120);
  const moved = await reading.evaluate(r => r.frames());
  const next = moved.at(-1)!;
  await reading.dispose();

  const shrink = before.max - after.max;
  const target = Math.max(0, Math.min(after.max, before.top - shrink));
  await info.attach('simultaneous', {
    body: JSON.stringify({ before, after, next, shrink, target, closed, moved }), contentType: 'application/json'
  });
  expect(shrink).toBeGreaterThan(before.max - before.top);
  expect(shrink).toBeGreaterThan(360);
  expect([before, ...closed, ...moved].every(s => s.visible)).toBe(true);
  expect(next.pinned).toBe(false);
  expect(Math.abs(after.top - next.top - 120)).toBeLessThan(2);
  expect(Math.abs(next.y - after.y + next.top - after.top)).toBeLessThan(2);
  expect(Math.max(...closed.map(s => Math.abs(s.top - target)))).toBeLessThan(2);
  expect(Math.max(...closed.map(s => Math.abs(s.y - before.y)))).toBeLessThan(2);
});

test('сворачивание одного блока во время прокрутки учитывает движение колеса', async ({ page }, info) => {
  const { feed, gap } = await expanded(page);
  await page.mouse.wheel(0, -90);
  await expect.poll(gap).toBe(90);
  const reading = await trackReading(feed);
  const before = await reading.evaluate(r => r.sample());
  await feed.evaluate(el => {
    el.addEventListener('wheel', () => {
      el.querySelector<HTMLButtonElement>('.reasoning > button')!.click();
    }, { once: true, passive: true });
  });
  await page.mouse.wheel(0, -60);
  await expect(feed.locator('.reasoning .body')).toHaveCount(2);
  const moved = await reading.evaluate(r => r.frames());
  await reading.dispose();
  const after = moved.at(-1)!;
  await info.attach('single', { body: JSON.stringify({ before, after, moved }), contentType: 'application/json' });
  expect(before.max - after.max).toBeGreaterThan(150);
  expect(before.visible && moved.every(s => s.visible)).toBe(true);
  expect(after.pinned).toBe(false);
  // Высота блока дробная, а scrollHeight округляется отдельно от scrollTop.
  // Проверяем движение самой строки на величину жеста с субпиксельной точностью.
  expect(Math.abs(after.y - before.y - 60)).toBeLessThan(1);
});

test('ручное сворачивание у самого низа сохраняет слежение', async ({ page }) => {
  const { feed, toggles, gap } = await expanded(page);
  await page.mouse.wheel(0, -24);
  await expect.poll(gap).toBe(24);
  await expect(feed).not.toHaveAttribute('data-pinned');
  for (const index of [0, 1]) {
    await toggles.nth(index).evaluate(node => (node as HTMLButtonElement).click());
    await expect(feed.locator('.reasoning .body')).toHaveCount(2 - index);
    await expect(feed).toHaveAttribute('data-pinned', '');
    await expect.poll(gap).toBeLessThanOrEqual(1);
  }
});
