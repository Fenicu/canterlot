<script lang="ts">
  import { fmt } from '#lib/format/ru.js';
  import CardLine from './CardLine.svelte';
  import CardShell from './CardShell.svelte';
  import type { InspectData } from './defs/sessions';
  import SessionProfile from './SessionProfile.svelte';
  import {
    activityText,
    branchText,
    commitsFromPlanTask,
    commitsSummaryText,
    elapsedText,
    effortForLive,
    executorText,
    findPlanTask,
    liveSession,
    planRef,
    runtimeModelTitles,
    type SessionProfileModel
  } from './sessionProfile';
  import { livePlan } from './plan/livePlan';
  import type { CardProps } from './types';

  let { call, data, line, link, word, grows, quiet, env }: CardProps<InspectData> = $props();

  const titles = $derived(runtimeModelTitles());
  const profile = $derived.by((): SessionProfileModel => {
    const live = liveSession(data.sessionId);
    const facts = call.session(data.sessionId);
    const harness = data.harness || live?.harness?.id || facts?.harness || '';
    const model = data.model || live?.model || facts?.model || '';
    const effort =
      data.harness && data.model ? effortForLive(data.sessionId, data.harness, data.model) : live?.effort ?? '';
    const task = findPlanTask(livePlan(), data.sessionId, call.conversationId);
    const activity = data.activity ? activityText(data.activity) : null;
    const commits = data.git ?? commitsFromPlanTask(task);
    return {
      executor: executorText(harness, model, effort, titles),
      plan: planRef(task),
      activity,
      elapsed: elapsedText(data.durationMs),
      branch: branchText(data.worktreeBranch),
      commits,
      commitsSummary: commitsSummaryText(commits)
    };
  });

  const blocksTruncated = $derived(data.messagesTruncated > 0);
  const truncatedText = $derived.by(() => {
    const parts: string[] = [];
    if (data.messagesOmitted > 0) {
      parts.push(`Пропущено ${data.messagesOmitted} ${fmt.plural(data.messagesOmitted, ['сообщение', 'сообщения', 'сообщений'])}`);
    }
    if (blocksTruncated) {
      parts.push(
        `${data.messagesTruncated} ${fmt.plural(data.messagesTruncated, ['сообщение', 'сообщения', 'сообщений'])} обрезано`
      );
    }
    return parts.join(' · ');
  });

  const KIND_WORDS: Record<string, string> = {
    text: 'текст',
    tool_call: 'вызов инструмента',
    tool_result: 'вывод инструмента',
    input: 'сообщение'
  };
  const blockWord = $derived(KIND_WORDS[data.blockKind] ?? 'блок');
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
    {#if data.identityError}
      <div class="inspect" data-role="inspect-identity-error">
        <p class="meta warn">Ответ не совпал с запрошенной сессией: профиль не показан</p>
      </div>
    {:else if data.page}
      <div class="inspect" data-role="inspect-page">
        <p class="meta">Страница ответа: {blockWord}{data.hasNextPage ? ' · есть следующая страница' : ''}</p>
      </div>
    {:else}
      <div class="inspect" data-role="inspect-overview">
        <SessionProfile {call} {env} {profile} identity={data.sessionId} />
        {#if truncatedText}<p class="meta warn" data-role="inspect-truncated">{truncatedText}</p>{/if}
      </div>
    {/if}
  {/if}
</CardShell>

<style>
  .inspect { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .meta { color: var(--secondary); }
  .warn { color: var(--warning); }
</style>
