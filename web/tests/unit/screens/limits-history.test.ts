import { getGoAccounts } from "#lib/go/accounts.js";
import { makeView, trialAccount } from "../go/fixtures.js";
vi.mock("#lib/go/accounts.js", () => ({ getGoAccounts: vi.fn().mockResolvedValue({ data: { accounts: [] } }) }));
import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import { limitsHistory } from "#lib/api/client.js";
import type { components } from "#lib/api/generated/openapi.js";
import { browserRuntime } from "#lib/app/browser.js";
import type { Runtime } from "#lib/app/runtime.js";
import { clock } from "#lib/clock.js";
import LimitsScreen from "#lib/screens/limits/LimitsScreen.svelte";
import { ListStore } from "#lib/stores/list.svelte.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type { HubEvent } from "#lib/sync/wire.js";

vi.mock("#lib/app/browser.js", () => ({ browserRuntime: vi.fn() }));
vi.mock("#lib/api/config.js", () => ({ loadConfig: vi.fn() }));
vi.mock("#lib/api/client.js", async (original) => ({
  ...await original<typeof import("#lib/api/client.js")>(),
  limitsHistory: vi.fn(),
}));

const primary = "go-primary";
const secondary = "go-secondary";
const provider = "opencode";
const at = "2026-11-20T12:00:00Z";
const row = (account: string) => ({
  provider, account, weekly_reserve_active: false,
  weekly: { used_permille: 200, observed_at: at, resets_at: "2026-11-25T12:00:00Z" },
});
const curve = (account: string, used: number) => ({
  provider, account, five_hour: [], weekly_fable: [],
  weekly: [{ observed_at: at, used_permille: used, used_pct: used / 10 }],
});

type Series = components["schemas"]["ProviderSeries"];
type Reply = Awaited<ReturnType<typeof limitsHistory>>;
const reply = (series: Series[], activity = false): Reply => ({
  status: 200, headers: new Headers(),
  data: {
    series,
    usage: activity ? [{
      day: at.slice(0, 10), provider, account: primary, model: "usage-fixture", agent: "test",
      conversation_id: "00000000-0000-4000-8000-000000000001",
      input_tokens: 100, output_tokens: 10, cache_read_tokens: 0, cache_write_tokens: 0,
      weekly_delta_permille: 10, overlapped_runs: 0, runs: 1,
    }] : [],
    speed: activity ? [{
      provider, model: "speed-fixture", today: { runs: 1, tokens_per_second: 20 },
      period: { runs: 1, tokens_per_second: 20 },
    }] : [],
  },
});
const original = () => reply([curve(primary, 200), curve(secondary, 400)], true);
const history = vi.mocked(limitsHistory);
let screen: ReturnType<typeof mount> | undefined;
let target: HTMLElement;

function snapshot(list: ListStore, accounts: string[], seq: string) {
  list.applier.applySnapshot({
    items: [], groups: [], counts: {}, limits: accounts.map(row), presets: [], truncated: false,
  }, seq);
}

function event(list: ListStore, kind: string, payload: unknown, seq: string) {
  list.applier.applyEvents([{ overlap: false, event: {
    v: 1, id: "00000000-0000-4000-8000-000000000002",
    correlation_id: "00000000-0000-4000-8000-000000000003",
    scope: "conversations", scope_seq: seq, scope_seq_from: seq,
    committed_at: at, committed_at_from: at, conversation_id: null, execution_id: null,
    kind, payload,
  } as HubEvent }]);
}

function invalidate(list: ListStore, seq: string) {
  event(list, "limits_pair_invalidated", { provider, account: primary }, seq);
}

async function settle() {
  for (let turn = 0; turn < 12; turn++) {
    await Promise.resolve();
    flushSync();
  }
}

async function show(broad: Promise<Reply> = Promise.resolve(original())) {
  const reload = vi.fn(async (_provider: string, account: string) => [row(account)]);
  const list = new ListStore({
    connection: {} as ConnectionManager,
    api: {
      snapshot: async () => ({ cursor: "0", data: {} as never }),
      events: async () => ({ events: [], head: "0" }),
    },
    reloadLimits: reload,
  });
  snapshot(list, [primary, secondary], "1");
  vi.spyOn(clock, "serverNow").mockReturnValue(Date.parse(at));
  vi.mocked(browserRuntime).mockResolvedValue({ list, machines: { items: new Map() } } as Runtime);
  const scoped = vi.fn<(account: string) => Promise<Reply>>().mockResolvedValue(reply([]));
  history.mockImplementation(async (query) => {
    if (query?.account) return scoped(String(query.account));
    return query?.provider === provider ? broad : reply([]);
  });
  target = document.createElement("div");
  document.body.appendChild(target);
  screen = mount(LimitsScreen, { target });
  flushSync();
  await settle();
  return { list, scoped, reload };
}

const chart = (account: string) => target.querySelector(`figure[data-account="${account}"]`)?.textContent;
const expectActivity = () => {
  expect(target.querySelector('[data-region="usage"]')?.textContent).toContain("usage-fixture");
  expect(target.querySelector('[data-region="speed"]')?.textContent).toContain("speed-fixture");
};

afterEach(async () => {
  if (screen) await unmount(screen);
  screen = undefined;
  target?.remove();
  history.mockReset();
  vi.restoreAllMocks();
});

it("shows both initial quota curves and historical activity", async () => {
  const { scoped } = await show();
  expect(chart(primary)).toContain("80%");
  expect(chart(secondary)).toContain("60%");
  expectActivity();
  expect(scoped).not.toHaveBeenCalled();
  expect(history).toHaveBeenCalledTimes(3);
});

it("hides an invalidated curve before reads settle, survives failure and recovers for the same name", async () => {
  const { list, scoped, reload } = await show();
  expect(chart(primary)).toContain("80%");
  const current = Promise.withResolvers<ReturnType<typeof row>[]>();
  reload.mockReturnValueOnce(current.promise);
  const failed = Promise.withResolvers<Reply>();
  scoped.mockReturnValueOnce(failed.promise);
  invalidate(list, "2");
  flushSync();
  expect(chart(primary), "invalidated quota curve").toBeUndefined();
  expect(chart(secondary)).toContain("60%");
  current.resolve([row(primary)]);
  await settle();
  expect(scoped).toHaveBeenCalledExactlyOnceWith(primary);
  failed.reject(new Error("synthetic history failure"));
  await settle();
  expect(chart(primary)).toBeUndefined();
  expectActivity();
  expect(scoped).toHaveBeenCalledTimes(1);

  scoped.mockResolvedValueOnce(reply([curve(primary, 700), curve(secondary, 900)]));
  invalidate(list, "3");
  await settle();
  expect(chart(primary)).toContain("30%");
  expect(chart(secondary)).toContain("60%");
  expectActivity();
  expect(scoped.mock.calls).toEqual([[primary], [primary]]);
});

it("drops a removed quota curve even when the initial history reply arrives late", async () => {
  const broad = Promise.withResolvers<Reply>();
  const { list, scoped } = await show(broad.promise);
  event(list, "limits_providers_changed", { providers: [provider], accounts: [row(secondary)] }, "2");
  broad.resolve(original());
  await settle();
  expect(chart(primary), "removed quota curve").toBeUndefined();
  expect(chart(secondary)).toContain("60%");
  expectActivity();
  expect(scoped).not.toHaveBeenCalled();
});

it("revalidates after a same-name snapshot and ignores a pending read from before it", async () => {
  const { list, scoped } = await show();
  const old = Promise.withResolvers<Reply>();
  scoped.mockImplementation(account => account === primary ? old.promise : Promise.resolve(reply([curve(secondary, 400)])));
  invalidate(list, "2");
  await settle();
  scoped.mockImplementation(async account => reply([account === primary ? curve(primary, 700) : curve(secondary, 400)]));
  snapshot(list, [primary, secondary], "3");
  flushSync();
  expect(chart(primary), "quota curve after authoritative snapshot").toBeUndefined();
  await settle();
  expect(chart(primary)).toContain("30%");
  old.resolve(reply([curve(primary, 200)]));
  await settle();
  expect(chart(primary)).toContain("30%");
  expect(chart(secondary)).toContain("60%");
  expectActivity();
  expect(scoped.mock.calls.filter(([account]) => account === primary)).toHaveLength(2);
});

it("discards a removed pair's pending reply and fetches fresh history when it is offered again", async () => {
  const { list, scoped, reload } = await show();
  const old = Promise.withResolvers<Reply>();
  scoped.mockReturnValueOnce(old.promise);
  invalidate(list, "2");
  await settle();
  expect(scoped).toHaveBeenCalledExactlyOnceWith(primary);
  const oldSignal = history.mock.calls.at(-1)?.[1]?.signal;
  expect(oldSignal?.aborted).toBe(false);
  event(list, "limits_providers_changed", { providers: [provider], accounts: [row(secondary)] }, "3");
  expect(oldSignal?.aborted).toBe(true);
  flushSync();
  expect(chart(primary)).toBeUndefined();
  expect(chart(secondary)).toContain("60%");

  scoped.mockResolvedValueOnce(reply([curve(primary, 700)]));
  event(list, "limits_providers_changed", { providers: [provider], accounts: [row(primary), row(secondary)] }, "4");
  await settle();
  expect(chart(primary)).toContain("30%");
  old.resolve(reply([curve(primary, 200)]));
  await settle();
  expect(chart(primary)).toContain("30%");
  expect(chart(secondary)).toContain("60%");
  expectActivity();

  reload.mockRejectedValueOnce(new Error("synthetic current-row failure"));
  invalidate(list, "5");
  await settle();
  expect(chart(primary)).toBeUndefined();
  expect(scoped).toHaveBeenCalledTimes(2);

  const pending = Promise.withResolvers<Reply>();
  scoped.mockReturnValueOnce(pending.promise);
  invalidate(list, "6");
  await settle();
  const pendingSignal = history.mock.calls.at(-1)?.[1]?.signal;
  expect(pendingSignal?.aborted).toBe(false);
  await unmount(screen!);
  screen = undefined;
  expect(pendingSignal?.aborted).toBe(true);
  pending.resolve(reply([curve(primary, 200)]));
  invalidate(list, "7");
  await settle();
  expect(scoped).toHaveBeenCalledTimes(3);
});

it("keeps two trial balances separate and never adds trial charts", async () => {
  const named = trialAccount("registered", 330, at);
  named.lifecycle.mode = "named";
  vi.mocked(getGoAccounts).mockResolvedValueOnce({
    status: 200, headers: new Headers(),
    data: makeView([trialAccount("main", 1000, at), trialAccount("secondary", 620, at), named]),
  });
  const { list } = await show();
  const trial = (name: string) => target.querySelector('[data-go-trial="' + name + '"]')?.textContent;
  expect(trial("main")).toContain("Месяц");
  expect(trial("main")).toContain("исчерпан");
  expect(trial("secondary")).toContain("38%");
  expect(trial("secondary")).toContain("89%");
  expect(trial("secondary")).toContain("100%");
  expect(trial("registered")).toBeUndefined();
  expect(chart("secondary")).toBeUndefined();
  vi.mocked(getGoAccounts).mockResolvedValueOnce({ data: makeView([named]), status: 200, headers: new Headers() });
  snapshot(list, [primary, secondary], "2");
  await settle();
  expect(trial("main")).toBeUndefined();
  expect(trial("secondary")).toBeUndefined();
});
