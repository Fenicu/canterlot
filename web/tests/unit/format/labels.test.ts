import { describe, expect, it } from "vitest";
import {
  DEFAULT_PERMISSION_MODE,
  PERMISSION_MODES,
  availabilityLabel,
  blockEndLabel,
  branchStartPathLabel,
  branchStartReasonLabel,
  diagnosticKindLabel,
  effortLabel,
  executionOutcomeLabel,
  executionStateLabel,
  failureLabel,
  permissionHint,
  permissionLabel,
  modelImagesNote,
  permissionValue,
  presetChangeNote,
  providerLabel,
  rejectionLabel,
  scopeStatusLabel,
  settingKeyLabel,
} from "#lib/format/labels.js";

const RAW = /^[a-z0-9]+(_[a-z0-9]+)*$/;

describe("format/labels", () => {
  it("permission_modes_have_the_owner_labels", () => {
    expect(PERMISSION_MODES.map(permissionLabel)).toEqual([
      "Как в настройках CLI",
      "Спрашивать",
      "Без подтверждений",
      "Только чтение",
    ]);
  });

  it("a_session_without_a_chosen_mode_reads_as_cli_settings", () => {
    expect(permissionLabel("")).toBe("Как в настройках CLI");
    expect(permissionValue("")).toBe("owner");
    expect(permissionValue("bypass")).toBe("bypass");
  });

  it("opencode_has_the_owner_names", () => {
    expect(providerLabel("opencode")).toBe("OpenCode");
    expect(providerLabel("pi")).toBe("Pi");
    expect(effortLabel("default")).toBe("По умолчанию");
  });

  it("new_sessions_default_to_bypass", () => {
    expect(DEFAULT_PERMISSION_MODE).toBe("bypass");
  });

  it("every_mode_has_a_hint_for_every_harness_family", () => {
    for (const provider of ["claude", "codex", "opencode", "pi"]) {
      for (const mode of PERMISSION_MODES) {
        expect(permissionHint(mode, provider)).not.toBe("");
      }
    }
    expect(permissionHint("owner", "claude")).toContain("~/.claude/settings.json");
    expect(permissionHint("owner", "claude")).toContain("dontAsk");
    expect(permissionHint("owner", "claude")).not.toMatch(/defaultMode|список allow/);
    expect(permissionHint("owner", "codex")).toContain("approval_policy");
    expect(permissionHint("owner", "opencode")).toContain("opencode.json");
    expect(permissionHint("read_only", "opencode")).toContain("OpenCode");
    expect(permissionHint("owner", "codex")).toContain("sandbox_mode");
    expect(permissionHint("ask", "pi")).toContain("Pi");
    expect(permissionHint("ask", "pi")).not.toContain("Claude Code");
    expect(permissionHint("read_only", "pi")).toContain("блокирует");
    expect(permissionHint("unknown_mode", "claude")).toBe("");
  });

  it("codex_ask_and_read_only_describe_the_real_access", () => {
    const ask = permissionHint("ask", "codex");
    expect(ask).toBe(
      "Codex работает без песочницы. Команды и правки могут выполняться без вопроса.",
    );
    expect(ask).not.toContain("только по запросу самой модели");

    const readOnly = permissionHint("read_only", "codex");
    expect(readOnly).toContain("только для чтения");
    expect(readOnly).toContain("карточ");
    expect(readOnly).not.toContain("ни о чём не спрашивает");

    expect(permissionHint("bypass", "codex")).not.toBe(ask);
    expect(permissionHint("owner", "codex")).toContain("config.toml");
  });

  it("efforts_keep_xhigh_and_max_apart", () => {
    expect(effortLabel("xhigh")).toBe("Очень высокое");
    expect(effortLabel("max")).toBe("Максимальное");
    expect(effortLabel("minimal")).toBe("Минимальное");
  });

  it("execution_outcomes_cover_what_the_worker_reports", () => {
    for (const outcome of [
      "user_stop",
      "force_stopped",
      "normal_exit",
      "start_cancelled",
      "start_failed",
      "start_rejected",
      "invalid_instructions",
      "auth_required",
      "crashed",
      "owner_lost",
    ]) {
      expect(executionOutcomeLabel(outcome)).not.toMatch(RAW);
      expect(executionOutcomeLabel(outcome)).not.toBe(
        executionOutcomeLabel("something_new"),
      );
    }
  });

  it("worktree_failures_have_their_own_russian_reason", () => {
    for (const reason of [
      "worktree_not_git",
      "worktree_base_unknown",
      "worktree_failed",
    ]) {
      expect(failureLabel(reason)).not.toMatch(RAW);
      expect(failureLabel(reason)).not.toBe(failureLabel("something_new"));
    }
  });

  it("a_missing_codex_sandbox_has_its_own_russian_reason", () => {
    const reason = "codex_sandbox_unavailable";
    expect(failureLabel(reason)).not.toMatch(RAW);
    expect(failureLabel(reason)).not.toBe(failureLabel("something_new"));
    expect(executionOutcomeLabel(reason)).not.toBe(
      executionOutcomeLabel("something_new"),
    );
  });

  it("an_inactive_go_subscription_has_its_own_russian_reason", () => {
    const reason = "provider_go_access";
    expect(failureLabel(reason)).not.toMatch(RAW);
    expect(failureLabel(reason)).not.toBe(failureLabel("something_new"));
    expect(failureLabel(reason)).toContain("OpenCode Go");
    expect(executionOutcomeLabel(reason)).not.toBe(
      executionOutcomeLabel("something_new"),
    );
  });

  it("a region refusal has its own russian reason", () => {
    const reason = "provider_region";
    expect(failureLabel(reason)).not.toMatch(RAW);
    expect(failureLabel(reason)).not.toBe(failureLabel("something_new"));
    expect(failureLabel(reason)).toContain("настройках OpenCode");
    expect(executionOutcomeLabel(reason)).not.toBe(
      executionOutcomeLabel("something_new"),
    );
  });

  it("provider account refusals have their own russian reasons", () => {
    for (const [reason, contains] of [
      ["provider_account_disabled", "апелляция"],
      ["provider_billing", "баланс API"],
    ] as const) {
      expect(failureLabel(reason)).not.toMatch(RAW);
      expect(failureLabel(reason)).not.toBe(failureLabel("something_new"));
      expect(failureLabel(reason)).toContain(contains);
      expect(executionOutcomeLabel(reason)).not.toBe(
        executionOutcomeLabel("something_new"),
      );
    }
  });

  it("provider billing stays truthful for both subscription and API balance refusals", () => {
    const label = failureLabel("provider_billing");
    expect(label).toContain("оплата");
    expect(label).toContain("баланс API");
    expect(label).toContain("подписку");
    expect(label).not.toContain("не оплачена");
    expect(label).not.toContain("продлите");
    expect(executionOutcomeLabel("provider_billing")).toContain("Оплата или баланс");
  });

  it("unknown_values_get_a_neutral_russian_fallback_never_the_raw_string", () => {
    const raw = "brand_new_value";
    for (const present of [
      permissionLabel,
      effortLabel,
      executionStateLabel,
      executionOutcomeLabel,
      scopeStatusLabel,
      diagnosticKindLabel,
      blockEndLabel,
      rejectionLabel,
      settingKeyLabel,
      availabilityLabel,
      providerLabel,
    ]) {
      expect(present(raw)).not.toContain(raw);
      expect(present(raw)).toMatch(/[А-Яа-яЁё]/);
    }
  });

  it("capability_missing_rejection_names_the_machine", () => {
    expect(rejectionLabel("capability_missing")).toBe("Машина не поддерживает это действие");
  });

  it("object_prototype_keys_are_not_mistaken_for_labels", () => {
    expect(permissionLabel("constructor")).toMatch(/[А-Яа-яЁё]/);
    expect(effortLabel("toString")).toMatch(/[А-Яа-яЁё]/);
  });

  it("provider_names_stay_readable_for_the_known_two", () => {
    expect(providerLabel("claude")).toBe("Claude");
    expect(providerLabel("CODEX")).toBe("Codex");
  });

  it("machine_availability_reads_in_russian", () => {
    expect(availabilityLabel("available")).toBe("В сети");
    expect(availabilityLabel("degraded")).toBe("Связь нестабильна");
    expect(availabilityLabel("unavailable")).toBe("Не в сети");
  });
});

describe("presetChangeNote", () => {
  it("warns about a restart except where the harness rereads the file", () => {
    expect(presetChangeNote("claude")).toContain("перезапускает агента между ходами");
    expect(presetChangeNote("codex")).toContain("перезапускает агента между ходами");
    expect(presetChangeNote("opencode")).toContain("без перезапуска");
    expect(presetChangeNote("opencode")).toContain("«Как у владельца»");
    expect(presetChangeNote("pi")).toContain("перезапускает агента между ходами");
    expect(presetChangeNote("pi")).toContain("не ждёт");
  });
});

describe("branchStart", () => {
  // Все значения BranchStartReason из контракта: новый код обязан получить свою фразу.
  const REASONS = [
    "harness_unsupported",
    "harness_differs",
    "machine_mismatch",
    "no_cut_point",
    "execution_rewound",
    "prefix_inside_cut",
    "capability_missing",
    "compaction_boundary",
    "model_unknown",
    "media_incompatible",
    "fork_failed",
  ];

  it("every_reason_has_its_own_russian_sentence", () => {
    const seen = new Set<string>();
    for (const reason of REASONS) {
      const text = branchStartReasonLabel(reason);
      expect(text, reason).not.toMatch(RAW);
      expect(text, reason).toMatch(/[А-Яа-яЁё]/);
      expect(seen.has(text), `${reason}: ${text}`).toBe(false);
      seen.add(text);
    }
  });

  it("names_the_examples_of_the_brief", () => {
    expect(branchStartReasonLabel("harness_unsupported")).toContain("Выбранный агент");
    expect(branchStartReasonLabel("harness_differs")).toContain("Другой агент");
    expect(branchStartReasonLabel("capability_missing")).toContain("обновите воркер");
    expect(branchStartReasonLabel("compaction_boundary")).toContain("сжатия");
    expect(branchStartReasonLabel("media_incompatible")).toContain("картинки");
    expect(branchStartReasonLabel("fork_failed")).toContain("нативного старта");
  });

  it("an_unknown_code_gets_a_neutral_sentence_without_the_code", () => {
    const text = branchStartReasonLabel("some_future_reason");
    expect(text).not.toContain("some_future_reason");
    expect(text).toMatch(/[А-Яа-яЁё]/);
    expect(text).toBe(branchStartReasonLabel(null));
  });

  it("the_path_is_named_shortly_for_a_phone", () => {
    expect(branchStartPathLabel("native")).toBe("Контекст агента переносится целиком");
    expect(branchStartPathLabel("text")).toBe("История передаётся текстом");
    expect(branchStartPathLabel(null)).toBe("История передаётся текстом");
  });
});

describe("modelImagesNote", () => {
  it("speaks only about a model that takes no pictures", () => {
    expect(modelImagesNote(false)).toContain("путём к файлу");
    expect(modelImagesNote(true)).toBe("");
    expect(modelImagesNote(null)).toBe("");
    expect(modelImagesNote(undefined)).toBe("");
  });
});
