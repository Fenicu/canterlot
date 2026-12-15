import { describe, expect, it } from "vitest";
import {
  WAKE_TRUTH_NOTE,
  actionEffectText,
  actionForTarget,
  actionLabel,
  consumerKey,
  consumerOriginLabel,
  consumerRule,
  groupLabel,
  harnessName,
  impactEffectLabel,
  impactSummary,
  impactTargetChange,
  impactWakeNote,
  invalidBindingText,
  isSameManualTarget,
  keyId,
  keyStateBrief,
  keyStateLabel,
  pairLabel,
  ruleAvailabilityNotice,
  sourceActionChoices,
  sourceBuckets,
  sourceLimitSummary,
  sourceReadingsLabel,
  staleConflictNotice,
  targetLabel,
  uniqueResolutionSummaries,
  type LimitSourceConsumerView,
  type LimitSourceRuleView,
  type LimitSourcesView
} from "#lib/screens/settings/limitSources.js";
import { DEFAULT_LIMIT_THRESHOLDS, type ProviderLimits } from "#lib/stores/limits.js";
import type { components } from "#lib/api/generated/openapi.js";

const MACHINE = "00000000-0000-4000-8000-000000000001";
const NOW = Date.parse("2026-12-15T12:00:00.000Z");

const pair = (
  subscription: string,
  label: string,
  account: string
): components["schemas"]["LimitSourceTargetView"] => ({
  kind: "pair",
  subscription,
  subscription_label: label,
  short_label: label,
  account
});

const subscription = (
  subscriptionId: string,
  label: string,
  account: string,
  readings: "observed" | "missing" = "observed",
  origin: components["schemas"]["LimitOriginView"] = { kind: "auto" }
): components["schemas"]["LimitResolutionView"] => ({
  kind: "subscription",
  subscription: subscriptionId,
  subscription_label: label,
  account,
  origin,
  readings,
  evidence: "confirmed",
  summary: readings === "missing"
    ? `Расход подписки: ${label}@${account}; показаний пока нет`
    : `Расход подписки: ${label}@${account}`
});

function consumer(patch: Partial<LimitSourceConsumerView> = {}): LimitSourceConsumerView {
  return {
    machine_id: MACHINE,
    machine_name: "workstation",
    harness: "pi",
    group: { kind: "prefix", prefix: "openai-codex" },
    physical: { provider: "pi", account: "work" },
    models: [
      {
        model: "openai-codex/gpt-6.1-sol",
        resolution: subscription("codex", "ChatGPT", "work")
      }
    ],
    options: [pair("codex", "ChatGPT", "work"), pair("opencode", "OpenCode Go", "personal"), { kind: "outside" }],
    allows_outside: true,
    rule_revision: null,
    ...patch
  };
}

function rule(patch: Partial<LimitSourceRuleView> = {}): LimitSourceRuleView {
  return {
    machine_id: MACHINE,
    machine_name: "workstation",
    harness: "pi",
    group: { kind: "prefix", prefix: "openai-codex" },
    target: pair("kimi", "Kimi", "work"),
    revision: 3,
    availability: "available",
    orphaned: false,
    reset_allowed: true,
    summary: "Ручная привязка ведёт на Kimi@work (ревизия 3)",
    ...patch
  };
}

function view(patch: Partial<LimitSourcesView> = {}): LimitSourcesView {
  return {
    revision: 0,
    machines: [{ id: MACHINE, name: "workstation" }],
    sources: [],
    consumers: [],
    legacy: [],
    rules: [],
    notice: "Настройка описывает расход уже подключённого источника и не меняет способ оплаты, входа, модель, соединение, ключи, аккаунты CLI или числовые пороги.",
    ...patch
  };
}

describe("limitSources labels and identities", () => {
  it("labels exact pair, group and harness in Russian", () => {
    expect(pairLabel({ subscription_label: "ChatGPT", account: "work" })).toBe("ChatGPT · work");
    expect(targetLabel(pair("opencode", "OpenCode Go", "personal"))).toBe("OpenCode Go · personal");
    expect(targetLabel({ kind: "outside" })).toBe("Вне подписки");
    expect(groupLabel({ kind: "native" })).toBe("Штатные модели");
    expect(groupLabel({ kind: "prefix", prefix: "openai-codex" })).toBe("openai-codex/*");
    expect(harnessName("pi")).toBe("Pi");
    expect(harnessName("claude_code")).toBe("Claude Code");
    expect(harnessName("codex")).toBe("Codex");
    expect(harnessName("opencode")).toBe("OpenCode");
    expect(actionLabel({ kind: "pair", subscription: "opencode", account: "personal" })).toBe("Привязать к opencode · personal");
    expect(actionLabel({ kind: "auto" })).toBe("Сбросить к авто");
    expect(sourceReadingsLabel("observed")).toBe("Показания есть");
    expect(sourceReadingsLabel("missing")).toBe("Показаний пока нет");
  });

  it("keeps keys distinct by machine, harness and full provider group", () => {
    const a = consumerKey(consumer());
    const b = consumerKey(consumer({ group: { kind: "prefix", prefix: "openai" } }));
    const c = consumerKey(consumer({ harness: "codex", group: { kind: "native" } }));
    expect(new Set([a, b, c]).size).toBe(3);
    expect(keyId({ machine_id: MACHINE, harness: "pi", group: { kind: "native" } })).not.toBe(
      keyId({ machine_id: MACHINE, harness: "pi", group: { kind: "prefix", prefix: "native" } })
    );
  });

  it("finds the saved rule of exactly one consumer", () => {
    const saved = rule();
    const current = view({ consumers: [consumer({ rule_revision: 3 })], rules: [saved] });
    expect(consumerRule(current, consumer())).toEqual(saved);
    expect(consumerRule(current, consumer({ harness: "codex", group: { kind: "native" } }))).toBeNull();
  });
});

describe("limitSources no-op and option restrictions", () => {
  it("blocks an identical manual target but allows auto reset and explicit auto to same pair", () => {
    const auto = consumer();
    const saved = rule({ target: pair("codex", "ChatGPT", "work") });
    expect(isSameManualTarget(null, { kind: "pair", subscription: "codex", account: "work" })).toBe(false);
    expect(isSameManualTarget(saved, { kind: "pair", subscription: "codex", account: "work" })).toBe(true);
    expect(isSameManualTarget(saved, { kind: "pair", subscription: "codex", account: "other" })).toBe(false);
    expect(isSameManualTarget(saved, { kind: "auto" })).toBe(false);
    expect(isSameManualTarget(saved, { kind: "outside" })).toBe(false);
    expect(actionForTarget(saved.target)).toEqual({ kind: "pair", subscription: "codex", account: "work" });
    const choices = sourceActionChoices(view({ rules: [saved] }), auto, saved);
    expect(choices.map((choice) => choice.id)).toContain("auto");
    expect(choices.find((choice) => choice.id === "pair:codex:work")?.disabled).toBe(true);
    // Авто → вручную на ту же эффективную пару не запрещено: сохранённого правила ещё нет.
    const fromAuto = sourceActionChoices(view(), auto, null);
    expect(fromAuto.map((choice) => choice.id)).toEqual([
      "pair:codex:work",
      "pair:opencode:personal",
      "outside"
    ]);
    expect(fromAuto.every((choice) => !choice.disabled)).toBe(true);
  });

  it("shows every allowed offered account and Outside only where the server allows it", () => {
    const withOutside = sourceActionChoices(view(), consumer(), null);
    expect(withOutside.map((choice) => choice.id)).toEqual([
      "pair:codex:work",
      "pair:opencode:personal",
      "outside"
    ]);
    const native = consumer({
      group: { kind: "prefix", prefix: "kimi-coding" },
      options: [pair("kimi", "Kimi", "work")],
      allows_outside: false
    });
    const locked = sourceActionChoices(view(), native, null);
    expect(locked.map((choice) => choice.id)).toEqual(["pair:kimi:work"]);
    expect(locked.some((choice) => choice.id === "outside")).toBe(false);
    // Дубликат Outside из options не превращается во второй вариант.
    const duplicate = sourceActionChoices(view(), consumer({
      options: [pair("codex", "ChatGPT", "work"), { kind: "outside" }],
      allows_outside: true
    }), null);
    expect(duplicate.map((choice) => choice.id)).toEqual(["pair:codex:work", "outside"]);
  });

  it("offers only explicit auto reset for an orphaned saved rule", () => {
    const orphan = rule({ availability: "orphaned_key", orphaned: true, target: { kind: "outside" } });
    const choices = sourceActionChoices(view(), null, orphan);
    expect(choices.map((choice) => choice.id)).toEqual(["auto"]);
    expect(choices[0]!.description).toContain("Удалить");
    expect(keyStateLabel({ rule: { target: orphan.target, saved: true, revision: 3 } })).toBe("Вручную: Вне подписки");
    expect(keyStateLabel({ rule: { target: pair("kimi", "Kimi", "work"), saved: false, revision: null } }, true)).toBe("Ручная привязка");
    expect(keyStateLabel({ rule: null })).toBe("Авто");
  });

  it("explains missing rule remediation in Russian", () => {
    expect(ruleAvailabilityNotice(rule({ availability: "available" }))).toBe("Правило действует.");
    expect(ruleAvailabilityNotice(rule({ availability: "invalid_native_target", orphaned: true }))).toContain("нативный источник");
    expect(ruleAvailabilityNotice(rule({ availability: "orphaned_target", orphaned: true }))).toContain("сброшено к авто");
    expect(ruleAvailabilityNotice(rule({ availability: "orphaned_key", orphaned: true }))).toContain("Ключа больше нет");
    expect(ruleAvailabilityNotice(rule({ availability: "orphaned_key", orphaned: true, reset_allowed: false }))).toContain("не может быть сброшено");
  });
});

describe("limitSources resolutions and previews", () => {
  it("keeps identical model names under different resolutions separate", () => {
    const rows = uniqueResolutionSummaries([
      {
        model: "openai-codex/gpt-6.1-sol",
        resolution: subscription("codex", "ChatGPT", "work")
      },
      {
        model: "openai/gpt-6.1-sol",
        resolution: {
          kind: "outside",
          origin: { kind: "auto" },
          evidence: "confirmed",
          summary: "Вне подписки (авто)"
        }
      },
      {
        model: "openai-codex/gpt-6.1-sol",
        resolution: subscription("kimi", "Kimi", "work", "missing", { kind: "manual", revision: 2 })
      }
    ]);
    expect(rows).toHaveLength(3);
    expect(rows.map((item) => item.badge)).toEqual(["авто", "вне подписки, авто", "вручную, показаний нет"]);
    expect(rows[2]!.summary).toContain("показаний пока нет");
  });

  it("lists windows, resets and owner reserve from existing data by exact pair", () => {
    const observed = new Date(NOW - 60_000).toISOString();
    const resets = new Date(NOW + 2 * 3_600_000).toISOString();
    const rows: ProviderLimits[] = [
      {
        provider: "codex",
        account: "work",
        five_hour: { used_permille: 410, resets_at: resets, observed_at: observed },
        weekly: { used_permille: 760, resets_at: resets, observed_at: observed },
        weekly_reserve_active: true
      },
      {
        provider: "codex",
        account: "personal",
        weekly: { used_permille: 100, resets_at: resets, observed_at: observed },
        weekly_reserve_active: false
      }
    ];
    const summary = sourceLimitSummary(
      { subscription: "codex", account: "work" },
      rows,
      NOW,
      { ...DEFAULT_LIMIT_THRESHOLDS, reserve_remaining_pct: 7 }
    )!;
    expect(summary.windows.map((item) => [item.label, item.value])).toEqual([
      ["5 часов", "осталось 59%"],
      ["неделя", "осталось 24%"]
    ]);
    expect(summary.windows[0]!.reset).toContain("через 2");
    expect(summary.reserve).toBe("Резерв владельца действует: оставить 7% недели");
    expect(summary.stale).toBe(false);
    // Другая метка не подменяет пару.
    expect(sourceLimitSummary({ subscription: "codex", account: "missing" }, rows, NOW, DEFAULT_LIMIT_THRESHOLDS)).toBeNull();
    const kimi = sourceLimitSummary(
      { subscription: "kimi", account: "work" },
      [{ provider: "kimi", account: "work", five_hour: { used_permille: 50, resets_at: resets, observed_at: observed }, weekly_reserve_active: false }],
      NOW,
      DEFAULT_LIMIT_THRESHOLDS
    )!;
    expect(kimi.reserve).toBeNull();
    expect(kimi.windows.map((item) => item.label)).toEqual(["5 часов"]);
  });

  it("groups consumers by exact source, keeps Outside separate and puts conflicts, orphan rules and missing sources in attention", () => {
    const codexSource = {
      subscription: "codex",
      subscription_label: "ChatGPT",
      short_label: "Codex",
      account: "work",
      machines: [{ id: MACHINE, name: "workstation" }],
      readings: "observed" as const,
      summary: "ChatGPT@work: показания есть"
    };
    const missingSource = {
      subscription: "opencode",
      subscription_label: "OpenCode Go",
      short_label: "OpenCode",
      account: "personal",
      machines: [{ id: MACHINE, name: "workstation" }],
      readings: "missing" as const,
      summary: "OpenCode Go@personal: показаний пока нет"
    };
    const shared = consumer();
    const outside = consumer({
      harness: "pi",
      group: { kind: "prefix", prefix: "openai" },
      models: [{
        model: "openai/gpt-6.1-sol",
        resolution: { kind: "outside", origin: { kind: "auto" }, evidence: "confirmed", summary: "Вне подписки (авто)" }
      }]
    });
    const conflict = consumer({
      harness: "pi",
      group: { kind: "prefix", prefix: "kimi-coding" },
      models: [{
        model: "kimi-coding/k3",
        resolution: {
          kind: "conflict",
          reason: { code: "local_source_label_mismatch", text: "Локальный источник сообщает другую метку (work)" },
          evidence: "confirmed",
          summary: "Конфликт привязки: Локальный источник сообщает другую метку (work)"
        }
      }]
    });
    const boundToMissing = consumer({
      machine_id: MACHINE,
      harness: "opencode",
      group: { kind: "prefix", prefix: "opencode-go" },
      models: [{
        model: "opencode-go/glm",
        resolution: subscription("opencode", "OpenCode Go", "personal", "missing")
      }]
    });
    const orphan = rule({
      group: { kind: "prefix", prefix: "legacy-provider" },
      availability: "orphaned_target",
      orphaned: true
    });
    const attachedRule = rule({ target: pair("codex", "ChatGPT", "work") });
    const saved = view({
      sources: [codexSource, missingSource],
      consumers: [shared, outside, conflict, boundToMissing],
      rules: [orphan, attachedRule]
    });
    const buckets = sourceBuckets(saved);
    expect(buckets.sources.map((item) => `${item.subscription}:${item.account}`)).toEqual([
      "codex:work",
      "opencode:personal"
    ]);
    expect(buckets.sources[0]!.consumers.map(consumerKey)).toEqual([consumerKey(shared)]);
    expect(buckets.sources[1]!.consumers.map(consumerKey)).toEqual([consumerKey(boundToMissing)]);
    expect(buckets.sources[1]!.readings).toBe("missing");
    expect(buckets.outside.map(consumerKey)).toEqual([consumerKey(outside)]);
    expect(buckets.attention.map(consumerKey)).toEqual([consumerKey(conflict)]);
    expect(buckets.orphanRules.map((item) => item.revision)).toEqual([orphan.revision]);
    expect(consumerOriginLabel(shared, null)).toBe("авто");
    expect(consumerOriginLabel(consumer({
      models: [{
        model: "openai-codex/gpt-6.1-sol",
        resolution: subscription("codex", "ChatGPT", "work", "observed", { kind: "manual", revision: 2 })
      }]
    }), null)).toBe("вручную");

    const missing = sourceBuckets(view({
      sources: [],
      consumers: [shared],
      rules: []
    }));
    expect(missing.sources).toHaveLength(1);
    expect(missing.sources[0]!.synthetic).toBe(true);
    expect(missing.sources[0]!.readings).toBe("missing");
    expect(missing.sources[0]!.consumers.map(consumerKey)).toEqual([consumerKey(shared)]);
  });

  it("builds compact before/after, action copy and impact summary for review before save", () => {
    const state = {
      rule: null,
      models: consumer().models,
      summary: "Расход подписки: ChatGPT@work (авто)"
    };
    expect(keyStateBrief(state)).toBe("Авто: ChatGPT · work");
    expect(keyStateBrief({
      rule: { target: pair("kimi", "Kimi", "work"), saved: false, revision: null },
      models: [],
      summary: ""
    }, true)).toBe("Вручную: Kimi · work");
    expect(keyStateBrief({
      rule: null,
      models: [],
      summary: "Ключ отсутствует в каталоге машины."
    })).toBe("Ключ отсутствует в каталоге машины.");
    const proposal = {
      preview_id: "p",
      revision: 0,
      machine_id: MACHINE,
      machine_name: "workstation",
      harness: "pi",
      group: { kind: "prefix" as const, prefix: "openai-codex" },
      action: { kind: "pair" as const, subscription: "kimi", account: "work" },
      changed: true,
      current: state,
      proposed: {
        rule: { target: pair("kimi", "Kimi", "work"), saved: false, revision: null },
        models: [{
          model: "openai-codex/gpt-6.1-sol",
          resolution: subscription("kimi", "Kimi", "work", "observed", { kind: "manual", revision: 1 })
        }],
        summary: ""
      },
      reason: "",
      notice: "",
      impacts: []
    };
    expect(actionEffectText(proposal.action, proposal)).toContain("Учитывать при проверке лимитов как Kimi · work");
    expect(actionEffectText({ kind: "outside" }, proposal)).toContain("Не привязывать к подписке при проверке лимитов");
    expect(actionEffectText({ kind: "auto" }, proposal)).toContain("Вернуть проверки лимитов");
    expect(actionEffectText({ kind: "outside" }, proposal)).not.toContain("не расходовать квоту");

    const baseImpact = {
      conversation_id: "c",
      title: "Сессия",
      queued_inputs: 2,
      effect: "holds_removed" as const,
      reserve_revoked: true,
      wakes_cancelled: 1,
      reason: "Цель изменится",
      current: { target: "ChatGPT@work", waiting: ["Удержание"], other_waiting: false },
      proposed: { target: "Kimi@work", waiting: [], other_waiting: false }
    };
    const summary = impactSummary([baseImpact]);
    expect(summary.count).toBe(1);
    expect(summary.lines.join(" ")).toContain("Затронуто ожидающих сессий: 1");
    expect(summary.lines.join(" ")).toContain("снимутся удержания");
    expect(summary.warnings.join(" ")).toContain("Разрешение тратить резерв будет отозвано");
    expect(summary.warnings.join(" ")).toContain("Текущие запланированные пробуждения будут отменены: 1");
    expect(summary.warnings.join(" ")).not.toContain("навсегда");
    expect(impactSummary([]).lines).toEqual(["Ожидающие ходы не затрагиваются."]);
  });

  it("shows truthful wait effects and readable remediation", () => {
    expect(impactEffectLabel("holds_removed")).toBe("Ожидания снимутся");
    expect(impactEffectLabel("authorization_reset")).toBe("Сбросятся разрешения и пробуждения");
    expect(impactWakeNote({ wakes_cancelled: 1 })).toBe(WAKE_TRUTH_NOTE);
    expect(WAKE_TRUTH_NOTE).not.toContain("навсегда");
    expect(impactWakeNote({ wakes_cancelled: 0 })).toBeNull();
    const base = {
      conversation_id: "c",
      title: "Сессия",
      queued_inputs: 2,
      effect: "holds_removed" as const,
      reserve_revoked: true,
      wakes_cancelled: 1,
      reason: "Цель изменится"
    };
    expect(impactTargetChange({
      ...base,
      current: { target: "ChatGPT@work", waiting: [], other_waiting: false },
      proposed: { target: "Kimi@work", waiting: [], other_waiting: false }
    })).toBe("ChatGPT@work → Kimi@work");
    expect(impactTargetChange({
      ...base,
      current: { target: "ChatGPT@work", waiting: [], other_waiting: false },
      proposed: { target: "ChatGPT@work", waiting: [], other_waiting: false }
    })).toBe("Цель не изменится: ChatGPT@work");
    expect(invalidBindingText("native_detachment", "x")).toContain("Нативный источник");
    expect(invalidBindingText("target_not_offered", "x")).toContain("больше не предлагается");
    expect(invalidBindingText("odd", "Некорректная привязка")).toBe("Некорректная привязка");
    expect(staleConflictNotice("save")).toContain("новый предпросмотр");
    expect(staleConflictNotice("preview")).toContain("заново");
  });
});
