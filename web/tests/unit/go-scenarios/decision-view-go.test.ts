import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import RouteDecisionView from '#lib/screens/chat/RouteDecisionView.svelte';
import { MODEL } from './fixtures.js';

let component: ReturnType<typeof mount> | undefined;

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.textContent = '';
});

describe('RouteDecisionView Go assignment', () => {
  it('names the assigned account and price class of the selected Go pair', () => {
    const target = document.createElement('div');
    document.body.appendChild(target);
    component = mount(RouteDecisionView, {
      target,
      props: {
        decision: {
          policy_revision: 51,
          task_type: 'bugfix',
          level: 'high',
          harness: 'pi',
          model: MODEL,
          effort: 'high',
          go_account: 'go-b',
          go_pricing: 'paid',
          go_basis: 'auto_paid',
          go_intent: 'auto',
          considered: [{ harness: 'pi', model: MODEL, verdict: 'chosen', reason: '' }],
        } as never,
      },
    });
    flushSync();
    const text = target.textContent ?? '';
    expect(text).toContain('go-b');
    expect(text).toContain('платно');
  });
});
