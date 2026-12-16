<script lang="ts">
  import type { CardCall, CardEnv } from './types';
  import { gitIncompleteText, type SessionProfileModel } from './sessionProfile';
  import PlanLink from './plan/PlanLink.svelte';
  import PlanStateWord from './plan/PlanStateWord.svelte';

  let {
    call,
    env,
    profile,
    identity = '',
    inline = false
  }: { call: CardCall; env: CardEnv; profile: SessionProfileModel; identity?: string; inline?: boolean } = $props();

  const planName = $derived(
    profile.plan
      ? profile.plan.title
        ? `#${profile.plan.number} ${profile.plan.title}`
        : `#${profile.plan.number}`
      : ''
  );
  const showPlan = $derived(profile.showPlan !== false && profile.plan !== null);
  const showBranch = $derived(profile.showBranch !== false && profile.branch !== '');
  const commitsKey = $derived(`profile-commits:${call.block.id}:${identity}`);
  const commitsOpen = $derived(env.folds.isOpen(commitsKey));
  const commitItems = $derived(profile.commits?.items ?? []);
  const commitCount = $derived(profile.commits?.count ?? 0);
  const moreCommits = $derived(commitCount > commitItems.length);
  const showCommits = $derived(profile.commitsSummary !== '' || commitItems.length > 0);
  const gitIncomplete = $derived(gitIncompleteText(profile.commits));
  const hasAny = $derived(
    profile.executor !== '' ||
      showPlan ||
      profile.activity !== null ||
      profile.elapsed !== '' ||
      showBranch ||
      showCommits ||
      gitIncomplete !== ''
  );
</script>

{#if hasAny}
  <div class="profile" class:inline data-role="session-profile">
    {#if profile.executor}<p class="meta" data-role="profile-executor">{profile.executor}</p>{/if}
    {#if showPlan && profile.plan}
      <p class="meta plan" data-role="profile-plan">
        <PlanLink orchestratorId={profile.plan.orchestratorId} number={profile.plan.number}>{planName}</PlanLink>
        {#if profile.plan.state}<PlanStateWord state={profile.plan.state} />{/if}
      </p>
    {/if}
    {#if profile.activity}
      <p class="meta" data-role="profile-activity" data-tone={profile.activity.tone}>{profile.activity.text}</p>
    {/if}
    {#if profile.elapsed}<p class="meta" data-role="profile-elapsed">{profile.elapsed}</p>{/if}
    {#if showBranch}<p class="meta" data-role="profile-branch">{profile.branch}</p>{/if}
    {#if profile.commitsSummary}
      <p class="meta" data-role="profile-commits-summary">{profile.commitsSummary}</p>
    {/if}
    {#if gitIncomplete}
      <p class="meta warn" data-role="profile-git-incomplete">{gitIncomplete}</p>
    {/if}
    {#if showCommits}
      {#if commitItems.length > 0}
        <button
          type="button"
          class="more"
          aria-expanded={commitsOpen}
          data-role="profile-commits-toggle"
          onclick={() => env.folds.toggle(commitsKey)}
        >
          {commitsOpen ? 'Свернуть коммиты' : `Коммиты · ${commitCount}`}
        </button>
        {#if commitsOpen}
          <ul data-role="profile-commits">
            {#each commitItems as item, index (`${item.sha}:${index}`)}
              <li>{#if item.sha}<code>{item.sha.slice(0, 7)}</code>{/if}{#if item.subject}<span>{item.subject}</span>{/if}</li>
            {/each}
          </ul>
          {#if moreCommits}
            <p class="meta">ещё {commitCount - commitItems.length}</p>
          {/if}
        {/if}
      {/if}
    {/if}
  </div>
{/if}

<style>
  .profile { display: flex; flex-direction: column; gap: var(--s1); min-width: 0; }
  .profile.inline { flex-direction: row; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s4); }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .meta { color: var(--secondary); }
  .warn { color: var(--warning); }
  .plan { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); min-width: 0; }
  p[data-tone='accent'] { color: var(--accent-link); }
  p[data-tone='success'] { color: var(--success); }
  p[data-tone='warning'] { color: var(--warning); }
  p[data-tone='danger'] { color: var(--danger); }
  p[data-tone='muted'] { color: var(--muted); }
  .more {
    align-self: flex-start;
    display: inline-flex;
    align-items: center;
    min-height: var(--target);
    min-width: var(--target);
    margin-block: calc(var(--s2) * -1);
    padding: var(--s0);
    background: var(--transparent);
    color: var(--accent-link);
    text-align: left;
    cursor: pointer;
  }
  ul { display: flex; flex-direction: column; gap: var(--s1); margin: var(--s0); padding-inline-start: var(--s6); color: var(--secondary); }
  li { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s2); overflow-wrap: anywhere; }
  code { font-family: var(--font-mono); }
</style>
