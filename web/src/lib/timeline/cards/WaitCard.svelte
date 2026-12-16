<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { WaitData } from './defs/sessions';
  import SessionProfile from './SessionProfile.svelte';
  import {
    activityText,
    commitsFromPlanTask,
    commitsSummaryText,
    elapsedText,
    executorText,
    findPlanTask,
    liveBranch,
    liveElapsedMs,
    liveSession,
    planRef,
    runtimeModelTitles,
    type SessionProfileModel
  } from './sessionProfile';
  import { livePlan } from './plan/livePlan';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<WaitData> = $props();

  const titles = $derived(runtimeModelTitles());
  const profile = $derived.by((): SessionProfileModel => {
    const live = liveSession(data.sessionId);
    const facts = call.session(data.sessionId);
    const harness = live?.harness?.id || facts?.harness || '';
    const model = live?.model || facts?.model || '';
    const effort = live?.effort ?? '';
    const task = findPlanTask(livePlan(), data.sessionId, call.conversationId);
    const activity = data.state ? activityText({ state: data.state }) : null;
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

<CardShell
  {call}
  {env}
  {line}
  {grows}
  {quiet}
  status={word?.word ?? ''}
  tone={word?.tone ?? 'muted'}
  live={word?.live === true}
>
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  {#if call.state === 'done' && call.answer}
    <SessionProfile {call} {env} {profile} identity={data.sessionId} />
  {/if}
</CardShell>
