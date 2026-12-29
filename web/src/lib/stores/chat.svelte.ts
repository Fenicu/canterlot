import { untrack } from "svelte";
import { SvelteMap, SvelteSet } from "svelte/reactivity";
import type { CacheHint, CostUsage } from "#lib/format/cost.js";
import type { OpJournal } from "#lib/ops/journal.js";
import { intents } from "#lib/ops/intent.js";
import type { DraftStore } from "#lib/drafts/store.js";
import type { DraftRecord } from "#lib/drafts/sync.js";
import type { ConnectionManager } from "#lib/sync/connection.js";
import type {
  AppliedEvent,
  RangeResult,
  ScopeApplier,
  ScopeStatus,
} from "#lib/sync/scope.js";
import { isSeq, type HubEvent, type ScopeName } from "#lib/sync/wire.js";
import {
  BlockModel,
  BlockSync,
  applyBlockEvent,
  pruneBlocks,
  type BlockIO,
  type BlockKind,
  type BlockPage,
} from "./blocks";
import { utf8Length } from "./blocks";
import type { ModelDirection } from "#lib/format/modelResolution.js";
import {
  assignFeedSeq,
  blankAttachment,
  freshInput,
  inputOfBody,
  marksFor,
  placeInput,
  type AttachmentRef,
  type InputOrigin,
  type InputUiState,
  type InputView,
} from "./inputs";
import {
  LOCAL_SEQ,
  TimelineModel,
  nearestPosition,
  isHistoryEntry,
  type ReadingPosition,
  cmpSeq,
  mergeCompactionModel,
  type CompactionModel,
  type TimelineEntry,
} from "./timeline";
import { rawCell } from "./cell.svelte.js";
import { RequestsModel, isDocked } from "./requests.svelte";
import { RewindsModel, type RewindFacts } from "./rewinds.svelte";
import { SecretRequestsModel } from "./secretRequests.svelte";
import {
  answerSecretRequest as postSecretAnswer,
  revokeSecretRequest as postSecretRevoke,
  type SecretRequestAnswer,
  type SecretRequestView,
} from "#lib/requests/secretRequest.js";
import { BackgroundModel, type BackgroundTask } from "./background.svelte";
import { TodosModel, type TodoList } from "./todos.svelte";
import type { components } from "#lib/api/generated/openapi.js";
import { RoutineReportsModel, type RoutineReport } from "#lib/routines/reports.js";
import { turnIsLive } from "#lib/composer/sendRules.js";
import type { SessionJobs } from "#lib/screens/sessions/sessionJobs.js";
import {
  isInlineHarness,
  safeInlineInsert,
  sameSource,
  terminalMarker,
  validateInlineView,
  type InlineProjection,
  type InlineSuggestionInsert,
  type InlineSuggestionSource,
  type InlineSuggestionView,
} from "#lib/composer/inlineSuggestion.js";
import { isMainAgent } from "#lib/timeline/present.js";
import { compactScope, trackAutoResumeQueue } from "#lib/screens/chat/controls.js";

export interface HistoryBlock {
  kind: "block";
  id: string;
  block_kind: BlockKind;
  content: string;
  content_bytes: number;
  content_truncated: boolean;
  created_seq: string;
  created_at: string;
  rev: number;
  state: string;
  parent_block_id?: string | null;
  agent?: string;
  model?: string;
  tool_name?: string | null;
  summary?: string | null;
  approved_by?: string | null;
  main_assistant_text?: boolean | null;
  /** Хаб знает о пропуске ревизий в потоке; у старого хаба поля нет. */
  revision_gap?: boolean | null;
  input_command_id?: string | null;
  incomplete_reason?: string | null;
  line_count?: number | null;
  started_at?: string | null;
  finished_at?: string | null;
  rewound_by?: string | null;
  media?: {
    media_id: string;
    mime: string;
    width?: number | null;
    height?: number | null;
    ready?: boolean;
  }[];
  files?: {
    attachment_id: string;
    name: string;
    mime: string;
    size: number;
    title: string;
    note: string;
    width?: number | null;
    height?: number | null;
  }[];
}

export interface HistoryInput {
  kind: "input";
  id: string;
  idempotency_key: string;
  state: string;
  content: {
    type: string;
    text?: string;
    attachment_id?: string;
    name?: string;
    mime?: string;
    size?: number;
    sha256?: string;
    image?: boolean;
  }[];
  attachments: AttachmentRef[];
  created_seq: string;
  feed_seq?: string | null;
  created_at: string;
  retry_of?: string | null;
  origin?: InputOrigin | null;
  rewound_by?: string | null;
  revision?: number | null;
}

export type HistoryRequest = components["schemas"]["RequestItemView"] & {
  kind: "request";
};

export interface HistoryCompaction {
  kind: "compaction";
  id: string;
  trigger: string;
  pre_tokens?: number | null;
  ok?: boolean | null;
  created_seq: string;
  created_at: string;
  finished_at?: string | null;
  rewound_by?: string | null;
}

export interface HistoryModelChange {
  kind: "model_change";
  id: string;
  previous: string;
  resolved: string;
  direction: ModelDirection;
  rewound_by?: string | null;
  created_seq: string;
  created_at: string;
}

export type HistoryBranch = components["schemas"]["BranchView"] & {
  kind: "branch";
};

export type HistoryRewind = components["schemas"]["RewindView"] & {
  kind: "rewind";
};

export type HistoryItem =
  | HistoryRewind
  | HistoryBranch
  | HistoryBlock
  | HistoryInput
  | HistoryRequest
  | HistoryCompaction
  | HistoryModelChange;

/** Виды записей истории, которые знает эта сборка; новый вид союза без строки здесь не соберётся. */
const HISTORY_KINDS: Record<HistoryItem["kind"], true> = {
  block: true,
  input: true,
  request: true,
  compaction: true,
  model_change: true,
  branch: true,
  rewind: true,
};

/**
 * Хаб бывает новее открытого приложения и присылает виды, которых нет в союзе.
 * Такая запись пропускается: она не ввод и строки в ленте не даёт.
 */
function isKnownItem(item: { kind: string }): boolean {
  return Object.hasOwn(HISTORY_KINDS, item.kind);
}

/** Расход и доля недели одного хода: строка цены под ответом приходит с историей, а не по запросу. */
export interface RunCost {
  run_id: string;
  usage: CostUsage[];
  limit?: { weekly_delta_permille: number } | null;
  cache_hint?: CacheHint | null;
}

export interface HistoryPage {
  items: HistoryItem[];
  /** Ходы, чьи блоки лежат на странице; у прежнего хаба поля нет. */
  runs?: RunCost[];
  next_before?: string | null;
  next_after?: string | null;
}

export type OwnerInputView = components["schemas"]["OwnerInputView"];
export type OwnerInputsPage = components["schemas"]["OwnerInputsPage"];
export type ImagesPage = components["schemas"]["ImagesPage"];

/** Страница ленты одного субагента: корень и потомки по возрастанию номера, без корня. */
export interface LanePage {
  root: Omit<HistoryBlock, "kind">;
  items: Omit<HistoryBlock, "kind">[];
  next_before?: string | null;
}

export interface ChatApi {
  conversationSnapshot(
    id: string,
  ): Promise<{ cursor: string; data: SnapshotData }>;
  history(
    id: string,
    query?: { before?: string; after?: string; around?: string; limit?: number },
  ): Promise<HistoryPage>;
  /** Сообщения владельца для списка перехода; без него список недоступен. */
  inputs?(id: string, query?: { before?: string; limit?: number }): Promise<OwnerInputsPage>;
  /** Все картинки разговора для общего просмотрщика; без него листаются только свои кадры. */
  images?(
    id: string,
    query?: { before?: string; after?: string; around?: string; limit?: number },
  ): Promise<ImagesPage>;
  /** Страница ленты субагента; без `before` отдаёт самых новых потомков. */
  lane?(
    id: string,
    blockId: string,
    query?: { before?: string; limit?: number },
  ): Promise<LanePage>;
  events(scope: string, after: string, limit: number): Promise<RangeResult>;
  /** Секретные запросы разговора: список всех состояний, новые первыми. */
  secretRequests?(id: string): Promise<SecretRequestView[]>;
  /** Проверенная терминальная подсказка закрытого ответа и живая привязка к пустому полю. */
  inlineSuggestion?(
    id: string,
    query: { block_id: string; revision: number },
  ): Promise<InlineSuggestionView>;
  markRead(id: string, seq: string): Promise<void>;
}

export interface SuggestionConsentChange {
  harness: string;
  enabled: boolean;
  revision: number;
}

export interface SuggestionConsentBus {
  current(harness: string): { enabled: boolean; revision: number } | null;
  onChange(fn: (change: SuggestionConsentChange) => void): () => void;
}

/** Одна живая привязка подстановки: показывается только у пустого синхронизированного поля. */
export interface InlineLive {
  token: number;
  blockId: string;
  blockRevision: number;
  text: string;
  insert: InlineSuggestionInsert;
  source: InlineSuggestionSource;
}

type QueueSnapshot = components["schemas"]["SnapshotQueueView"];
/** Снимок даёт всё исполнение, событие смены состояния только часть полей. */
export type ChatExecution = Partial<components["schemas"]["LiveExecutionView"]> & {
  last_run?: unknown;
};

const LIVE_EXECUTION_STATES = ["created", "starting", "running", "stopping"];

export function executionLive(execution: ChatExecution | null): boolean {
  return LIVE_EXECUTION_STATES.includes(execution?.state ?? "");
}
type QueuedInput = QueueSnapshot["queued"][number];
export type ScheduledMessage = components["schemas"]["ScheduledMessage"];
export type AlarmView = components["schemas"]["AlarmView"];
export type SpawnQueueItemView = components["schemas"]["QueueItemView"];
export type NudgeRule = components["schemas"]["NudgeRuleView"];
export type NudgeEvent = components["schemas"]["NudgeEventView"];
export type ContinuationView = components["schemas"]["ContinuationView"];

/**
 * Снимок и повторное событие приходят и без изменений: тот же список будильников
 * не должен заново подписывать и перерисовывать плашку; то же для очереди запусков.
 */
function sameAlarms<T>(before: T[], after: T[]): boolean {
  return (
    before.length === after.length &&
    JSON.stringify(before) === JSON.stringify(after)
  );
}

function samePauseReasons(before: readonly unknown[], after: readonly unknown[]): boolean {
  const sortFields = (_key: string, value: unknown) => {
    if (!value || typeof value !== "object" || Array.isArray(value)) return value;
    const fields = value as Record<string, unknown>;
    return Object.fromEntries(Object.keys(fields).sort().map((key) => [key, fields[key]]));
  };
  return before.length === after.length &&
    JSON.stringify(before, sortFields) === JSON.stringify(after, sortFields);
}

/** Элементы очереди по времени постановки: так их запускает хаб. */
function queueOrder(a: SpawnQueueItemView, b: SpawnQueueItemView): number {
  return a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id);
}

// Метка относится к конкретному запросу и не приходит по сети.
const snapshotNavigation = Symbol();

export interface SnapshotData {
  [snapshotNavigation]?: number;
  detail?: Record<string, unknown> | null;
  context?: { tokens: number; window_tokens?: number | null } | null;
  queue?: Partial<QueueSnapshot>;
  history?: HistoryPage;
  scheduled?: ScheduledMessage[];
  draft?: DraftRecord | null;
  prompt_suggestion?: { text: string } | null;
  goal?: components["schemas"]["GoalView"] | null;
  alarms?: AlarmView[];
  spawn_queue?: SpawnQueueItemView[];
  nudge?: NudgeRule | null;
  nudge_events?: NudgeEvent[];
  continuation?: ContinuationView | null;
  open_requests?: unknown[];
  todos?: TodoList[];
  background?: BackgroundTask[];
  jobs?: SessionJobs | null;
  routine_reports?: RoutineReport[];
}

/** Слот очереди: `input_id` — ввод (`inputs.id`), `command_id` — его команда, под которой идут блоки хода. */
export type RunSlot =
  | "free"
  | { dispatching: { input_id: string; attempt: number; command_id?: string } }
  | { running: { input_id: string; command_id?: string } };

type Clock = {
  now(): number;
  schedule?: (fn: () => void, ms: number) => () => void;
};

const SERVER_STATES = new Set<InputUiState>([
  "queued",
  "dispatched",
  "on_machine",
  "transmitting",
  "accepted",
  "acceptance_unconfirmed",
  "cancelled",
  "rejected",
  "unknown",
]);

function asState(value: string): InputUiState {
  return SERVER_STATES.has(value as InputUiState)
    ? (value as InputUiState)
    : "unknown";
}

/** Состояния, в которых сообщение уже отправлено, но ход по нему ещё не принят. */
const ON_ITS_WAY: ReadonlySet<InputUiState> = new Set([
  "saving",
  "queued",
  "dispatched",
  "on_machine",
  "transmitting",
]);
/** Эти удержания принадлежат самому сообщению и не делают его ждущим чужого хода. */
const OWN_HOLDS: ReadonlySet<string> = new Set(["attachments_pending", "run_in_progress"]);

/** Ввод, который занимает место очереди, или `null`, когда место свободно. */
function slotInput(slot: RunSlot): string | null {
  if (typeof slot !== "object" || slot === null) return null;
  if ("running" in slot) return slot.running.input_id;
  if ("dispatching" in slot) return slot.dispatching.input_id;
  return null;
}

function reasonOf(hold: unknown): string {
  return typeof hold === "object" && hold !== null
    ? String((hold as { reason?: unknown }).reason ?? "")
    : "";
}

function textOf(content: HistoryInput["content"]): string {
  return content
    .filter((block) => block.type === "text")
    .map((block) => block.text ?? "")
    .join("");
}

const MAX_DELTA_MARKS = 512;
const LIVE_TRACK_LIMIT = 512;
const MAX_DIAGNOSTICS = 200;
/** Сколько событий ленты ждут страницу истории; больше — состояние берётся из нового снимка. */
const MAX_HELD = 2000;
/** Сколько ждать старта сжатия от агента после запроса: дольше признак не держится. */
const COMPACT_REQUEST_TTL_MS = 90_000;
/** События, которые меняют строки ленты: их порядок со страницей истории важен. */
const SHAPING: ReadonlySet<string> = new Set([
  "input_queued",
  "input_state_changed",
  "block_started",
  "block_delta",
  "block_final",
  "block_incomplete",
  "block_file_attached",
  "block_media_attached",
  "compaction_started",
  "compaction_finished",
  "run_finished",
  "session_model_changed",
  "session_branched",
  "session_rewound",
  "rewind_updated",
  "request_opened",
  "request_closed",
  "request_decided",
  "request_transmitting",
  "secret_request_changed",
]);

function scopeOf(id: string): ScopeName {
  return `conversation:${id}`;
}

/** Записи полосы меняются на месте (состояние, место, отметки): без прокси SvelteMap об этом не узнает. */
function reactiveInput(value: InputView): InputView {
  const view = $state(value);
  return view;
}

class InputMap extends SvelteMap<string, InputView> {
  override set(key: string, value: InputView): this {
    return super.set(key, reactiveInput(value));
  }
}

export class ChatStore {
  readonly blocks = new SvelteMap<string, BlockModel>();
  /** Цена ходов по номеру хода: страницы истории и событие `run_cost_updated` кладут сюда. */
  readonly runCosts = new SvelteMap<string, RunCost>();
  readonly inputs = new InputMap();
  readonly timeline = new TimelineModel(() => this.#pruneBlocks());
  readonly requests: RequestsModel;
  readonly secretRequests: SecretRequestsModel;
  readonly todos = new TodosModel();
  readonly background = new BackgroundModel();
  /** Открытые карточки рутин: отдельные записи, не ввод и не блоки ленты. */
  readonly routineReports = new RoutineReportsModel();
  readonly rewinds = new RewindsModel();
  readonly diagnostics: unknown[] = [];
  readonly #autoResumeQueue: ReturnType<typeof trackAutoResumeQueue>;
  readonly autoResumeEpoch = $state({ arm: 0, cancel: 0 });
  readonly queue = $state({
    pause_reasons: [] as unknown[],
    manual_pi_pauses: undefined as QueueSnapshot["manual_pi_pauses"],
    hold_reasons: [] as unknown[],
    run_slot: "free" as RunSlot,
    queued: 0,
  });
  detail = $state<Record<string, unknown> | null>(null);
  /** Записан принятый ход: снимок даёт хаб, новый ход виден по событию. */
  turnRecorded = $state(false);
  /** Сессию удалили, пока чат был открыт: подписка уже закрыта. */
  deleted = $state(false);
  execution = $state<ChatExecution | null>(null);
  /** Исполнения ещё не знаем сразу после снимка: строки снимка хаб уже привёл к его состоянию. */
  readonly backgroundFacts = $derived(
    this.background.facts(this.execution === null || executionLive(this.execution)),
  );
  activity = $state<Record<string, unknown> | null>(null);
  /** Незавершённые задачи на месте этого разговора: своя сводка, не активность харнесса. */
  jobs = $state<SessionJobs | null>(null);
  /** Последний известный расход контекста; `null` — данных нет, индикатор скрыт. */
  context = $state<{ tokens: number; window: number | null } | null>(null);
  /** Исполнение, которому принадлежит контекст (или для которого он уже очищен); чужой замер его не воскрешает. */
  #contextExecution: string | null = null;
  /** Контекст пришёл снимком без живого исполнения (остановленный разговор): чьё исполнение — неизвестно. */
  #contextUnattributed = false;
  settings = $state<{
    effective: unknown;
    pending: unknown;
    rev: number;
    rejected?: { keys: string[]; reason: string } | null;
  }>({
    effective: null,
    pending: null,
    rev: 0,
    rejected: null,
  });
  crunch = $state<{
    enabled: boolean;
    resume_pending: boolean;
    resume_text?: string | null;
    reserve_override_until?: string | null;
  }>({
    enabled: false,
    resume_pending: false,
  });
  scheduled = $state<ScheduledMessage[]>([]);
  draft = $state<DraftRecord | null>(null);
  /** Номер изменения черновика: экран применяет каждое новое значение один раз. */
  draftSerial = $state(0);
  /** Подсказка следующего сообщения Claude Code; в черновик не попадает. */
  promptSuggestion = $state<string | null>(null);
  /** Проверенные исторические фразы Pi, Codex и OpenCode по блоку: только текст, без исполнения. */
  readonly inlineProjections = new SvelteMap<string, InlineProjection>();
  /** Живая привязка к пустому полю для текущего успешного хода; `null` — предложения нет. */
  inlineLive = $state<InlineLive | null>(null);
  /** Блок, рядом с которым композер показывает живое предложение: историческая подпись тогда не дублируется. */
  inlineOfferBlock = $state<string | null>(null);
  /** Текущая цель сессии; приходит живыми событиями области разговора. */
  goal = $state<components["schemas"]["GoalView"] | null>(null);
  /** Разговор откатили, а свежая сессия историю ещё не приняла: она перезапускается. */
  readonly rewinding = $derived.by(() => {
    const active = this.detail?.active_rewind as
      | components["schemas"]["ActiveRewindView"]
      | null
      | undefined;
    // Поле появилось после отката: его отсутствие отличаем от известного null.
    if (active !== undefined) return active !== null;
    const state = this.rewinds.latest?.state;
    return state === "pending" || state === "dispatched";
  });
  /** Цель, которую ведёт нынешняя родная сессия: записанная до отката принадлежит прежней. */
  readonly currentGoal = $derived.by(() => {
    if (!this.goal) return null;
    if (this.goal.rewound_by !== undefined) return this.goal.rewound_by ? null : this.goal;
    // Прежний хаб отметки не знает: оставляем только для него сравнение часов.
    const rewind = this.rewinds.latest;
    if (!rewind) return this.goal;
    return Date.parse(this.goal.updated_at) < rewind.createdAt ? null : this.goal;
  });
  alarms = $state<AlarmView[]>([]);
  nudge = $state<NudgeRule | null>(null);
  nudgeEvents = $state<NudgeEvent[]>([]);
  /** Ожидающее автоматическое продолжение после временной ошибки API. */
  continuation = $state<ContinuationView | null>(null);
  /** Очередь запусков этой сессии-родителя: ожидающие и недавно завершённые элементы. */
  spawnQueue = $state<SpawnQueueItemView[]>([]);
  phase = $state<Record<string, unknown> | null>(null);
  /** Текущая фаза context_maintenance уже закрыта более поздним финишем и ждёт новой phase_changed. */
  #phaseSettled = $state(false);
  /** Номер события текущей фазы: запоздавший старый финиш не делает новую фазу устаревшей. */
  #phaseSeq: string | null = null;
  /** Сжатие попросили с этого устройства, а агент о старте ещё не сообщил. */
  compactRequested = $state(false);
  /**
   * Сессия сжимает контекст: идущая строка ленты, свежая фаза агента или запрос.
   * Строку и индикатор поля ввода ведёт один признак.
   */
  readonly compacting = $derived(
    this.compactRequested ||
      ((this.phase as { phase?: string } | null)?.phase === "context_maintenance" &&
        !this.#phaseSettled) ||
      this.timeline.entries.some((entry) =>
        entry.kind === "compaction" && entry.compaction.ok === null && this.#currentEpisode(entry.compaction.id),
      ),
  );
  /** Последнее прерывание хода; после начала нового хода запись снимается, это уже прошлый ход. */
  interrupt = $state<Record<string, unknown> | null>(null);
  // Команды прерываний, чей ход уже сменился новым. Машина закрывает прерывание вместе
  // с концом хода, а это бывает уже следующий ход: поздний итог старой команды не должен
  // вернуть «Прервано» под новый ход. Хранилище живёт дольше экрана, поэтому знание здесь.
  readonly #interruptDismissed = new SvelteSet<string>();
  // Ввод, который держал место очереди, когда пришла запись прерывания.
  #interruptInput: string | null = null;
  #turnLive = false;

  /** Итог этой команды прерывания относится к ходу, после которого уже начался новый. */
  interruptDismissed(commandId: string | null | undefined): boolean {
    return !!commandId && this.#interruptDismissed.has(commandId);
  }
  attachments = new SvelteMap<string, Record<string, unknown>>();
  unknownKinds = $state(0);
  hiddenCount = $state(0);
  queuePausedCount = $state(0);
  following = true;
  deltaMarks: string[] = [];
  deltaSerial = $state(0);
  /** Номер живого появления записи: история, снимки и страницы его не меняют. */
  liveArrivalSerial = $state(0);
  /** Записи (block:id, input:key), впервые пришедшие живым событием при открытом разговоре. */
  readonly #liveArrived = new SvelteMap<string, number>();
  /** Записи, которые живое событие меняло после последнего снимка: свидетельство для плавного сдвига. */
  readonly #liveTouched = new SvelteSet<string>();
  /** Номер живого появления записи; 0 — запись пришла историей или снимком. */
  liveArrivalFor(key: string): number {
    return this.#liveArrived.get(key) ?? 0;
  }
  liveTouchedFor(key: string): boolean {
    return this.#liveTouched.has(key);
  }
  /** Первый ввод этой сессии, если она ветка: в нём перед сообщением лежит история. */
  #branchInput: string | null = null;

  #noteBranch(inputId: string): void {
    if (this.#branchInput === inputId) return;
    this.#branchInput = inputId;
    // Ввод в очереди приходит раньше строки ветки: уже разложенные делятся заново.
    for (const input of this.inputs.values()) this.#splitBranch(input);
  }

  #takeContent(input: InputView, content: HistoryInput["content"]): void {
    const parts = content
      .filter((block) => block.type === "text")
      .map((block) => block.text ?? "");
    input.parts = parts.length > 1 ? parts : undefined;
    input.text = parts.join("");
    this.#splitBranch(input);
  }

  /** Ввод ветки узнаётся по номеру из строки ветки (или по повтору с него), а не по тексту. */
  #splitBranch(input: InputView): void {
    const parts = input.parts;
    if (!parts) return;
    const first =
      this.#branchInput !== null &&
      (input.id === this.#branchInput || input.retryOf === this.#branchInput);
    input.preface = first ? parts[0] : undefined;
    input.text = (first ? parts.slice(1) : parts).join("");
  }

  /** Счётчик отправок с этого устройства: лента по нему возвращается к хвосту. */
  ownSends = $state(0);
  /** Просьба ленты прыгнуть к сообщению: место в ленте и номер попытки. */
  jumpRequest = $state<{ inputId: string; seq: string; nonce: number; blockId?: string } | null>(null);

  /** Просьба открыть правку ожидающего сообщения в полосе очереди. */
  stripEdit = $state<{ inputId: string } | null>(null);

  requestStripEdit(inputId: string): void {
    this.stripEdit = { inputId };
  }

  requestJump(inputId: string, seq: string): void {
    this.jumpRequest = {
      inputId,
      seq,
      nonce: (this.jumpRequest?.nonce ?? 0) + 1,
    };
  }

  /**
   * Прыжок к блоку ответа по ссылке «Отчёт» из плана или по совпадению поиска.
   * С местом в ленте лента сразу встаёт вокруг него; без места блок ищется по страницам.
   */
  requestBlockJump(blockId: string, seq = ""): void {
    this.jumpRequest = {
      inputId: "",
      seq,
      blockId,
      nonce: (this.jumpRequest?.nonce ?? 0) + 1,
    };
  }

  /**
   * Лента забирает просьбу о прыжке один раз: тёплый разговор переживает экран,
   * и повторный монтаж не должен возвращать владельца к якорю прошлого визита.
   */
  takeJumpRequest(): { inputId: string; seq: string; nonce: number; blockId?: string } | null {
    const request = this.jumpRequest;
    if (request) this.jumpRequest = null;
    return request;
  }


  readonly #sync: BlockSync;
  #sub: {
    release(): void;
    resync(): void;
    readonly status: ScopeStatus;
    readonly cursor: string;
  } | null = null;
  /** Сколько страниц истории сейчас в пути: пока их больше нуля, события ленты ждут. */
  #holds = 0;
  #held: HubEvent[] = [];
  /** Ожидание переполнилось: события потеряны, нужен новый снимок. */
  #lost = false;
  /** Общая граница для ответов истории и отложенной прокрутки в ленте. */
  navigation = $state(0);
  restoring = $state.raw<Promise<void> | null>(null);

  #destination: "search" | "tail" | null = null;
  #tailReady?: () => void;
  #pendingAround?: { snapshot?: HistoryPage };
  #compactionRefresh?: symbol;

  beginNavigation(destination: "search" | "tail" | null = null): number {
    this.#compactionRefresh = undefined;
    this.#tailReady?.();
    this.#tailReady = undefined;
    this.#pendingAround = undefined;
    this.#destination = destination;
    this.navigation += 1;
    this.restoring = null;
    // Устаревший запрос не должен задерживать события нового окна.
    if (this.#holds) {
      this.#holds = 0;
      this.#resumeEvents();
    }
    return this.navigation;
  }
  #lanes = new SvelteMap<string, number>();
  #laneLive = rawCell<TimelineEntry[]>([]);
  #readSeq = 0n;
  #readAt = -10_000;
  #readWanted: string | null = null;
  #readFailures = 0;
  #readTimer: (() => void) | null = null;
  #noteTimers = new SvelteMap<string, () => void>();
  #applier: ScopeApplier | null = null;
  #stopRefused: (() => void) | null = null;
  #compactTimer: (() => void) | null = null;
  /** Курсор ленты в момент запроса: эпизод этого сжатия встанет после него. */
  #compactAfter: string | null = null;
  #compactExecution?: string;
  readonly #episodeExecutions = new SvelteMap<string, string | null>();
  /** Последнее известное состояние эпизода сжатия: переживает смену окна и защищает итог от устаревших страниц. */
  readonly #compactions = new SvelteMap<string, { compaction: CompactionModel; seq: string }>();
  /** Запрошенная проекция блока: ревизия и длина текста; повтор того же не шлётся. */
  readonly #inlineAsked = new SvelteMap<string, string>();
  /** Номер последнего запроса проекции на блок: поздний ответ не перетирает новый. */
  #inlineTokens = new SvelteMap<string, number>();
  /** Согласие по харнессу из области владельца: включённость и ревизия. */
  #consent = new SvelteMap<string, { enabled: boolean; revision: number }>();
  /** Поколение согласия: любой его ответ или событие отменяет более ранний ответ GET. */
  #consentEpoch = new SvelteMap<string, number>();
  #releaseConsent: (() => void) | null = null;
  /** Ход, после которого хабу можно спросить живую привязку. */
  #runFacts: {
    key: string;
    executionId: string | null;
    generation: number | null;
    inputId: string;
    commandId: string;
    committedAt: number;
  } | null = null;
  #liveToken = 0;
  #liveCheckKey: string | null = null;
  #liveRevoked = false;
  #armed = false;
  #inlineVisible = false;
  /** Время сервера, с которого события считаются свежими: снимок и догон старых не в счёт. */
  #connectedAt = 0;
  #insertPending = false;

  constructor(
    readonly id: string,
    private deps: {
      api: ChatApi;
      ops: OpJournal;
      drafts: DraftStore;
      connection: ConnectionManager;
      blockIO: BlockIO;
      clock: Clock;
      probe: unknown;
      /** События согласия владельца приходят в область списка, не разговора. */
      suggestionConsent?: SuggestionConsentBus;
      /** Идентификатор установки: своё эхо подстановки не считается чужой правкой. */
      deviceId?: string;
    },
  ) {
    this.#sync = new BlockSync(this.blocks, deps.blockIO, {
      schedule: deps.clock.schedule,
    });
    this.requests = new RequestsModel(this.id);
    this.secretRequests = new SecretRequestsModel(this.id);
    this.#autoResumeQueue = trackAutoResumeQueue(this.id);
  }

  get status(): ScopeStatus {
    return this.#sub?.status ?? "idle";
  }

  get cursor(): string | null {
    return this.#sub?.cursor ?? null;
  }

  /** Экран, который заменит чат, когда открывать больше нечего. */
  get gone(): "deleted" | "unavailable" | null {
    if (this.deleted || this.status === "deleted") return "deleted";
    return this.status === "forbidden" ? "unavailable" : null;
  }

  /** Сессия в корзине: страница показывает возврат вместо ленты и поля ввода. */
  get trashed(): boolean {
    return Boolean(
      (this.detail as { trashed_at?: string | null } | null)?.trashed_at,
    );
  }

  markDeleted(): void {
    this.deleted = true;
    this.close();
  }

  get applier(): ScopeApplier {
    // Один получатель на хранилище: по нему соединение отличает своё отпущенное окно от чужого.
    return (this.#applier ??= {
      loadSnapshot: async () => {
        const navigation = untrack(() => this.navigation);
        const snap = await this.deps.api.conversationSnapshot(this.id);
        return { cursor: snap.cursor, data: { ...snap.data, [snapshotNavigation]: navigation } };
      },
      applySnapshot: (data) => {
        this.#applySnapshot(data as SnapshotData);
        this.#noteTurn();
      },
      applyEvents: (batch) => this.#applyBatch(batch),
      fetchRange: (after, limit) =>
        this.deps.api.events(scopeOf(this.id), after, limit),
    });
  }

  get ops(): OpJournal {
    return this.deps.ops;
  }

  open(): void {
    // Тёплый чат открывается прямо из $effect маршрута: без untrack экран пересоздавался бы при каждой операции.
    untrack(() => {
      this.#adoptSaving();
      this.#reviveNotes();
    });
    this.#stopRefused ??= this.deps.ops.onOrphanRefused((op) => {
      this.discardLocal(op.key);
    });
    if (!this.#releaseConsent && this.deps.suggestionConsent) {
      this.#releaseConsent = this.deps.suggestionConsent.onChange((change) =>
        this.noteSuggestionConsent(change),
      );
    }
    if (this.#sub) return;
    this.#sub = this.deps.connection.subscribe(scopeOf(this.id), this.applier);
  }

  close(): void {
    untrack(() => this.beginNavigation());
    this.#sub?.release();
    this.#sub = null;
    this.#readTimer?.();
    this.#readTimer = null;
    this.#readWanted = null;
    for (const cancel of this.#noteTimers.values()) cancel();
    this.#noteTimers.clear();
    this.dismissInlineLive();
    this.#armed = false;
    this.#runFacts = null;
    this.#liveCheckKey = null;
  }

  dispose(): void {
    this.close();
    this.#autoResumeQueue.dispose();
    this.#stopRefused?.();
    this.#stopRefused = null;
    this.#releaseConsent?.();
    this.#releaseConsent = null;
    this.#settleCompactRequest();
    this.#sync.stop();
    this.blocks.clear();
    this.inputs.clear();
    this.timeline.clear();
    this.#liveArrived.clear();
    this.#liveTouched.clear();
    this.#compactions.clear();
    this.#episodeExecutions.clear();
    this.attachments.clear();
    this.requests.items.clear();
    this.secretRequests.clear();
    this.todos.clear();
    this.background.clear();
    this.routineReports.clear();
    this.rewinds.items.clear();
    this.diagnostics.length = 0;
    this.#held = [];
    this.#laneLive.set([]);
    this.detail = null;
    this.execution = null;
    this.activity = null;
    this.#phaseSettled = false;
    this.#phaseSeq = null;
    this.context = null;
    this.#contextExecution = null;
    this.#contextUnattributed = false;
    this.scheduled = [];
    this.alarms = [];
    this.nudge = null;
    this.nudgeEvents = [];
    this.continuation = null;
    this.spawnQueue = [];
    this.promptSuggestion = null;
    this.inlineProjections.clear();
    this.inlineLive = null;
    this.inlineOfferBlock = null;
    this.#inlineAsked.clear();
    this.#inlineTokens.clear();
    this.#consent.clear();
    this.#consentEpoch.clear();
    this.#runFacts = null;
    this.#liveRevoked = false;
    this.#armed = false;
    this.#insertPending = false;
    this.settings = { effective: null, pending: null, rev: 0 };
    this.crunch = { enabled: false, resume_pending: false };
  }

  /** Сканирует ленту на закрытые главные ответы с точной меткой; повтор ревизии не запрашивается. */
  scanInlineProjections(): void {
    for (const block of this.blocks.values()) this.#projectBlock(block);
  }

  /**
   * Согласие владельца на подсказки изменилось в другом месте или на этом
   * устройстве. Живое предложение снимается сразу, историческая проекция остаётся,
   * а более ранний ответ GET с прежней ревизией уже не оживит кнопку.
   */
  noteSuggestionConsent(change: SuggestionConsentChange): void {
    if (!isInlineHarness(change.harness)) return;
    if (
      typeof change.revision !== "number" ||
      !Number.isSafeInteger(change.revision) ||
      change.revision < 0 ||
      typeof change.enabled !== "boolean"
    ) {
      return;
    }
    const known = this.#consent.get(change.harness);
    if (known && known.revision >= change.revision) return;
    this.#consent.set(change.harness, {
      enabled: change.enabled,
      revision: change.revision,
    });
    this.#consentEpoch.set(change.harness, (this.#consentEpoch.get(change.harness) ?? 0) + 1);
    const current = this.#inlineConversation();
    if (current?.harness === change.harness) this.dismissInlineLive();
  }

  /** Экран чата виден и смонтирован: только тогда живое предложение имеет смысл. */
  markInlineVisible(visible: boolean): void {
    this.#inlineVisible = visible;
    if (!visible) {
      this.dismissInlineLive();
      this.#armed = false;
    }
  }

  /** Соединение снова живое: события раньше этого времени — догон, не свежий ход. */
  markConnected(at = 0): void {
    this.#connectedAt = Number.isFinite(at) && at > 0 ? at : 0;
  }

  markDisconnected(): void {
    this.#connectedAt = Number.POSITIVE_INFINITY;
    this.#armed = false;
    this.#runFacts = null;
    this.#liveCheckKey = null;
    this.dismissInlineLive();
  }

  /** POST подстановки начался: эхо своего устройства не должно считаться чужой правкой. */
  noteInsertStarted(): void {
    this.#insertPending = true;
  }

  noteInsertFinished(): void {
    this.#insertPending = false;
  }

  /** Убирает живое предложение и запрещает его оживлять в этом ходе. */
  dismissInlineLive(): void {
    this.#clearLive();
    this.#liveRevoked = true;
  }

  /** Локальные условия живого предложения: те же, что проверяет хаб, без доверия одной метке. */
  get inlineEligible(): boolean {
    const detail = this.detail as
      | (Record<string, unknown> & {
          harness?: { id?: string };
          side_of?: string | null;
          parent_conversation_id?: string | null;
          spawn_depth?: number;
          trashed_at?: string | null;
        })
      | null;
    if (!detail || detail.trashed_at) return false;
    if (detail.side_of || detail.parent_conversation_id != null) return false;
    if (Number(detail.spawn_depth ?? 0) > 0) return false;
    if (!isInlineHarness(detail.harness?.id)) return false;
    if (this.deleted || this.rewinding) return false;
    if (this.activity?.state !== "idle") return false;
    const phase = (this.phase as { phase?: string } | null)?.phase;
    if (
      phase === "generating" ||
      phase === "running_tool" ||
      phase === "context_maintenance" ||
      phase === "awaiting_permission" ||
      phase === "awaiting_answer"
    ) {
      return false;
    }
    if (this.queue.run_slot !== "free" || this.#queuedCount() > 0) return false;
    if (this.queue.pause_reasons.length > 0 || this.queue.hold_reasons.length > 0) return false;
    if (this.goal || this.currentGoal) return false;
    if (this.compacting || this.interrupt || this.continuation) return false;
    if ([...this.requests.items.values()].some(isDocked)) return false;
    if (
      [...this.secretRequests.items.values()].some(
        (item) => (item as { state?: unknown }).state === "open",
      )
    ) {
      return false;
    }
    const execution = this.execution as { state?: string } | null;
    if (execution?.state !== "running") return false;
    const pending = this.settings.pending;
    if (pending && typeof pending === "object" && Object.keys(pending).length > 0) return false;
    return true;
  }

  #queuedCount(): number {
    const value = (this.queue as { queued?: unknown }).queued;
    return Array.isArray(value) ? value.length : typeof value === "number" ? value : 0;
  }

  #inlineConversation(): { harness: string } | null {
    const detail = this.detail as
      | (Record<string, unknown> & {
          harness?: { id?: string };
          side_of?: string | null;
          parent_conversation_id?: string | null;
          spawn_depth?: number;
          trashed_at?: string | null;
        })
      | null;
    if (!detail || detail.trashed_at) return null;
    if (detail.side_of || detail.parent_conversation_id != null) return null;
    if (Number(detail.spawn_depth ?? 0) > 0) return null;
    const harness = detail.harness?.id;
    return isInlineHarness(harness) ? { harness } : null;
  }

  /** Блок пригоден для выделения метки: закрытый верхний главный текст без дыр и отката. */
  #inlineBlock(block: BlockModel): boolean {
    return (
      block.kind === "text" &&
      block.state === "final" &&
      block.mainAssistantText === true &&
      block.parentId === null &&
      isMainAgent(block.agent) &&
      !block.provisional &&
      !block.truncated &&
      !block.sawGap &&
      !block.revisionGap &&
      block.rewoundBy === null &&
      Number.isSafeInteger(block.rev) &&
      block.rev >= 0 &&
      terminalMarker(block.text) !== null
    );
  }

  /** Просит историческую проекцию один раз на ревизию закрытого блока. */
  #projectBlock(block: BlockModel): void {
    if (!this.#inlineConversation() || !this.#inlineBlock(block)) return;
    const api = this.deps.api.inlineSuggestion;
    if (!api) return;
    const asked = `${block.rev}:${block.text.length}`;
    if (this.#inlineAsked.get(block.id) === asked) return;
    this.#inlineAsked.set(block.id, asked);
    const token = (this.#inlineTokens.get(block.id) ?? 0) + 1;
    this.#inlineTokens.set(block.id, token);
    const id = block.id;
    const rev = block.rev;
    void api.call(this.deps.api, this.id, { block_id: id, revision: rev }).then(
      (view) => this.#takeProjection(id, rev, token, view),
      () => {
        // Неудача или сомнительный ответ оставляют буквальный текст; повтора на ту же ревизию нет.
      },
    );
  }

  #takeProjection(blockId: string, rev: number, token: number, view: InlineSuggestionView): void {
    if (this.#inlineTokens.get(blockId) !== token) return;
    const block = this.blocks.get(blockId);
    if (!block || block.rev !== rev) return;
    const projection = validateInlineView(block, view);
    if (!projection) {
      const known = this.inlineProjections.get(blockId);
      if (known && known.rev === rev) this.inlineProjections.delete(blockId);
      return;
    }
    const known = this.inlineProjections.get(blockId);
    if (
      known &&
      known.rev === projection.rev &&
      known.text === projection.text &&
      known.display === projection.display
    ) {
      return;
    }
    this.inlineProjections.set(blockId, projection);
  }

  #freshForLive(at: number): boolean {
    return Number.isFinite(at) && at >= this.#connectedAt;
  }

  #clearLive(): void {
    this.#liveToken += 1;
    this.inlineLive = null;
    this.inlineOfferBlock = null;
  }

  #revokeLive(): void {
    this.#clearLive();
    this.#liveRevoked = true;
  }

  #armLive(blockStartedAt: number): void {
    this.#clearLive();
    this.#armed = true;
    // Страница могла ждать блоки: RunFinished этого же хода уже пришёл и его факты нужны.
    if (!this.#runFacts || blockStartedAt > this.#runFacts.committedAt) this.#runFacts = null;
    this.#liveCheckKey = null;
    this.#liveRevoked = false;
    this.#insertPending = false;
  }

  #isMainTextStart(event: HubEvent): boolean {
    if (event.kind !== "block_started") return false;
    const payload = event.payload;
    return (
      payload.kind === "text" &&
      payload.main_assistant_text === true &&
      payload.parent_block_id === null &&
      isMainAgent(payload.agent)
    );
  }

  /** Последний подходящий закрытый блок именно этого ввода: остальные строки хода не считаются. */
  #liveCandidate(commandId: string): BlockModel | null {
    let best: BlockModel | null = null;
    for (const block of this.blocks.values()) {
      if (block.inputCommandId !== commandId || !this.#inlineBlock(block)) continue;
      if (!best || cmpSeq(block.createdSeq, best.createdSeq) > 0) best = block;
    }
    return best;
  }

  /**
   * Событийная финальная проверка: только после завершённого хода, простоя и
   * свободной очереди, один раз на ход и блок. Не таймер и не повтор по кругу.
   */
  #maybeLiveCheck(): void {
    if (!this.#inlineVisible || !this.#armed || this.#liveRevoked) return;
    if (!this.inlineEligible) return;
    const facts = this.#runFacts;
    if (!facts || !this.#freshForLive(facts.committedAt)) return;
    const conversation = this.#inlineConversation();
    if (!conversation) return;
    const local = this.#consent.get(conversation.harness) ?? this.deps.suggestionConsent?.current(conversation.harness) ?? null;
    if (local && !local.enabled) return;
    const block = this.#liveCandidate(facts.commandId);
    if (!block) return;
    const api = this.deps.api.inlineSuggestion;
    if (!api) return;
    const key = `${facts.key}:${block.id}:${block.rev}`;
    if (this.#liveCheckKey === key) return;
    this.#liveCheckKey = key;
    const token = ++this.#liveToken;
    const consentEpoch = this.#consentEpoch.get(conversation.harness) ?? 0;
    void api.call(this.deps.api, this.id, { block_id: block.id, revision: block.rev }).then(
      (view) => this.#takeLive(token, block.id, block.rev, facts.key, view, consentEpoch),
      () => {
        // Хаб не ответил: историческая проекция и буквальный текст остаются как есть.
      },
    );
  }

  #takeLive(
    token: number,
    blockId: string,
    rev: number,
    factsKey: string,
    view: InlineSuggestionView,
    consentEpoch: number,
  ): void {
    if (
      token !== this.#liveToken ||
      !this.#inlineVisible ||
      !this.#armed ||
      this.#liveRevoked ||
      this.#runFacts?.key !== factsKey
    ) {
      return;
    }
    const conversation = this.#inlineConversation();
    if (!conversation) return;
    const block = this.blocks.get(blockId);
    if (!block || block.rev !== rev) return;
    const projection = validateInlineView(block, view);
    if (!projection) return;
    const known = this.inlineProjections.get(blockId);
    if (!known || known.rev !== projection.rev || known.text !== projection.text) {
      this.inlineProjections.set(blockId, projection);
    }
    // Живой ответ новее любого незавершённого исторического запроса этого блока:
    // его поздний ответ не должен стирать проекцию, а повтор того же запроса не нужен.
    this.#inlineTokens.set(blockId, (this.#inlineTokens.get(blockId) ?? 0) + 1);
    this.#inlineAsked.set(blockId, `${rev}:${block.text.length}`);
    const insert = safeInlineInsert(view.insert);
    if (!insert) return;
    const facts = this.#runFacts;
    if (!facts) return;
    const source = insert.source;
    if (!sameSource(source, projection.source)) return;
    if (
      source.block_id !== blockId ||
      source.block_revision !== rev ||
      source.input_command_id !== facts.commandId ||
      source.input_id !== facts.inputId ||
      (facts.executionId !== null && source.execution_id !== facts.executionId) ||
      (facts.generation !== null && source.execution_generation !== facts.generation)
    ) {
      return;
    }
    if ((this.#consentEpoch.get(conversation.harness) ?? 0) !== consentEpoch) return;
    const local =
      this.#consent.get(conversation.harness) ??
      this.deps.suggestionConsent?.current(conversation.harness) ??
      null;
    if (local && (!local.enabled || local.revision !== source.consent_revision)) return;
    this.inlineLive = {
      token,
      blockId,
      blockRevision: rev,
      text: projection.text,
      insert,
      source,
    };
  }

  #noteRunFinished(event: HubEvent): void {
    if (event.kind !== "run_finished") return;
    const executionId = typeof event.execution_id === "string" ? event.execution_id : null;
    const payload = event.payload;
    const committedAt = Date.parse(event.committed_at);
    // Факты хода запоминаются даже до block_started: страница могла держать блоки,
    // а RunFinished приходит раньше их. Живое предложение всё равно ждёт block_started.
    if (!this.#freshForLive(committedAt)) return;
    const generation =
      typeof (this.execution as { generation?: unknown } | null)?.generation === "number"
        ? ((this.execution as { generation: number }).generation)
        : null;
    const facts = {
      key: `${executionId ?? ""}:${payload.input_command_id}:${event.committed_at}`,
      executionId,
      generation,
      inputId: payload.input_id,
      commandId: payload.input_command_id,
      committedAt,
    };
    const same = this.#runFacts?.key === facts.key;
    this.#runFacts = facts;
    if (!same) {
      this.#liveCheckKey = null;
      this.#liveRevoked = false;
    }
    this.#maybeLiveCheck();
  }

  #pruneBlocks(): void {
    // Открытая лента субагента держит свои страницы вне окна разговора.
    if (this.#lanes.size > 0) return;
    const keep: string[] = [];
    for (const entry of this.timeline.entries)
      if (entry.kind === "block") keep.push(entry.block.id);
    for (const entry of this.#laneLive.get())
      if (entry.kind === "block") keep.push(entry.block.id);
    // Дельты живого хвоста продолжают приходить и после перехода к старому окну.
    if (this.timeline.tailDetached) {
      for (const block of this.blocks.values())
        if (block.state === "streaming" || block.state === "stale") keep.push(block.id);
    }
    pruneBlocks(this.blocks, keep);
    this.#pruneLiveTracking();
  }

  /** Старые вытесненные записи не тянут за собой след живого появления. */
  #pruneLiveTracking(): void {
    const alive = (key: string): boolean =>
      key.startsWith("block:")
        ? this.blocks.has(key.slice("block:".length))
        : key.startsWith("input:") && this.inputs.has(key.slice("input:".length));
    for (const key of [...this.#liveArrived.keys()]) if (!alive(key)) this.#liveArrived.delete(key);
    for (const key of [...this.#liveTouched]) if (!alive(key)) this.#liveTouched.delete(key);
  }

  /**
   * Страница старых или новых за краем окна. Край стоит на известной записи, поэтому страница
   * из одних незнакомых его не сдвинет и запрашивалась бы вечно: её проходят по указателю хаба.
   */
  async #historyBeyond(dir: "before" | "after", edge: string | null, navigation: number): Promise<HistoryPage | null> {
    let cursor = edge ?? undefined;
    for (;;) {
      const page = await this.deps.api.history(
        this.id,
        dir === "before" ? { before: cursor } : { after: cursor },
      );
      if (navigation !== this.navigation) return null;
      const next = (dir === "before" ? page.next_before : page.next_after) ?? undefined;
      if (next && cursor && cmpSeq(next, cursor) !== (dir === "before" ? -1 : 1))
        throw new Error("history cursor did not advance");
      if (!next || page.items.some(isKnownItem))
        return page;
      cursor = next;
    }
  }

  loadOlder(): Promise<void> {
    return this.#loadPage("before");
  }

  loadNewer(): Promise<void> {
    return this.#loadPage("after");
  }

  async #loadPage(dir: "before" | "after"): Promise<void> {
    const navigation = this.navigation;
    const version = this.timeline.windowVersion;
    const edge = () => dir === "before"
      ? this.timeline.before ?? this.timeline.oldestSeq()
      : this.timeline.after ?? this.timeline.newestSeq();
    const cursor = edge();
    // На полном окне даже одна живая строка вытеснила бы запись на стыке.
    this.#holds += 1;
    try {
      const costClock = this.#costClock;
      const page = await this.#historyBeyond(dir, cursor, navigation);
      // Поиск мог заменить окно, а встречная страница — обрезать его с нашего края.
      if (!page || navigation !== this.navigation || version !== this.timeline.windowVersion || cursor !== edge()) return;
      this.#takeRunCosts(page.runs, costClock);
      if (dir === "before") {
        this.#ingest(page.items, "older");
        this.timeline.before = page.next_before ?? null;
        this.timeline.hasOlder = Boolean(page.next_before);
        return;
      }
      this.#ingest(page.items, "newer");
      this.timeline.after = page.next_after ?? null;
      if (page.next_after) return;
      this.timeline.tailDetached = false;
      this.timeline.newerCount = 0;
      this.#placeSecretRequests();
    } finally {
      this.#release(navigation);
    }
  }

  /** Список секретных запросов дополняет события: состояния и старые карточки живут и после перезагрузки. */
  async loadSecretRequests(): Promise<void> {
    const fetchList = this.deps.api.secretRequests;
    if (!fetchList) return;
    const items = await fetchList.call(this.deps.api, this.id);
    const applied = this.secretRequests.ingest(items);
    // Сверху список новых первыми, а в ленте старые должны встать раньше.
    for (const view of applied.toSorted((a, b) => a.created_at.localeCompare(b.created_at) || a.id.localeCompare(b.id)))
      this.#placeSecretRequest(view);
  }

  async answerSecretRequest(id: string, body: SecretRequestAnswer): Promise<void> {
    const view = await postSecretAnswer(id, body);
    if (this.secretRequests.apply(view)) this.#placeSecretRequest(view);
  }

  async revokeSecretRequest(id: string): Promise<void> {
    const view = await postSecretRevoke(id);
    if (this.secretRequests.apply(view)) this.#placeSecretRequest(view);
  }

  /** Список сообщений владельца живёт вне окна ленты и покрывает весь разговор. */
  async ownerMessages(query: { before?: string; limit?: number } = {}): Promise<OwnerInputsPage> {
    const fetchInputs = this.deps.api.inputs;
    if (!fetchInputs) throw new Error("inputs_unavailable");
    return fetchInputs.call(this.deps.api, this.id, query);
  }

  /** Страница картинок всей сессии вокруг одной: просмотрщик листает их, а не только своё сообщение. */
  async images(
    query: { before?: string; after?: string; around?: string; limit?: number } = {},
  ): Promise<ImagesPage> {
    const fetchImages = this.deps.api.images;
    if (!fetchImages) throw new Error("images_unavailable");
    return fetchImages.call(this.deps.api, this.id, query);
  }

  /**
   * Окно вокруг сообщения, которого нет в ленте: хаб отдаёт только соседей цели,
   * а не всю историю между хвостом и ею. Лента заменяется этим окном.
   */
  async focusMessage(inputId: string, seq: string): Promise<void> {
    const navigation = this.beginNavigation("search");
    if (this.timeline.entries.some((entry) => entry.kind === "input" && entry.input.id === inputId))
      return;
    const at = seq || (await this.#seqOfOwnerMessage(inputId, navigation));
    if (at) await this.#focusAround(at, navigation);
  }

  /** Ссылка ветки не знает места сообщения: оно ищется в списке сообщений владельца. */
  async #seqOfOwnerMessage(inputId: string, navigation: number, maxPages = 10): Promise<string | null> {
    let before: string | undefined;
    for (let page = 0; page < maxPages; page++) {
      const found = await this.ownerMessages({ before, limit: 200 });
      if (navigation !== this.navigation) return null;
      const hit = found.items.find((item) => item.id === inputId);
      if (hit) return hit.seq;
      if (!found.next_before) break;
      before = found.next_before;
    }
    return null;
  }

  async #focusAround(seq: string, navigation: number, reading?: ReadingPosition): Promise<void> {
    if (navigation !== this.navigation) return;
    const pending: { snapshot?: HistoryPage } = {};
    this.#pendingAround = pending;
    this.#holds += 1;
    try {
      const costClock = this.#costClock;
      const page = await this.deps.api.history(this.id, { around: seq, limit: 80 });
      if (navigation !== this.navigation) return;
      // За время сети палец мог уйти к другой записи. За пределами ответа
      // сохраняем текущее окно, а внутри него держим уже новое место.
      const current = reading && this.timeline.reader?.capture();
      if (reading && !current) return;
      if (current && current.key !== reading?.key && !page.items.some((item) => seqOf(item) === current.seq))
        return;
      const window = pending.snapshot ? joinSearchPage(page, pending.snapshot) : page;
      this.#takeRunCosts(window.runs, costClock);
      this.timeline.replaceWindow(this.#entriesFrom(window.items, false), window.next_before, window.next_after);
      if (current) this.#restorePosition(current);
    } finally {
      if (this.#pendingAround === pending) this.#pendingAround = undefined;
      this.#release(navigation);
    }
  }

  /**
   * Блок с известным местом в ленте: окно сразу встаёт вокруг него, без поиска по страницам.
   * Для вложенного блока место — его верхний предок, поэтому проверка окна по id лишь сокращает путь.
   */
  async focusAt(blockId: string, seq: string): Promise<void> {
    const navigation = this.beginNavigation("search");
    if (this.timeline.entries.some((entry) => entry.kind === "block" && entry.block.id === blockId))
      return;
    await this.#focusAround(seq, navigation);
  }

  /**
   * Блок, которого нет в окне ленты: место блока ищется по страницам истории без вставки
   * их в ленту, затем лента заменяется окном вокруг него, как при прыжке к сообщению.
   * Отчёт исполнителя — его последний ответ, поэтому обычно хватает хвоста или пары страниц.
   */
  async focusBlock(blockId: string, maxPages = 10): Promise<void> {
    const navigation = this.beginNavigation("search");
    if (this.timeline.entries.some((entry) => entry.kind === "block" && entry.block.id === blockId))
      return;
    let before = this.timeline.before ?? this.timeline.oldestSeq() ?? undefined;
    let seq: string | null = null;
    for (let page = 0; page < maxPages && before; page++) {
      const found = await this.deps.api.history(this.id, { before });
      if (navigation !== this.navigation) return;
      const hit = found.items.find((item) => item.kind === "block" && item.id === blockId);
      if (hit) {
        seq = seqOf(hit);
        break;
      }
      if (!found.next_before || found.items.length === 0) break;
      before = found.next_before;
    }
    if (seq) await this.#focusAround(seq, navigation);
  }

  /**
   * Одна страница ленты субагента. Блоки попадают в общую карту, как при чтении истории,
   * но лента разговора и её окно не меняются; записи возвращаются для ленты субагента.
   */
  async loadLane(
    rootId: string,
    before?: string,
  ): Promise<{ entries: TimelineEntry[]; nextBefore: string | null }> {
    const fetchLane = this.deps.api.lane;
    if (!fetchLane) throw new Error("lane_unavailable");
    const page = await fetchLane.call(this.deps.api, this.id, rootId, { before });
    const entries = [page.root, ...page.items].map((item) => {
      const known = this.blocks.get(item.id);
      // Живое событие могло обогнать ответ: более новую ревизию не затирает снимок.
      const block =
        known && known.rev >= item.rev && known.state !== "stale" && !known.provisional
          ? known
          : this.#blockFromHistory({ ...item, kind: "block" }, false);
      block.rewoundBy = this.rewinds.markOf(item.created_seq, item.rewound_by);
      return {
        kind: "block" as const,
        key: `block:${block.id}`,
        seq: block.createdSeq || item.created_seq,
        block,
      };
    });
    return { entries, nextBefore: page.next_before ?? null };
  }

  // Финиш может прийти без старта. История уточняет место и время эпизода,
  // но фоновый ответ не должен заменять окно поиска или уводить читателя вниз.
  async #refreshCompaction(id: string): Promise<void> {
    const refresh = Symbol();
    this.#compactionRefresh = refresh;
    const navigation = this.navigation;
    this.#holds += 1;
    try {
      const costClock = this.#costClock;
      const page = await this.deps.api.history(this.id, {});
      if (this.#compactionRefresh !== refresh || this.timeline.tailDetached) return;
      this.#takeRunCosts(page.runs, costClock);
      const item = page.items.find((item) => item.kind === "compaction" && item.id === id);
      if (!item) return;
      const [row] = this.#entriesFrom([item], false);
      if (!row || !this.timeline.entries.some((entry) => entry.key === row.key)) return;
      // При изменении номера строку нужно заново поставить в порядке ленты.
      this.timeline.remove(row.key);
      this.timeline.upsert(row);
    } finally {
      if (this.#compactionRefresh === refresh) {
        this.#compactionRefresh = undefined;
        this.#release(navigation);
      }
    }
  }

  async reloadTail(): Promise<void> {
    const navigation = this.beginNavigation("tail");
    // Снимок тоже приносит хвост. Его достаточно для доводки вниз,
    // даже если отдельная страница опоздает или вернётся с ошибкой.
    const ready = Promise.withResolvers<void>();
    this.#tailReady = ready.resolve;
    this.#holds += 1;
    try {
      const costClock = this.#costClock;
      const page = await Promise.race([this.deps.api.history(this.id, {}), ready.promise]);
      if (!page || navigation !== this.navigation || !this.#tailReady) return;
      this.#takeRunCosts(page.runs, costClock);
      this.#takeTail(page);
      this.#placeSecretRequests();
    } finally {
      if (navigation === this.navigation) this.#tailReady = undefined;
      this.#release(navigation);
    }
  }

  #release(navigation: number): void {
    if (navigation !== this.navigation) return;
    this.#holds = Math.max(0, this.#holds - 1);
    if (!this.#holds) this.#resumeEvents();
  }

  #resumeEvents(): void {
    if (this.#lost) {
      this.#lost = false;
      this.#held = [];
      this.#sub?.resync();
      return;
    }
    this.#flushHeld();
  }

  /** Владелец видит последние записи: хаб снимает непрочитанное до этого номера. Чаще раза в две секунды не шлёт, последнюю отметку досылает. */
  markRead(createdSeq: string): void {
    if (!this.following || !visible()) return;
    let seq: bigint;
    try {
      seq = BigInt(createdSeq);
    } catch {
      return;
    }
    if (seq <= this.#readSeq) return;
    const wait = this.#readAt + this.#readPause() - this.deps.clock.now();
    if (wait > 0) {
      this.#readWanted = createdSeq;
      this.#armRead(wait);
      return;
    }
    const previous = this.#readSeq;
    this.#readSeq = seq;
    this.#readAt = this.deps.clock.now();
    this.deps.api.markRead(this.id, createdSeq).then(
      () => {
        this.#readFailures = 0;
      },
      () => {
        // Более новая отметка уже ушла и покрывает эту.
        if (this.#readSeq !== seq) return;
        // Запрос не дошёл: номер возвращается, иначе та же отметка больше не отправится,
        // а лента зовёт её снова только на новой записи.
        this.#readSeq = previous;
        this.#readFailures += 1;
        // Закрытый чат сам не повторяет: отметка уйдёт, когда владелец в него вернётся.
        if (!this.#sub) return;
        this.#readWanted ??= createdSeq;
        this.#armRead(this.#readAt + this.#readPause() - this.deps.clock.now());
      },
    );
  }

  /** Обычная пауза между отметками — две секунды; после отказов она растёт до минуты. */
  #readPause(): number {
    if (this.#readFailures === 0) return 2000;
    return Math.min(60_000, 2000 * 2 ** (this.#readFailures - 1));
  }

  #armRead(wait: number): void {
    this.#readTimer ??= this.#later(() => {
      this.#readTimer = null;
      const wanted = this.#readWanted;
      this.#readWanted = null;
      if (wanted) this.markRead(wanted);
    }, wait);
  }

  /** Хаб принял запрос сжатия: идущее состояние видно сразу, не дожидаясь агента. */
  noteCompactionRequested(after = this.cursor): void {
    // Пока шёл ответ HTTP, ручное сжатие могло уже закончиться. Другие события
    // тоже двигают курсор, поэтому сверяем именно начало эпизода сжатия.
    if (after !== null) {
      for (const { compaction, seq } of this.#compactions.values()) {
        if (compaction.trigger === "manual" && this.#currentEpisode(compaction.id) && cmpSeq(seq, after) > 0) return;
      }
    }
    this.compactRequested = true;
    this.#compactAfter = after;
    this.#compactExecution = this.execution?.execution_id;
    this.#compactTimer?.();
    this.#compactTimer = this.#later(() => {
      this.#compactTimer = null;
      this.compactRequested = false;
    }, COMPACT_REQUEST_TTL_MS);
  }

  #currentEpisode(id: string): boolean {
    // История без события не указывает исполнение. Для неё остаётся проверка по курсору.
    return !this.#episodeExecutions.has(id) ||
      this.#episodeExecutions.get(id) === (this.execution?.execution_id ?? null);
  }

  #settleCompactRequest(): void {
    this.#compactTimer?.();
    this.#compactTimer = null;
    this.#compactAfter = null;
    this.#compactExecution = undefined;
    this.compactRequested = false;
  }

  /** Единое место слияния сведений об эпизоде сжатия из событий, истории и снимков. */
  #rememberCompaction(incoming: CompactionModel, seq: string): { compaction: CompactionModel; seq: string } {
    const known = this.#compactions.get(incoming.id);
    const compaction = known ? mergeCompactionModel(known.compaction, incoming) : incoming;
    // Начало эпизода всегда раньше финиша: история уточняет место строки, пришедшей одним финишем.
    const order = known ? (cmpSeq(known.seq, seq) <= 0 ? known.seq : seq) : seq;
    const record = { compaction, seq: order };
    this.#compactions.set(incoming.id, record);
    return record;
  }

  /** Снимок заменяет пропущенные события: эпизод после запроса или мёртвое исполнение его закрывают. */
  #reconcileCompactRequest(items: HistoryItem[]): void {
    if (!this.compactRequested) return;
    const after = this.#compactAfter;
    const episode = items.some(
      (item) => item.kind === "compaction" && item.trigger === "manual" && this.#currentEpisode(item.id) &&
        (after === null || cmpSeq(item.created_seq, after) > 0),
    );
    if (episode || this.#compactExecution !== this.execution?.execution_id ||
        (this.execution !== null && !executionLive(this.execution)))
      this.#settleCompactRequest();
  }

  #later(fn: () => void, ms: number): () => void {
    if (this.deps.clock.schedule) return this.deps.clock.schedule(fn, ms);
    const timer = setTimeout(fn, ms);
    return () => clearTimeout(timer);
  }

  async blockContent(blockId: string): Promise<AsyncIterable<BlockPage>> {
    const io = this.deps.blockIO;
    return (async function* () {
      let offset = 0;
      for (;;) {
        const page = await io.fetchContent(blockId, offset);
        yield page;
        const next = page.next_offset ?? page.offset + utf8Length(page.content);
        if (next <= offset || next >= page.total_bytes) break;
        offset = next;
      }
    })();
  }

  strip(): InputView[] {
    return [...this.inputs.values()].filter(
      (input) =>
        input.placement === "strip" ||
        (input.state === "cancelled" && input.stripUntil !== null),
    );
  }

  /**
   * Новое сообщение владельца. Если ничто не мешает уйти сразу, пузырь входит в ленту с первого
   * кадра; ожидающее за ходом, паузой или другим сообщением остаётся плашкой над полем ввода.
   */
  admitLocal(view: InputView): void {
    const free = this.#mayGoNow();
    this.inputs.set(view.key, view);
    this.ownSends += 1;
    if (!free) return;
    const input = this.inputs.get(view.key)!;
    input.optimistic = true;
    input.placement = "feed";
    this.#seat(input, LOCAL_SEQ);
  }

  /** Сообщение, которое не ушло и возвращается автору: пузырь исчезает вместе с записью. */
  discardLocal(key: string): void {
    this.inputs.delete(key);
    this.timeline.remove(`input:${key}`);
  }

  #mayGoNow(): boolean {
    if (this.timeline.tailDetached) return false;
    if (this.activity?.state !== "idle") return false;
    if (this.queue.queued > 0) return false;
    if (this.queue.pause_reasons.length > 0 || this.queue.hold_reasons.length > 0)
      return false;
    if (this.queue.run_slot && this.queue.run_slot !== "free") return false;
    return ![...this.inputs.values()].some((input) => ON_ITS_WAY.has(input.state));
  }

  /** Причина, по которой отправленное сообщение уже не уходит само: чужой ход или пауза. */
  #mustWait(input: InputView): boolean {
    const slot = this.queue.run_slot;
    const other =
      slot && slot !== "free"
        ? "running" in slot
          ? slot.running.input_id
          : slot.dispatching.input_id
        : null;
    return (
      this.queue.pause_reasons.length > 0 ||
      this.queue.hold_reasons.some((hold) => !OWN_HOLDS.has(reasonOf(hold))) ||
      (other !== null && other !== input.id)
    );
  }

  #seat(input: InputView, seq: string): void {
    this.timeline.upsert({
      kind: "input",
      key: `input:${input.key}`,
      seq,
      input,
    });
  }

  #demote(input: InputView): void {
    input.optimistic = false;
    input.placement = "strip";
    this.timeline.remove(`input:${input.key}`);
  }

  /** Пауза, пришедшая после отправки: отменить ввод можно только из полосы. */
  #demoteWaiting(): void {
    for (const input of this.inputs.values()) {
      if (input.optimistic && placeInput(input.state) === "strip" && this.#mustWait(input))
        this.#demote(input);
    }
  }

  #setQueueReasons(
    pauseReasons: unknown[],
    holdReasons?: unknown[],
    projection?: Pick<QueueSnapshot,
      "auto_resume_arm_revision" | "auto_resume_cancel_revision" | "manual_pi_pauses">,
  ): void {
    if (this.#autoResumeQueue.observe("arm", pauseReasons, projection?.auto_resume_arm_revision))
      this.autoResumeEpoch.arm++;
    this.queue.pause_reasons = pauseReasons;
    // Метки относятся только к массиву причин из того же снимка или события.
    this.queue.manual_pi_pauses = projection?.manual_pi_pauses;
    if (holdReasons !== undefined) {
      if (this.#autoResumeQueue.observe("cancel", holdReasons, projection?.auto_resume_cancel_revision))
        this.autoResumeEpoch.cancel++;
      this.queue.hold_reasons = holdReasons;
    }
  }

  #applyBatch(batch: AppliedEvent[]): void {
    for (const { event } of batch) {
      if (event.kind === "compaction_started" || event.kind === "compaction_finished") {
        // Страница задерживает строку, но не исход команды. К моменту повтора
        // пачки могло смениться исполнение или уйти ещё один запрос сжатия.
        const { id, trigger } = event.payload;
        if (event.execution_id || !this.#episodeExecutions.has(id))
          this.#episodeExecutions.set(id, event.execution_id ?? this.execution?.execution_id ?? null);
        // Без номера исполнения событие не подтверждает ключ конкретного запуска.
        if (trigger === "manual") intents.forget(compactScope(this.id, event.execution_id));
      }
      this.#take(event);
    }
  }

  #take(event: HubEvent): void {
    if (event.kind === "hidden") {
      this.hiddenCount += 1;
      return;
    }
    // Лента держит события, пока читают старое; панели задач ждать нечего, порядок даёт ревизия.
    if (event.kind === "todo_updated") {
      this.todos.apply(event.payload);
      return;
    }
    if (event.kind === "background_work_changed") {
      this.background.apply(event.payload.tasks);
      return;
    }
    // Сводка задач — вторичное состояние: она не входит в ленту и не начинает ход.
    if (event.kind === "session_jobs_changed") {
      if (event.payload.conversation_id === this.id) this.jobs = event.payload.jobs;
      return;
    }
    // Пока страница истории в пути, события ленты ждут её; остальное состояние живёт сразу.
    // Между запросами оторванное окно ничего не держит: новые строки только считаются и придут страницами.
    if (this.#holds > 0 && SHAPING.has(event.kind)) {
      if (this.#lost) return;
      this.#held.push(event);
      if (this.#held.length > MAX_HELD) {
        this.#held = [];
        this.#lost = true;
      }
      return;
    }
    this.#apply(event);
    this.#noteTurn();
  }

  #apply(event: HubEvent): void {
    // Индикатор уступает место самой строке. Ответ HTTP мог прийти уже во время удержания.
    if (this.compactRequested &&
        (event.kind === "compaction_started" || event.kind === "compaction_finished") &&
        event.payload.trigger === "manual" && this.#currentEpisode(event.payload.id) &&
        (this.#compactAfter === null || cmpSeq(event.scope_seq, this.#compactAfter) > 0))
      this.#settleCompactRequest();
    this.#dispatch(event);
    this.#markLive(event);
  }

  /** Лента субагента открыта: её блоки применяются сразу, пока лента разговора оторвана от хвоста. */
  watchLane(rootId: string): () => void {
    this.#lanes.set(rootId, (this.#lanes.get(rootId) ?? 0) + 1);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const left = (this.#lanes.get(rootId) ?? 1) - 1;
      if (left > 0) this.#lanes.set(rootId, left);
      else this.#lanes.delete(rootId);
      if (this.#lanes.size === 0) this.#laneLive.set([]);
    };
  }

  /** Записи блоков открытых лент, пришедших живыми, пока лента разговора оторвана от хвоста. */
  get laneLive(): TimelineEntry[] {
    return this.#laneLive.get();
  }

  #underOpenLane(start: string | null): boolean {
    let id = start;
    for (let depth = 0; id && depth < 64; depth += 1) {
      if (this.#lanes.has(id)) return true;
      id = this.blocks.get(id)?.parentId ?? null;
    }
    return false;
  }

  #flushHeld(): void {
    const events = this.#held.splice(0);
    // Финиш сжатия может начать новый запрос посреди пачки. Остальные
    // события должны дождаться его так же, как при обычной доставке.
    for (const event of events) this.#take(event);
  }

  /** Начался новый ход: прерывание прошлого хода больше не его итог. */
  #noteTurn(): void {
    const live = turnIsLive(this.activity, this.queue.run_slot);
    const started = live && !this.#turnLive;
    this.#turnLive = live;
    if (!started || !this.interrupt) return;
    // Фаза того же хода (ожидание разрешения и обратно) новым ходом не считается.
    const input = slotInput(this.queue.run_slot);
    if (input !== null && input === this.#interruptInput) return;
    const command = this.interrupt.command_id;
    if (typeof command === "string") this.#interruptDismissed.add(command);
    this.interrupt = null;
    this.#interruptInput = null;
  }


  #dispatch(event: HubEvent): void {
    const kind = event.kind as string;
    switch (kind) {
      case "hidden":
        this.hiddenCount += 1;
        return;
      case "input_queued":
        this.#queued(event);
        return;
      case "input_state_changed":
        this.#inputState(event);
        return;
      case "block_started":
      case "block_delta":
      case "block_final":
      case "block_incomplete":
        this.#block(event);
        return;
      case "block_file_attached":
        if (event.kind === "block_file_attached") this.#attachFile(event.payload);
        break;
      case "block_media_attached":
        if (event.kind === "block_media_attached")
          this.#attachMedia(event.payload);
        return;
      case "run_finished":
        if (event.kind === "run_finished") {
          this.execution = {
            ...(this.execution ?? {}),
            last_run: event.payload,
          };
          this.#noteRunFinished(event);
        }
        return;
      case "run_cost_updated":
        if (event.kind === "run_cost_updated") {
          this.#costStamp.set(event.payload.run_id, ++this.#costClock);
          this.runCosts.set(event.payload.run_id, event.payload);
        }
        return;
      case "phase_changed":
        if (event.kind === "phase_changed") {
          this.phase = { ...event.payload };
          this.#phaseSeq = event.scope_seq;
          this.#phaseSettled = false;
          const phase = (event.payload as { phase?: unknown }).phase;
          if (
            this.inlineLive &&
            (phase === "generating" ||
              phase === "running_tool" ||
              phase === "context_maintenance" ||
              phase === "awaiting_permission" ||
              phase === "awaiting_answer")
          ) {
            this.dismissInlineLive();
          }
          this.#maybeLiveCheck();
        }
        return;
      case "context_changed":
        if (event.kind === "context_changed") {
          const owner = typeof event.execution_id === "string" ? event.execution_id : null;
          const current =
            typeof this.execution?.execution_id === "string"
              ? this.execution.execution_id
              : this.#contextExecution;
          // Поздний замер прежнего исполнения не воскрешает его контекст под новым.
          if (owner === null || current === null || owner === current) {
            const tokens = event.payload.tokens;
            this.context =
              typeof tokens === "number"
                ? {
                    tokens,
                    window:
                      typeof event.payload.window_tokens === "number"
                        ? event.payload.window_tokens
                        : null,
                  }
                : null;
            this.#contextExecution = owner ?? current;
            if (this.#contextExecution !== null) this.#contextUnattributed = false;
          }
        }
        return;
      case "compaction_finished":
        if (event.kind === "compaction_finished") {
          const id = event.payload.id;
          const existing = this.timeline.entries.find(
            (entry) => entry.kind === "compaction" && entry.compaction.id === id,
          );
          const remembered = this.#compactions.get(id);
          const base =
            existing?.kind === "compaction" ? existing.compaction : remembered?.compaction;
          if (!base || base.ok === null) {
            // Фаза context_maintenance, стоявшая до этого финиша, уже исполнена; новая
            // фаза придёт отдельным phase_changed и снова включит ожидание.
            if (
              this.#currentEpisode(id) &&
              (this.phase as { phase?: string } | null)?.phase === "context_maintenance" &&
              (this.#phaseSeq === null || cmpSeq(this.#phaseSeq, event.scope_seq) <= 0)
            ) {
              this.#phaseSettled = true;
            }
            const at = Date.parse(event.committed_at);
            const trigger =
              typeof event.payload.trigger === "string" && event.payload.trigger
                ? event.payload.trigger
                : base?.trigger ?? "auto";
            const candidate: CompactionModel = {
              id,
              trigger,
              preTokens: base?.preTokens ?? null,
              ok: event.payload.ok === true,
              createdAt: base && Number.isFinite(base.createdAt) ? base.createdAt : at,
              finishedAt: at,
              rewoundBy: base?.rewoundBy,
            };
            const seq = remembered?.seq ?? existing?.seq ?? event.scope_seq;
            const merged = this.#rememberCompaction(candidate, seq);
            // Знакомая строка оседает на месте даже в оторванном окне; новый итог без старта
            // не добавляется в чужое окно, чтобы не менять читаемое место.
            if (existing || (!base && !this.timeline.tailDetached)) {
              this.timeline.upsert({
                kind: "compaction",
                key: `compaction:${id}`,
                seq: merged.seq,
                compaction: merged.compaction,
              });
            }
            if (!this.timeline.tailDetached) this.#refreshCompaction(id).catch(() => undefined);
          } else if (existing?.kind === "compaction") {
            this.#rememberCompaction(base, existing.seq);
          }
        }
        return;
      case "compaction_started":
        if (event.kind === "compaction_started") {
          if (this.#currentEpisode(event.payload.id)) this.#revokeLive();
          const id = event.payload.id;
          const key = `compaction:${id}`;
          const existing = this.timeline.entries.find(
            (entry) => entry.kind === "compaction" && entry.compaction.id === id,
          );
          const remembered = this.#compactions.get(id);
          const base =
            existing?.kind === "compaction" ? existing.compaction : remembered?.compaction;
          // История уже знает итог: запоздавший старт не возвращает анимацию.
          if (base && base.ok !== null) return;
          const at = Date.parse(event.committed_at);
          const trigger =
            typeof event.payload.trigger === "string" && event.payload.trigger
              ? event.payload.trigger
              : base?.trigger ?? "auto";
          if (!base) {
            const merged = this.#rememberCompaction(
              {
                id,
                trigger,
                preTokens: null,
                ok: null,
                createdAt: at,
                finishedAt: null,
              },
              event.scope_seq,
            );
            this.timeline.upsert({
              kind: "compaction",
              key,
              seq: merged.seq,
              compaction: merged.compaction,
            });
          } else if (existing?.kind === "compaction") {
            // Старт уже известен: не сдвигаем начало и не плодим вторую строку.
            const merged = this.#rememberCompaction(
              {
                ...base,
                trigger,
                createdAt: Number.isFinite(base.createdAt) ? base.createdAt : at,
                finishedAt: null,
              },
              remembered?.seq ?? existing.seq,
            );
            this.timeline.upsert({
              ...existing,
              seq: merged.seq,
              compaction: merged.compaction,
            });
          } else if (remembered) {
            // Строка вне текущего окна: помним старт, но не оживляем её отдельно.
            this.#rememberCompaction(
              {
                ...base,
                trigger,
                createdAt: Number.isFinite(base.createdAt) ? base.createdAt : at,
                finishedAt: null,
              },
              remembered.seq,
            );
          }
        }
        return;
      case "session_model_changed":
        if (event.kind === "session_model_changed") {
          this.timeline.upsert(
            modelChangeEntry(event.payload, event.scope_seq, event.committed_at),
          );
          if (this.inlineLive || this.#runFacts) this.#revokeLive();
        }
        return;
      case "session_branched":
        if (event.kind === "session_branched") {
          this.#noteBranch(event.payload.input_id);
          this.timeline.upsert(
            branchEntry(event.payload, event.scope_seq, event.committed_at),
          );
        }
        return;
      case "session_rewound":
        if (event.kind === "session_rewound") {
          this.#rewound(event.payload, event.scope_seq, event.committed_at);
          this.#revokeLive();
        }
        return;
      case "rewind_updated":
        if (event.kind === "rewind_updated") {
          this.#rewindUpdated(event.payload);
          this.#revokeLive();
        }
        return;
      case "queue_state_changed":
        if (event.kind === "queue_state_changed") {
          const queue = event.payload;
          this.#setQueueReasons(queue.pause_reasons, queue.hold_reasons, queue);
          this.queue.run_slot = queue.run_slot;
          this.#demoteWaiting();
          const blocked =
            queue.run_slot !== "free" ||
            queue.pause_reasons.length > 0 ||
            queue.hold_reasons.length > 0;
          if (blocked) {
            if (this.inlineLive || this.#runFacts) this.#revokeLive();
          } else {
            this.#maybeLiveCheck();
          }
        }
        return;
      case "queue_paused":
        this.queuePausedCount += 1;
        if (this.inlineLive || this.#runFacts) this.#revokeLive();
        return;
      case "queue_resumed":
        intents.forget(`continue:${this.id}`);
        if (event.kind === "queue_resumed") {
          const reasons = event.payload.pause_reasons;
          const previousMarkers = this.queue.manual_pi_pauses;
          // После пробуждения событие может повторять полный вид очереди без меток.
          const markers = previousMarkers !== undefined && samePauseReasons(this.queue.pause_reasons, reasons)
            ? previousMarkers
            : undefined;
          this.#setQueueReasons(reasons, undefined, { manual_pi_pauses: markers });
          this.#demoteWaiting();
        }
        return;
      case "execution_state_changed":
        if (event.kind === "execution_state_changed") {
          const p = event.payload;
          const incoming = typeof event.execution_id === "string" ? event.execution_id : null;
          const incomingGeneration = typeof p.generation === "number" ? p.generation : null;
          const currentGeneration = typeof this.execution?.generation === "number" ? this.execution.generation : null;
          const newExecution =
            (incoming !== null && incoming !== this.execution?.execution_id) ||
            (incomingGeneration ?? 0) > (currentGeneration ?? 0);
          // Запоздавшая смена состояния старого исполнения не откатывает новое.
          if (incomingGeneration === null || currentGeneration === null || incomingGeneration >= currentGeneration) {
            if (incoming !== null) {
              // Контекст прежнего исполнения под новым не показываем; тот же номер — прежний замер жив.
              const belongs =
                this.#contextExecution ??
                (typeof this.execution?.execution_id === "string" ? this.execution.execution_id : null);
              // Безымянный контекст снимка остановленного разговора новому исполнению не принадлежит.
              if ((belongs !== null && belongs !== incoming) || (this.#contextUnattributed && this.#contextExecution !== incoming))
                this.context = null;
              this.#contextExecution = incoming;
              this.#contextUnattributed = false;
            }
            this.execution = {
              ...this.execution,
              ...p,
              execution_id: event.execution_id ?? this.execution?.execution_id,
            };
            // Назначение и подтверждение воркера — часть факта исполнения, но показываются
            // отдельно от слова «работает»: старый частичный кадр того же поколения поля не стирает,
            // а новое поколение или другое исполнение без полей Go не наследует прежнюю квитанцию.
            if ("go_account" in p || "go_confirmed" in p || newExecution) {
              const d = (this.detail = { ...(this.detail ?? {}) });
              if ("go_account" in p) d.go_account = p.go_account || null;
              if ("go_confirmed" in p) d.go_confirmed = p.go_confirmed === true;
              else if (newExecution) d.go_confirmed = false;
            }
            // Исполнение кончилось: просьба о сжатии уже не исполнится.
            if (!executionLive(this.execution) || this.#compactExecution !== this.execution.execution_id)
              this.#settleCompactRequest();
            // Исход «Стоп» и «Продолжить» виден в потоке: потерянный ответ повторять незачем.
            intents.forget(`stop:${this.id}:`);
            intents.forget(`resume:${this.id}:`);
            if ((this.execution as { state?: unknown } | null)?.state !== "running") {
              if (this.inlineLive || this.#runFacts) this.#revokeLive();
            } else {
              this.#maybeLiveCheck();
            }
          }
        }
        return;
      case "conversation_settings_changed":
        if (event.kind === "conversation_settings_changed") {
          this.settings = {
            effective: event.payload.effective,
            pending: event.payload.pending,
            rev: event.payload.rev,
            rejected: event.payload.rejected ?? null,
          };
          if (this.inlineLive || this.#runFacts) this.#revokeLive();
        }
        return;
      case "conversation_updated":
        if (event.kind === "conversation_updated") {
          this.detail = { ...(this.detail ?? {}), ...event.payload };
          if ((event.payload as { trashed_at?: unknown }).trashed_at) this.#revokeLive();
        }
        return;
      case "crunch_changed":
        if (event.kind === "crunch_changed") {
          this.crunch = {
            enabled: event.payload.enabled,
            resume_text: event.payload.resume_text,
            reserve_override_until: event.payload.reserve_override_until,
            resume_pending: event.payload.resume_pending,
          };
        }
        return;
      case "crunch_held":
        if (event.kind === "crunch_held")
          this.crunch = {
            ...this.crunch,
            resume_pending: event.payload.resume_pending,
          };
        return;
      case "crunch_woken":
        if (event.kind === "crunch_woken")
          this.crunch = {
            ...this.crunch,
            resume_pending: event.payload.resume_pending,
          };
        return;
      case "limit_reached":
        if (event.kind === "limit_reached") this.#diagnose(event);
        return;
      case "alarm_changed":
        if (event.kind === "alarm_changed") {
          const next = this.alarms.filter(
            (item) => item.alarm_id !== event.payload.alarm_id,
          );
          if (event.payload.state !== "cancelled") next.push(event.payload);
          if (!sameAlarms(this.alarms, next)) this.alarms = next;
        }
        return;
      case "routine_report_changed":
        if (event.kind === "routine_report_changed") this.routineReports.apply(event.payload);
        return;
      case "routine_report_dismissed":
        if (event.kind === "routine_report_dismissed") this.routineReports.dismiss(event.payload.report_id);
        return;
      case "spawn_queue_changed":
        if (event.kind === "spawn_queue_changed") {
          const item = event.payload as unknown as SpawnQueueItemView;
          const next = this.spawnQueue.filter((known) => known.id !== item.id);
          next.push(item);
          next.sort(queueOrder);
          if (!sameAlarms(this.spawnQueue, next)) this.spawnQueue = next;
        }
        return;
      case "nudge_changed":
        if (event.kind === "nudge_changed") {
          const payload = event.payload as NudgeRule & { detail?: string };
          this.nudge =
            payload.detail === "cleared" || payload.detail === "accepted"
              ? null
              : payload;
        }
        return;
      case "continuation_changed":
        if (event.kind === "continuation_changed") {
          const payload = event.payload as ContinuationView;
          this.continuation = payload.state === "idle" ? null : payload;
          if (this.continuation) this.#revokeLive();
        }
        return;
      case "prompt_suggestion_changed":
        if (event.kind === "prompt_suggestion_changed")
          this.promptSuggestion = event.payload.suggestion?.text ?? null;
        return;
      case "suggestion_consent_changed":
        if (event.kind === "suggestion_consent_changed") {
          this.noteSuggestionConsent(event.payload);
        }
        return;
      case "goal_changed":
        if (event.kind === "goal_changed") {
          this.goal = event.payload.goal as components["schemas"]["GoalView"] | null;
          if (this.goal) this.#revokeLive();
        }
        return;
      case "draft_changed":
        if (event.kind === "draft_changed") {
          this.draft = {
            text: event.payload.text,
            attachment_ids: event.payload.attachment_ids,
            revision: event.payload.revision,
            updated_at: null,
            device_id: event.payload.device_id,
          };
          this.draftSerial += 1;
          // Подстановка сама меняет черновик: только эхо своего устройства не считается чужой правкой.
          const live = this.inlineLive;
          const own = !!this.deps.deviceId && event.payload.device_id === this.deps.deviceId;
          const inserted =
            !!live &&
            this.#insertPending &&
            own &&
            event.payload.revision > live.insert.empty_revision &&
            event.payload.text === live.text &&
            (event.payload.attachment_ids ?? []).length === 0;
          if (!inserted && live) this.dismissInlineLive();
        }
        return;
      case "scheduled_changed":
        if (event.kind === "scheduled_changed") {
          const next = this.scheduled.filter(
            (item) => item.id !== event.payload.id,
          );
          next.push(event.payload as ScheduledMessage);
          this.scheduled = next;
          if (this.inlineLive || this.#runFacts) this.#revokeLive();
        }
        return;
      case "attachment_state_changed":
        if (event.kind === "attachment_state_changed") {
          const prev = this.attachments.get(event.payload.attachment_id) ?? {};
          const next: Record<string, unknown> = {
            ...prev,
            ...(event.payload as unknown as Record<string, unknown>),
          };
          this.attachments.set(event.payload.attachment_id, next);
          for (const input of this.inputs.values()) {
            for (let i = 0; i < input.attachments.length; i++) {
              if (
                input.attachments[i]?.attachment_id ===
                event.payload.attachment_id
              ) {
                const current = input.attachments[i]!;
                input.attachments[i] = {
                  attachment_id: event.payload.attachment_id,
                  name:
                    typeof next.name === "string" ? next.name : current.name,
                  mime:
                    typeof next.mime === "string" ? next.mime : current.mime,
                  size:
                    typeof next.size === "number" ? next.size : current.size,
                  sha256:
                    typeof next.sha256 === "string"
                      ? next.sha256
                      : current.sha256,
                  image:
                    typeof next.image === "boolean"
                      ? next.image
                      : current.image,
                };
              }
            }
          }
        }
        return;
      case "derived_changed":
        if (event.kind === "derived_changed") {
          this.activity = { ...event.payload.activity };
          this.queue.queued = event.payload.queue.queued;
          if ("snoozed_until" in event.payload && this.detail) {
            this.detail = { ...this.detail, snoozed_until: event.payload.snoozed_until ?? null };
          }
          const settings = event.payload.settings;
          // Конкретная модель приходит с первым блоком хода: шапка узнаёт её без перечитывания.
          if (this.detail && (settings.model_resolved ?? null) !== (this.detail.model_resolved ?? null)) {
            this.detail = { ...this.detail, model: settings.model, model_resolved: settings.model_resolved ?? null };
          }
          // Прежнее разрешение меняется и без смены самой модели: поля нет — сравнивать не с чем.
          if (this.detail) {
            const change = settings.model_change ?? null;
            const known = (this.detail.model_change ?? null) as typeof change;
            if (change?.previous !== known?.previous || change?.direction !== known?.direction) {
              this.detail = { ...this.detail, model_change: change };
            }
          }
          if (this.inlineLive && this.activity?.state !== "idle") this.dismissInlineLive();
          this.#maybeLiveCheck();
        }
        return;
      case "interrupt_state_changed":
        if (event.kind === "interrupt_state_changed") {
          // Запросы прерванного хода закрывает машина, и на каждый приходит request_closed.
          // Сами их не закрываем: одобрение запуска, предложение настройки и облачное окно
          // к ходу не привязаны, хаб их при прерывании не трогает.
          const command = event.payload.command_id;
          if (typeof command === "string" && this.#interruptDismissed.has(command)) return;
          const previous = this.interrupt?.command_id;
          if (command !== previous) this.#interruptInput = slotInput(this.queue.run_slot);
          this.interrupt = { ...event.payload };
          this.#revokeLive();
        }
        return;
      case "request_opened":
        this.requests.applyOpened(event);
        this.#placeRequest(event);
        this.#revokeLive();
        return;
      case "request_closed":
        this.requests.applyClosed(event);
        return;
      case "request_decided":
        this.requests.applyDecided(event);
        return;
      case "request_transmitting":
        this.requests.applyTransmitting(event);
        return;
      case "secret_request_changed":
        if (event.kind === "secret_request_changed") {
          const view = event.payload as SecretRequestView;
          if (this.secretRequests.apply(view, event.scope_seq))
            this.#placeSecretRequest(view, event.scope_seq);
          if ((view as { state?: unknown }).state === "open") this.#revokeLive();
        }
        return;
      case "block_conflicting_final":
      case "adapter_diagnostic":
      case "state_divergence":
      case "block_checksum_mismatch":
        this.#diagnose(event);
        return;
      case "block_revision_gap": {
        this.#diagnose(event);
        // Диагностика уточняет знание о полноте тела, но транспорт не меняет:
        // состояние, sawGap и догрузка остаются прежними, карточкам путь закрыт до подтверждённого тела.
        const blockId = (event.payload as { block_id?: unknown } | null)?.block_id;
        if (typeof blockId === "string") {
          const known = this.blocks.get(blockId);
          if (known) known.revisionGap = true;
        }
        return;
      }
      default:
        this.unknownKinds += 1;
    }
  }

  #rewound(facts: RewindFacts, seq: string, at: string): void {
    const rewind = this.rewinds.ingest(facts, seq, Date.parse(at));
    this.detail = {
      ...(this.detail ?? {}),
      active_rewind: { id: rewind.id, state: rewind.state },
    };
    if (this.goal?.rewound_by === null)
      this.goal = { ...this.goal, rewound_by: rewind.id };
    this.todos.retire(rewind.id);
    this.#remarkLoaded();
    this.timeline.upsert({ kind: "rewind", key: `rewind:${rewind.id}`, seq, rewind });
  }

  #rewindUpdated(change: {
    id: string;
    state: "dispatched" | "seeded" | "undone";
    excerpt_bytes?: number;
    truncated?: boolean;
  }): void {
    this.rewinds.advance(change.id, change.state, change);
    const active = this.detail?.active_rewind as
      | components["schemas"]["ActiveRewindView"]
      | null
      | undefined;
    if (this.detail && active !== undefined) {
      const next =
        change.state === "dispatched" && (active === null || active.id === change.id)
          ? { id: change.id, state: change.state }
          : active?.id === change.id
            ? null
            : active;
      this.detail = { ...this.detail, active_rewind: next };
    }
    if (change.state !== "undone") return;
    this.todos.restore(change.id);
    if (this.goal?.rewound_by === change.id)
      this.goal = { ...this.goal, rewound_by: null };
    // Отмена возвращает прежнюю родную сессию, а в ней откаченное сообщение было принято.
    this.turnRecorded = true;
    this.#remarkLoaded();
  }

  /** Новый откат или отмена меняют отметки уже загруженного; остальное приносят страницы и события. */
  #remarkLoaded(): void {
    const rewinds = this.rewinds;
    if (rewinds.items.size === 0) return;
    for (const rewind of rewinds.items.values())
      rewind.rewoundBy = rewinds.remark(rewind.createdSeq, rewind.rewoundBy);
    for (const block of this.blocks.values())
      if (block.createdSeq !== "0")
        block.rewoundBy = rewinds.remark(block.createdSeq, block.rewoundBy);
    for (const input of this.inputs.values())
      if (input.feedSeq) input.rewoundBy = rewinds.remark(input.feedSeq, input.rewoundBy);
    this.timeline.replace((entry) => {
      if (entry.kind === "request")
        entry.request.rewoundBy = rewinds.remark(entry.seq, entry.request.rewoundBy);
      else if (entry.kind === "compaction") {
        const mark = rewinds.remark(entry.seq, entry.compaction.rewoundBy);
        if (mark !== (entry.compaction.rewoundBy ?? null))
          return { ...entry, compaction: { ...entry.compaction, rewoundBy: mark } };
      } else if (entry.kind === "model_change") {
        const mark = rewinds.remark(entry.seq, entry.change.rewoundBy);
        if (mark !== (entry.change.rewoundBy ?? null))
          return { ...entry, change: { ...entry.change, rewoundBy: mark } };
      } else if (entry.kind === "branch") {
        const mark = rewinds.remark(entry.seq, entry.branch.rewoundBy);
        if (mark !== (entry.branch.rewoundBy ?? null))
          return { ...entry, branch: { ...entry.branch, rewoundBy: mark } };
      }
      return entry;
    });
  }

  /** Живое событие о скрытой записи несёт отметку само, например запоздалый вывод прежнего процесса. */
  #markLive(event: HubEvent): void {
    const payload = event.payload as {
      rewound_by?: string;
      block_id?: string;
      request_id?: string;
      input_id?: string;
      id?: string;
    };
    const mark = payload.rewound_by;
    if (!mark || this.rewinds.undone(mark)) return;
    const kind = event.kind as string;
    if (kind.startsWith("block_")) {
      const block = this.blocks.get(payload.block_id ?? "");
      if (block) block.rewoundBy = mark;
    } else if (kind.startsWith("request_")) {
      const request = this.requests.items.get(payload.request_id ?? "");
      if (request) request.rewoundBy = mark;
    } else if (kind === "input_state_changed") {
      for (const input of this.inputs.values())
        if (input.id === payload.input_id) input.rewoundBy = mark;
    } else {
      this.timeline.replace((entry) => {
        if (entry.kind === "compaction" && entry.compaction.id === payload.id && entry.compaction.rewoundBy !== mark)
          return { ...entry, compaction: { ...entry.compaction, rewoundBy: mark } };
        if (entry.kind === "model_change" && entry.change.id === payload.id && entry.change.rewoundBy !== mark)
          return { ...entry, change: { ...entry.change, rewoundBy: mark } };
        return entry;
      });
    }
  }

  /** Место в ленте запрос получает сразу: туда он и перейдёт, когда владелец ответит. */
  #placeRequest(event: HubEvent): void {
    if (event.kind !== "request_opened") return;
    const request = this.requests.items.get(event.payload.request_id);
    if (!request) return;
    this.timeline.upsert({
      kind: "request",
      key: `request:${request.id}`,
      seq: event.scope_seq,
      request,
    });
  }

  /**
   * Карточка секрета встаёт по `created_at`: событие создания даёт номер сразу,
   * а список без события ищет ближайшую запись ленты по времени.
   */
  #placeSecretRequest(view: SecretRequestView, anchor?: string): void {
    const seq = this.secretRequests.anchorOf(view.id) ?? anchor ?? this.#secretAnchor(view.created_at);
    this.secretRequests.setAnchor(view.id, seq);
    this.timeline.upsert({
      kind: "secret_request",
      key: `secret_request:${view.id}`,
      seq,
      view,
    });
  }

  #placeSecretRequests(): void {
    for (const view of this.secretRequests.items.values()) this.#placeSecretRequest(view);
  }

  #secretAnchor(createdAt: string): string {
    const at = Date.parse(createdAt);
    if (!Number.isFinite(at)) return this.timeline.newestSeq() ?? "0";
    let seq = "0";
    for (const entry of this.timeline.entries) {
      if (entry.kind === "input" && entry.input.placement !== "feed") continue;
      if (entry.kind === "request") continue;
      const stamp =
        entry.kind === "block"
          ? entry.block.createdAt
          : entry.kind === "compaction"
            ? entry.compaction.createdAt
            : entry.kind === "model_change"
              ? entry.change.createdAt
              : entry.kind === "branch"
              ? entry.branch.createdAt
              : entry.kind === "rewind"
              ? entry.rewind.createdAt
              : entry.kind === "input"
              ? entry.input.createdAt
              : Date.parse(entry.view.created_at);
      if (!stamp || stamp > at) continue;
      seq = entry.seq;
    }
    return seq;
  }

  #diagnose(item: unknown): void {
    this.diagnostics.push(item);
    if (this.diagnostics.length > MAX_DIAGNOSTICS)
      this.diagnostics.splice(0, this.diagnostics.length - MAX_DIAGNOSTICS);
  }

  #attachFile(payload: {
    block_id: string;
    attachment_id: string;
    name: string;
    mime: string;
    size: number;
    title: string;
    note: string;
    width: number | null;
    height: number | null;
  }): void {
    const block = this.blocks.get(payload.block_id);
    if (!block) return;
    const next = block.files.map((item) => ({ ...item }));
    const found = next.find((item) => item.attachment_id === payload.attachment_id);
    const file = {
      attachment_id: payload.attachment_id,
      name: payload.name,
      mime: payload.mime,
      size: payload.size,
      title: payload.title,
      note: payload.note,
      width: payload.width,
      height: payload.height,
    };
    if (found) Object.assign(found, file);
    else next.push(file);
    block.files = next;
  }

  #attachMedia(payload: {
    block_id: string;
    media_id: string;
    mime: string;
    width: number | null;
    height: number | null;
  }): void {
    const block = this.blocks.get(payload.block_id);
    if (!block) return;
    const next = block.media.map((item) => ({ ...item }));
    const found = next.find((item) => item.media_id === payload.media_id);
    const ready = {
      media_id: payload.media_id,
      mime: payload.mime,
      width: payload.width ?? 1,
      height: payload.height ?? 1,
      ready: true,
    };
    if (found) Object.assign(found, ready);
    else next.push(ready);
    block.media = next;
  }

  #block(event: HubEvent): void {
    const blockId =
      "block_id" in event.payload && typeof event.payload.block_id === "string"
        ? event.payload.block_id
        : null;
    const freshBlock = blockId !== null && !this.blocks.has(blockId);
    const effects = applyBlockEvent(this.blocks, event);
    this.#sync.handle(effects);
    for (const effect of effects)
      if (effect.type === "diag") this.#diagnose(effect);
    if (blockId !== null && this.blocks.has(blockId)) {
      this.#touchLive(`block:${blockId}`);
      if (
        freshBlock &&
        (event.kind === "block_started" ||
          event.kind === "block_final" ||
          event.kind === "block_incomplete")
      )
        this.#markLiveBlock(blockId);
    }
    if (event.kind === "block_delta") {
      this.deltaMarks.push(event.committed_at_from);
      if (this.deltaMarks.length > MAX_DELTA_MARKS)
        this.deltaMarks.splice(0, this.deltaMarks.length - MAX_DELTA_MARKS);
      this.deltaSerial += 1;
    }
    if (event.kind === "block_started") {
      const block = this.blocks.get(event.payload.block_id);
      if (block) {
        const entry: TimelineEntry = {
          kind: "block",
          key: `block:${block.id}`,
          seq: block.createdSeq,
          block,
        };
        this.timeline.upsert(entry);
        if (
          this.timeline.tailDetached &&
          this.#underOpenLane(event.payload.parent_block_id)
        )
          this.#laneLive.set([...this.#laneLive.get(), entry]);
      }
      // Свежий ход начался на глазах: только его завершение может дать живое предложение.
      if (
        freshBlock &&
        this.#isMainTextStart(event) &&
        this.#inlineVisible &&
        this.#freshForLive(Date.parse(event.committed_at))
      ) {
        this.#armLive(Date.parse(event.committed_at));
      }
    }
    if (event.kind === "block_final") {
      // Тело могло догружаться: смотрим блок после того, как поток собрал финал.
      void this.#sync.settled.then(() => {
        this.scanInlineProjections();
        this.#maybeLiveCheck();
      });
    }
  }

  /** Запись впервые пришла живым событием, пока разговор видим: свидетельство для появления. */
  #markLiveRecord(key: string): void {
    if (typeof document !== "undefined" && document.hidden) return;
    this.liveArrivalSerial += 1;
    this.#liveArrived.delete(key);
    this.#liveArrived.set(key, this.liveArrivalSerial);
    while (this.#liveArrived.size > LIVE_TRACK_LIMIT) {
      const oldest = this.#liveArrived.keys().next().value;
      if (oldest === undefined) break;
      this.#liveArrived.delete(oldest);
    }
  }

  #markLiveBlock(blockId: string): void {
    this.#markLiveRecord(`block:${blockId}`);
  }

  #markLiveInput(key: string): void {
    this.#markLiveRecord(`input:${key}`);
  }

  #touchLive(key: string): void {
    if (typeof document !== "undefined" && document.hidden) return;
    this.#liveTouched.delete(key);
    this.#liveTouched.add(key);
    while (this.#liveTouched.size > LIVE_TRACK_LIMIT) {
      const oldest = this.#liveTouched.values().next().value;
      if (oldest === undefined) break;
      this.#liveTouched.delete(oldest);
    }
  }

  #queued(event: HubEvent): void {
    if (event.kind !== "input_queued") return;
    const payload = event.payload;
    this.#revokeLive();
    this.#armed = false;
    // Задержанный input_queued идёт раньше своего же RunFinished в порядке scope_seq:
    // факты уже записанного конца этого ввода не стираются, чужого хода — стираются.
    if (this.#runFacts?.inputId !== payload.input_id) {
      this.#runFacts = null;
      this.#liveCheckKey = null;
    }
    const existing =
      this.inputs.get(payload.idempotency_key) ??
      freshInput(payload.idempotency_key, "", this.deps.clock.now());
    existing.id = payload.input_id;
    existing.origin = payload.origin ?? null;
    this.#takeContent(existing, payload.content as HistoryInput["content"]);
    const rawContent =
      (payload.content as Array<Partial<AttachmentRef> & { type: string }> | undefined) ?? [];
    const attBlocks = rawContent.filter(
      (b) => b.type === "attachment" && typeof b.attachment_id === "string",
    );
    if (attBlocks.length > 0) {
      existing.attachments = attBlocks.map((b) => {
        const id = b.attachment_id!;
        const registered = this.attachments.get(id) ?? {};
        const prior = existing.attachments.find((a) => a.attachment_id === id);
        // Событие готовности вложения может не нести имени: известное раньше не затирается пустым.
        const text = (key: "name" | "mime" | "sha256"): string => {
          const known = [registered[key], prior?.[key], b[key]].find(
            (value) => typeof value === "string" && value !== "",
          );
          return typeof known === "string" ? known : "";
        };
        const size = [registered.size, prior?.size, b.size].find(
          (value) => typeof value === "number" && value > 0,
        );
        return {
          attachment_id: id,
          name: text("name"),
          mime: text("mime"),
          size: typeof size === "number" ? size : 0,
          sha256: text("sha256"),
          image: Boolean(registered.image ?? prior?.image ?? b.image),
        };
      });
    }
    existing.state = "queued";
    existing.marks = marksFor("queued");
    existing.localOnly = false;
    existing.createdSeq = payload.input_seq;
    this.inputs.set(existing.key, existing);
    const seated = this.inputs.get(existing.key)!;
    if (seated.optimistic && this.#mustWait(seated)) this.#demote(seated);
    else if (!seated.optimistic) {
      seated.placement = placeInput("queued");
      this.timeline.remove(`input:${seated.key}`);
    }
    this.deps.ops.settle(existing.key);
  }

  #inputState(event: HubEvent): void {
    if (event.kind !== "input_state_changed") return;
    const payload = event.payload;
    const input = [...this.inputs.values()].find(
      (item) => item.id === payload.input_id,
    );
    if (!input) return;
    const state = asState(payload.state);
    input.state = state;
    input.marks = marksFor(state);
    if (state === "accepted") {
      this.turnRecorded = true;
      if (this.inlineLive) this.dismissInlineLive();
    }
    input.attempt = payload.attempt ?? input.attempt;
    if (payload.retry_of) {
      input.retryOf = payload.retry_of;
      this.#splitBranch(input);
    }
    // Итог вливания не отклоняет ввод: причина не становится причиной отказа.
    if (payload.cause === "steer_requested") input.steer = "pending";
    else if (payload.cause === "steer_rejected" || payload.cause === "steer_deferred") input.steer = "returned";
    else if (state !== "queued") input.steer = undefined;
    if (payload.reason && input.steer === undefined) input.rejection = payload.reason;
    if (payload.cause === "cancel_requested") input.cancelRequested = true;
    if (typeof payload.revision === "number" && Number.isFinite(payload.revision)) {
      input.revision = Math.max(1, Math.floor(payload.revision));
    }
    if (payload.cause === "edited" && Array.isArray(payload.content)) {
      this.#takeContent(input, payload.content as HistoryInput["content"]);
      input.attachments = (payload.content as HistoryInput["content"])
        .filter(
          (b): b is Extract<HistoryInput["content"][number], { type: string }> & {
            attachment_id: string;
          } => b.type === "attachment" && typeof b.attachment_id === "string",
        )
        .map((b) => ({
          attachment_id: b.attachment_id,
          name: typeof b.name === "string" ? b.name : "",
          mime: typeof b.mime === "string" ? b.mime : "",
          size: typeof b.size === "number" ? b.size : 0,
          sha256: typeof b.sha256 === "string" ? b.sha256 : "",
          image: b.image === true,
        }));
    }
    const hadFeedSeq = input.feedSeq !== null;
    assignFeedSeq(input, state, event.scope_seq);
    if (state === "cancelled") {
      input.optimistic = false;
      input.placement = "strip";
      input.stripUntil = this.deps.clock.now() + 4000;
      this.timeline.remove(`input:${input.key}`);
      this.#armNote(input.key);
      return;
    }
    input.stripUntil = null;
    if (input.optimistic && placeInput(state) === "strip") {
      if (this.#mustWait(input)) this.#demote(input);
      return;
    }
    input.placement = placeInput(state);
    if (input.placement === "feed") input.optimistic = false;
    if (input.placement === "feed" && input.feedSeq) {
      this.timeline.upsert({
        kind: "input",
        key: `input:${input.key}`,
        seq: input.feedSeq,
        input,
      });
      if (!hadFeedSeq) this.#markLiveInput(input.key);
      this.#touchLive(`input:${input.key}`);
    } else this.timeline.remove(`input:${input.key}`);
  }

  /** close снимает таймеры заметок: при возврате просроченные убираются, остальные дожидаются срока. */
  #reviveNotes(): void {
    for (const input of [...this.inputs.values()]) {
      if (input.state !== "cancelled" || input.stripUntil === null) continue;
      const left = input.stripUntil - this.deps.clock.now();
      if (left > 0) this.#armNote(input.key, left);
      else this.inputs.delete(input.key);
    }
  }

  #armNote(key: string, ms = 4000): void {
    this.#noteTimers.get(key)?.();
    const drop = (): void => {
      this.#noteTimers.delete(key);
      const input = this.inputs.get(key);
      if (!input || input.state !== "cancelled") return;
      input.stripUntil = null;
      input.placement = "none";
      this.inputs.delete(key);
    };
    if (this.deps.clock.schedule)
      this.#noteTimers.set(key, this.deps.clock.schedule(drop, ms));
    else {
      const timer = setTimeout(drop, ms);
      this.#noteTimers.set(key, () => clearTimeout(timer));
    }
  }


  #applySnapshot(data: SnapshotData): void {
    // Снимок новее всего, что ждало страницу: повтор этих событий вернул бы старое.
    // Снимок мог уйти до выбора цели. Доводка уже забрала одноразовую
    // просьбу, а захват видимой строки сейчас вернул бы прежнее место.
    const started = data[snapshotNavigation] ?? this.navigation;
    const destination = started < this.navigation ? this.#destination : null;
    const reading = destination ? null : this.timeline.reader?.capture();
    if (!destination) {
      this.#holds = 0;
      this.beginNavigation();
    } else if (this.#compactionRefresh) {
      // Снимок заменяет и фоновый запрос, но поиск может ещё ждать свою страницу.
      this.#compactionRefresh = undefined;
      this.#holds -= 1;
    }
    this.#liveArrived.clear();
    this.#liveTouched.clear();
    this.#held = [];
    this.#lost = false;
    const prevExecution = this.execution;
    const prevExecutionId = typeof prevExecution?.execution_id === "string" ? prevExecution.execution_id : null;
    const prevGeneration = typeof prevExecution?.generation === "number" ? prevExecution.generation : null;
    const prevContextExecution = this.#contextExecution;
    const prevContextUnattributed = this.#contextUnattributed;
    if (data.detail) {
      this.detail = data.detail;
      this.turnRecorded = data.detail.turn_recorded === true;
      // Нет живого исполнения — хаб присылает null, а не пропускает поле.
      this.execution = (data.detail.execution as ChatExecution | null | undefined) ?? null;
      if (data.detail.activity)
        this.activity = data.detail.activity as Record<string, unknown>;
      {
        const previous = this.phase as { phase?: string } | null;
        const next = phaseOf(this.activity) as { phase?: string } | null;
        // Снимок с той же незакрытой фазой не воскрешает уже исполненную; смена фазы
        // из снимка — новая фаза, даже если история уже знает прошлые сжатия.
        if (next?.phase !== "context_maintenance" || previous?.phase !== "context_maintenance")
          this.#phaseSettled = false;
        this.phase = next;
        this.#phaseSeq = null;
      }
      this.interrupt = null;
      if (data.detail.settings) {
        const s = data.detail.settings as {
          effective?: unknown;
          pending?: unknown;
          rev?: number;
        };
        this.settings = {
          effective: s.effective ?? null,
          pending: s.pending ?? null,
          rev: s.rev ?? 0,
          rejected: null,
        };
      }
      if (data.detail.crunch) {
        const c = data.detail.crunch as {
          enabled?: boolean;
          resume_pending?: boolean;
          resume_text?: string | null;
          reserve_override_until?: string | null;
        };
        this.crunch = {
          enabled: Boolean(c.enabled),
          resume_pending: Boolean(c.resume_pending),
          resume_text: c.resume_text,
          reserve_override_until: c.reserve_override_until,
        };
      }
    }
    if (data.queue) {
      this.#setQueueReasons(data.queue.pause_reasons ?? [], data.queue.hold_reasons ?? [], data.queue);
      if (data.queue.run_slot) this.queue.run_slot = data.queue.run_slot;
    }
    if (data.scheduled) this.scheduled = data.scheduled;
    this.draft = data.draft ?? null;
    this.draftSerial += 1;
    this.promptSuggestion = data.prompt_suggestion?.text ?? null;
    this.goal = data.goal ?? null;
    if (data.alarms && !sameAlarms(this.alarms, data.alarms))
      this.alarms = data.alarms;
    if (data.nudge !== undefined) this.nudge = data.nudge ?? null;
    if (data.spawn_queue) {
      const next = data.spawn_queue.toSorted(queueOrder);
      if (!sameAlarms(this.spawnQueue, next)) this.spawnQueue = next;
    }
    if (data.nudge_events) this.nudgeEvents = data.nudge_events;
    if (data.continuation !== undefined) this.continuation = data.continuation ?? null;
    if (data.open_requests) this.requests.reconcileSnapshot(data.open_requests);
    // Решение, записанное до перезагрузки, ещё в журнале: карточка не должна снова стать открытой.
    this.requests.restoreQueued(this.deps.ops);
    // Секретные запросы приходят списком: история их не знает и событий прошлого не повторяет.
    void this.loadSecretRequests().catch(() => undefined);
    if (data.todos) this.todos.ingestSnapshot(data.todos);
    if (data.background) this.background.ingestSnapshot(data.background);
    if (data.jobs !== undefined) this.jobs = data.jobs ?? null;
    if (data.routine_reports) this.routineReports.ingestSnapshot(data.routine_reports);
    {
      const snapExecution = data.detail?.execution as ChatExecution | null | undefined;
      const snapId = typeof snapExecution?.execution_id === "string" ? snapExecution.execution_id : null;
      const snapGeneration = typeof snapExecution?.generation === "number" ? snapExecution.generation : null;
      // Снимок старше уже известного исполнения (гонка загрузки): свежий контекст он не затирает.
      const stale =
        snapId !== null &&
        prevExecutionId !== null &&
        snapId !== prevExecutionId &&
        snapGeneration !== null &&
        prevGeneration !== null &&
        snapGeneration < prevGeneration;
      if (stale) {
        this.execution = prevExecution;
      } else if (data.context !== undefined) {
        this.context = data.context
          ? { tokens: data.context.tokens, window: data.context.window_tokens ?? null }
          : null;
        if (snapId !== null) {
          this.#contextExecution = snapId;
          this.#contextUnattributed = false;
        } else if (data.detail) {
          // Живого исполнения нет: замер принадлежит законченному, какому именно — снимок не говорит.
          this.#contextExecution = null;
          this.#contextUnattributed = this.context !== null;
        }
      } else if (data.detail && snapId !== null) {
        // Поля контекста нет, а исполнение в снимке уже новое: прежний замер не его.
        const belongs = prevContextExecution ?? prevExecutionId;
        if ((belongs !== null && belongs !== snapId) || (prevContextUnattributed && this.context !== null))
          this.context = null;
        this.#contextExecution = snapId;
        this.#contextUnattributed = false;
      }
    }
    // Курсор подписки уже учтёт снимок. Опоздавшая страница поиска
    // не должна выбросить его хвост или перезаписать общие модели.
    if (this.#pendingAround) this.#pendingAround.snapshot = data.history;
    this.#takeRunCosts(data.history?.runs);
    const items = data.history?.items ?? [];
    this.#takeTail(data.history ?? { items }, true, reading, destination === "search");
    if (destination === "tail") {
      this.#tailReady?.();
      this.#tailReady = undefined;
    }
    if (data.queue?.queued) this.#adoptQueued(data.queue.queued);
    this.#dropLostsends(items, data.queue?.queued);
    this.#reconcileCompactRequest(items);
    // Снимок не оживляет живое предложение: даже самый свежий ход в нём — уже история.
    this.#clearLive();
    this.#armed = false;
    this.#runFacts = null;
    this.#liveCheckKey = null;
    this.#liveRevoked = false;
    this.#insertPending = false;
    this.scanInlineProjections();
    // Записи старше страницы снимка могли откатить или вернуть, пока чат не слушал.
    this.#remarkLoaded();
    // Снимок несёт готовые отметки задач нового хаба; прежнему нужен лишь забор по ревизии.
    if (this.rewinding && this.rewinds.latest) this.todos.retireRevision(this.rewinds.latest.id);
  }

  #takeTail(page: HistoryPage, snapshot = false, reading?: ReadingPosition | null, searching = false): void {
    const { items } = page;
    const floor = floorOf(items);
    const before = page.next_before;
    // Локальные и секретные записи не подтверждают стык с хвостом хаба.
    const window = this.timeline.entries.filter(isHistoryEntry);
    const older = floor ? window.filter((entry) => cmpSeq(entry.seq, floor) < 0) : [];
    // Явный null исключает записи до снимка. У старой страницы без поля
    // сохраняем проверенный стык, но не склеиваем окна через пропуск.
    const keepOlder =
      !this.timeline.tailDetached && floor !== null &&
      (older.length === 0 || (before !== null && older.length < window.length)) &&
      (!snapshot || older.every(terminalEntry));
    // Отменённый за время отсутствия откат не должен метить новые страницы.
    if (snapshot && !keepOlder) this.rewinds.items.clear();
    const persistent = this.timeline.entries.length - window.length;
    const separate = !keepOlder || persistent + older.length + items.length > this.timeline.maxLoaded;
    const outside = searching ? older.length > 0 : reading && floor && cmpSeq(reading.seq, floor) < 0;
    if (before && separate && outside) {
      // Снимок обновляет общие записи и состояние хода сразу. До успеха
      // around читаем прежнее окно отдельно, без склейки через пропуск.
      this.timeline.tailDetached = true;
      this.#entriesFrom(items, true);
      // Поиск сам ставит окно и доводит его до цели, в том числе если ответ уже пришёл.
      if (!reading) return;
      const navigation = this.navigation;
      this.restoring = this.#focusAround(reading.seq, navigation, reading)
        .catch(() => { /* Окно остаётся доступным для листания и возврата вниз. */ })
        .finally(() => {
          if (navigation === this.navigation) this.restoring = null;
        });
    } else {
      if (!keepOlder) {
        this.timeline.markReplaced();
        this.timeline.applyHistoryPage([], "tail");
      }
      if (!keepOlder || !older.length) {
        this.timeline.before = before ?? null;
        this.timeline.hasOlder = Boolean(before);
      }
      this.#ingest(items, "tail");
      if (reading && (!keepOlder || !this.timeline.entries.some((entry) => entry.key === reading.key)))
        this.#restorePosition(reading);
    }
  }

  #restorePosition(reading: ReadingPosition): void {
    const target = nearestPosition(this.timeline.entries, reading);
    if (target) this.timeline.reader?.restore(target);
  }

  /** Вводы без места в ленте есть только в очереди снимка: полоса сходится с ней в обе стороны. */
  #adoptQueued(queued: QueuedInput[]): void {    this.queue.queued = queued.length;
    const held = new SvelteSet(
      queued.map((view) => this.#inputFromHistory({ ...view, kind: "input" }).key),
    );
    for (const input of [...this.inputs.values()]) {
      const waiting = input.placement === "strip" || (input.optimistic && input.state === "queued");
      if (input.id && waiting && input.state !== "cancelled" && !held.has(input.key)) {
        this.inputs.delete(input.key);
        this.timeline.remove(`input:${input.key}`);
      }
    }
  }

  /**
   * Подтверждённый на хабе ввод без серверного id остался без `input_queued` (заморозка,
   * офлайн, длинная лента). Держать его «Сохраняется» навсегда нельзя: место в очереди и
   * странице снимка уже определено, а позднее событие заведёт запись заново.
   */
  #dropLostsends(items: HistoryItem[], queued: QueuedInput[] | undefined): void {
    const placed = new SvelteSet<string>();
    for (const item of items)
      if (item.kind === "input") placed.add(item.idempotency_key);
    for (const view of queued ?? []) placed.add(view.idempotency_key);
    for (const input of [...this.inputs.values()]) {
      if (input.id !== null || placed.has(input.key)) continue;
      if (this.deps.ops.ops.get(input.key)?.state !== "committed") continue;
      this.inputs.delete(input.key);
      this.timeline.remove(`input:${input.key}`);
    }
  }

  /**
   * Страница истории не затирает цену, которую событие принесло после начала её запроса:
   * `since` — значение часов событий цены в момент запроса.
   */
  #takeRunCosts(runs: RunCost[] | undefined, since?: number): void {
    for (const run of runs ?? []) {
      if (since !== undefined && (this.#costStamp.get(run.run_id) ?? 0) > since) continue;
      this.runCosts.set(run.run_id, run);
    }
  }

  #costClock = 0;
  /** Часы события цены по ходу: больше, чем у запроса истории, — событие новее страницы. */
  #costStamp = new SvelteMap<string, number>();

  #ingest(items: HistoryItem[], dir: "older" | "newer" | "tail"): void {
    this.timeline.applyHistoryPage(this.#entriesFrom(items, dir === "tail"), dir);
    this.scanInlineProjections();
  }

  #entriesFrom(items: HistoryItem[], wholesale: boolean): TimelineEntry[] {
    const entries: TimelineEntry[] = [];
    // Сначала строки откатов: по ним отмечаются записи страницы, прочитанные до отката.
    for (const item of items) {
      if (item.kind !== "rewind") continue;
      this.rewinds.ingest(item, item.created_seq, Date.parse(item.created_at), item.rewound_by ?? null);
    }
    for (const item of items) {
      if (item.kind === "rewind") {
        const rewind = this.rewinds.items.get(item.id)!;
        entries.push({ kind: "rewind", key: `rewind:${item.id}`, seq: item.created_seq, rewind });
      } else if (item.kind === "request") {
        const request = this.requests.ingestHistory(item);
        request.rewoundBy = this.rewinds.markOf(item.created_seq, item.rewound_by);
        entries.push({
          kind: "request",
          key: `request:${item.id}`,
          seq: item.created_seq,
          request,
        });
      } else if (item.kind === "block") {
        const block = this.#blockFromHistory(item, wholesale);
        entries.push({
          kind: "block",
          key: `block:${block.id}`,
          seq: block.createdSeq,
          block,
        });
      } else if (item.kind === "model_change") {
        const rewound_by = this.rewinds.markOf(item.created_seq, item.rewound_by);
        entries.push(modelChangeEntry({ ...item, rewound_by }, item.created_seq, item.created_at));
      } else if (item.kind === "branch") {
        this.#noteBranch(item.input_id);
        const rewound_by = this.rewinds.markOf(item.created_seq, item.rewound_by);
        entries.push(branchEntry({ ...item, rewound_by }, item.created_seq, item.created_at));
      } else if (item.kind === "compaction") {
        const remembered = this.#rememberCompaction(
          {
            id: item.id,
            trigger: item.trigger,
            preTokens: item.pre_tokens ?? null,
            ok: item.ok ?? null,
            createdAt: Date.parse(item.created_at),
            finishedAt:
              item.finished_at !== null && item.finished_at !== undefined
                ? Date.parse(item.finished_at)
                : null,
            rewoundBy: this.rewinds.markOf(item.created_seq, item.rewound_by),
          },
          item.created_seq,
        );
        entries.push({
          kind: "compaction",
          key: `compaction:${item.id}`,
          seq: remembered.seq,
          compaction: remembered.compaction,
        });
      } else if (item.kind === "input") {
        const input = this.#inputFromHistory(item);
        if (input.feedSeq && input.placement === "feed") {
          entries.push({
            kind: "input",
            key: `input:${input.key}`,
            seq: input.feedSeq,
            input,
          });
        }
      }
    }
    return entries;
  }

  #blockFromHistory(item: HistoryBlock, wholesale: boolean): BlockModel {
    let block = this.blocks.get(item.id);
    // Финал без начала создал модель наугад, текстом: вид, родителя и тело даёт только история.
    if (block?.provisional) {
      block = undefined;
      wholesale = true;
    }
    if (!block) {
      block = new BlockModel(item.id, item.block_kind);
      this.blocks.set(item.id, block);
    }
    block.parentId = item.parent_block_id ?? block.parentId;
    block.agent = item.agent ?? block.agent;
    block.model = item.model ?? block.model;
    block.toolName = item.tool_name ?? block.toolName;
    block.summary = item.summary ?? block.summary;
    block.approvedBy = item.approved_by ?? block.approvedBy;
    // Старая строка без поля и любой явный false оставляют текст неподтверждённым.
    block.mainAssistantText = item.main_assistant_text === true;
    block.inputCommandId = item.input_command_id ?? block.inputCommandId;
    block.createdSeq = item.created_seq;
    block.rewoundBy = this.rewinds.markOf(item.created_seq, item.rewound_by);
    block.createdAt = Date.parse(item.created_at);
    if (item.started_at) block.startedAt = Date.parse(item.started_at);
    else if (block.startedAt === null) block.startedAt = block.createdAt;
    if (item.finished_at) block.finishedAt = Date.parse(item.finished_at);
    if (item.media) {
      block.media = item.media.map((shot) => ({
        media_id: shot.media_id,
        mime: shot.mime,
        width: shot.width ?? 1,
        height: shot.height ?? 1,
        ready: shot.ready !== false,
      }));
    }
    if (item.files) {
      block.files = item.files.map((file) => ({
        attachment_id: file.attachment_id,
        name: file.name,
        mime: file.mime,
        size: file.size,
        title: file.title,
        note: file.note,
        width: file.width,
        height: file.height,
      }));
    }
    // У идущего вывода инструмента история отдаёт только начало, но ревизию всего текста:
    // следующая дельта легла бы прямо на это начало, и середина пропала бы.
    const prefixOnly = item.state === "streaming" && item.content_truncated;
    // Живое тело той же или более новой ревизии полнее начала из истории.
    const ahead =
      prefixOnly && block.state === "streaming" && block.body !== "" && block.rev >= item.rev;
    if (!ahead) block.truncated = item.content_truncated;
    // Известная дыра хаба: только строка не старше живого тела, иначе устаревший снимок её затёр бы.
    // Полный финал хаба (целое тело известной длины, без обрезки и причины неполноты) дыру подтверждает закрытой:
    // сама колонка revision_gap у хаба после канонического финала не сбрасывается.
    if (!ahead && item.rev >= block.rev) {
      const confirmed =
        item.state === "final" &&
        !item.content_truncated &&
        !item.incomplete_reason &&
        item.content_bytes === utf8Length(item.content);
      block.revisionGap = item.revision_gap === true && !confirmed;
    }
    block.contentBytes = item.content_bytes;
    const replace =
      !ahead &&
      (wholesale ||
        block.state === "streaming" ||
        block.state === "stale" ||
        block.body === "");
    if (replace) {
      // Тело из истории полнее прежнего: догрузка, начатая за него, уже не та, а ожидающие
      // дельты легли бы поверх нового тела и удвоили текст.
      ++block.ticket;
      block.pending.length = 0;
      block.body = item.content;
      block.bytes = utf8Length(item.content);
      block.rev = item.rev;
      block.text =
        item.block_kind === "tool_call" && item.state !== "final"
          ? (item.summary ?? "")
          : item.content;
    }
    // Счёт хаба идёт по всему тексту, а в истории лежит только его начало.
    block.lineCount = item.line_count ?? block.lineCount;
    if (
      item.state === "final" ||
      item.state === "incomplete" ||
      item.state === "streaming" ||
      item.state === "stale"
    ) {
      block.state = item.state;
    }
    block.incompleteReason = item.incomplete_reason ?? block.incompleteReason;
    if (replace && prefixOnly) {
      // Тело читается с хаба целиком; дельты до его прихода ждут в очереди блока.
      block.state = "stale";
      block.sawGap = true;
      this.#sync.handle([{ type: "refetch", blockId: block.id, fromBytes: 0 }]);
    }
    return block;
  }

  #inputFromHistory(item: HistoryInput): InputView {
    const state = asState(item.state);
    const input =
      this.inputs.get(item.idempotency_key) ??
      freshInput(
        item.idempotency_key,
        textOf(item.content),
        Date.parse(item.created_at),
      );
    input.id = item.id;
    input.retryOf = item.retry_of ?? null;
    this.#takeContent(input, item.content);
    input.attachments = item.attachments;
    input.state = state;
    input.revision = item.revision ?? 1;
    if (item.feed_seq || placeInput(state) !== "strip") input.optimistic = false;
    input.placement = input.optimistic ? "feed" : placeInput(state);
    input.marks = marksFor(state);
    input.localOnly = false;
    input.createdSeq = item.created_seq;
    input.createdAt = Date.parse(item.created_at);
    input.origin = item.origin ?? null;
    if (item.feed_seq) input.feedSeq = item.feed_seq;
    input.rewoundBy = input.feedSeq ? this.rewinds.markOf(input.feedSeq, item.rewound_by) : null;
    this.inputs.set(input.key, input);
    this.deps.ops.settle(input.key);
    // Лента держит ту же реактивную копию, что и карта: поздняя правка ввода видна в строке.
    return this.inputs.get(input.key)!;
  }

  #adoptSaving(): void {
    for (const op of this.deps.ops.ops.values()) {
      if (op.kind !== "input" || op.conversationId !== this.id) continue;
      if (op.state !== "saving" && op.state !== "unknown") continue;
      if (this.inputs.has(op.key)) continue;
      const { text, attachmentIds } = inputOfBody(op.body);
      this.inputs.set(
        op.key,
        freshInput(
          op.key,
          text,
          op.createdAt,
          attachmentIds.map(blankAttachment),
        ),
      );
    }
  }
}

/** Фаза хода в снимке есть только в показаниях активности. */
function phaseOf(activity: Record<string, unknown> | null): Record<string, unknown> | null {
  if (activity?.state !== "working") return null;
  const evidence = activity.evidence as
    | { phase?: unknown; tool_name?: unknown; summary?: unknown }
    | undefined;
  if (typeof evidence?.phase !== "string") return null;
  return {
    phase: evidence.phase,
    tool_name: evidence.tool_name ?? null,
    summary: evidence.summary ?? null,
  };
}

function visible(): boolean {
  return (
    typeof document === "undefined" || document.visibilityState !== "hidden"
  );
}

function seqOf(item: HistoryItem): string {
  if (item.kind === "input") return item.feed_seq || item.created_seq;
  return item.created_seq;
}

/**
 * Начало страницы истории. Незнакомая запись с номером тоже занимает место на странице,
 * а без номера о месте ничего не говорит и в расчёт не идёт.
 */
function floorOf(items: HistoryItem[]): string | null {
  return items.map(seqOf).filter(isSeq).sort(cmpSeq)[0] ?? null;
}

/** Стык подтверждает общая запись хаба. Соседние номера событий сами по себе его не доказывают. */
function joinSearchPage(page: HistoryPage, snapshot: HistoryPage): HistoryPage {
  const floor = floorOf(snapshot.items);
  const end = page.items.map(seqOf).filter(isSeq).sort(cmpSeq).at(-1);
  if (!floor || !end) return page;
  const shared = new Set(snapshot.items.map(seqOf).filter(isSeq));
  const runs = page.runs?.filter((run) => !snapshot.runs?.some((fresh) => fresh.run_id === run.run_id));
  if (!page.items.some((item) => shared.has(seqOf(item)))) {
    // Даже явный конец старой страницы мог устареть за время запроса.
    return { ...page, runs, next_after: page.next_after ?? (cmpSeq(end, floor) < 0 ? end : null) };
  }
  const last = [...shared].sort(cmpSeq).at(-1)!;
  const older = page.items.filter((item) => isSeq(seqOf(item)) && cmpSeq(seqOf(item), floor) < 0);
  const newer = page.items.filter((item) => isSeq(seqOf(item)) && cmpSeq(seqOf(item), last) > 0);
  return {
    items: [...older, ...snapshot.items, ...newer],
    next_before: older.length ? page.next_before : snapshot.next_before,
    next_after: newer.length ? page.next_after : snapshot.next_after,
    runs,
  };
}

/** Строка смены модели из истории и из события одинакова: у обоих есть все факты. */
function modelChangeEntry(
  facts: { id: string; previous: string; resolved: string; direction: ModelDirection; rewound_by?: string | null },
  seq: string,
  at: string,
): TimelineEntry {
  const { id, previous, resolved, direction } = facts;
  return {
    kind: "model_change",
    key: `model_change:${id}`,
    seq,
    change: { id, previous, resolved, direction, createdAt: Date.parse(at), rewoundBy: facts.rewound_by ?? null },
  };
}

/** Строка ветки из истории и из события одинакова, кроме места и времени. */
function branchEntry(
  facts: {
    id: string;
    source_conversation_id?: string | null;
    source_input_id?: string | null;
    source_title: string;
    input_id: string;
    base_commit?: string | null;
    rewound_by?: string | null;
  },
  seq: string,
  at: string,
): TimelineEntry {
  return {
    kind: "branch",
    key: `branch:${facts.id}`,
    seq,
    branch: {
      id: facts.id,
      sourceConversationId: facts.source_conversation_id ?? null,
      sourceInputId: facts.source_input_id ?? null,
      sourceTitle: facts.source_title,
      inputId: facts.input_id,
      baseCommit: facts.base_commit ?? null,
      createdAt: Date.parse(at),
      rewoundBy: facts.rewound_by ?? null,
    },
  };
}

function compactionTerminal(entry: Extract<TimelineEntry, { kind: "compaction" }>): boolean {
  return entry.compaction.ok !== null;
}

function terminalEntry(entry: TimelineEntry): boolean {
  if (entry.kind === "block")
    return entry.block.state === "final" || entry.block.state === "incomplete";
  if (entry.kind === "request") return !isDocked(entry.request);
  if (entry.kind === "secret_request") return true;
  if (entry.kind === "model_change") return true;
  if (entry.kind === "branch") return true;
  if (entry.kind === "rewind") return true;
  if (entry.kind === "compaction") return compactionTerminal(entry);
  return (
    entry.input.state === "accepted" ||
    entry.input.state === "rejected" ||
    entry.input.state === "cancelled" ||
    entry.input.state === "acceptance_unconfirmed"
  );
}
