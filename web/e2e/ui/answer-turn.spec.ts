import { streamCall } from '../../testing/fixtures/feed-cards';
import { answerTurn } from './answer-turn';
import { expect, test } from './fixtures';

test.use({ reducedMotion: 'reduce' });

const thought = Array.from({ length: 12 }, (_, i) => `Проверка ${i + 1}. Изучаю связи модулей проекта.`).join('\n');

for (const mode of ['live', 'line', 'expanded']) {
  test(`рассуждение и вызов сохраняют место чтения в режиме ${mode}`, async ({ page }) => {
    await page.addInitScript(value => localStorage.setItem('canterlot.reasoning', value), mode);
    const turn = await answerTurn(page);
    turn.working('reasoning');
    const block = turn.start('reasoning');
    block.write(thought);
    const reasoning = turn.card.locator('.reasoning');
    const toggle = reasoning.getByRole('button', { name: /Рассуждает/ });
    await expect(toggle).toBeVisible();
    if (mode === 'live') await expect(reasoning.locator('[data-role="reasoning-window"]')).toHaveAttribute('data-clipped', '');
    if (mode === 'line') await expect(toggle).toHaveAttribute('aria-expanded', 'false');
    if (mode === 'expanded') await expect(reasoning.locator('.body')).toContainText('Проверка 12.');
    const height = () => turn.card.evaluate(el => el.getBoundingClientRect().height);
    const before = await height();
    block.finish();
    await expect(reasoning.getByRole('button', { name: /Рассуждение/ })).toBeVisible();
    const after = await height();
    streamCall(turn.hub, turn.api, turn.id, turn.run, 'Read', { file_path: '/srv/app.ts' }, { result: 'ok' });
    await expect(turn.card.getByText(/app.ts/).first()).toBeVisible();
    await expect(turn.card.locator('[data-interrupt]')).toBeEnabled();
    if (mode !== 'expanded') await reasoning.getByRole('button', { name: /Рассуждение/ }).click();
    await expect(reasoning.locator('.body')).toContainText('Проверка 12.');
    expect(Math.abs(after - before)).toBeLessThan(12);
  });
}

for (const paid of [false, true]) {
  test(`завершение хода ${paid ? 'с ценой' : 'без цены'} сохраняет высоту ответа`, async ({ page }) => {
    const turn = await answerTurn(page);
    turn.working('generating');
    const answer = turn.start('text');
    const text = 'Модуль проверен. Замечаний нет.';
    answer.write(text);
    const stop = turn.card.getByRole('button', { name: 'Прервать' });
    await expect(stop).toBeVisible();
    await expect(turn.card.getByText(text)).toBeVisible();
    answer.finish();
    if (paid) turn.cost();
    await expect(turn.card.locator('.prose')).toContainText(text);
    await expect(stop).toBeEnabled();
    const height = () => turn.card.evaluate(el => el.getBoundingClientRect().height);
    const live = await height();
    turn.idle();
    await expect(turn.card.locator('[data-interrupt], [data-working]')).toHaveCount(0);
    await expect(turn.card.getByText(text)).toBeInViewport();
    await expect(turn.card.getByRole('button', { name: 'В избранное' })).toBeVisible();
    const cost = turn.card.locator('[data-role="run-cost"]');
    await expect(cost).toHaveCount(paid ? 1 : 0);
    const done = await height();
    if (paid) {
      await expect(cost).toContainText('$0,25');
      await cost.click();
      await expect(page.getByText('Об ответе', { exact: true })).toBeVisible();
    }
    expect(Math.abs(done - live)).toBeLessThan(2);
  });
}
