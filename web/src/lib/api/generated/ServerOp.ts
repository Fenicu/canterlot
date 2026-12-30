export type ServerOp =
  | {
      op: "subscribed";
      id: string;
      scope: Scope;
      head: Seq;
    }
  | {
      op: "event";
      id: string;
      event:
        | InputQueued
        | InputStateChanged
        | QueueStateChanged
        | QueuePaused
        | ExecutionStateChanged
        | RunFinished
        | RunCostUpdated
        | InterruptStateChanged
        | BlockStarted
        | BlockDelta
        | BlockFinal
        | BlockIncomplete
        | AdapterDiagnostic
        | StateDivergence
        | BlockRevisionGap
        | BlockChecksumMismatch
        | BlockConflictingFinal
        | BlockMediaAttached
        | BlockFileAttached
        | ConversationCreated
        | ConversationUpdated
        | ConversationDeleted
        | BookmarkChanged
        | ConversationSettingsChanged
        | CrunchChanged
        | CrunchHeld
        | CrunchWoken
        | DerivedChanged
        | GroupChanged
        | ScheduledChanged
        | DraftChanged
        | PromptSuggestionChanged
        | SuggestionConsentChanged
        | AlarmChanged
        | RoutineReportChanged
        | RoutineReportDismissed
        | NudgeChanged
        | ContinuationChanged
        | RoutingPolicyChanged
        | SpawnWhitelistChanged
        | SpawnQueueChanged
        | PlanTaskChanged
        | GoalChanged
        | LimitsChanged
        | LimitsPairInvalidated
        | LimitsProvidersChanged
        | ProviderStatusChanged
        | LimitReached
        | AttachmentStateChanged
        | RequestOpened
        | RequestClosed
        | RequestDecided
        | RequestTransmitting
        | SecretRequestChanged
        | TodoUpdated
        | BackgroundWorkChanged
        | MachineAvailabilityChanged
        | MachineReportUpdated
        | MachineMetrics
        | MachineJournalStopsChanged
        | MachineWatchChanged
        | MachineLeaseChanged
        | JobChanged
        | SessionJobsChanged
        | MachineUpdate
        | HarnessLoginChanged
        | Hidden
        | PhaseChanged
        | Oversized
        | QueueResumed
        | InstructionPresetChanged
        | MessageSnippetChanged
        | CompactionStarted
        | CompactionFinished
        | SessionModelChanged
        | SessionBranched
        | SessionRewound
        | RewindUpdated
        | ContextChanged
        | ScheduleChanged
        | ScheduleRunChanged;
    }
  | {
      op: "resync_required";
      id: string;
      reason: "cursor_too_old" | "cursor_ahead";
      oldest_available_seq: Seq;
    }
  | {
      op: "lagged";
      id: string;
      cursor: Seq;
    }
  | {
      op: "unsubscribed";
      id: string;
    }
  | {
      op: "pong";
      t: number;
    }
  | {
      op: "error";
      id: string;
      code: "bad_scope" | "forbidden" | "too_many_subscriptions" | "bad_message";
    }
  | {
      op: "close";
      reason: "reauth" | "revoked";
    };
export type Scope = string;
export type Seq = string;
export type Uuid = string;
export type Time = string;
export type ContentBlock =
  | {
      type: "text";
      text: string;
    }
  | {
      type: "attachment";
      attachment_id: Uuid;
      name: string;
      mime: string;
      size: number;
      sha256: string;
      image: boolean;
    };
export type ModelDirection = "upgrade" | "downgrade" | "unknown";
export type PresetKind = "clean" | "owner" | "custom" | "nudge";

export interface InputQueued {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "input_queued";
  payload: {
    input_id: Uuid;
    input_seq: Seq;
    idempotency_key: string;
    state: "queued";
    content: ContentBlock[];
    origin?: InputOrigin | null;
  };
}
export interface InputOrigin {
  kind: "message" | "spawn" | "event" | "alarm" | "nudge" | "continuation";
  from?: Uuid;
  title?: string;
  harness?: string;
  model?: string;
  chain_depth: number;
  sha256?: string;
  sender_deleted?: boolean;
  event?: HubEvent;
}
export interface HubEvent {
  kind: string;
  state?: string;
  session_id?: Uuid;
  turns?: number;
  duration_ms?: number;
  working_ms?: number;
  tokens_in?: number;
  tokens_out?: number;
  commits?: HubCommit[];
  changed_files?: number;
  tests?: TestSummary[];
  answer?: string;
  answer_bytes?: number;
  answer_block_id?: Uuid;
  question?: string;
  phase?: string;
  last_event_at?: Time;
  process_alive?: boolean;
  cpu_busy?: boolean;
  reason?: string;
  provider?: string;
  window?: string;
  until?: Time;
  outcome?: string;
  worktree?: string;
  branch?: string;
  branch_kept?: boolean;
  decision?: string;
  request_id?: Uuid;
  child_id?: Uuid;
  closed?: boolean;
  detail?: string;
  nudges?: number;
  nudge_exhausted?: boolean;
  plan_tasks?: number[];
  todo_revision?: number;
  turn_hung_action?: string;
  turn_hung_notice?: boolean;
  turn_hung_episode?: Uuid;
  queued_input_id?: Uuid;
  asks_in_text?: boolean;
  alarm_id?: Uuid;
  alarm_key?: string;
  fired_reason?: string;
  alarm_path?: string;
  alarm_size?: number;
  armed_at?: Time;
  condition?: {};
  note?: string;
  sessions?: AlarmSession[];
  alarms?: AlarmEvent[];
  details?: {};
  machine_id?: Uuid;
  machine_name?: string;
  resets_at?: Time;
}
export interface HubCommit {
  sha: string;
  title: string;
}
export interface TestSummary {
  tool: string;
  passed: number;
  failed: number;
  flaky: number;
  skipped: number;
  did_not_run: number;
  timed_out: number;
  duration_ms?: number | null;
  ran_at: Time;
  freshness: "fresh" | "stale" | "unknown";
  stale_before?: string | null;
}
export interface AlarmSession {
  id: Uuid;
  title: string;
  state: string;
}
export interface AlarmEvent {
  alarm_id?: Uuid;
  alarm_key?: string;
  fired_reason?: string;
  alarm_path?: string;
  alarm_size?: number;
  armed_at?: Time;
  condition?: {};
  note?: string;
  sessions?: AlarmSession[];
}
export interface InputStateChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "input_state_changed";
  payload: {
    rewound_by?: Uuid;
    input_id: Uuid;
    state:
      | "queued"
      | "dispatched"
      | "on_machine"
      | "transmitting"
      | "accepted"
      | "acceptance_unconfirmed"
      | "cancelled"
      | "rejected";
    attempt?: number;
    cause?: string;
    revision?: number;
    content?: ContentBlock[];
    command_id?: Uuid;
    reason?: string;
    retry_of?: Uuid | null;
  };
}
export interface QueueStateChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "queue_state_changed";
  payload: {
    pause_reasons: {}[];
    /**
     * Ручные паузы Pi по сохранённым меткам. Пустой массив означает, что таких пауз нет. У старых событий поле отсутствует.
     */
    manual_pi_pauses?: {
      /**
       * Индекс с нуля в массиве pause_reasons этого события.
       */
      index: number;
      scope: "conversation" | "reason";
    }[];
    hold_reasons: {}[];
    /**
     * Ревизия пауз по лимиту для действия «Продолжить при сбросе»
     */
    auto_resume_arm_revision?: string;
    /**
     * Ревизия удержаний по исчерпанной квоте для действия «Не продолжать»
     */
    auto_resume_cancel_revision?: string;
    run_slot:
      | "free"
      | {
          dispatching: {
            input_id: Uuid;
            attempt: number;
            /**
             * Команда ввода в слоте: её несут блоки хода в input_command_id; у старых событий поля нет
             */
            command_id?: string;
          };
        }
      | {
          running: {
            input_id: Uuid;
            /**
             * Команда ввода в слоте: её несут блоки хода в input_command_id; у старых событий поля нет
             */
            command_id?: string;
          };
        };
  };
}
export interface QueuePaused {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "queue_paused";
  payload: {
    pause_reasons: {}[];
  };
}
export interface ExecutionStateChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "execution_state_changed";
  payload: {
    state: "created" | "starting" | "running" | "stopping" | "stopped" | "failed" | "owner_lost";
    generation: number;
    outcome: string | null;
    go_account?: string | null;
    go_confirmed?: boolean;
  };
}
export interface RunFinished {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "run_finished";
  payload: {
    input_id: Uuid;
    input_command_id: Uuid;
  };
}
export interface RunCostUpdated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "run_cost_updated";
  payload: {
    run_id: Uuid;
    usage: {
      model: string;
      agent: string;
      input_tokens: number;
      output_tokens: number;
      cache_read_tokens: number;
      cache_write_tokens: number;
      cost_micro_usd: number | null;
      cost_source: ("cli" | "prices") | null;
      cost_complete: boolean;
    }[];
    limit: {
      provider: string;
      weekly_delta_permille: number;
      exact: boolean;
    } | null;
    cache_hint: {
      kind: "expired" | "model_changed" | "compaction" | "rebuilt";
      idle_minutes: number | null;
    } | null;
  };
}
export interface InterruptStateChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "interrupt_state_changed";
  payload: {
    command_id: Uuid;
    status: "sent_to_agent" | "acknowledged" | "completed" | "not_applicable" | "superseded" | "rejected_stale";
  };
}
export interface BlockStarted {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_started";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    rev: number;
    kind: "text" | "reasoning" | "tool_call" | "tool_result" | "warning" | "error";
    input_command_id: Uuid | null;
    parent_block_id: Uuid | null;
    agent: string;
    model: string;
    tool_name: string | null;
    summary: string | null;
    approved_by: string | null;
    /**
     * Подтверждённое происхождение основного видимого текста ответа; у старых событий поле отсутствует и считается false.
     */
    main_assistant_text?: boolean;
  };
}
export interface BlockDelta {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_delta";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    base_rev: number;
    rev: number;
    append: string;
  };
}
export interface BlockFinal {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_final";
  /**
   * Три вида. Полный текст: text есть, text_omitted=false. Текст убрал хаб: ключа text нет, text_omitted=true; старый клиент получает его из blocks.content, новый сверяет собранное с checksum. Текст убрал воркер (крупный финал): text="", text_omitted=true — прежний вид, тело не восполняется.
   */
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    rev: number;
    text?: string;
    checksum: string;
    text_omitted: boolean;
    summary: string | null;
  };
}
export interface BlockIncomplete {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_incomplete";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    rev: number;
    reason: string;
  };
}
export interface AdapterDiagnostic {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "adapter_diagnostic";
  payload: {
    kind: string;
    event_type: string;
    /**
     * @maxItems 32
     */
    field_names?: string[];
  };
}
export interface StateDivergence {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "state_divergence";
  payload: {
    machine_id?: Uuid;
    execution_id?: Uuid;
    reason?: string;
    expected?: string;
    observed?: string;
  };
}
export interface BlockRevisionGap {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_revision_gap";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    current_rev: number;
    base_rev: number;
    rev: number;
  };
}
export interface BlockChecksumMismatch {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_checksum_mismatch";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    rev: number;
  };
}
export interface BlockConflictingFinal {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_conflicting_final";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    rev: number;
  };
}
export interface BlockMediaAttached {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_media_attached";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    media_id: Uuid;
    mime: "image/png" | "image/jpeg" | "image/webp" | "image/gif";
    size: number;
    width: number | null;
    height: number | null;
  };
}
export interface BlockFileAttached {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "block_file_attached";
  payload: {
    rewound_by?: Uuid;
    block_id: Uuid;
    attachment_id: Uuid;
    name: string;
    mime: string;
    size: number;
    title: string;
    note: string;
    width: number | null;
    height: number | null;
  };
}
export interface ConversationCreated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "conversation_created";
  payload: {
    id: Uuid;
    title: string;
    title_source: "auto" | "user";
    color: string | null;
    pinned: boolean;
    archived: boolean;
    notifications_muted?: boolean;
    accepted?: boolean;
    trashed?: boolean;
    trashed_at?: Time | null;
    groups: Uuid[];
    group_pins?: GroupPin[];
    machine: {
      id: Uuid;
      name: string;
    };
    harness: {
      id: string;
      title: string;
      provider: string;
      goals?: boolean;
    };
    workdir: string;
    created_at: Time;
    model: string;
    /**
     * Конкретная модель за псевдонимом model; null — неизвестна
     */
    model_resolved?: string | null;
    effort: string;
    permission_mode: string;
    activity: Activity;
    jobs: SessionJobsView;
    unread_count: number;
    queue: Queue;
    crunch: {
      enabled: boolean;
    };
    last_activity_at: Time | null;
    snoozed_until?: Time | null;
    working_ms?: number;
    routing?: {} | null;
    preview?: string | null;
    counts: Counts;
    parent_id?: Uuid | null;
    spawn_depth?: number;
    worktree?: {
      branch: string;
      state: string;
      path: string;
    } | null;
    side_of?: Uuid | null;
    go_account?: string | null;
    go_confirmed?: boolean;
  };
}
export interface GroupPin {
  group_id: Uuid;
  pinned_at: Time;
}
export interface Activity {
  state: "idle" | "working" | "waiting_for_user" | "stalled" | "quota_paused" | "failed" | "stopped";
  evidence: {};
  since: Time;
}
/**
 * Незавершённые задачи на месте одного разговора: короткая сводка для шапки чата и строки списка
 */
export interface SessionJobsView {
  waiting: number;
  preparing: number;
  running: number;
  collecting: number;
  title?: string | null;
}
export interface Queue {
  queued: number;
  pause_reasons: {}[];
  hold_reasons: {}[];
}
export interface Counts {
  all: number;
  pinned: number;
  archived: number;
  trashed: number;
  groups: {
    id: Uuid;
    count: number;
  }[];
}
export interface ConversationUpdated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "conversation_updated";
  payload: {
    id: Uuid;
    title: string;
    title_source: "auto" | "user";
    color: string | null;
    pinned: boolean;
    archived: boolean;
    notifications_muted?: boolean;
    accepted?: boolean;
    trashed?: boolean;
    trashed_at?: Time | null;
    groups: Uuid[];
    group_pins?: GroupPin[];
    machine: {
      id: Uuid;
      name: string;
    };
    harness: {
      id: string;
      title: string;
      provider: string;
      goals?: boolean;
    };
    workdir: string;
    created_at: Time;
    counts: Counts;
    parent_id?: Uuid | null;
    spawn_depth?: number;
    worktree?: {
      branch: string;
      state: string;
      path: string;
    } | null;
    side_of?: Uuid | null;
    go_account?: string | null;
    go_confirmed?: boolean;
  };
}
export interface ConversationDeleted {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "conversation_deleted";
  payload: {
    id: Uuid;
    counts: Counts;
  };
}
export interface BookmarkChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "bookmark_changed";
  payload: {
    conversation_id: Uuid;
    target_kind: "input" | "block";
    target_id: Uuid;
    bookmarked: boolean;
    bookmark?: {
      id: Uuid;
      conversation_id: Uuid;
      target_kind: "input" | "block";
      target_id: Uuid;
      created_at: Time;
      target_created_at: Time;
      kind: "answer" | "message";
      origin_kind: ("owner" | "message" | "spawn" | "result") | null;
      block_id: Uuid | null;
      input_id: Uuid | null;
      seq: Seq;
      jump_seq: Seq;
      harness: string;
      model: string;
      archived: boolean;
      role: string;
      agent: string | null;
      excerpt: string;
      conversation_title: string;
    };
  };
}
export interface ConversationSettingsChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "conversation_settings_changed";
  payload: {
    effective: {};
    pending: {};
    rev: number;
    rejected?: {
      keys: string[];
      reason: string;
    };
  };
}
export interface CrunchChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "crunch_changed";
  payload: {
    enabled: boolean;
    resume_text?: string | null;
    reserve_override_until: Time | null;
    resume_pending: boolean;
  };
}
export interface CrunchHeld {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "crunch_held";
  payload: {
    provider: string;
    window: "five_hour" | "weekly";
    reason: "quota_exhausted" | "weekly_reserve";
    wake_at: Time | null;
    resume_pending: boolean;
  };
}
export interface CrunchWoken {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "crunch_woken";
  payload: {
    provider: string;
    window: "five_hour" | "weekly";
    hold_key?: string;
    input_id: Uuid | null;
    skipped:
      | (
          | "closed"
          | "crunch_disabled"
          | "no_live_execution"
          | "resume_already_queued"
          | "queue_not_empty"
          | "not_pending"
          | "paused"
          | "weekly_reserve"
        )
      | null;
    resume_pending: boolean;
  };
}
export interface DerivedChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "derived_changed";
  payload: {
    conversation_id: Uuid;
    activity: Activity;
    unread_count: number;
    queue: Queue;
    last_activity_at: Time | null;
    snoozed_until?: Time | null;
    settings: Settings;
    crunch: {
      enabled: boolean;
    };
    working_ms?: number;
    preview?: string | null;
    routing?: {} | null;
  };
}
export interface Settings {
  model: string;
  /**
   * Конкретная модель за псевдонимом model; null — неизвестна
   */
  model_resolved?: string | null;
  /**
   * С чем сравнивать model_resolved; поля нет, пока сравнивать не с чем
   */
  model_change?: {
    previous: string;
    direction: ModelDirection;
  };
  effort: string;
  permission_mode: string;
}
export interface GroupChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "group_changed";
  payload: {
    group: Group | null;
    groups: Group[];
    counts: Counts;
  };
}
export interface Group {
  id: Uuid;
  name: string;
  position: number;
  icon?:
    | (
        | "folder"
        | "briefcase"
        | "home"
        | "star"
        | "code"
        | "rocket"
        | "book"
        | "flask"
        | "wrench"
        | "server"
        | "globe"
        | "heart"
        | "user"
        | "users"
        | "gamepad"
        | "music"
      )
    | null;
  created_at: Time;
}
export interface ScheduledChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "scheduled_changed";
  payload: {
    id: Uuid;
    conversation_id: Uuid;
    run_at: Time;
    content: ContentBlock[];
    attachment_ids: Uuid[];
    state: "pending" | "fired" | "cancelled" | "failed";
    input_id: Uuid | null;
    attempts: number;
  };
}
export interface DraftChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "draft_changed";
  payload: {
    conversation_id: Uuid;
    revision: number;
    text: string;
    /**
     * @maxItems 10
     */
    attachment_ids:
      | []
      | [Uuid]
      | [Uuid, Uuid]
      | [Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid]
      | [Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid];
    device_id: string | null;
  };
}
export interface PromptSuggestionChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "prompt_suggestion_changed";
  /**
   * Последняя подсказка следующего сообщения Claude Code; null — подсказку стёрли (новый ввод, новый ход или настройка выключена).
   */
  payload: {
    conversation_id: Uuid;
    suggestion: {
      text: string;
      execution_id: Uuid;
      created_at: Time;
    } | null;
  };
}
export interface SuggestionConsentChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "suggestion_consent_changed";
  /**
   * Согласие на подсказку в основном ответе для Pi, Codex или OpenCode изменилось: харнесс, признак и ревизия без текста. Другие устройства сразу убирают активное предложение.
   */
  payload: {
    harness: "pi" | "codex" | "opencode";
    enabled: boolean;
    revision: number;
  };
}
export interface AlarmChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "alarm_changed";
  payload: {
    alarm_id: Uuid;
    conversation_id: Uuid;
    key: string | null;
    kind: string;
    condition: string;
    provider?: string | null;
    window?: string | null;
    below_percent?: number | null;
    free_disk_gb_above?: number | null;
    load_per_core_below?: number | null;
    mem_available_gb_above?: number | null;
    session_ids: Uuid[];
    states: string[];
    fires_at: Time | null;
    deadline_at: Time | null;
    only_on_timeout: boolean;
    batch: boolean;
    state: "armed" | "fired" | "cancelled" | "expired" | "failed";
    fired_reason: string | null;
    failure_reason: string | null;
    fired_at: Time | null;
    note: string | null;
    note_bytes: number;
    path?: string | null;
    min_bytes?: number | null;
    fresh?: boolean | null;
    read_head?: boolean | null;
    created_at: Time;
  };
}
export interface RoutineReportChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "routine_report_changed";
  payload: {
    id: Uuid;
    conversation_id: Uuid;
    schedule_id: Uuid;
    run_id: Uuid | null;
    title: string;
    state: "pending" | "ready" | "failed";
    body: string | null;
    error: null | {
      reason: string;
      message: string;
    };
    created_at: Time;
    completed_at: Time | null;
  };
}
export interface RoutineReportDismissed {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "routine_report_dismissed";
  payload: {
    report_id: Uuid;
    conversation_id: Uuid;
    schedule_id: Uuid;
    reason: "owner" | "replaced" | "schedule_deleted";
  };
}
export interface NudgeChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "nudge_changed";
  payload: {
    session_id?: Uuid;
    enabled?: boolean;
    state?: string;
    idle_minutes?: number;
    background_minutes?: number;
    max_consecutive?: number;
    max_total?: number;
    done_markers?: string[];
    context_warn_percent?: number | null;
    report_file?: string | null;
    set_by?: string;
    set_by_session?: Uuid | null;
    notify_session_id?: Uuid | null;
    consecutive?: number;
    total?: number;
    held?: boolean;
    detail?: string;
  };
}
export interface ContinuationChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "continuation_changed";
  payload: {
    session_id: Uuid;
    state: string;
    attempts: number;
    category: string | null;
    due_at: Time | null;
    detail: string | null;
  };
}
export interface RoutingPolicyChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "routing_policy_changed";
  payload: {
    revision?: number;
  };
}
export interface SpawnWhitelistChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "spawn_whitelist_changed";
  payload: {
    revision?: number;
  };
}
export interface SpawnQueueChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "spawn_queue_changed";
  payload: {
    id: Uuid;
    parent_id: Uuid;
    title: string | null;
    task_type: string | null;
    level: ("low" | "medium" | "high" | "xhigh") | null;
    harness: string | null;
    model: string | null;
    go_account?: string;
    reason: "rate" | "concurrency" | "limits" | "resources" | "children" | "stagger";
    detail: {};
    state: "queued" | "starting" | "started" | "cancelled" | "failed" | "expired";
    not_before: Time;
    expires_at: Time;
    attempts: number;
    child_id: Uuid | null;
    result: {} | null;
    created_at: Time;
    updated_at: Time;
    position: number;
  };
}
export interface PlanTaskChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "plan_task_changed";
  payload: {
    task: PlanTask;
  };
}
export interface PlanTask {
  id: Uuid;
  orchestrator_id: Uuid;
  number: number;
  title: string;
  note: string | null;
  blocker: string | null;
  findings: string[];
  state: "waiting" | "in_progress" | "in_review" | "done" | "cancelled" | "blocked";
  executor_id: Uuid | null;
  attempts: number;
  created_at: Time;
  updated_at: Time;
  revision: number;
  archived: boolean;
}
export interface GoalChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "goal_changed";
  payload: {
    conversation_id: Uuid;
    goal: null | {
      objective: string;
      status: "active" | "paused" | "blocked" | "usage_limited" | "budget_limited" | "complete";
      tokens_used: number;
      time_used_seconds: number;
      token_budget: number | null;
      turns_used: number | null;
      updated_at: Time;
      rewound_by: Uuid | null;
    };
  };
}
export interface LimitsChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "limits_changed";
  payload: {
    provider: string;
    account?: string;
    machine_credentials?: {
      machine_id: Uuid;
      machine_name: string;
      expires_at: Time | null;
    }[];
    machine_credits?: {
      machine_id: Uuid;
      machine_name: string;
      reset_count: number | null;
      resets: unknown[];
      observed_at: Time;
    }[];
    window: "five_hour" | "weekly" | "monthly" | "weekly_fable";
    used_permille: number | null;
    resets_at: Time | null;
    observed_at: Time;
    weekly_reserve_active: boolean;
    weekly_reserve_resets_at: Time | null;
    data_confidence?: "exact" | "estimated";
    plan?: string | null;
    credential_expires_at?: Time | null;
    credits?: {
      reset_count: number | null;
      resets: {
        title: string;
        expires_at: Time | null;
      }[];
      observed_at: Time;
    } | null;
    forecast?: {
      rate_permille_per_hour: number;
      recent_rate_permille_per_hour: number | null;
      exhausts_at: Time | null;
      before_reset: boolean;
    } | null;
  };
}
export interface LimitsPairInvalidated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "limits_pair_invalidated";
  payload: {
    provider: string;
    account: string;
  };
}
export interface LimitsProvidersChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "limits_providers_changed";
  payload: {
    providers: string[];
    accounts?: {
      provider: string;
      account: string;
    }[];
  };
}
export interface ProviderStatusChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "provider_status_changed";
  payload: {
    provider: string;
    status: {
      level: "ok" | "degraded" | "maintenance" | "partial_outage" | "major_outage" | "unknown";
      description: string;
      components: string[];
      /**
       * @maxItems 3
       */
      incidents:
        | []
        | [
            {
              name: string;
              url: string | null;
            }
          ]
        | [
            {
              name: string;
              url: string | null;
            },
            {
              name: string;
              url: string | null;
            }
          ]
        | [
            {
              name: string;
              url: string | null;
            },
            {
              name: string;
              url: string | null;
            },
            {
              name: string;
              url: string | null;
            }
          ];
      console?: {
        level: "ok" | "degraded" | "maintenance" | "partial_outage" | "major_outage" | "unknown";
        description: string;
        /**
         * @maxItems 3
         */
        incidents:
          | []
          | [
              {
                name: string;
                url: string | null;
              }
            ]
          | [
              {
                name: string;
                url: string | null;
              },
              {
                name: string;
                url: string | null;
              }
            ]
          | [
              {
                name: string;
                url: string | null;
              },
              {
                name: string;
                url: string | null;
              },
              {
                name: string;
                url: string | null;
              }
            ];
      };
      url: string;
      fetched_at: Time | null;
      changed_at: Time;
      stale: boolean;
    };
  };
}
export interface LimitReached {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "limit_reached";
  payload: {
    provider: string;
    window: "five_hour" | "weekly" | "weekly_fable";
    resets_at: Time | null;
    model?: string;
  };
}
export interface AttachmentStateChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "attachment_state_changed";
  payload: {
    rewound_by?: Uuid;
    attachment_id: Uuid;
    state?: "created" | "uploading" | "ready" | "failed" | "cancelled" | "released";
    reason?: string | null;
    input_id?: Uuid;
    machine_state?: "pending" | "ready" | "failed";
    machine_reason?: string | null;
  };
}
export interface RequestOpened {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "request_opened";
  payload: {
    rewound_by?: Uuid;
    request_id: Uuid;
    kind: string;
    payload: {};
  };
}
export interface RequestClosed {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "request_closed";
  payload: {
    rewound_by?: Uuid;
    request_id: Uuid;
    reason: string;
  };
}
export interface RequestDecided {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "request_decided";
  payload: {
    rewound_by?: Uuid;
    request_id: Uuid;
    winner_decision_id: Uuid;
    decision: {};
  };
}
export interface RequestTransmitting {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "request_transmitting";
  payload: {
    rewound_by?: Uuid;
    request_id: Uuid;
  };
}
export interface SecretRequestChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "secret_request_changed";
  payload: {
    id: Uuid;
    conversation_id: Uuid;
    name: string;
    purpose: string;
    state: "open" | "sending" | "delivered" | "declined" | "revoking" | "revoked" | "expired" | "lost" | "cancelled";
    path?: string | null;
    expires_at?: Time | null;
    note?: string | null;
    created_at: Time;
    updated_at: Time;
    revision: number;
  };
}
export interface TodoUpdated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "todo_updated";
  payload: {
    lane_block_id: Uuid | null;
    revision: number;
    items: {
      text: string;
      status: "pending" | "in_progress" | "completed" | "cancelled";
    }[];
    omitted: number;
    rewound_by: Uuid | null;
  };
}
export interface BackgroundWorkChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "background_work_changed";
  payload: {
    tasks: {
      task_id: string;
      kind: "agent" | "bash";
      block_id: Uuid | null;
      parent_task_id: string | null;
      description: string;
      state: "running" | "completed" | "failed" | "stopped";
      started_at: Time;
      ended_at: Time | null;
    }[];
  };
}
export interface MachineAvailabilityChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_availability_changed";
  payload: {
    machine_id: Uuid;
    availability: "available" | "degraded" | "unavailable" | "online" | "offline" | "unknown";
    metrics_invalidated?: boolean;
    observed_at?: Time;
  };
}
export interface MachineReportUpdated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_report_updated";
  payload: {
    machine_id: Uuid;
    worker_version: string;
    capabilities: string[];
    limits_ok: boolean;
    home_dir?: string | null;
    missing_harnesses?: {
      id: string;
      title: string;
      error: string | null;
    }[];
  };
}
export interface MachineMetrics {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_metrics";
  payload: {
    machine_id: Uuid;
    observed_at?: string | null;
    received_at?: string;
    machine_time_ms: number;
    cpu_cores: number;
    cpu_permille: number;
    mem_total_bytes: number;
    mem_available_bytes: number;
    load1_centi: number;
    load5_centi: number;
    load15_centi: number;
    disks: {}[];
    executions: {}[];
  };
}
export interface MachineJournalStopsChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_journal_stops_changed";
  payload: {
    machine_id: Uuid;
    stopped: ("cj" | "sj")[];
    sealed: ("cj" | "sj")[];
  };
}
export interface MachineWatchChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_watch_changed";
  payload: {
    machine_id: Uuid;
    watch: {
      observed_at: Time;
      hotspots: {
        path: string;
        kind: "target" | "node_modules" | "svelte_kit" | "web_build";
        bytes: number;
        incremental_bytes: number;
        newest_at: Time | null;
        measured_at: Time | null;
        conversation_id: Uuid | null;
        title: string | null;
      }[];
      leaked: {
        execution_id: Uuid;
        conversation_id: Uuid | null;
        title: string | null;
        pid: number;
        comm: string;
        rss_bytes: number;
        age_s: number;
      }[];
      unleased_count: number;
    } | null;
    memory_low: boolean;
  };
}
export interface MachineLeaseChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_lease_changed";
  payload: {
    machine_id: Uuid;
    lease: LeaseState | null;
  };
}
export interface LeaseState {
  slots: number;
  observed_at: Time;
  holders: LeaseEntry[];
  waiters: LeaseEntry[];
}
export interface LeaseEntry {
  lease_id: string;
  kind: "gate" | "build";
  weight: number;
  label: string;
  holder: "execution" | "owner";
  execution_id: Uuid | null;
  conversation_id: Uuid | null;
  since: Time | null;
  requested_at: Time | null;
  position: number | null;
  dir: string;
}
export interface JobChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "job_changed";
  payload: {
    job: JobView;
  };
}
/**
 * Задача на месте целиком, без вывода; состояние ведёт только вперёд
 */
export interface JobView {
  id: Uuid;
  state:
    | "waiting_runner"
    | "staging"
    | "queued"
    | "dispatched"
    | "waiting_lease"
    | "running"
    | "collecting"
    | "retry_pending"
    | "succeeded"
    | "failed"
    | "timed_out"
    | "canceled"
    | "lost";
  machine_id: Uuid | null;
  machine_name: string | null;
  conversation_id: Uuid | null;
  conversation_title: string | null;
  title: string | null;
  workdir: string | null;
  shell: string;
  lease: "none" | "build" | "gate";
  timeout_minutes: number;
  exit_code: number | null;
  duration_ms: number | null;
  output_bytes: number;
  truncated: boolean;
  end_reason: string | null;
  cancel_requested: boolean;
  has_log: boolean;
  machine_offline: boolean;
  late_report: {} | null;
  labels: string[];
  expected_minutes: number;
  source: {
    repo: string;
    rev: string;
  } | null;
  outputs_dir: string | null;
  outputs_note: string | null;
  result_error: string | null;
  created_at: Time;
  started_at: Time | null;
  finished_at: Time | null;
}
export interface SessionJobsChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "session_jobs_changed";
  payload: {
    conversation_id: Uuid;
    jobs: SessionJobsView;
  };
}
export interface MachineUpdate {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "machine_update";
  payload: {
    id: Uuid;
    kind: string;
    machine: string;
    harness: string;
    created_at: Time;
    payload: {};
  };
}
export interface HarnessLoginChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "harness_login_changed";
  payload: {
    machine_id: Uuid;
    state: "pending" | "complete" | "failed" | "expired" | "cancelled";
    url: string | null;
    user_code: string | null;
    expires_at: Time | null;
    account_label: string | null;
    reason: string | null;
  };
}
export interface Hidden {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: null;
  execution_id: null;
  correlation_id: Uuid;
  kind: "hidden";
  payload: {};
}
export interface PhaseChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "phase_changed";
  payload: {
    phase:
      | "awaiting_input"
      | "generating"
      | "running_tool"
      | "awaiting_permission"
      | "awaiting_answer"
      | "context_maintenance"
      | "unknown";
    tool_name: string | null;
    summary: string | null;
    retry?: {
      attempt: number;
      max_retries: number | null;
      delay_ms: number;
      http_status: number | null;
      category:
        | "authentication_failed"
        | "oauth_org_not_allowed"
        | "account_on_hold"
        | "billing_error"
        | "rate_limit"
        | "overloaded"
        | "invalid_request"
        | "model_not_found"
        | "server_error"
        | "max_output_tokens"
        | "cloud_credential_error"
        | "unknown";
      no_response_waited_ms: number | null;
    };
  };
}
/**
 * WSS-заполнитель одиночного события, превышающего бюджет данных соединения; полный факт доступен по payload.href.
 */
export interface Oversized {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "oversized";
  payload: {
    kind: string;
    href: string;
  };
}
export interface QueueResumed {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "queue_resumed";
  payload: {
    pause_reasons: {}[];
  };
}
export interface InstructionPresetChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "instruction_preset_changed";
  payload: {
    preset: PresetSummary;
    deleted: boolean;
  };
}
export interface PresetSummary {
  id: string;
  kind: PresetKind;
  purpose: "instructions" | "nudge";
  title: string;
  description: string;
  revision?: number | null;
  text_bytes?: number | null;
  created: PresetOrigin;
  last_edit?: PresetOrigin | null;
  used_by: number;
}
export interface PresetOrigin {
  by: string;
  conversation_id: Uuid | null;
  conversation_title: string | null;
  at?: Time | null;
}
export interface MessageSnippetChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "message_snippet_changed";
  payload: {
    snippet: MessageSnippet | null;
    deleted: boolean;
  };
}
export interface MessageSnippet {
  id: Uuid;
  scope: "global" | "project";
  project_key: string;
  title: string;
  body: string;
  position: number;
  revision: number;
  created_at: Time;
  updated_at: Time;
}
export interface CompactionStarted {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "compaction_started";
  payload: {
    rewound_by?: Uuid;
    id: Uuid;
    trigger: string;
  };
}
export interface CompactionFinished {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "compaction_finished";
  payload: {
    rewound_by?: Uuid;
    id: Uuid;
    trigger: string;
    ok: boolean;
  };
}
export interface SessionModelChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "session_model_changed";
  payload: {
    rewound_by?: Uuid;
    id: Uuid;
    previous: string;
    resolved: string;
    direction: ModelDirection;
  };
}
export interface SessionBranched {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "session_branched";
  payload: {
    id: Uuid;
    source_conversation_id: Uuid | null;
    source_input_id: Uuid | null;
    source_title: string;
    input_id: Uuid;
    base_commit: string | null;
    base_source: "message" | "current_head" | "no_git";
  };
}
export interface SessionRewound {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "session_rewound";
  payload: {
    id: Uuid;
    input_id: Uuid;
    cut_input_id: Uuid;
    from_seq: Seq;
    state: "pending";
    hidden_items: number;
    excerpt_bytes: number;
    truncated: boolean;
    git_summary: {
      commits: {
        sha: string;
        subject: string;
      }[];
      files_count: number;
      partial: boolean;
    };
    restore_text_bytes: number;
    restore_attachments: {
      attachment_id: Uuid;
      name: string;
      mime: string;
      size: number;
      sha256: string;
      image: boolean;
      owned: boolean;
    }[];
  };
}
export interface RewindUpdated {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "rewind_updated";
  payload: {
    id: Uuid;
    state: "dispatched" | "seeded" | "undone";
    seeded_execution_id?: Uuid;
    excerpt_bytes?: number;
    truncated?: boolean;
  };
}
export interface ContextChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "context_changed";
  payload: {
    tokens: number | null;
    window_tokens: number | null;
  };
}
export interface ScheduleChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "schedule_changed";
  payload: {
    id: Uuid;
    owner_id: Uuid;
    name: string;
    enabled: boolean;
    cron: string;
    timezone: string;
    target: {};
    prompt: string;
    precheck: string | null;
    precheck_timeout_seconds: number;
    catch_up_minutes: number;
    overlap: "skip" | "allow";
    title_template: string;
    next_fire_at: Time;
    created_at: Time;
    updated_at: Time;
    revision: number;
    go_intent?:
      | {
          kind: "explicit";
          account: string;
        }
      | {
          kind: "auto";
        }
      | {
          kind: "native_auto";
        }
      | null;
    go_account?: string | null;
  };
}
export interface ScheduleRunChanged {
  v: 1;
  id: Uuid;
  scope: Scope;
  scope_seq: Seq;
  scope_seq_from: Seq;
  committed_at: Time;
  committed_at_from: Time;
  conversation_id: Uuid | null;
  execution_id: Uuid | null;
  correlation_id: Uuid;
  kind: "schedule_run_changed";
  payload: {
    id: Uuid;
    schedule_id: Uuid;
    scheduled_at: Time;
    claimed_revision: number;
    state:
      | "claimed"
      | "prechecking"
      | "started"
      | "skipped_precheck"
      | "skipped_limits"
      | "skipped_overlap"
      | "skipped_machine_offline"
      | "skipped_changed"
      | "missed"
      | "failed";
    created_at: Time;
    started_at: Time | null;
    delay_ms: number | null;
    session_id: Uuid | null;
    input_id: Uuid | null;
    manual: boolean;
    run_anyway: boolean;
    attempt_id?: Uuid | null;
    idempotency_key: string;
    detail: {};
  };
}
