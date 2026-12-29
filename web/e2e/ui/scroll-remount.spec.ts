import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed } from '../../testing/fixtures/feed-cards';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

test('возврат последнего ввода и готового ответа в окно не отрывает ленту от низа', async ({ page }) => {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation', harnesses: [] });
  const id = seedConversation(api, { title: 'Прокрутка' });
  const scope = `conversation:${id}`;
  const source = new Feed(api, Date.parse('2026-10-28T08:00:00Z'));
  source.input('Вопрос');
  source.text(api.id(), 'Готовый абзац.\n\n'.repeat(12));
  const live = source.block({ content: 'Длинный ответ.\n\n'.repeat(100), state: 'streaming', input_command_id: api.id() });
  api.histories.set(id, source.items);
  hub.reach(scope, String(source.seq));
  await installChatRoutes(page, hub, api, '00000000-0000-4000-8000-0000000000d1');
  await page.goto(`/c/${id}`);
  const feed = page.locator('.feed');
  const input = feed.locator('[data-kind="input"]');
  const gap = () => feed.evaluate(el => el.scrollHeight - el.clientHeight - el.scrollTop);
  await expect(input).toHaveCount(1);
  await expect.poll(() => hub.subscribed(scope)).toBe(true);
  await expect.poll(gap).toBeLessThanOrEqual(1);

  const move = (deltaY: number) => feed.evaluate(async (el, deltaY) => {
    el.dispatchEvent(new WheelEvent('wheel', { deltaY }));
    el.scrollTop += deltaY;
    await new Promise(requestAnimationFrame);
    await new Promise(requestAnimationFrame);
  }, deltaY);
  const append = (rev: number) => {
    hub.append(scope, {
      kind: 'block_delta', conversation_id: id,
      payload: { block_id: live.id, base_rev: rev - 1, rev, append: `\n\n${'Продолжение.\n\n'.repeat(6)}Часть ${rev}` }
    });
    hub.flush();
    return expect(feed.getByText(`Часть ${rev}`, { exact: true })).toBeAttached();
  };

  await move(-300);
  await expect(input).toHaveCount(0);
  await expect(feed).not.toHaveAttribute('data-pinned');
  const reading = await feed.evaluate(el => el.scrollTop);
  await append(2);
  expect(await feed.evaluate(el => el.scrollTop)).toBe(reading);

  // Текст стоит, меняется только состав окна. Замер пузыря до отрисовки
  // готового ответа не должен поджать scrollTop на неполной раскладке.
  await move(2000);
  expect(await gap()).toBeLessThanOrEqual(1);
  await expect(input).toHaveCount(1);
  await expect(feed).toHaveAttribute('data-pinned', '');
  await append(3);
  await expect.poll(gap).toBeLessThanOrEqual(1);
  await move(-300);
  await expect(feed).not.toHaveAttribute('data-pinned');
  expect(await gap()).toBeGreaterThan(250);
});
