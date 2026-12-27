import { compactionLabel, failureLabel, freeLimitText, pauseReasonLabel, providerLabel } from "#lib/format/labels.js";
import { untilText } from "#lib/format/countdown.js";
import { fmt } from "#lib/format/ru.js";
import { subscriptionName } from "#lib/limits/registry.js";
import { originLabel } from "#lib/timeline/origin.js";
import { isRetryableInput, type InputView } from "#lib/stores/inputs.js";
import type { components } from "#lib/api/generated/openapi.js";

export type PauseReason = components["schemas"]["PauseReason"];
export type HoldView = components["schemas"]["HoldView"];
export type QueueView = components["schemas"]["QueueView"] &
  Pick<components["schemas"]["SnapshotQueueView"], "manual_pi_pauses">;

export interface Card {
  key: string;
  tone: "warning" | "default" | "danger";
  title: string;
  body: string[];
  actions: CardAction[];
  /** Вводы неподтверждённой доставки: карточка показывает их списком. */
  entries?: CardEntry[];
}

export interface CardEntry {
  key: string;
  /** Подпись отправителя из ленты; у ввода владельца пусто. */
  from: string | null;
  /** Первые ~160 знаков текста одной строкой или честная заглушка. */
  excerpt: string;
  /** Текста ввода нет на клиенте: показана заглушка. */
  unavailable: boolean;
  /** Повтор доступен только по актуальному опознанному вводу в `acceptance_unconfirmed`. */
  action?: CardAction;
}

export const UNCONFIRMED_TEXT_FALLBACK = "Текст сообщения недоступен";
const EXCERPT_LIMIT = 160;

export type CardAction = {
  id:
    | "continue_queue"
    | "run"
    | "spend_reserve"
    | "edit_resume_text"
    | "retry_as_new"
    | "compact_context"
    | "resolve_owner_lost"
    | "auto_resume"
    | "cancel_resume"
    | "edit_input"
    | "cancel_input";
  label: string;
  /** Ввод, который повторяет `retry_as_new`, правит `edit_input` или отменяет `cancel_input`. */
  inputId?: string;
};

export interface PauseCardsContext {
  provider: string | null;
  crunch: boolean;
  resumePending?: boolean;
  cancelUnconfirmed?: boolean;
  resumeText: string | null;
  liveExecution: boolean;
  now: number;
  /** Записанный ход: единое действие продолжит беседу, а не начнёт новую. */
  turnRecorded?: boolean;
  /** Исполнение ещё в `owner_lost`: хаб отказал бы в запуске до сверки с машиной. */
  executionOwnerLost?: boolean;
  /** Разговор откатили, а свежая сессия историю ещё не приняла. */
  rewinding?: boolean;
  /** Причина сбоя из активности сессии. */
  failureReason?: string | null;
  /** Действующий недельный резерв владельца из настроек; без него процент не подставляется. */
  reserveRemainingPct?: number;
  /** Вводы разговора: из них карточка неподтверждённой доставки берёт текст и отправителя. */
  inputs?: Iterable<InputView>;
}

export type ReserveHoldDetails = components["schemas"]["ReserveHoldDetails"];

export interface ReserveConfirmation {
  subscription: string;
  model: string;
  remaining: string;
  reset: string;
  threshold: string;
  note: string;
}

/** Данные подтверждения резерва показываются из ответа хаба, без пересчёта порога клиентом. */
export function reserveConfirmation(
  details: ReserveHoldDetails,
  now: number,
): ReserveConfirmation {
  const subscription = `${details.subscription_label} · ${details.account}`;
  const model = details.pending
    ? `${details.effective_model} (ожидающая смена)`
    : details.effective_model;
  const remaining =
    details.weekly_remaining_pct != null
      ? `Остаток недели: ${fmt.pct(Math.round(details.weekly_remaining_pct * 10))}`
      : "Остаток недели: данных пока нет";
  let reset = "Сброс недели: время пока неизвестно";
  if (details.weekly_resets_at) {
    const at = Date.parse(details.weekly_resets_at);
    if (Number.isFinite(at)) {
      const until = untilText(at - now);
      reset = `Сброс недели: ${fmt.resetAt(at, now)}${until ? ` (${until})` : ""}`;
    }
  }
  const threshold = `Порог резерва: расход ${details.reserve_used_pct}%, оставить ${details.reserve_remaining_pct}% недели`;
  const note =
    "Подтверждение относится к показанному удержанию этой сессии и не меняет оплату, вход, модель или доступ к модели.";
  return { subscription, model, remaining, reset, threshold, note };
}

function quotaName(provider: string | null | undefined, account: string | null | undefined, fallback: string): string {
  const name = providerLabel(provider ?? fallback);
  return account ? `${name} · ${account}` : name;
}

const QUOTA_WINDOWS: Record<string, string> = {
  "5h": "окно 5 часов",
  five_hour: "окно 5 часов",
  weekly: "неделя",
  monthly: "месяц",
  weekly_fable: "неделя Fable"
};
const RESET_WINDOWS = new Set(["five_hour", "weekly", "monthly", "weekly_fable"]);
const MANUAL_CONTINUE = "Для продолжения очереди требуется ваше действие.";

function quotaCardKey(base: string, fields: unknown[], occurrences: Map<string, number>): string {
  const identity = `${base}:${JSON.stringify(fields)}`;
  const occurrence = (occurrences.get(identity) ?? 0) + 1;
  occurrences.set(identity, occurrence);
  return `${identity}:${occurrence}`;
}

const ACTION_LABELS: Record<
  Exclude<CardAction["id"], "run"> | "resume_to_compact",
  string
> = {
  resume_to_compact: "Возобновить для сжатия",
  continue_queue: "Продолжить очередь",
  spend_reserve: "Продолжить, тратя резерв",
  edit_resume_text: "Изменить текст продолжения",
  retry_as_new: "Отправить повторно как новое",
  compact_context: "Сжать контекст",
  resolve_owner_lost: "Завершить исполнение",
  auto_resume: "Продолжить при сбросе",
  cancel_resume: "Не продолжать",
  edit_input: "Изменить",
  cancel_input: "Отменить сообщение",
};

export const RESOLVE_WARNING =
  "Оставшиеся процессы исполнения получат сигнал завершения, незавершённая работа в них пропадёт. Если сопровождение на самом деле живо, сессия вернётся без потерь. Если подтвердить завершение не выйдет, исполнение всё равно закроется, а часть процессов может продолжить работу.";

/** Что осталось неизвестным после аварийного выхода: владелец видит это рядом с причиной. */
const EXIT_NOTES: Record<string, string> = {
  supervisor_died:
    "Последний вывод мог не сохраниться. При возобновлении контекст берётся из истории агента.",
  admin_resolved:
    "Часть процессов могла продолжить работу. Проверьте рабочую папку, прежде чем возобновлять.",
};

const STUCK_NOTE = "Причина отказа неизвестна. Сжатие контекста может его снять и тратит токены.";

/** Переполнение: что случилось и как выйти. Агент и провайдер любые. */
const OVERFLOW_NOTE = "Он больше, чем принимает модель или тариф провайдера.";
const OVERFLOW_STOPPED_NOTE =
  "Возобновите сессию и нажмите «Сжать контекст» (это тратит токены) или начните новую сессию. Сообщения в очереди пока подождут.";
const OVERFLOW_STARTING_NOTE =
  "Сессия запускается. Когда она запустится, здесь появится «Сжать контекст».";
const OVERFLOW_LIVE_NOTE =
  "Сожмите контекст (это тратит токены): после удачного сжатия очередь пойдёт дальше. Если не поможет, начните новую сессию.";

/**
 * Снимать ли паузы вместе с запуском. После переполнения паузы остаются: ждущие
 * сообщения ушли бы в тот же отказ раньше, чем владелец сожмёт разговор.
 */
export function continueOnRun(pauses: readonly unknown[]): boolean {
  return (
    pauses.length > 0 &&
    !pauses.some((p) => (p as { reason?: string })?.reason === "context_exhausted")
  );
}

/** Единое действие запуска: хаб сам решает, продолжить ли беседу. */
export function runLabel(turnRecorded: boolean | undefined, rewinding = false): string {
  // До засева хаб отвечает, что записанного хода нет, а разговор при этом не новый.
  if (rewinding) return "Запустить после отката";
  return turnRecorded ? "Возобновить" : "Запустить";
}

/** Начало текста ввода для списка: пробелы схлопнуты, обрезка отмечена многоточием. */
export function inputExcerpt(text: string | null | undefined): string | null {
  const flat = (text ?? "").replace(/\s+/g, " ").trim();
  if (!flat) return null;
  return flat.length > EXCERPT_LIMIT
    ? `${flat.slice(0, EXCERPT_LIMIT).trimEnd()}…`
    : flat;
}

export function pauseHoldCards(q: QueueView, ctx: PauseCardsContext): Card[] {
  const cards: Card[] = [];
  const inputsById = new Map<string, InputView>();
  for (const input of ctx.inputs ?? []) {
    if (input.id) inputsById.set(input.id, input);
  }
  let unconfirmed: Card | null = null;
  const hasNoLiveExecutionHold = q.hold_reasons.some(
    (h) => h.reason === "no_live_execution",
  );
  const effectiveLive = ctx.liveExecution && !hasNoLiveExecutionHold;
  const hasPauses = q.pause_reasons.length > 0;
  const run: CardAction = { id: "run", label: runLabel(ctx.turnRecorded, ctx.rewinding) };
  const blockedForward =
    ctx.executionOwnerLost ||
    q.pause_reasons.some(
      (reason) => reason.reason === "restore_pending" || reason.reason === "context_exhausted",
    );
  const forward: CardAction[] = blockedForward
    ? []
    : [
        effectiveLive
          ? { id: "continue_queue", label: ACTION_LABELS.continue_queue }
          : run,
      ];

  const limits = q.pause_reasons.flatMap((reason, index) =>
    reason.reason === "limit_reached" ? [{ reason, index }] : []);
  const manual = new Map(
    q.manual_pi_pauses?.filter(({ index }) => q.pause_reasons[index]?.reason === "limit_reached")
      .map(({ index, scope }) => [index, scope]),
  );
  const conversationManual = [...manual.values()].includes("conversation");
  // Для старой одиночной карточки сохраняем действие даже при неполной причине.
  const armIndex = conversationManual ? undefined : limits.find(({ reason, index }) =>
    !manual.has(index) && (limits.length === 1 ||
      (reason.provider && (reason.provider === "pi" || subscriptionName(reason.provider)) &&
        RESET_WINDOWS.has(reason.window ?? ""))))?.index;
  const quotaHoldCount = q.hold_reasons.filter((hold) => hold.reason === "quota_exhausted").length;
  const occurrences = new Map<string, number>();

  // Process pause reasons
  for (const [index, p] of q.pause_reasons.entries()) {
    switch (p.reason) {
      case "user_stop": {
        cards.push({
          key: "pause:user_stop",
          tone: "warning",
          title: "Очередь остановлена: вы остановили работу",
          body: [],
          actions: forward,
        });
        break;
      }
      case "fatal_error": {
        // Переполнение стоит рядом отдельной причиной и объясняет эту ошибку.
        if (q.pause_reasons.some((other) => other.reason === "context_exhausted"))
          break;
        cards.push({
          key: "pause:fatal_error",
          tone: "danger",
          title: "Очередь остановлена из-за ошибки агента",
          body: ctx.failureReason
            ? [
                `Причина: ${failureLabel(ctx.failureReason)}`,
                ...(EXIT_NOTES[ctx.failureReason]
                  ? [EXIT_NOTES[ctx.failureReason]!]
                  : []),
              ]
            : [],
          actions: forward,
        });
        break;
      }
      case "process_exited": {
        cards.push({
          key: "pause:process_exited",
          tone: "warning",
          title: "Процесс агента завершился",
          body: [],
          actions: forward,
        });
        break;
      }
      case "limit_reached": {
        const name = quotaName(p.provider, p.account, ctx.provider ?? "claude");
        const resetTime = p.resets_at
          ? fmt.resetAt(Date.parse(p.resets_at), ctx.now)
          : "";
        const until = p.resets_at ? untilText(Date.parse(p.resets_at) - ctx.now) : "";
        const reset = resetTime ? `, сброс ${until ? `${until} (${resetTime})` : resetTime}` : "";
        const manualReason = manual.has(index);
        const freeModel = !manualReason && p.model?.endsWith("-free") ? p.model : null;
        const window = p.window && !freeModel ? ` (${QUOTA_WINDOWS[p.window] ?? p.window})` : "";
        const limit = freeModel
          ? freeLimitText(freeModel, resetTime).replace(/^Б/, "б")
          : `достигнут лимит ${name}${window}${reset}`;
        const key = "pause:limit_reached";
        const actions = index === armIndex
          ? [...forward, { id: "auto_resume" as const, label: ACTION_LABELS.auto_resume }]
          : forward;
        cards.push({
          key: limits.length === 1 ? key : quotaCardKey(key, [
            p.provider, p.account ?? "owner", p.window, p.model, p.resets_at, p.unmetered ?? false,
          ], occurrences),
          tone: "warning",
          title: `Остановлена: ${limit}${manualReason ? "" : "; без «кранча» продолжение не отправляется"}`,
          body: manualReason ? [MANUAL_CONTINUE] : [],
          actions,
        });
        break;
      }
      case "unconfirmed_delivery": {
        if (!unconfirmed) {
          unconfirmed = {
            key: "pause:unconfirmed_delivery",
            tone: "warning",
            title: "Приём сообщения не подтверждён",
            body: [],
            entries: [],
            actions: forward,
          };
          cards.push(unconfirmed);
        }
        const input = inputsById.get(p.input_id);
        const excerpt = inputExcerpt(input?.text);
        unconfirmed.entries!.push({
          key: p.input_id,
          from: originLabel(input?.origin),
          excerpt: excerpt ?? UNCONFIRMED_TEXT_FALLBACK,
          unavailable: excerpt === null,
          ...(isRetryableInput(input) && input.id === p.input_id
            ? {
                action: {
                  id: "retry_as_new" as const,
                  label: ACTION_LABELS.retry_as_new,
                  inputId: p.input_id,
                },
              }
            : {}),
        });
        break;
      }
      case "owner_lost": {
        cards.push({
          key: "pause:owner_lost",
          tone: "danger",
          title: "Связь с исполнением потеряна",
          body: ctx.executionOwnerLost
            ? [
                "Если процессы исполнения завершились, сессия закроется сама. Если что-то ещё работает, машина ждёт вашего решения.",
              ]
            : [],
          actions: ctx.executionOwnerLost
            ? [
                {
                  id: "resolve_owner_lost",
                  label: ACTION_LABELS.resolve_owner_lost,
                },
              ]
            : forward,
        });
        break;
      }
      case "restore_pending": {
        cards.push({
          key: "pause:restore_pending",
          tone: "warning",
          title: "Восстановление сессии",
          body: [],
          actions: [],
        });
        break;
      }
      case "context_exhausted": {
        const progress = compactionLabel(p.compaction);
        const requested = p.compaction === "requested";
        // Запуск уже идёт: сжимать хаб даст только работающее исполнение.
        const starting = q.hold_reasons.some(
          (h) => h.reason === "execution_starting",
        );
        const resume: CardAction[] =
          ctx.turnRecorded === false
            ? [run]
            : [{ id: "run", label: ACTION_LABELS.resume_to_compact }];
        const live: CardAction[] = [
          { id: "compact_context", label: ACTION_LABELS.compact_context },
          { id: "continue_queue", label: ACTION_LABELS.continue_queue },
        ];
        cards.push({
          key: "pause:context_exhausted",
          tone: "danger",
          title: "Разговор не помещается в контекст",
          body: requested
            ? [progress ?? ""]
            : [
                ...(progress ? [progress] : []),
                OVERFLOW_NOTE,
                starting
                  ? OVERFLOW_STARTING_NOTE
                  : effectiveLive
                    ? OVERFLOW_LIVE_NOTE
                    : OVERFLOW_STOPPED_NOTE,
              ],
          actions:
            requested || starting || ctx.executionOwnerLost
              ? []
              : effectiveLive
                ? live
                : resume,
        });
        break;
      }
      case "repeated_failure": {
        cards.push({
          key: "pause:repeated_failure",
          tone: "danger",
          title: `Очередь остановлена: ${pauseReasonLabel("repeated_failure")}`,
          body: [
            "Сообщения ждут в очереди. Проверьте причину и продолжите: следующее сообщение владельца тоже снимает остановку.",
          ],
          actions: forward,
        });
        break;
      }
      case "session_stuck": {
        const progress = compactionLabel(p.compaction);
        const requested = p.compaction === "requested";
        const compact: CardAction[] = effectiveLive
          ? [{ id: "compact_context", label: ACTION_LABELS.compact_context }]
          : [];
        cards.push({
          key: "pause:session_stuck",
          tone: "danger",
          title: `Очередь остановлена: ${failureLabel("session_stuck")}`,
          body: requested
            ? [progress ?? ""]
            : [...(progress ? [progress] : []), STUCK_NOTE],
          actions: requested ? [] : [...compact, ...forward],
        });
        break;
      }
    }
  }

  if (unconfirmed) {
    const count = unconfirmed.entries!.length;
    if (count > 1) {
      unconfirmed.title = `Приём ${count} ${fmt.plural(count, ["сообщение", "сообщений", "сообщений"])} не подтверждён`;
    }
  }

  // Process hold reasons
  for (const h of q.hold_reasons) {
    switch (h.reason) {
      case "run_in_progress":
      case "awaiting_user_request":
        // Filtered out / handled elsewhere
        break;

      case "no_live_execution": {
        if (hasPauses) {
          // Пауза сама предлагает единое действие, а `restore_pending` ждёт процедуры восстановления.
          break;
        }
        cards.push({
          key: "hold:no_live_execution",
          tone: "default",
          title: "Сессия не запущена",
          body: [],
          actions: [run],
        });
        break;
      }

      case "execution_starting": {
        cards.push({
          key: "hold:execution_starting",
          tone: "default",
          title: ctx.rewinding ? "Сессия перезапускается после отката" : "Сессия запускается",
          body: [],
          actions: [],
        });
        break;
      }

      case "context_maintenance": {
        cards.push({
          key: "hold:context_maintenance",
          tone: "default",
          title: "Сжатие контекста",
          body: [],
          actions: [],
        });
        break;
      }

      case "storage_low": {
        cards.push({
          key: "hold:storage_low",
          tone: "danger",
          title: "Недостаточно места на диске",
          body: [],
          actions: [],
        });
        break;
      }

      case "workdir_busy": {
        cards.push({
          key: `hold:workdir_busy:${h.conflict_conversation_id}`,
          tone: "warning",
          title: "Рабочая директория занята другой сессией",
          body: [],
          actions: [],
        });
        break;
      }

      case "side_parent_busy": {
        cards.push({
          key: "hold:side_parent_busy",
          tone: "default",
          title: "Ждём основную сессию",
          body: [
            "Боковой чат начнётся, когда она закончит ход, перезапустится после отката или получит первый ответ, с которого можно начать копию.",
          ],
          actions: [],
        });
        break;
      }

      case "rewind_retiring": {
        cards.push({
          key: "hold:rewind_retiring",
          tone: "default",
          title: "Идёт откат: останавливаю прежний процесс агента",
          body: ["Затем сессия запустится заново. Сообщения пока подождут в очереди."],
          actions: [],
        });
        break;
      }

      case "rewind_preface_too_large": {
        const input = inputsById.get(h.input_id);
        const excerpt = inputExcerpt(input?.text);
        cards.push({
          key: `hold:rewind_preface_too_large:${h.input_id}`,
          tone: "warning",
          title: "Сообщение не помещается вместе с историей отката",
          body: [
            ...(excerpt ? [`«${excerpt}»`] : []),
            "Сократите или отмените его: до этого очередь дальше не пойдёт.",
          ],
          actions: (["edit_input", "cancel_input"] as const).map((id) => ({
            id,
            label: ACTION_LABELS[id],
            inputId: h.input_id,
          })),
        });
        break;
      }

      case "codex_sandbox_unavailable": {
        const excerpt = inputExcerpt(inputsById.get(h.input_id)?.text);
        cards.push({
          key: `hold:codex_sandbox_unavailable:${h.input_id}`,
          tone: "warning",
          title: "Сообщение ждёт: песочница Codex недоступна",
          body: [
            ...(excerpt ? [`«${excerpt}»`] : []),
            "Вы переключили сессию в режим «только чтение», а песочница Codex на этой машине не работает. Выберите другой режим в настройках сессии или дождитесь, пока песочница заработает.",
          ],
          actions: [
            { id: "cancel_input", label: ACTION_LABELS.cancel_input, inputId: h.input_id },
          ],
        });
        break;
      }

      case "attachments_pending": {
        const body: string[] = [];
        if (h.machine_reason === "hub_unreachable") {
          body.push(
            "Хаб недоступен, передача продолжится после восстановления связи",
          );
        } else if (h.machine_reason === "transfer_retrying") {
          body.push("Передача повторяется");
        }
        cards.push({
          key: `hold:attachments_pending:${h.input_id}`,
          tone: "default",
          title: "Ждём передачи файлов на машину",
          body,
          actions: [],
        });
        break;
      }

      case "quota_exhausted": {
        const time = fmt.whenTime(Date.parse(h.wake_at), ctx.now);
        const who = quotaName(h.provider, h.account, ctx.provider ?? "claude");
        const window = h.window ? ` (${QUOTA_WINDOWS[h.window] ?? h.window})` : "";
        const key = "hold:quota_exhausted";
        cards.push({
          key: quotaHoldCount === 1 ? key : quotaCardKey(key, [
            h.provider, h.account ?? "owner", h.window, h.wake_at,
          ], occurrences),
          tone: "warning",
          title: ctx.cancelUnconfirmed
            ? "Состояние таймера неизвестно"
            : manual.size ? `Удержание по лимиту до ${time}` : `Пауза до ${time}, затем продолжу автоматически`,
          body: [`Лимит: ${who}${window}.`, ctx.cancelUnconfirmed
            ? `Последнее известное время продолжения: ${time}.`
            : manual.size ? MANUAL_CONTINUE : "Вкладку можно закрыть: продолжение отправит хаб."],
          // У «кранча» продолжение — настройка сессии; отменить здесь можно только
          // одноразовое «Продолжить при сбросе».
          actions: ctx.crunch
            ? []
            : [{ id: "cancel_resume", label: ACTION_LABELS.cancel_resume }],
        });
        break;
      }

      case "weekly_reserve": {
        const name = quotaName(h.provider, h.account, ctx.provider ?? "claude");
        const body: string[] = [];
        if (manual.size) {
          body.push(MANUAL_CONTINUE);
        } else if (ctx.crunch && ctx.resumePending) {
          const resetStr = h.resets_at
            ? fmt.resetAt(Date.parse(h.resets_at), ctx.now)
            : "";
          const until = h.resets_at ? untilText(Date.parse(h.resets_at) - ctx.now) : "";
          body.push(`Автоматическое продолжение · ${resetStr}${until ? ` · ${until}` : ""}`);
        } else {
          body.push("Пауза снимется после сброса недельного лимита.");
        }
        body.push("Оставшийся резерв сохранён для ваших задач.");
        const threshold =
          ctx.reserveRemainingPct != null
            ? ` — порог расхода ${100 - ctx.reserveRemainingPct}%`
            : "";
        cards.push({
          key: "hold:weekly_reserve",
          tone: "warning",
          title: `Пауза: недельный резерв ${name}${threshold} · резерв владельца`,
          body,
          actions: [
            { id: "spend_reserve", label: ACTION_LABELS.spend_reserve },
            { id: "edit_resume_text", label: ACTION_LABELS.edit_resume_text },
          ],
        });
        break;
      }

      case "machine_not_reconciled": {
        cards.push({
          key: "hold:machine_not_reconciled",
          tone: "warning",
          title: "Машина сверяет состояние после перезапуска",
          body: [],
          actions: [],
        });
        break;
      }

      case "capability_missing": {
        cards.push({
          key: `hold:capability_missing:${h.input_id}`,
          tone: "warning",
          title:
            "Машине нужна версия воркера с поддержкой пилота: сообщение ждёт",
          body: [],
          actions: [],
        });
        break;
      }
    }
  }

  // Sort most severe first: danger (0) > warning (1) > default (2)
  const score: Record<Card["tone"], number> = {
    danger: 0,
    warning: 1,
    default: 2,
  };
  cards.sort((a, b) => score[a.tone] - score[b.tone]);

  return cards;
}
