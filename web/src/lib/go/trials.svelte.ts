import type { ListStore } from '#lib/stores/list.svelte.js';
import { ticker } from '#lib/ticker.svelte.js';
import { getGoAccounts } from './accounts.js';
import { goControlsEnabled } from './release.js';
import type { GoAccountView } from './types.js';

type Source = Pick<ListStore, 'onLimitsHistoryChanged'>;

/** Только для показа. Пробные остатки не попадают в общую сводку и историю расхода. */
export function useGoTrials(source: () => Source | null) {
  let accounts = $state<GoAccountView[]>([]);
  let revision = $state(0);
  const minute = $derived(Math.floor(ticker.second / 60));
  const list = $derived(goControlsEnabled() ? source() : null);

  function refresh() { revision++; }

  $effect(() => list?.onLimitsHistoryChanged(change => {
    if (change.kind === 'snapshot' || (change.kind === 'invalidated' && change.pair.provider === 'opencode')) {
      accounts = [];
      refresh();
    }
  }));

  $effect(() => {
    if (!list) {
      accounts = [];
      return;
    }
    void minute;
    void revision;
    const request = new AbortController();
    void getGoAccounts({ signal: request.signal }).then(({ data }) => {
      if (!request.signal.aborted) {
        accounts = data.accounts.filter(a => a.lifecycle.mode === 'legacy' && a.evidence === 'trial' && a.windows);
      }
    }).catch(() => {
      if (!request.signal.aborted) accounts = [];
    });
    return () => request.abort();
  });

  return { get accounts() { return accounts; }, refresh };
}
