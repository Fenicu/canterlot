import { afterEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import type { PlanUpdateData } from '../../../../src/lib/timeline/cards/defs/plan';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { PlanModel, type PlanTask, type PlanTaskState } from '../../../../src/lib/stores/plan.svelte';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import { hub, made } from './helpers';

const plan = new PlanModel();
vi.mock('#lib/app/runtime.js', () => ({ getRuntime: () => ({ list: { plan } }) }));

const { resolveCard } = await import('../../../../src/lib/timeline/cards/registry');
const { default: PlanUpdateCard } = await import('../../../../src/lib/timeline/cards/plan/PlanUpdateCard.svelte');

const NOW = Date.parse('2026-11-07T10:05:00Z');
const ME = '01a1b3b9-0000-7000-8000-00000000aa01';

function task(state: PlanTaskState, revision: number): PlanTask {
  return { id: 't-5', orchestrator_id: ME, number: 5, title: 'Свести отчёты', note: null, blocker: null, findings: [], state, executor_id: null, attempts: 0, created_at: '', updated_at: '', revision, archived: false } as PlanTask;
}

describe('plan_update card: «сейчас …»', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
    plan.clear();
  });

  /** Слово состояния в шапке; `null`, когда его нет. */
  function status(answer: PlanTask | null): { word: string; tone: string } | null {
    const call = made('mcp__canterlot__plan_update', { number: 5, state: 'done' }, answer ? hub({ status: 'updated', task: answer }) : null, { conversationId: ME, working: answer === null });
    const resolved = resolveCard(call, NOW)!;
    const target = document.createElement('div');
    document.body.appendChild(target);
    const env: CardEnv = { open: false, onToggle: () => {}, icon: null, folds: new FeedFolds(), load: async () => { throw new Error('unused'); } } as unknown as CardEnv;
    instance = mount(PlanUpdateCard, { target, props: { call, data: resolved.data as PlanUpdateData, line: resolved.line, word: resolved.word, link: resolved.link, quiet: false, grows: false, env } });
    flushSync();
    const word = target.querySelector<HTMLElement>('[data-role="card-state"]');
    return word ? { word: word.textContent ?? '', tone: word.dataset.tone ?? '' } : null;
  }

  it('a_running_call_does_not_repeat_the_state_before_it', () => {
    plan.apply(task('blocked', 6));
    expect(status(null)).toMatchObject({ word: 'идёт' });
  });

  it('a_store_that_has_not_caught_up_with_the_answer_says_nothing', () => {
    plan.apply(task('blocked', 7));
    expect(status(task('done', 7))).toBeNull();
  });

  it('a_store_older_than_the_answer_says_nothing', () => {
    plan.apply(task('blocked', 6));
    expect(status(task('done', 7))).toBeNull();
  });

  it('a_task_that_moved_on_after_the_update_names_its_state_in_that_tone', () => {
    plan.apply(task('in_progress', 8));
    expect(status(task('done', 7))).toEqual({ word: 'сейчас в работе', tone: 'accent' });
  });

  it('an_answer_without_a_revision_says_nothing', () => {
    plan.apply(task('in_progress', 8));
    const answer: Partial<PlanTask> = task('done', 7);
    delete answer.revision;
    expect(status(answer as PlanTask)).toBeNull();
  });
});
