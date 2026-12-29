import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import ChatHeader from "#lib/screens/chat/ChatHeader.svelte";
import { LANE_CLOSED_KEY, pane } from "#lib/shell/pane.svelte.js";
import { criticalLimit } from "#lib/screens/chat/criticalLimit.js";
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from "#lib/stores/limits.js";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import { BlockModel } from "#lib/stores/blocks.js";

vi.mock("#lib/api/client.js", async (original) => ({
  ...(await original<typeof import("#lib/api/client.js")>()),
  getRoutingPolicy: () =>
    Promise.resolve({ data: { policy: { task_types: { brief: { title: "Реализация по брифу" } } }, builtin: null } }),
}));

const NOW = Date.parse("2026-11-25T10:00:00.000Z");
const at = (minutes: number) => new Date(NOW + minutes * 60_000).toISOString();
/** Отсчёты пишутся с неразрывными пробелами: сравниваем слова. */
const plain = (text: string | null | undefined) => (text ?? "").replace(/\s+/g, " ").trim();

function chatWith(patch: Record<string, unknown> = {}, detail: Record<string, unknown> = {}): ChatStore {
  return {
    id: "conv-1",
    detail: {
      title: "Сверка харнессов",
      harness: { id: "codex", title: "Codex", provider: "codex" },
      machine: { name: "workstation" },
      model: "gpt-6.1-sol",
      ...detail,
    },
    settings: null,
    execution: { state: "running", live: true },
    activity: {
      state: "working",
      evidence: { phase: "running_tool", tool_name: "shell", summary: "shell: cd /srv/worktrees/a1 && cargo test", phase_since: at(-1) },
      since: at(-2),
    },
    phase: null,
    queue: { pause_reasons: [], hold_reasons: [], run_slot: "free", queued: 0 },
    requests: { items: new Map() },
    alarms: [],
    spawnQueue: [],
    timeline: { entries: [] },
    blocks: new Map(),
    backgroundFacts: new Map(),
    nudge: null,
    goal: null,
    turnRecorded: true,
    ...patch,
  } as unknown as ChatStore;
}

function limits(provider: string, fiveUsed: number, weekUsed = 200): ProviderLimits {
  return {
    provider,
    weekly_reserve_active: false,
    five_hour: { used_permille: fiveUsed, resets_at: at(70), observed_at: at(-1) },
    weekly: { used_permille: weekUsed, resets_at: at(3 * 24 * 60), observed_at: at(-1) },
  } as ProviderLimits;
}

describe("chat/ChatHeader", () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = "";
  });

  function show(chat: ChatStore, props: Record<string, unknown> = {}): HTMLElement {
    const target = document.createElement("div");
    document.body.appendChild(target);
    instance = mount(ChatHeader, { target, props: { chat, now: NOW, ...props } });
    flushSync();
    return target;
  }

  function openMenu(target: HTMLElement): HTMLElement {
    target.querySelector<HTMLButtonElement>('[aria-label="Меню сессии"]')!.click();
    flushSync();
    return target.querySelector<HTMLElement>('[role="menu"]')!;
  }

  it("hands off the persistent menu button as the native chat opener", () => {
    const onOpenSide = vi.fn(() => document.activeElement);
    const target = show(chatWith(), { onOpenSide });
    const opener = target.querySelector<HTMLButtonElement>('[aria-label="Меню сессии"]')!;
    openMenu(target);
    const item = [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((item) =>
      item.textContent?.includes("Спросить в стороне")
    )!;
    item.focus();
    item.click();
    expect(onOpenSide).toHaveReturnedWith(opener);
  });

  const delegated = () =>
    chatWith(
      { nudge: { enabled: true, state: "watching" } },
      { parent_id: "parent-1", routing: { task_type: "brief", harness: "codex", model: "gpt-6.1-sol" } },
    );

  it("header_has_one_meta_line_with_short_state_harness_model_and_machine", () => {
    const target = show(chatWith());
    const meta = target.querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(plain(meta.textContent)).toBe("Выполняет shell · Codex · GPT-6.1 Sol · workstation");
    // Полный текст состояния с аргументом остаётся подсказкой строки.
    expect(meta.title).toContain("Выполняет shell: cd /srv/worktrees/a1 && cargo test");
    expect(meta.title).toContain("Codex · GPT-6.1 Sol · workstation");
  });

  it("keeps a single running mark and the full activity tooltip during reasoning", () => {
    const target = show(chatWith({ activity: { state: "working", evidence: { phase: "reasoning" } } }));
    const meta = target.querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(target.querySelector('.mark[data-state="running"]')?.textContent).toBe("Идёт ход");
    expect(meta.title).toContain("Работает");
    expect(plain(meta.querySelector(".subtitle")?.textContent)).toBe("Codex · GPT-6.1 Sol · workstation");
  });

  it.each([
    [{ state: "working", evidence: { phase: "no_link" } }, "Нет связи с машиной"],
    [{ state: "working", evidence: { phase: "context_maintenance" } }, "Сжимает контекст"],
    [{ state: "idle", evidence: { background_work: 2 } }, "Ожидает сообщения"],
    [{ state: "failed", evidence: { reason: "process_exited" } }, "Сбой"],
  ] as const)("keeps the explicit header status for %s", (activity, expected) => {
    const meta = show(chatWith({ activity })).querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(plain(meta.textContent)).toContain(expected);
    expect(meta.querySelector(".meta-sep")).not.toBeNull();
  });

  const aliasDetail = (direction: string) => ({
    harness: { id: "claude_code", title: "Claude Code", provider: "claude" },
    model: "opus",
    model_resolved: "claude-opus-4-8",
    model_change: { previous: "claude-opus-5-5", direction },
  });

  it("downgraded_alias_marks_the_model_in_the_header", () => {
    const target = show(chatWith({}, aliasDetail("downgrade")));
    const mark = target.querySelector<HTMLElement>('[data-role="header-meta"] [data-role="model-downgrade"]')!;
    expect(mark.getAttribute("role")).toBe("img");
    expect(mark.getAttribute("aria-label")).toBe("Псевдоним отдал более старую версию");
    const meta = target.querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(meta.title).toContain("Псевдоним отдал более старую версию, раньше была Opus 5.5");
  });

  it("upgrade_leaves_the_header_unmarked", () => {
    const target = show(chatWith({}, aliasDetail("upgrade")));
    expect(target.querySelector('[data-role="model-downgrade"]')).toBeNull();
    expect(plain(target.querySelector('[data-role="header-meta"]')!.textContent)).toContain("Opus 4.8");
  });

  it("idle_session_meta_line_is_just_the_subtitle", () => {
    const target = show(chatWith({ activity: { state: "idle", evidence: { last_turn_at: at(-5) } }, execution: null }));
    const subtitle = target.querySelector<HTMLElement>('[data-role="header-meta"] .subtitle')!;
    expect(subtitle.textContent).toBe("Codex · GPT-6.1 Sol · workstation");
  });

  it("an idle session names its live background job without starting a turn", () => {
    const target = show(
      chatWith({
        activity: { state: "idle", evidence: { last_turn_at: at(-5) } },
        execution: null,
        jobs: { waiting: 0, preparing: 0, running: 1, collecting: 0, title: "сборка" },
      }),
    );
    const line = target.querySelector<HTMLElement>('[data-role="header-jobs"]')!;
    expect(plain(line.textContent)).toBe("В фоне: сборка");
    // Вторичная строка не подменяет состояние сессии и не делает её работающей.
    const meta = target.querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(plain(meta.textContent)).toContain("Codex · GPT-6.1 Sol · workstation");
    expect(target.querySelector('[data-role="header-meta"] .state-chip')?.classList.contains("live")).toBe(false);
  });

  it("a question keeps its primary status when a job also runs", () => {
    const target = show(
      chatWith({
        activity: { state: "waiting_for_user", evidence: { question: "Выбрать ветку" } },
        execution: { state: "running", live: true },
        jobs: { waiting: 1, preparing: 0, running: 0, collecting: 0 },
      }),
    );
    const meta = target.querySelector<HTMLElement>('[data-role="header-meta"]')!;
    expect(plain(meta.textContent)).toContain("Ждёт ответа");
    expect(plain(target.querySelector('[data-role="header-jobs"]')?.textContent)).toBe("В очереди: 1");
  });

  it("a long job title stays one truncated line and does not push the header actions", () => {
    const title = "Полная пересборка и проверка всех пакетов рабочего пространства вместе с интеграционными тестами второй машины";
    const target = show(
      chatWith({
        activity: { state: "idle", evidence: { last_turn_at: at(-5) } },
        execution: null,
        jobs: { waiting: 0, preparing: 0, running: 1, collecting: 0, title },
      }),
    );
    const line = target.querySelector<HTMLElement>('[data-role="header-jobs"]')!;
    expect(line.textContent).toBe(`В фоне: ${title}`);
    expect(line.className).toContain("job-line");
    expect(target.querySelector<HTMLElement>('[aria-label="Меню сессии"]')).not.toBeNull();
  });

  it("parent_route_nudge_and_limits_are_not_rows_of_the_header", () => {
    const target = show(delegated(), { parentTitle: "Кантерлот", providers: [limits("codex", 400)] });
    const header = target.querySelector<HTMLElement>(".chat-header")!;
    expect(header.textContent).not.toContain("Запущена сессией");
    expect(header.textContent).not.toContain("Автопинок");
    expect(header.querySelector("[data-parent-link]")).toBeNull();
    expect(header.querySelector('[data-role="route-state-line"]')).toBeNull();
    expect(header.querySelector('[data-role="nudge-state-line"]')).toBeNull();
    expect(header.querySelector(".header-limits, details.limits")).toBeNull();
    expect(header.querySelector('[data-role="limit-alert"]')).toBeNull();
  });

  it("menu_starts_with_parent_route_and_nudge_items", async () => {
    const onOpenRoute = vi.fn();
    const onOpenNudge = vi.fn();
    const target = show(delegated(), { parentTitle: "Кантерлот", onOpenRoute, onOpenNudge });
    await vi.waitFor(() => {
      openMenu(target);
      expect(target.querySelector('[data-role="menu-route"]')?.textContent).toBe("Маршрут: Реализация по брифу");
    });
    const items = [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')];
    expect(items[0]!.textContent).toBe("Запущена сессией Кантерлот");
    expect(items[0]!.getAttribute("href")).toBe("c/parent-1");
    expect(items[1]!.textContent).toBe("Маршрут: Реализация по брифу");
    expect(items[2]!.textContent).toBe("Автопинок: следит");

    items[1]!.click();
    flushSync();
    expect(onOpenRoute).toHaveBeenCalledOnce();
    expect(target.querySelector('[role="menu"]')).toBeNull();

    openMenu(target);
    target.querySelector<HTMLElement>('[data-role="menu-nudge"]')!.closest<HTMLElement>('[role="menuitem"]')!.click();
    flushSync();
    expect(onOpenNudge).toHaveBeenCalledOnce();
  });

  it("parent_route_and_nudge_items_have_icons_of_their_own", async () => {
    const target = show(delegated(), { parentTitle: "Кантерлот", onOpenRoute: vi.fn(), onOpenNudge: vi.fn(), onOpenSheet: vi.fn() });
    await vi.waitFor(() => {
      openMenu(target);
      expect(target.querySelector('[data-role="menu-route"]')).not.toBeNull();
    });
    const icons = [...target.querySelectorAll<HTMLElement>('[role="menuitem"]')].map((item) => [...item.querySelectorAll("svg path")].map((path) => path.getAttribute("d")).join("|"));
    // Родитель, маршрут, автопинок и «Название, цвет и группы» не делят значок.
    expect(new Set(icons.slice(0, 4)).size).toBe(4);
    expect(icons.slice(4)).not.toContain(icons[0]);
    expect(icons.slice(3)).not.toContain(icons[2]);
  });

  it("menu_has_no_parent_route_or_nudge_items_when_they_do_not_apply", () => {
    const target = show(chatWith(), { onOpenRoute: vi.fn(), onOpenNudge: vi.fn() });
    const menu = openMenu(target);
    expect(menu.querySelector('[data-role="menu-parent"]')).toBeNull();
    expect(menu.querySelector('[data-role="menu-route"]')).toBeNull();
    expect(menu.querySelector('[data-role="menu-nudge"]')).toBeNull();
    expect(menu.querySelector('[data-role="menu-continuation"]')).toBeNull();
    expect(menu.textContent).not.toContain("Автопинок");
  });

  it("a_pending_auto_continuation_shows_its_due_time_in_the_menu", () => {
    const target = show(
      chatWith({
        continuation: {
          session_id: "conv-1",
          state: "pending",
          attempts: 1,
          category: "overloaded",
          due_at: at(1),
          detail: "scheduled",
        },
      }),
    );
    const menu = openMenu(target);
    const text = plain(menu.querySelector('[data-role="menu-continuation"]')?.textContent);
    expect(text).toContain("Продолжение после ошибки API");
    expect(text).toMatch(/в \d{2}:\d{2}$/);
  });

  it("critical_limit_of_the_session_provider_shows_one_line_linking_to_limits", () => {
    const target = show(chatWith(), { providers: [limits("claude", 990), limits("codex", 970)] });
    const alert = target.querySelectorAll<HTMLAnchorElement>('[data-role="limit-alert"]');
    expect(alert).toHaveLength(1);
    expect(plain(alert[0]!.textContent)).toBe("Лимит 5 ч: осталось 3% · сброс через 1 ч 10 мин");
    expect(alert[0]!.getAttribute("href")).toBe("limits");
  });

  it("warning_level_or_other_provider_limits_stay_out_of_the_chat", () => {
    // 10% остатка — жёлтый порог, не тревожный; Claude на нуле — не провайдер этой сессии.
    const target = show(chatWith(), { providers: [limits("claude", 1000), limits("codex", 900)] });
    expect(target.querySelector('[data-role="limit-alert"]')).toBeNull();
    expect(target.textContent).not.toContain("Лимит");
  });

  describe("панель плана и делегатов на столе", () => {
    const button = (target: HTMLElement) =>
      [...target.querySelectorAll<HTMLButtonElement>(".pane-action")].find((node) => node.textContent?.startsWith("Делегирование"));

    beforeEach(() => {
      localStorage.removeItem(LANE_CLOSED_KEY);
      pane.closed = false;
      pane.close();
      pane.mode = "desktop";
    });

    afterEach(() => {
      pane.close();
      pane.closed = false;
      pane.mode = "phone";
      pane.width = 0;
      localStorage.removeItem(LANE_CLOSED_KEY);
    });

    it("header_reports_plan_or_delegates_and_shows_the_auto_opened_pane_as_pressed", () => {
      pane.width = 1920;
      const target = show(chatWith({ blocks: new Map(), backgroundFacts: [] }), { hasChildren: true });
      expect(pane.delegated).toBe(true);
      expect(pane.shown).toBe("delegation");
      const toggle = button(target)!;
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
      toggle.click();
      flushSync();
      expect(pane.shown).toBeNull();
      expect(localStorage.getItem(LANE_CLOSED_KEY)).toBe("closed");
      expect(toggle.getAttribute("aria-pressed")).toBe("false");
      toggle.click();
      flushSync();
      expect(pane.shown).toBe("delegation");
      expect(localStorage.getItem(LANE_CLOSED_KEY)).toBeNull();
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
    });

    it("session_without_plan_or_delegates_does_not_open_the_pane", () => {
      pane.width = 1920;
      const target = show(chatWith());
      expect(pane.delegated).toBe(false);
      expect(pane.shown).toBeNull();
      expect(button(target)).toBeUndefined();
    });

    it("below_the_threshold_the_button_opens_the_pane_as_today", () => {
      pane.width = 1440;
      const target = show(chatWith({ blocks: new Map(), backgroundFacts: [] }), { hasChildren: true });
      const toggle = button(target)!;
      expect(toggle.getAttribute("aria-pressed")).toBe("false");
      toggle.click();
      flushSync();
      expect(pane.view).toBe("delegation");
      expect(toggle.getAttribute("aria-pressed")).toBe("true");
    });

    /** Зеркало фоновых задач хаба по блокам вызовов, как `ChatStore.backgroundFacts`. */
    const facts = (...items: [string, string, string][]) =>
      new Map(items.map(([blockId, kind, state]) => [blockId, { kind, state, endedAt: null, description: blockId, startedAt: NOW - 60_000 }]));
    const claude = { harness: { id: "claude_code", title: "Claude Code", provider: "claude" } };

    it("a_running_subagent_known_only_from_the_background_mirror_shows_delegation", () => {
      pane.width = 1440;
      const chat = chatWith({ blocks: new Map(), backgroundFacts: facts(["00000000-0000-0000-0000-000000000001", "agent", "running"]) }, claude);
      const target = show(chat);
      expect(pane.delegated).toBe(true);
      expect(plain(button(target)?.textContent)).toBe("Делегирование · 1");
    });

    it("a_loaded_call_block_of_the_same_subagent_is_counted_once", () => {
      pane.width = 1440;
      const id = "00000000-0000-0000-0000-000000000001";
      const call = new BlockModel(id, "tool_call");
      call.toolName = "Agent";
      call.agent = "main";
      call.state = "final";
      call.createdSeq = "1";
      const chat = chatWith(
        { blocks: new Map([[id, call]]), timeline: { entries: [{ kind: "block", block: call }] }, backgroundFacts: facts([id, "agent", "running"]) },
        claude,
      );
      expect(plain(button(show(chat))?.textContent)).toBe("Делегирование · 1");
    });

    it("a_finished_subagent_from_the_mirror_still_shows_delegation_without_a_count", () => {
      pane.width = 1440;
      const chat = chatWith({ blocks: new Map(), backgroundFacts: facts(["00000000-0000-0000-0000-000000000001", "agent", "completed"]) }, claude);
      expect(plain(button(show(chat))?.textContent)).toBe("Делегирование");
    });

    it("a_background_bash_command_is_not_delegation", () => {
      pane.width = 1440;
      const chat = chatWith({ blocks: new Map(), backgroundFacts: facts(["00000000-0000-0000-0000-000000000002", "bash", "running"]) }, claude);
      const target = show(chat);
      expect(pane.delegated).toBe(false);
      expect(button(target)).toBeUndefined();
    });

    it("leaving_the_chat_clears_the_report", () => {
      pane.width = 1920;
      show(chatWith({ blocks: new Map(), backgroundFacts: [] }), { hasChildren: true });
      expect(pane.delegated).toBe(true);
      void unmount(instance!);
      instance = undefined;
      flushSync();
      expect(pane.delegated).toBe(false);
      expect(pane.shown).toBeNull();
    });
  });
});

describe("chat/criticalLimit", () => {
  const cfg = DEFAULT_LIMIT_THRESHOLDS;

  it("picks_the_window_with_the_least_left_among_critical_ones", () => {
    expect(plain(criticalLimit([limits("codex", 970, 990)], "codex", NOW, cfg)?.text)).toBe(
      "Недельный лимит: осталось 1% · сброс через 3 д",
    );
  });

  it("follows_the_configured_critical_threshold", () => {
    expect(criticalLimit([limits("codex", 900)], "codex", NOW, cfg)).toBeNull();
    expect(plain(criticalLimit([limits("codex", 900)], "codex", NOW, { ...cfg, danger_remaining_pct: 15 })?.text)).toBe(
      "Лимит 5 ч: осталось 10% · сброс через 1 ч 10 мин",
    );
  });

  it("stale_readings_do_not_alarm", () => {
    const stale = limits("codex", 990);
    stale.five_hour!.observed_at = at(-120);
    expect(criticalLimit([stale], "codex", NOW, cfg)).toBeNull();
  });
});
