<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import { say } from './copy';
  import type { SendData } from './defs/sessions';
  import SessionProfile from './SessionProfile.svelte';
  import { activityText, commitsFromPlanTask, commitsSummaryText, elapsedText, executorText, findPlanTask, liveBranch, liveElapsedMs, liveSession, planRef, runtimeModelTitles, type SessionProfileModel } from './sessionProfile';
  import { livePlan } from './plan/livePlan';
  import type { CardProps } from './types';

  let { call, data, line, link, word, env }: CardProps<SendData> = $props();
  const key = $derived(`text:${call.block.id}`);
  const open = $derived(env.folds.isOpen(key));
  // Два ряда текста видны сразу; длинное сообщение раскрывается целиком.
  const long = $derived(data.text.length > 140 || data.text.split('\n').length > 2 || data.textCut);
  const status = $derived(word?.word ?? (data.subscribed ? say(call.voice, 'подписана', 'с подпиской') : ''));
  const warning = $derived(data.stopped ? 'Получатель остановлен: сообщение ждёт в очереди' : data.paused ? 'Очередь получателя на паузе у владельца' : '');
  const titles = $derived(runtimeModelTitles());
  const profile = $derived.by((): SessionProfileModel => {
    const live = liveSession(data.sessionId);
    const known = call.session(data.sessionId);
    const harness = live?.harness?.id || known?.harness || '';
    const model = live?.model || known?.model || '';
    const effort = live?.effort ?? '';
    const task = findPlanTask(livePlan(), data.sessionId, call.conversationId);
    const activity = live?.activity
      ? activityText(live.activity, { accepted: live.accepted === true })
      : known?.state
        ? activityText({ state: known.state })
        : null;
    const commits = commitsFromPlanTask(task);
    return {
      executor: executorText(harness, model, effort, titles),
      plan: planRef(task),
      activity,
      elapsed: elapsedText(liveElapsedMs(live)),
      branch: liveBranch(live),
      commits,
      commitsSummary: commitsSummaryText(commits)
    };
  });
</script>

<CardShell {call} {env} {line} {status} tone={word?.tone ?? 'muted'}>
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  <SessionProfile {call} {env} {profile} identity={data.sessionId} />
  {#if data.text}
    <p class="text" data-open={open ? '' : undefined} data-role="send-text">{data.text}{#if data.textCut && open}…{/if}</p>
    {#if long}
      <button type="button" class="more" aria-expanded={open} onclick={() => env.folds.toggle(key)}>{open ? 'Свернуть' : 'Весь текст'}</button>
    {/if}
  {/if}
  {#if warning}<p class="warn">{warning}</p>{/if}
  {#if data.error}<p class="danger">{data.error}</p>{/if}
</CardShell>

<style>
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .text { display: -webkit-box; overflow: hidden; color: var(--secondary); white-space: pre-wrap; -webkit-box-orient: vertical; -webkit-line-clamp: 2; line-clamp: 2; }
  .text[data-open] { display: block; -webkit-line-clamp: unset; line-clamp: none; }
  .more { align-self: flex-start; min-height: var(--target); margin-block: calc(var(--s2) * -1); padding: var(--s0); background: var(--transparent); color: var(--accent-link); }
  .warn { color: var(--warning); }
  .danger { color: var(--danger); }
</style>
