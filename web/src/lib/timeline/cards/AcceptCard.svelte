<script lang="ts">
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import { acceptFacts, acceptWord, type AcceptData } from './defs/sessions';
  import SessionProfile from './SessionProfile.svelte';
  import { activityText, branchText, commitsFromPlanTask, commitsSummaryText, elapsedText, executorText, findPlanTask, liveBranch, liveElapsedMs, liveSession, planRef, runtimeModelTitles, type SessionProfileModel } from './sessionProfile';
  import { livePlan } from './plan/livePlan';
  import type { CardProps } from './types';

  let { call, data, line, link, env }: CardProps<AcceptData> = $props();
  // «останавливается» сменяется на «остановлена», когда ребёнок остановился: строка списка живая.
  const word = $derived(acceptWord(call, data));
  const facts = $derived(acceptFacts(data));
  const titles = $derived(runtimeModelTitles());
  const profile = $derived.by((): SessionProfileModel => {
    const live = liveSession(data.sessionId);
    const known = call.session(data.sessionId);
    const harness = live?.harness?.id || known?.harness || '';
    const model = live?.model || known?.model || '';
    const effort = live?.effort ?? '';
    const task = findPlanTask(livePlan(), data.sessionId, call.conversationId);
    const accepted = live?.accepted === true;
    const activity = live?.activity
      ? activityText(live.activity, { accepted })
      : known?.state
        ? activityText({ state: known.state }, { accepted })
        : null;
    const elapsed = elapsedText(data.resultElapsedMs ?? liveElapsedMs(live));
    const commits = data.commitsInfo ?? commitsFromPlanTask(task);
    const branchInFacts = data.branch !== '' && data.branchKept !== null;
    return {
      executor: executorText(harness, model, effort, titles),
      plan: planRef(task),
      activity,
      elapsed,
      branch: branchInFacts ? '' : live ? liveBranch(live) : branchText(data.branch),
      commits,
      commitsSummary: commitsSummaryText(commits),
      showBranch: !branchInFacts
    };
  });
</script>

<CardShell {call} {env} {line} status={word.word} tone={word.tone} dot live={word.live}>
  {#snippet head()}<CardLine {line} {link} />{/snippet}
  <SessionProfile {call} {env} {profile} identity={data.sessionId} />
  {#if facts.length > 0}<p class="meta" data-role="accept-facts">{facts.join(' · ')}</p>{/if}
  {#if data.error}<p class="meta danger">{data.error}</p>{/if}
</CardShell>

<style>
  p { margin: var(--s0); }
  .meta { color: var(--secondary); overflow-wrap: anywhere; }
  .danger { color: var(--danger); }
</style>
