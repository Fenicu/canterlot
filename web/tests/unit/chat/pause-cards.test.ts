import { describe, expect, it } from "vitest";
import { fmt } from "#lib/format/ru.js";
import {
  UNCONFIRMED_TEXT_FALLBACK,
  inputExcerpt,
  pauseHoldCards,
  continueOnRun,
  reserveConfirmation,
  runLabel,
  type Card,
  type CardAction,
} from "#lib/screens/chat/pauseCards.js";
import type { InputView } from "#lib/stores/inputs.js";
import type { components } from "#lib/api/generated/openapi.js";

import {
  timedGo, conversationMarker, legacyPi, paidGo, quotaHold, reasonMarker,
} from "./support/manual-pi.js";

type PauseReason = components["schemas"]["PauseReason"];
type HoldView = components["schemas"]["HoldView"];
type QueueView = components["schemas"]["QueueView"];

const NOW = Date.parse("2026-10-29T12:00:00.000Z");
const RESET_AT_ISO = "2026-10-30T09:00:00.000Z";
const RESET_AT_FMT = fmt.resetAt(Date.parse(RESET_AT_ISO), NOW);
const WAKE_AT_ISO = "2026-10-29T13:30:00.000Z";
const WAKE_AT_FMT = fmt.clock(Date.parse(WAKE_AT_ISO));

const OPENCODE = {
  provider: "opencode",
  crunch: false,
  resumeText: null,
  now: NOW,
};

function inputView(
  id: string,
  text: string,
  origin: InputView["origin"] = null,
): InputView {
  return {
    key: id,
    id,
    text,
    attachments: [],
    state: "acceptance_unconfirmed",
    revision: 1,
    placement: "feed",
    marks: { saved: true, accepted: false },
    cancelRequested: false,
    attempt: null,
    createdSeq: "1",
    feedSeq: "1",
    createdAt: NOW,
    retryOf: null,
    origin,
    localOnly: false,
    optimistic: false,
    stripUntil: null,
  };
}

function unconfirmedCards(inputs: InputView[], ids: string[]): Card[] {
  return pauseHoldCards(
    {
      pause_reasons: ids.map((input_id) => ({
        reason: "unconfirmed_delivery",
        input_id,
      })),
      hold_reasons: [],
      queued: ids.length,
    },
    { ...OPENCODE, liveExecution: true, inputs },
  );
}

function stuckCard(compaction?: "requested" | "failed", liveExecution = true) {
  const reason: PauseReason = { reason: "session_stuck", compaction };
  const q: QueueView = { pause_reasons: [reason], hold_reasons: [], queued: 1 };
  return pauseHoldCards(q, { ...OPENCODE, liveExecution })[0]!;
}

function overflowCard(
  compaction?: "requested" | "failed",
  liveExecution = true,
) {
  const q: QueueView = {
    pause_reasons: [
      { reason: "fatal_error" },
      { reason: "context_exhausted", compaction },
    ],
    hold_reasons: liveExecution ? [] : [{ reason: "no_live_execution" }],
    queued: 1,
  };
  const cards = pauseHoldCards(q, {
    ...OPENCODE,
    provider: "pi",
    liveExecution,
    turnRecorded: true,
    failureReason: liveExecution ? null : "context_exhausted",
  });
  // Общая карточка «ошибка агента» говорит о том же и не показывается.
  expect(cards.map((card) => card.key)).toEqual(["pause:context_exhausted"]);
  return cards[0]!;
}

describe("chat/pauseCards", () => {
  it("overflow_without_an_execution_says_what_happened_and_resumes_to_compact", () => {
    const card = overflowCard(undefined, false);
    expect(card.title).toBe("Разговор не помещается в контекст");
    expect(card.body.join(" ")).toContain("модель или тариф провайдера");
    expect(card.body.join(" ")).toContain("«Сжать контекст»");
    expect(card.body.join(" ")).toContain("новую сессию");
    expect(card.actions).toEqual([
      { id: "run", label: "Возобновить для сжатия" },
    ]);
  });

  it("overflow_with_a_live_execution_offers_compaction_right_there", () => {
    const card = overflowCard();
    expect(card.actions).toEqual([
      { id: "compact_context", label: "Сжать контекст" },
      { id: "continue_queue", label: "Продолжить очередь" },
    ]);
    expect(card.body.join(" ")).toContain("тратит токены");
  });

  it("overflow_offers_nothing_while_the_resumed_session_is_still_starting", () => {
    // Хаб отклонил бы сжатие: исполнение ещё не работает.
    const cards = pauseHoldCards(
      {
        pause_reasons: [{ reason: "fatal_error" }, { reason: "context_exhausted" }],
        hold_reasons: [{ reason: "execution_starting" }],
        queued: 1,
      },
      { ...OPENCODE, liveExecution: true, turnRecorded: true },
    );
    const card = cards.find((c) => c.key === "pause:context_exhausted")!;
    expect(card.actions).toEqual([]);
    expect(card.body.join(" ")).toContain("«Сжать контекст»");
  });

  it("overflow_compaction_progress_is_shown_and_a_failure_may_be_retried", () => {
    const requested = overflowCard("requested");
    expect(requested.actions).toEqual([]);
    expect(requested.body).toEqual(["Контекст сжимается"]);
    const failed = overflowCard("failed");
    expect(failed.body[0]).toBe("Сжатие не удалось");
    expect(failed.actions[0]!.id).toBe("compact_context");
  });

  it("resume_after_an_overflow_keeps_the_queue_waiting", () => {
    // Иначе ждущее сообщение ушло бы в тот же отказ раньше сжатия.
    expect(
      continueOnRun([{ reason: "fatal_error" }, { reason: "context_exhausted" }]),
    ).toBe(false);
    expect(continueOnRun([{ reason: "fatal_error" }])).toBe(true);
    expect(continueOnRun([])).toBe(false);
  });

  it("stuck_session_offers_compaction_and_claims_no_cause", () => {
    const card = stuckCard();
    expect(card.tone).toBe("danger");
    expect(card.title).toBe(
      "Очередь остановлена: один и тот же отказ провайдера подряд",
    );
    expect(card.actions.map((action) => action.id)).toEqual([
      "compact_context",
      "continue_queue",
    ]);
    expect(card.actions[0]!.label).toBe("Сжать контекст");
    expect(card.body.join(" ")).toContain("Причина отказа неизвестна");
    expect(card.body.join(" ")).toContain("тратит токены");
  });

  it("requested_compaction_waits_without_actions", () => {
    const card = stuckCard("requested");
    expect(card.actions).toEqual([]);
    expect(card.body).toEqual(["Контекст сжимается"]);
  });

  it("failed_compaction_says_so_and_may_be_tried_again", () => {
    const card = stuckCard("failed");
    expect(card.body[0]).toBe("Сжатие не удалось");
    expect(card.actions.map((action) => action.id)).toEqual([
      "compact_context",
      "continue_queue",
    ]);
  });

  it("stopped_session_cannot_compact_and_offers_the_run", () => {
    const card = stuckCard(undefined, false);
    expect(card.actions.map((action) => action.id)).toEqual(["run"]);
  });

  it("limit_without_a_reset_time_does_not_promise_one", () => {
    const q: QueueView = {
      pause_reasons: [{ reason: "limit_reached", provider: "opencode" }],
      hold_reasons: [],
      queued: 1,
    };
    const card = pauseHoldCards(q, { ...OPENCODE, liveExecution: true })[0]!;
    expect(card.title).toBe(
      "Остановлена: достигнут лимит OpenCode; без «кранча» продолжение не отправляется",
    );
  });

  it("a_free_limit_names_the_free_tier_instead_of_the_provider_window", () => {
    const q: QueueView = {
      pause_reasons: [
        {
          reason: "limit_reached",
          provider: "opencode",
          window: "weekly",
          resets_at: RESET_AT_ISO,
          model: "opencode/deepseek-v4.1-flash-free",
        },
      ],
      hold_reasons: [],
      queued: 0,
    };
    const card = pauseHoldCards(q, { ...OPENCODE, liveExecution: true })[0]!;
    expect(card.title).toBe(
      `Остановлена: бесплатный лимит OpenCode Zen до ${RESET_AT_FMT}; без «кранча» продолжение не отправляется`,
    );
    expect(card.title).not.toContain("deepseek");
    expect(card.title).not.toContain("сброс");
  });

  it("pause_hold_cards_cover_every_reason_with_the_exact_action", () => {
    // Table over every PauseReason
    const pauseCases: {
      reason: PauseReason;
      liveExecution?: boolean;
      expectedTitle: string;
      expectedTone: Card["tone"];
      expectedActionIds: CardAction["id"][];
    }[] = [
      {
        reason: { reason: "user_stop" },
        liveExecution: true,
        expectedTitle: "Очередь остановлена: вы остановили работу",
        expectedTone: "warning",
        expectedActionIds: ["continue_queue"],
      },
      {
        reason: { reason: "user_stop" },
        liveExecution: false,
        expectedTitle: "Очередь остановлена: вы остановили работу",
        expectedTone: "warning",
        expectedActionIds: ["run"],
      },
      {
        reason: { reason: "fatal_error" },
        expectedTitle: "Очередь остановлена из-за ошибки агента",
        expectedTone: "danger",
        expectedActionIds: ["run"],
      },
      {
        reason: { reason: "fatal_error" },
        liveExecution: true,
        expectedTitle: "Очередь остановлена из-за ошибки агента",
        expectedTone: "danger",
        expectedActionIds: ["continue_queue"],
      },
      {
        reason: { reason: "process_exited" },
        liveExecution: false,
        expectedTitle: "Процесс агента завершился",
        expectedTone: "warning",
        expectedActionIds: ["run"],
      },
      {
        reason: { reason: "process_exited" },
        liveExecution: true,
        expectedTitle: "Процесс агента завершился",
        expectedTone: "warning",
        expectedActionIds: ["continue_queue"],
      },
      {
        reason: {
          reason: "limit_reached",
          provider: "claude",
          resets_at: RESET_AT_ISO,
          window: "5h",
        },
        expectedTitle: `Остановлена: достигнут лимит Claude (окно 5 часов), сброс через 21\u00a0ч (${RESET_AT_FMT}); без «кранча» продолжение не отправляется`,
        expectedTone: "warning",
        expectedActionIds: ["run", "auto_resume"],
      },
      {
        reason: {
          reason: "unconfirmed_delivery",
          input_id: "00000000-0000-4000-8000-000000000001",
        },
        expectedTitle: "Приём сообщения не подтверждён",
        expectedTone: "warning",
        expectedActionIds: ["run"],
      },
      {
        reason: { reason: "owner_lost" },
        expectedTitle: "Связь с исполнением потеряна",
        expectedTone: "danger",
        expectedActionIds: ["run"],
      },
      {
        reason: { reason: "restore_pending" },
        expectedTitle: "Восстановление сессии",
        expectedTone: "warning",
        expectedActionIds: [],
      },
    ];

    for (const tc of pauseCases) {
      const q: QueueView = {
        pause_reasons: [tc.reason],
        hold_reasons: [],
        queued: 1,
      };
      const cards = pauseHoldCards(q, {
        provider: "claude",
        crunch: false,
        resumeText: null,
        liveExecution: tc.liveExecution ?? false,
        now: NOW,
      });
      expect(cards.length, `Expected card for pause ${tc.reason.reason}`).toBe(
        1,
      );
      expect(cards[0]!.title).toBe(tc.expectedTitle);
      expect(cards[0]!.tone).toBe(tc.expectedTone);
      expect(cards[0]!.actions.map((a) => a.id)).toEqual(tc.expectedActionIds);
    }

    // Table over every HoldView
    const holdCases: {
      hold: HoldView;
      queued?: number;
      expectedOmitted?: boolean;
      expectedTitle?: string;
      expectedTone?: Card["tone"];
      expectedActionIds?: CardAction["id"][];
      expectedBody?: string[];
    }[] = [
      {
        hold: { reason: "run_in_progress" },
        expectedOmitted: true,
      },
      {
        hold: { reason: "awaiting_user_request" },
        expectedOmitted: true,
      },
      {
        hold: { reason: "no_live_execution" },
        queued: 1,
        expectedTitle: "Сессия не запущена",
        expectedTone: "default",
        expectedActionIds: ["run"],
      },
      {
        hold: { reason: "no_live_execution" },
        queued: 0,
        expectedTitle: "Сессия не запущена",
        expectedTone: "default",
        expectedActionIds: ["run"],
      },
      {
        hold: { reason: "execution_starting" },
        expectedTitle: "Сессия запускается",
        expectedTone: "default",
        expectedActionIds: [],
      },
      {
        hold: { reason: "context_maintenance" },
        expectedTitle: "Сжатие контекста",
        expectedTone: "default",
        expectedActionIds: [],
      },
      {
        hold: { reason: "storage_low" },
        expectedTitle: "Недостаточно места на диске",
        expectedTone: "danger",
        expectedActionIds: [],
      },
      {
        hold: {
          reason: "workdir_busy",
          conflict_conversation_id: "00000000-0000-4000-8000-000000000002",
        },
        expectedTitle: "Рабочая директория занята другой сессией",
        expectedTone: "warning",
        expectedActionIds: [],
      },
      {
        hold: {
          reason: "attachments_pending",
          input_id: "00000000-0000-4000-8000-000000000003",
        },
        expectedTitle: "Ждём передачи файлов на машину",
        expectedTone: "default",
        expectedActionIds: [],
        expectedBody: [],
      },
      {
        hold: {
          reason: "attachments_pending",
          input_id: "00000000-0000-4000-8000-000000000003",
          machine_reason: "hub_unreachable",
        },
        expectedTitle: "Ждём передачи файлов на машину",
        expectedTone: "default",
        expectedActionIds: [],
        expectedBody: [
          "Хаб недоступен, передача продолжится после восстановления связи",
        ],
      },
      {
        hold: {
          reason: "attachments_pending",
          input_id: "00000000-0000-4000-8000-000000000003",
          machine_reason: "transfer_retrying",
        },
        expectedTitle: "Ждём передачи файлов на машину",
        expectedTone: "default",
        expectedActionIds: [],
        expectedBody: ["Передача повторяется"],
      },
      {
        hold: {
          reason: "quota_exhausted",
          provider: "claude",
          wake_at: WAKE_AT_ISO,
          window: "5h",
        },
        expectedTitle: `Пауза до ${WAKE_AT_FMT}, затем продолжу автоматически`,
        expectedTone: "warning",
        expectedActionIds: ["cancel_resume"],
        expectedBody: [
          "Лимит: Claude (окно 5 часов).",
          "Вкладку можно закрыть: продолжение отправит хаб.",
        ],
      },
      {
        hold: {
          reason: "weekly_reserve",
          provider: "claude",
          resets_at: RESET_AT_ISO,
        },
        expectedTitle:
          "Пауза: недельный резерв Claude — порог расхода 95% · резерв владельца",
        expectedTone: "warning",
        expectedActionIds: ["spend_reserve", "edit_resume_text"],
      },
      {
        hold: { reason: "machine_not_reconciled" },
        expectedTitle: "Машина сверяет состояние после перезапуска",
        expectedTone: "warning",
        expectedActionIds: [],
      },
      {
        hold: {
          reason: "capability_missing",
          input_id: "00000000-0000-4000-8000-000000000004",
        },
        expectedTitle:
          "Машине нужна версия воркера с поддержкой пилота: сообщение ждёт",
        expectedTone: "warning",
        expectedActionIds: [],
      },
    ];

    for (const tc of holdCases) {
      const q: QueueView = {
        pause_reasons: [],
        hold_reasons: [tc.hold],
        queued: tc.queued ?? 0,
      };
      const cards = pauseHoldCards(q, {
        provider: "claude",
        crunch: false,
        resumeText: null,
        liveExecution: false,
        reserveRemainingPct: 5,
        now: NOW,
      });
      if (tc.expectedOmitted) {
        expect(
          cards.length,
          `Expected hold ${tc.hold.reason} to be omitted`,
        ).toBe(0);
      } else {
        expect(cards.length, `Expected card for hold ${tc.hold.reason}`).toBe(
          1,
        );
        expect(cards[0]!.title).toBe(tc.expectedTitle);
        expect(cards[0]!.tone).toBe(tc.expectedTone);
        expect(cards[0]!.actions.map((a) => a.id)).toEqual(
          tc.expectedActionIds,
        );
        if (tc.expectedBody) {
          expect(cards[0]!.body).toEqual(tc.expectedBody);
        }
      }
    }
  });

  it("weekly_reserve_card_shows_reset_time_and_override_only_in_that_state", () => {
    const weeklyQueue: QueueView = {
      pause_reasons: [],
      hold_reasons: [
        {
          reason: "weekly_reserve",
          provider: "claude",
          resets_at: RESET_AT_ISO,
        },
      ],
      queued: 0,
    };
    const cards = pauseHoldCards(weeklyQueue, {
      provider: "claude",
      crunch: true,
      resumePending: true,
      resumeText: null,
      liveExecution: false,
      reserveRemainingPct: 5,
      now: NOW,
    });
    expect(cards.length).toBe(1);
    expect(cards[0]!.title).toBe(
      "Пауза: недельный резерв Claude — порог расхода 95% · резерв владельца",
    );
    expect(cards[0]!.body.some((b) => b.includes(RESET_AT_FMT))).toBe(true);
    expect(cards[0]!.actions.some((a) => a.id === "spend_reserve")).toBe(true);

    const otherQueue: QueueView = {
      pause_reasons: [{ reason: "user_stop" }],
      hold_reasons: [],
      queued: 1,
    };
    const otherCards = pauseHoldCards(otherQueue, {
      provider: "claude",
      crunch: true,
      resumePending: true,
      resumeText: null,
      liveExecution: true,
      now: NOW,
    });
    expect(
      otherCards.some((c) => c.actions.some((a) => a.id === "spend_reserve")),
    ).toBe(false);
  });

  it("weekly_reserve_title_uses_current_settings_not_a_hardcoded_threshold", () => {
    const q: QueueView = {
      pause_reasons: [],
      hold_reasons: [
        { reason: "weekly_reserve", provider: "claude", resets_at: RESET_AT_ISO },
      ],
      queued: 0,
    };
    const [ten] = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      reserveRemainingPct: 10,
      now: NOW,
    });
    expect(ten!.title).toBe(
      "Пауза: недельный резерв Claude — порог расхода 90% · резерв владельца",
    );
    const [unknown] = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(unknown!.title).toBe("Пауза: недельный резерв Claude · резерв владельца");
  });

  it("quota_cards_name_the_account_and_threshold_not_the_remaining_usage", () => {
    const q: QueueView = {
      pause_reasons: [
        { reason: "limit_reached", provider: "claude", account: "work", window: "weekly" },
      ],
      hold_reasons: [
        { reason: "weekly_reserve", provider: "claude", account: "work", resets_at: RESET_AT_ISO },
        {
          reason: "quota_exhausted",
          provider: "claude",
          account: "work",
          window: "weekly",
          wake_at: WAKE_AT_ISO,
        },
      ],
      queued: 1,
    };
    const cards = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      reserveRemainingPct: 7,
      now: NOW,
    });
    const limit = cards.find((card) => card.key === "pause:limit_reached")!;
    expect(limit.title).toContain("Claude · work");
    expect(limit.title).toContain("неделя");
    const reserve = cards.find((card) => card.key === "hold:weekly_reserve")!;
    expect(reserve.title).toBe(
      "Пауза: недельный резерв Claude · work — порог расхода 93% · резерв владельца",
    );
    expect(reserve.title).not.toContain("3,5");
    expect(reserve.title).not.toContain("95%");
    const exhausted = cards.find((card) => card.key === "hold:quota_exhausted")!;
    expect(exhausted.body[0]).toBe("Лимит: Claude · work (неделя).");
  });

  it("reserve_confirmation_shows_server_account_model_remainder_reset_and_threshold", () => {
    const details = {
      subscription: "codex",
      subscription_label: "ChatGPT",
      account: "work",
      effective_model: "gpt-6.1-sol",
      pending: true,
      reserve_remaining_pct: 10,
      reserve_used_pct: 90,
      weekly_remaining_pct: 4.5,
      weekly_used_permille: 955,
      weekly_resets_at: RESET_AT_ISO,
      weekly_observed_at: "2026-10-29T11:00:00.000Z",
    };
    const info = reserveConfirmation(details, NOW);
    expect(info.subscription).toBe("ChatGPT · work");
    expect(info.model).toBe("gpt-6.1-sol (ожидающая смена)");
    expect(info.remaining).toBe("Остаток недели: 4,5%");
    expect(info.reset).toContain(RESET_AT_FMT);
    expect(info.reset).toContain("через");
    expect(info.threshold).toBe("Порог резерва: расход 90%, оставить 10% недели");
    expect(info.note).toContain("не меняет оплату");
    const empty = reserveConfirmation(
      {
        ...details,
        pending: false,
        weekly_remaining_pct: null,
        weekly_used_permille: null,
        weekly_resets_at: null,
        weekly_observed_at: null,
      },
      NOW,
    );
    expect(empty.model).toBe("gpt-6.1-sol");
    expect(empty.remaining).toBe("Остаток недели: данных пока нет");
    expect(empty.reset).toBe("Сброс недели: время пока неизвестно");
  });

  it("weekly_card_promises_automatic_continuation_only_for_resume_pending_crunch_sessions", () => {
    const weeklyQueue: QueueView = {
      pause_reasons: [],
      hold_reasons: [
        {
          reason: "weekly_reserve",
          provider: "claude",
          resets_at: RESET_AT_ISO,
        },
      ],
      queued: 0,
    };

    // Crunch enabled AND resume pending
    const autoCards = pauseHoldCards(weeklyQueue, {
      provider: "claude",
      crunch: true,
      resumePending: true,
      resumeText: "Продолжай",
      liveExecution: false,
      now: NOW,
    });
    expect(
      autoCards[0]!.body.some((b) => b.includes("Автоматическое продолжение")),
    ).toBe(true);
    expect(
      autoCards[0]!.body.some((b) => b.includes("Пауза снимется после сброса")),
    ).toBe(false);

    // Crunch disabled
    const noCrunchCards = pauseHoldCards(weeklyQueue, {
      provider: "claude",
      crunch: false,
      resumePending: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(
      noCrunchCards[0]!.body.some((b) =>
        b.includes("Пауза снимется после сброса недельного лимита"),
      ),
    ).toBe(true);
    expect(
      noCrunchCards[0]!.body.some((b) =>
        b.includes("Автоматическое продолжение"),
      ),
    ).toBe(false);

    // Crunch enabled but NOT resume_pending
    const notPendingCards = pauseHoldCards(weeklyQueue, {
      provider: "claude",
      crunch: true,
      resumePending: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(
      notPendingCards[0]!.body.some((b) =>
        b.includes("Пауза снимется после сброса недельного лимита"),
      ),
    ).toBe(true);
    expect(
      notPendingCards[0]!.body.some((b) =>
        b.includes("Автоматическое продолжение"),
      ),
    ).toBe(false);
  });

  it("five_hour_card_says_the_tab_may_be_closed", () => {
    const q: QueueView = {
      pause_reasons: [],
      hold_reasons: [
        {
          reason: "quota_exhausted",
          provider: "claude",
          wake_at: WAKE_AT_ISO,
          window: "5h",
        },
      ],
      queued: 0,
    };
    const cards = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(cards.length).toBe(1);
    expect(cards[0]!.title).toBe(
      `Пауза до ${WAKE_AT_FMT}, затем продолжу автоматически`,
    );
    expect(cards[0]!.body).toContain(
      "Вкладку можно закрыть: продолжение отправит хаб.",
    );
  });

  it("limit_pause_without_crunch_states_the_reason_and_reset_without_auto_continue", () => {
    const q: QueueView = {
      pause_reasons: [
        {
          reason: "limit_reached",
          provider: "claude",
          resets_at: RESET_AT_ISO,
          window: "5h",
        },
      ],
      hold_reasons: [],
      queued: 1,
    };
    const cards = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(cards.length).toBe(1);
    expect(cards[0]!.title).toBe(
      `Остановлена: достигнут лимит Claude (окно 5 часов), сброс через 21\u00a0ч (${RESET_AT_FMT}); без «кранча» продолжение не отправляется`,
    );
    expect(
      cards[0]!.body.some((b) => b.includes("Автоматическое продолжение")),
    ).toBe(false);
  });

  it("pause_with_no_live_execution_offers_resume_and_continue_not_continue_alone", () => {
    const q: QueueView = {
      pause_reasons: [{ reason: "user_stop" }],
      hold_reasons: [{ reason: "no_live_execution" }],
      queued: 1,
    };
    const cards = pauseHoldCards(q, {
      provider: "claude",
      crunch: false,
      resumeText: null,
      liveExecution: false,
      now: NOW,
    });
    expect(cards.length).toBeGreaterThan(0);
    // Карточка остановки без живого исполнения предлагает единое действие
    const stopCard = cards.find((c) => c.key === "pause:user_stop");
    expect(stopCard).toBeDefined();
    expect(stopCard!.actions.map((a) => a.id)).toEqual(["run"]);
    expect(stopCard!.actions.some((a) => a.id === "continue_queue")).toBe(
      false,
    );

    // With live execution, user_stop offers continue_queue
    const liveCards = pauseHoldCards(
      {
        pause_reasons: [{ reason: "user_stop" }],
        hold_reasons: [],
        queued: 1,
      },
      {
        provider: "claude",
        crunch: false,
        resumeText: null,
        liveExecution: true,
        now: NOW,
      },
    );
    const liveStopCard = liveCards.find((c) => c.key === "pause:user_stop");
    expect(liveStopCard).toBeDefined();
    expect(liveStopCard!.actions.map((a) => a.id)).toEqual(["continue_queue"]);
  });

  const base = {
    provider: "claude",
    crunch: false,
    resumeText: null,
    liveExecution: false,
    now: NOW,
  };
  const failedStart: QueueView = {
    pause_reasons: [{ reason: "fatal_error" }],
    hold_reasons: [{ reason: "no_live_execution" }],
    queued: 0,
  };

  it("the_single_action_is_labelled_by_whether_a_turn_was_recorded", () => {
    expect(runLabel(false)).toBe("Запустить");
    expect(runLabel(true)).toBe("Возобновить");
    const fresh = pauseHoldCards(
      { pause_reasons: [], hold_reasons: [{ reason: "no_live_execution" }], queued: 0 },
      { ...base, turnRecorded: false },
    );
    expect(fresh[0]!.actions).toEqual([{ id: "run", label: "Запустить" }]);
    const used = pauseHoldCards(
      { pause_reasons: [], hold_reasons: [{ reason: "no_live_execution" }], queued: 2 },
      { ...base, turnRecorded: true },
    );
    expect(used[0]!.actions).toEqual([{ id: "run", label: "Возобновить" }]);
  });

  it("a_failed_start_is_not_a_dead_end_and_names_the_reason", () => {
    const cards = pauseHoldCards(failedStart, {
      ...base,
      turnRecorded: false,
      failureReason: "start_rejected",
    });
    expect(cards.map((card) => card.key)).toEqual(["pause:fatal_error"]);
    expect(cards[0]!.actions).toEqual([{ id: "run", label: "Запустить" }]);
    expect(cards[0]!.body).toEqual(["Причина: запуск отклонён машиной"]);
  });

  it("an_unknown_failure_reason_adds_no_line", () => {
    const cards = pauseHoldCards(failedStart, { ...base, failureReason: null });
    expect(cards[0]!.body).toEqual([]);
  });

  it("every_pause_but_restore_offers_a_way_forward", () => {
    const reasons: QueueView["pause_reasons"] = [
      { reason: "user_stop" },
      { reason: "fatal_error" },
      { reason: "process_exited" },
      { reason: "owner_lost" },
      { reason: "unconfirmed_delivery", input_id: "00000000-0000-4000-8000-000000000001" },
      { reason: "limit_reached", provider: "claude", resets_at: RESET_AT_ISO, window: "five_hour" },
    ];
    for (const liveExecution of [false, true]) {
      for (const reason of reasons) {
        const cards = pauseHoldCards(
          { pause_reasons: [reason], hold_reasons: [], queued: 1 },
          { ...base, liveExecution },
        );
        expect(cards[0]!.actions.length, `${reason.reason} live=${liveExecution}`).toBeGreaterThan(0);
      }
    }
  });

  it("an_execution_still_in_owner_lost_offers_only_the_owners_decision", () => {
    const cards = pauseHoldCards(
      { pause_reasons: [{ reason: "owner_lost" }], hold_reasons: [], queued: 0 },
      { ...base, executionOwnerLost: true },
    );
    expect(cards[0]!.actions).toEqual([
      { id: "resolve_owner_lost", label: "Завершить исполнение" },
    ]);
    expect(cards[0]!.body).toEqual([
      "Если процессы исполнения завершились, сессия закроется сама. Если что-то ещё работает, машина ждёт вашего решения.",
    ]);
  });

  it("an_emergency_exit_names_what_may_be_incomplete", () => {
    const fatal: QueueView = {
      pause_reasons: [{ reason: "fatal_error" }],
      hold_reasons: [],
      queued: 0,
    };
    const died = pauseHoldCards(fatal, { ...base, failureReason: "supervisor_died" });
    expect(died[0]!.body).toEqual([
      "Причина: процесс сопровождения завершился",
      "Последний вывод мог не сохраниться. При возобновлении контекст берётся из истории агента.",
    ]);
    const resolved = pauseHoldCards(fatal, { ...base, failureReason: "admin_resolved" });
    expect(resolved[0]!.body[1]).toContain("могла продолжить работу");
    expect(resolved[0]!.actions[0]!.id).toBe("run");
  });

  it("retry_as_new_names_the_input_it_repeats", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const cards = pauseHoldCards(
      { pause_reasons: [{ reason: "unconfirmed_delivery", input_id: inputId }], hold_reasons: [], queued: 0 },
      { ...base, liveExecution: true, inputs: [inputView(inputId, "Текст для повтора")] },
    );
    expect(cards[0]!.entries![0]!.action).toMatchObject({
      id: "retry_as_new",
      inputId,
    });
    expect(cards[0]!.actions.map((action) => action.id)).toEqual([
      "continue_queue",
    ]);
  });

  it("retry_is_offered_only_for_the_matching_identified_acceptance_unconfirmed_input", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const eligible = unconfirmedCards([inputView(inputId, "Текст для повтора")], [inputId]);
    expect(eligible[0]!.entries![0]!.action).toMatchObject({ id: "retry_as_new", inputId });

    // Ввод с тем же текстом, но другим идентификатором, отсутствующий ввод и
    // ввод без идентификатора не дают права повторять чужое или неопознанное.
    for (const [label, inputs] of [
      ["чужой", [inputView("00000000-0000-4000-8000-000000000099", "Текст для повтора")]],
      ["без идентификатора", [{ ...inputView(inputId, "Текст для повтора"), id: null }]],
      ["отсутствует", []],
    ] as const) {
      const cards = unconfirmedCards([...inputs], [inputId]);
      expect(cards[0]!.entries![0]!.action, label).toBeUndefined();
    }

    for (const state of [
      "dispatched",
      "on_machine",
      "transmitting",
      "queued",
      "accepted",
      "cancelled",
      "rejected",
      "unknown",
      "saving",
    ] as const) {
      const cards = unconfirmedCards(
        [{ ...inputView(inputId, "Текст для повтора"), state }],
        [inputId],
      );
      expect(cards[0]!.entries![0]!.action, state).toBeUndefined();
    }
  });

  it("unavailable_retry_keeps_the_warning_origin_excerpt_and_fallback", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const dispatched = unconfirmedCards(
      [{
        ...inputView(inputId, "Уже на машине", { kind: "event", chain_depth: 0 }),
        state: "dispatched",
      }],
      [inputId],
    );
    expect(dispatched[0]!.title).toBe("Приём сообщения не подтверждён");
    expect(dispatched[0]!.entries![0]!.from).toBe("Сообщение хаба");
    expect(dispatched[0]!.entries![0]!.excerpt).toBe("Уже на машине");
    expect(dispatched[0]!.entries![0]!.unavailable).toBe(false);
    expect(dispatched[0]!.entries![0]!.action).toBeUndefined();

    const blankUnknown = {
      ...inputView(inputId, "  "),
      state: "unknown" as const,
    };
    for (const inputs of [[], [blankUnknown]]) {
      const cards = unconfirmedCards(inputs, [inputId]);
      expect(cards[0]!.entries![0]!.excerpt).toBe(UNCONFIRMED_TEXT_FALLBACK);
      expect(cards[0]!.entries![0]!.unavailable).toBe(true);
      expect(cards[0]!.entries![0]!.action).toBeUndefined();
    }
  });

  it("mixed_unconfirmed_entries_offer_retry_only_where_the_authoritative_input_matches", () => {
    const ids = [
      "00000000-0000-4000-8000-000000000001",
      "00000000-0000-4000-8000-000000000002",
      "00000000-0000-4000-8000-000000000003",
      "00000000-0000-4000-8000-000000000004",
      "00000000-0000-4000-8000-000000000005",
    ];
    const cards = unconfirmedCards(
      [
        inputView(ids[0]!, "Подтверждённый сбой"),
        { ...inputView(ids[1]!, "Уже отправлено"), state: "dispatched" as const },
        { ...inputView(ids[2]!, "Неизвестное состояние"), state: "unknown" as const },
        // ids[3] отсутствует в карте вводов
        inputView(ids[4]!, "Ещё один подтверждённый сбой"),
      ],
      ids,
    );
    expect(cards[0]!.title).toBe("Приём 5 сообщений не подтверждён");
    expect(cards[0]!.entries!.map((entry) => entry.excerpt)).toEqual([
      "Подтверждённый сбой",
      "Уже отправлено",
      "Неизвестное состояние",
      UNCONFIRMED_TEXT_FALLBACK,
      "Ещё один подтверждённый сбой",
    ]);
    expect(cards[0]!.entries!.map((entry) => entry.action?.inputId ?? null)).toEqual([
      ids[0],
      null,
      null,
      null,
      ids[4],
    ]);
  });

  it("a_steered_message_in_transmitting_alone_has_no_pause_card", () => {
    // Медленное доказательство вливания — передача, а не пауза: карточку
    // создаёт только причина паузы хаба.
    const input = { ...inputView("00000000-0000-4000-8000-000000000001", "Влито"), state: "transmitting" as const };
    const cards = pauseHoldCards(
      { pause_reasons: [], hold_reasons: [], queued: 0 },
      { ...OPENCODE, liveExecution: true, inputs: [input] },
    );
    expect(cards).toEqual([]);
  });

  it("one_unconfirmed_delivery_shows_the_input_text", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const cards = unconfirmedCards(
      [inputView(inputId, "  Первое\n сообщение  ")],
      [inputId],
    );
    expect(cards).toHaveLength(1);
    expect(cards[0]!.title).toBe("Приём сообщения не подтверждён");
    expect(cards[0]!.entries).toHaveLength(1);
    expect(cards[0]!.entries![0]!.excerpt).toBe("Первое сообщение");
    expect(cards[0]!.entries![0]!.unavailable).toBe(false);
    expect(cards[0]!.entries![0]!.from).toBeNull();
  });

  it("several_unconfirmed_deliveries_collapse_into_one_card_with_a_count", () => {
    const ids = [
      "00000000-0000-4000-8000-000000000001",
      "00000000-0000-4000-8000-000000000002",
      "00000000-0000-4000-8000-000000000003",
    ];
    const cards = unconfirmedCards(
      ids.map((id, index) => inputView(id, `Сообщение ${index + 1}`)),
      ids,
    );
    expect(cards).toHaveLength(1);
    expect(cards[0]!.title).toBe("Приём 3 сообщений не подтверждён");
    expect(cards[0]!.entries).toHaveLength(3);
    expect(cards[0]!.entries!.map((entry) => entry.excerpt)).toEqual([
      "Сообщение 1",
      "Сообщение 2",
      "Сообщение 3",
    ]);
    expect(cards[0]!.entries!.map((entry) => entry.action?.inputId ?? null)).toEqual(ids);
  });

  it("missing_input_text_falls_back_instead_of_an_empty_body", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    for (const inputs of [[], [inputView(inputId, "   ")]]) {
      const cards = unconfirmedCards(inputs, [inputId]);
      expect(cards[0]!.entries![0]!.excerpt).toBe(
        UNCONFIRMED_TEXT_FALLBACK,
      );
      expect(cards[0]!.entries![0]!.unavailable).toBe(true);
    }
  });

  it("unconfirmed_message_from_the_hub_names_its_sender", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const cards = unconfirmedCards(
      [
        inputView(inputId, "Итог другой сессии", {
          kind: "event",
          chain_depth: 0,
        }),
      ],
      [inputId],
    );
    expect(cards[0]!.entries![0]!.from).toBe("Сообщение хаба");
  });

  it("long_input_text_is_cut_with_an_ellipsis", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const cards = unconfirmedCards(
      [inputView(inputId, "слово ".repeat(60))],
      [inputId],
    );
    const excerpt = cards[0]!.entries![0]!.excerpt;
    expect(excerpt.length).toBeLessThanOrEqual(161);
    expect(excerpt.endsWith("…")).toBe(true);
    expect(inputExcerpt("   ")).toBeNull();
  });

  it("other_pauses_stay_separate_cards", () => {
    const inputId = "00000000-0000-4000-8000-000000000001";
    const cards = pauseHoldCards(
      {
        pause_reasons: [
          { reason: "user_stop" },
          { reason: "unconfirmed_delivery", input_id: inputId },
        ],
        hold_reasons: [],
        queued: 1,
      },
      { ...base, liveExecution: true, inputs: [inputView(inputId, "текст")] },
    );
    expect(cards.map((card) => card.key)).toEqual([
      "pause:user_stop",
      "pause:unconfirmed_delivery",
    ]);
    expect(cards[0]!.entries).toBeUndefined();
  });

  it("a_limit_pause_offers_the_one_shot_continuation_at_reset", () => {
    const cards = pauseHoldCards(
      {
        pause_reasons: [
          {
            reason: "limit_reached",
            provider: "claude",
            resets_at: RESET_AT_ISO,
            window: "five_hour",
          },
        ],
        hold_reasons: [],
        queued: 1,
      },
      { ...base, crunch: false, liveExecution: true },
    );
    expect(cards[0]!.actions).toEqual([
      { id: "continue_queue", label: "Продолжить очередь" },
      { id: "auto_resume", label: "Продолжить при сбросе" },
    ]);
  });

  it("a_one_shot_quota_hold_can_be_refused_but_a_crunch_hold_cannot", () => {
    const queue: QueueView = {
      pause_reasons: [],
      hold_reasons: [
        {
          reason: "quota_exhausted",
          provider: "claude",
          wake_at: WAKE_AT_ISO,
          window: "five_hour",
        },
      ],
      queued: 0,
    };
    const oneShot = pauseHoldCards(queue, {
      ...base,
      crunch: false,
      liveExecution: false,
    });
    expect(oneShot[0]!.actions).toEqual([
      { id: "cancel_resume", label: "Не продолжать" },
    ]);
    const crunch = pauseHoldCards(queue, {
      ...base,
      crunch: true,
      liveExecution: false,
    });
    expect(crunch[0]!.actions).toEqual([]);
  });
});

describe("переключение в «только чтение» без песочницы Codex", () => {
  it("называет причину, показывает сообщение и предлагает отменить его", () => {
    const held = inputView("inp-held", "прочитай только это");
    const [card] = pauseHoldCards(
      {
        pause_reasons: [],
        hold_reasons: [{ reason: "codex_sandbox_unavailable", input_id: "inp-held" }],
        queued: 1,
      },
      { provider: "codex", crunch: false, resumeText: null, liveExecution: true, now: NOW, inputs: [held] },
    );
    expect(card!.title).toBe("Сообщение ждёт: песочница Codex недоступна");
    expect(card!.body).toEqual([
      "«прочитай только это»",
      "Вы переключили сессию в режим «только чтение», а песочница Codex на этой машине не работает. Выберите другой режим в настройках сессии или дождитесь, пока песочница заработает.",
    ]);
    expect(card!.actions).toEqual([
      { id: "cancel_input", label: "Отменить сообщение", inputId: "inp-held" },
    ]);
  });
});

describe("ручная пауза Pi", () => {
  const ctx = { ...OPENCODE, liveExecution: true };
  const actions = (cards: Card[]) => cards.flatMap((card) => card.actions.map((action) => action.id));

  it.each([false, true])("505: разговорная метка блокирует все повторы (обратный порядок: %s)", (reverse) => {
    const queue = {
      queued: 1,
      pause_reasons: reverse ? [timedGo, legacyPi] : [legacyPi, timedGo],
      hold_reasons: [],
      manual_pi_pauses: [{ ...conversationMarker, index: reverse ? 1 : 0 }],
    };
    const cards = pauseHoldCards(queue, ctx);
    expect(actions(cards)).toContain("continue_queue");
    expect(actions(cards)).not.toContain("auto_resume");
  });

  it("505: платный Go с меткой не называется бесплатным", () => {
    const queue = {
      queued: 1, pause_reasons: [paidGo], hold_reasons: [], manual_pi_pauses: [reasonMarker],
    };
    const [card] = pauseHoldCards(queue, ctx);
    expect(card!.title).not.toMatch(/бесплатн/i);
  });

  it("505: одиночная причина Go с меткой предлагает только ручное продолжение", () => {
    const queue = {
      queued: 1, pause_reasons: [paidGo], hold_reasons: [], manual_pi_pauses: [reasonMarker],
    };
    expect(actions(pauseHoldCards(queue, ctx))).toEqual(["continue_queue"]);
  });

  it.each([false, true])("505: локальная метка оставляет один повтор у подходящей причины (обратный порядок: %s)", (reverse) => {
    const queue = {
      queued: 1,
      pause_reasons: reverse ? [timedGo, timedGo, paidGo] : [paidGo, timedGo, timedGo],
      hold_reasons: [],
      manual_pi_pauses: [{ ...reasonMarker, index: reverse ? 2 : 0 }],
    };
    const armed = pauseHoldCards(queue, ctx).filter((card) =>
      card.actions.some((action) => action.id === "auto_resume"));
    const eligibleQueue = { ...queue, pause_reasons: [timedGo], manual_pi_pauses: [] };
    expect(armed.map((card) => card.title)).toEqual([pauseHoldCards(eligibleQueue, ctx)[0]!.title]);
  });

  it("505: одинаковые причины и удержания имеют отдельные ключи", () => {
    const queue = {
      queued: 1,
      pause_reasons: [paidGo, timedGo, timedGo],
      hold_reasons: [quotaHold, quotaHold],
      manual_pi_pauses: [reasonMarker],
    };
    const cards = pauseHoldCards(queue, ctx);
    expect(cards).toHaveLength(5);
    expect(new Set(cards.map((card) => card.key)).size).toBe(5);
    expect(actions(cards)).toContain("cancel_resume");
    const reversed = pauseHoldCards({
      ...queue, pause_reasons: [timedGo, timedGo, paidGo],
      manual_pi_pauses: [{ ...reasonMarker, index: 2 }],
    }, ctx);
    expect(reversed.map((card) => card.key).sort()).toEqual(cards.map((card) => card.key).sort());
  });

  it("пропускает старую причину без окна, если есть подходящая причина для повтора", () => {
    const older: PauseReason = { reason: "limit_reached", provider: "pi" };
    const queue = { queued: 1, pause_reasons: [older, timedGo], hold_reasons: [] };
    const [old, timed] = pauseHoldCards(queue, ctx);
    expect(actions([old!])).toEqual(["continue_queue"]);
    expect(actions([timed!])).toEqual(["continue_queue", "auto_resume"]);
  });

  it("505: удержание сохраняет отмену без обещания автоматического продолжения", () => {
    const queue = {
      queued: 1, pause_reasons: [legacyPi], hold_reasons: [quotaHold],
      manual_pi_pauses: [conversationMarker],
    };
    const [hold] = pauseHoldCards(queue, ctx).filter((card) =>
      card.actions.some((action) => action.id === "cancel_resume"));
    expect(hold).toBeDefined();
    expect([hold!.title, ...hold!.body].join(" ")).not.toMatch(/продолжу автоматически|продолжение отправит хаб/i);
  });

  it("505: недельный резерв не обещает продолжить поверх ручной паузы", () => {
    const holds: HoldView[] = [{ reason: "weekly_reserve", provider: "claude", resets_at: RESET_AT_ISO }];
    const queue = {
      queued: 1, pause_reasons: [legacyPi], hold_reasons: holds,
      manual_pi_pauses: [conversationMarker],
    };
    const cards = pauseHoldCards(queue, { ...ctx, crunch: true, resumePending: true });
    const [reserve] = cards.filter((card) => card.actions.some((action) => action.id === "spend_reserve"));
    expect(reserve).toBeDefined();
    expect([reserve!.title, ...reserve!.body].join(" ")).not.toMatch(/автоматическое продолжение/i);
  });

  const stillEligible: [string, PauseReason][] = [
    ["старый Pi", legacyPi],
    ["старый Go", paidGo],
    ["Go с подтверждённым временем", timedGo],
    ["Kimi с подтверждённым временем", {
      reason: "limit_reached", provider: "kimi", window: "five_hour", resets_at: RESET_AT_ISO,
    }],
    ["бесплатная модель", {
      reason: "limit_reached", provider: "opencode", model: "opencode/deepseek-v4.1-flash-free",
      resets_at: RESET_AT_ISO, window: "weekly",
    }],
    ["Outside без срока", { ...legacyPi, unmetered: true }],
  ];

  it.each(stillEligible)("сохраняет повтор без метки: %s", (_name, reason) => {
    const queue = { queued: 1, pause_reasons: [reason], hold_reasons: [] };
    const classified = { ...queue, manual_pi_pauses: [] };
    for (const view of [queue, classified]) {
      const cards = pauseHoldCards(view, ctx);
      expect(actions(cards)).toEqual(["continue_queue", "auto_resume"]);
      if (reason.reason === "limit_reached" && reason.model?.endsWith("-free")) {
        expect(cards[0]!.title).toMatch(/бесплатн/i);
      }
    }
  });

  it.each(["owner_lost", "restore_pending", "context_exhausted"] as const)(
    "блокирует обычное продолжение на карточке лимита при состоянии %s", (reason) => {
      const competing: PauseReason = { reason };
      const queue = {
        queued: 1,
        pause_reasons: [legacyPi, competing],
        hold_reasons: [],
        manual_pi_pauses: [conversationMarker],
      };
      const cards = pauseHoldCards(queue, { ...ctx, executionOwnerLost: reason === "owner_lost" });
      const limit = cards.find((card) => card.key === "pause:limit_reached");
      expect(limit).toBeDefined();
      expect(actions([limit!])).not.toContain("continue_queue");
      expect(actions([limit!])).not.toContain("run");
    },
  );
});
