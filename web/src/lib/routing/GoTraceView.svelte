<script lang="ts">
  import { pairName, type ModelTitles } from './decision.js';
  import {
    goAccountOutcomeText,
    goAccountRefusalText,
    goCandidateReasonText,
    goCandidateVerdictText,
    goScoreText,
    type GoTracePreview,
  } from './goText.js';

  let { trace, titles }: { trace: GoTracePreview | null; titles?: ModelTitles } = $props();
</script>

{#if trace}
  <div class="go-trace" data-role="go-trace">
    {#if trace.turnCost !== null}
      <p class="meta" data-role="go-turn-cost">Стоимость хода Авто: K={trace.turnCost} п.п.</p>
    {/if}
    {#if trace.selected}
      {@const selected = trace.selected}
      <p class="selected" data-role="go-selected">
        Подписка Go: <strong>{selected.account}</strong>{#if selected.pricing} · {selected.pricing}{/if}{#if selected.basis} · {selected.basis}{/if}
        {#if selected.harness || selected.model}
          <span class="meta"> · {pairName(selected.harness, selected.model, titles)}</span>
        {/if}
      </p>
    {/if}
    {#if trace.approvalRequired}
      {@const approval = trace.approvalRequired}
      <p class="warning" data-role="go-approval-required">
        Нужно разовое согласие владельца: аккаунт {approval.account}{#if approval.pricing} · {approval.pricing}{/if}
      </p>
    {/if}
    {#if trace.candidates.length > 0}
      <ol class="candidates" data-role="go-candidates">
        {#each trace.candidates as candidate, index (`${candidate.harness}:${candidate.model}:${index}`)}
          {@const why = goCandidateReasonText(candidate.reason)}
          <li data-role="go-candidate" data-verdict={candidate.verdict}>
            <p class="head">
              <span class="pair">{pairName(candidate.harness, candidate.model, titles)}</span>
              <span class="verdict" data-role="go-candidate-verdict">{goCandidateVerdictText(candidate.verdict)}</span>
            </p>
            <p class="meta" data-role="go-intent">
              Намерение: {candidate.accountIntent}{#if why} · {why}{/if}
            </p>
            {#if candidate.accounts.length > 0}
              <ul class="accounts">
                {#each candidate.accounts as account (account.account)}
                  {@const score = goScoreText(account.score)}
                  <li data-role="go-account" data-account={account.account} data-outcome={account.outcome}>
                    <p class="account-line">
                      <strong>{account.account}</strong>
                      <span data-role="go-outcome">{goAccountOutcomeText(account.outcome)}</span>
                      {#if account.pricing}<span>{account.pricing}</span>{/if}
                      {#if account.basis}<span>{account.basis}</span>{/if}
                    </p>
                    {#if account.refusalCode}
                      <p class="warning" data-role="go-refusal">{goAccountRefusalText(account.refusalCode)}</p>
                    {/if}
                    {#if score}<p class="meta" data-role="go-score">{score}</p>{/if}
                  </li>
                {/each}
              </ul>
            {/if}
          </li>
        {/each}
      </ol>
    {/if}
  </div>
{/if}

<style>
  .go-trace { display: grid; gap: var(--s2); min-width: 0; }
  p { margin: var(--s0); overflow-wrap: anywhere; }
  .meta { color: var(--secondary); font-size: var(--fs-sm); }
  .selected { color: var(--text); }
  .warning { color: var(--warning); font-size: var(--fs-sm); }
  .candidates, .accounts { display: grid; gap: var(--s2); margin: var(--s0); padding-inline-start: var(--s6); min-width: 0; }
  .head { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); }
  .pair { color: var(--text); }
  .verdict { color: var(--secondary); font-size: var(--fs-sm); }
  li[data-verdict='chosen'] .verdict { color: var(--success); }
  .account-line { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--s1) var(--s3); }
</style>
