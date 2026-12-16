<script lang="ts">
  import { resolve } from '$app/paths';
  import CardShell from './CardShell.svelte';
  import { sessionWord } from './copy';
  import type { ListedSession, ListData } from './defs/sessions';
  import SessionProfile from './SessionProfile.svelte';
  import {
    activityText,
    branchText,
    commitsFromPlanTask,
    commitsSummaryText,
    elapsedText,
    executorText,
    liveBranch,
    liveElapsedMs,
    liveSession,
    planRef,
    planTasksByExecutor,
    runtimeModelTitles,
    type SessionProfileModel
  } from './sessionProfile';
  import { livePlan } from './plan/livePlan';
  import type { CardProps } from './types';

  let { call, data, line, word, env }: CardProps<ListData> = $props();
  const SHOWN = 4;
  // Сначала занятые и требующие внимания: ждущие сообщения сессии в конце.
  const order = ['waiting_for_user', 'stalled', 'failed', 'quota_paused', 'working', 'idle', 'stopped'];
  const rows = $derived(data.sessions.toSorted((a, b) => order.indexOf(a.state) - order.indexOf(b.state)));
  const shown = $derived(rows.slice(0, SHOWN));
  const titles = $derived(runtimeModelTitles());
  const planMap = $derived(planTasksByExecutor(livePlan(), call.conversationId));

  function rowProfile(row: ListedSession): SessionProfileModel {
    const live = liveSession(row.id);
    const matches = live !== null && (live.harness?.id ?? '') === row.harness && live.model === row.model;
    const harness = row.harness || (matches ? live?.harness?.id ?? '' : '');
    const model = row.model || (matches ? live?.model ?? '' : '');
    const effort = matches ? live?.effort ?? '' : '';
    const activity = row.activity.state
      ? activityText(row.activity)
      : live?.activity
        ? activityText(live.activity, { accepted: live.accepted === true })
        : null;
    const elapsed = matches ? elapsedText(liveElapsedMs(live)) : '';
    const branch = row.branch ? branchText(row.branch) : matches ? liveBranch(live) : '';
    const task = planMap.get(row.id) ?? null;
    const commits = commitsFromPlanTask(task);
    return {
      executor: executorText(harness, model, effort, titles),
      plan: planRef(task),
      activity,
      elapsed,
      branch,
      commits,
      commitsSummary: commitsSummaryText(commits)
    };
  }

  const rendered = $derived(shown.map((row) => ({ row, profile: rowProfile(row) })));
</script>

<CardShell {call} {env} {line} status={word?.word ?? ''} tone={word?.tone ?? 'muted'}>
  {#if rendered.length > 0}
    <ul class="list">
      {#each rendered as entry (entry.row.id)}
        {@const row = entry.row}
        {@const state = sessionWord(row.state)}
        <li data-session-id={row.id}>
          <span class="main">
            <a href={resolve(`/c/${row.id}` as '/')}>«{call.session(row.id)?.title || row.title || row.id.slice(0, 8)}»</a>
            <span class="word" data-tone={state.tone}>{state.word}</span>
          </span>
          <SessionProfile {call} {env} profile={entry.profile} identity={row.id} inline />
        </li>
      {/each}
      {#if rows.length > SHOWN}<li class="more">ещё {rows.length - SHOWN}</li>{/if}
    </ul>
  {/if}
</CardShell>

<style>
  .list { display: flex; flex-direction: column; gap: var(--s2); margin: var(--s0); padding: var(--s0); list-style: none; min-width: 0; }
  li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s5); min-width: 0; max-width: 100%; }
  .main { display: inline-flex; align-items: center; gap: var(--s3); min-width: 0; max-width: 100%; }
  a { min-width: 0; overflow: hidden; color: var(--accent-link); text-decoration: none; text-overflow: ellipsis; white-space: nowrap; }
  .word { flex: none; color: var(--secondary); white-space: nowrap; }
  .word[data-tone='accent'] { color: var(--accent-link); }
  .word[data-tone='success'] { color: var(--success); }
  .word[data-tone='warning'] { color: var(--warning); }
  .word[data-tone='danger'] { color: var(--danger); }
  .word[data-tone='muted'], .more { color: var(--muted); }
</style>
