import { createHash } from 'node:crypto';
import type { Page } from '@playwright/test';
import { FakeHub, FakeHubApi, seedMachine } from '../../testing/fake-hub';
import { installChatRoutes } from '../../testing/fake-hub/http-playwright';
import { seedConversation } from '../../testing/fake-hub/seed';
import { Feed, setActivity } from '../../testing/fixtures/feed-cards';
import { expect } from './fixtures';

/** Раздельные события конца блока и конца хода: между ними ещё можно прервать работу. */
export async function answerTurn(page: Page, turns = 6) {
  const hub = new FakeHub();
  const api = new FakeHubApi(hub);
  seedMachine(api, { id: 'workstation', name: 'workstation' });
  const id = seedConversation(api, { title: 'Проверка модулей' });
  const seed = new Feed(api, Date.now() - 6 * 3_600_000);
  for (let i = 0; i < turns; i++) {
    const run = api.id();
    seed.input(`Проверь модуль ${i}`);
    seed.call(run, `read-${i}`, 'Read', { file_path: `/srv/module-${i}.ts` }, 'ok');
    const paragraphs = Array.from({ length: [1, 3, 8, 2, 14][i % 5]! }, (_, j) =>
      `Проверка ${i}.${j}. Все зависимости доступны. Проверяю сборку и тесты модуля, затем перехожу к следующей части.`);
    if (i % 5 === 2) paragraphs.push(['```ts', ...Array.from({ length: 18 }, (_, j) => `const row${j} = ${j};`), '```'].join('\n'));
    if (i % 5 === 3) paragraphs.push(['| Модуль | Итог |', '|---|---|', ...Array.from({ length: 8 }, (_, j) => `| ${j} | Готово |`)].join('\n'));
    seed.text(run, paragraphs.join('\n\n'));
  }
  seed.input('Подведи итог');
  const scope = `conversation:${id}`;
  api.histories.set(id, seed.items);
  api.bindConversation(id);
  hub.reach(scope, String(seed.seq));
  await installChatRoutes(page, hub, api, '00000000-0000-4000-8000-0000000000d1');
  await page.goto(`/c/${id}`);
  const feed = page.locator('.feed');
  await expect(feed.getByText('Подведи итог', { exact: true })).toBeVisible();
  const run = api.id();
  const send = (kind: string, payload: unknown) => {
    hub.append(scope, { kind, payload, conversation_id: id });
    hub.flush();
  };
  function start(kind: 'text' | 'reasoning') {
    const block_id = api.id();
    send('block_started', {
      block_id, rev: 0, kind, input_command_id: run, parent_block_id: null,
      agent: 'orchestrator', model: 'opus', tool_name: null, summary: null, approved_by: null
    });
    let text = '';
    let rev = 0;
    return {
      write(append: string) {
        text += append;
        send('block_delta', { block_id, base_rev: rev, rev: ++rev, append });
      },
      finish() {
        api.blocks.set(block_id, { text, rev: ++rev, state: 'final' });
        const checksum = createHash('sha256').update(text).digest('hex');
        send('block_final', { block_id, rev, text, checksum, text_omitted: false, summary: null });
      }
    };
  }
  const card = feed.locator('.row[data-kind="answer"] article.card').last();
  function cost() {
    const usage = [{
      model: 'opus', agent: 'orchestrator', input_tokens: 1200, output_tokens: 500,
      cache_read_tokens: 0, cache_write_tokens: 0, cost_micro_usd: 250_000, cost_source: 'prices', cost_complete: true
    }];
    api.runs.set(run, { run_id: run, input_id: '', started_at: new Date().toISOString(), parts: [], usage });
    send('run_cost_updated', { run_id: run, usage, limit: null, cache_hint: null });
  }
  return {
    api, hub, id, run, start, card, cost,
    working: (phase: string) => setActivity(hub, api, id, 'working', { phase, phase_since: new Date().toISOString() }),
    idle: () => setActivity(hub, api, id, 'idle')
  };
}
