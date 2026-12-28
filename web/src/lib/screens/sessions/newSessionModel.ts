import { recentWorkdirs } from "#lib/api/client.js";
import { DEFAULT_PERMISSION_MODE, availabilityLabel } from "#lib/format/labels.js";
import { ApiError } from "#lib/api/http.js";
import type { components } from "#lib/api/generated/openapi.js";
import { nativeCreate, type Op, type OpJournal } from "#lib/ops/journal.js";
import { withGoIntent } from "#lib/go/intent.js";
import type { NativeSelection } from "#lib/go/native.js";
import type { GoChoice } from "#lib/go/types.js";
import type {
  MachineRecord,
  MachinesStore,
} from "#lib/stores/machines.svelte.js";

export type SendGate = { ok: true } | { ok: false; reason: string };
export type Field =
  | "machine"
  | "workdir"
  | "harness"
  | "model"
  | "effort"
  | "profile"
  | "permission"
  | "group";

type Config = components["schemas"]["ConfigView"];

const FIELD_OF: Record<string, Field> = {
  machine_not_found: "machine",
  capability_missing: "machine",
  machine_is_runner: "machine",
  harness_unknown: "harness",
  model_unknown: "model",
  model_not_in_catalog: "model",
  effort_not_allowed: "effort",
  permission_mode_unknown: "permission",
  codex_sandbox_unavailable: "permission",
  profile_unknown: "profile",
  workdir_not_allowed: "workdir",
  group_not_found: "group",
};

/** Не агент каталога: исполнителя выберет политика маршрутизации. */
export const AUTO_HARNESS = "auto";

const RUNNER_PROBLEM = "Раннер выполняет только задачи: сессии на нём не запускаются";

const MESSAGE: Record<string, string> = {
  machine_not_found: "Машина не найдена",
  capability_missing: "У машины нет возможности пилота",
  machine_is_runner: RUNNER_PROBLEM,
  harness_unknown: "Агент неизвестен",
  model_unknown: "Модель неизвестна",
  model_not_in_catalog:
    "Модели нет в каталоге машины: включите провайдера в «Модели OpenCode»",
  effort_not_allowed: "Усилие недоступно",
  permission_mode_unknown: "Режим разрешений неизвестен",
  codex_sandbox_unavailable: "Песочница Codex недоступна на этой машине",
  profile_unknown: "Инструкции не найдены",
  workdir_not_allowed: "Рабочая папка не разрешена",
  group_not_found: "Группа не найдена",
};

export function workdirProblem(path: string): string | null {
  if (!path.startsWith("/")) return "Укажите абсолютный путь";
  const parts = path.split("/");
  if (parts.includes("..")) return "Путь не должен содержать ..";
  // Корни проверяет хаб: клиент принимает любой абсолютный путь.
  return null;
}

export function soleMachine(machines: { id: string }[]): string | null {
  return machines.length === 1 ? (machines[0]?.id ?? null) : null;
}

/** Путь, введённый владельцем, остаётся; подставленный ранее следует за машиной. */
export function prefillWorkdir(
  current: string,
  prefilled: string,
  home: string,
): string {
  return current === "" || current === prefilled ? home : current;
}

/** Пропавшего у машины агента форма не держит: выбор сбрасывается явно, а не остаётся невидимым. */
export function keptHarness(
  harnesses: { id: string }[],
  current: string,
): string {
  return current === AUTO_HARNESS || harnesses.some((item) => item.id === current)
    ? current
    : "";
}

/** С «Авто» агент ещё не выбран: владельцу доступны режимы всех агентов машины. */
export function autoPermissions(
  harnesses: { permission_modes?: string[] }[],
): string[] {
  return [...new Set(harnesses.flatMap((item) => item.permission_modes ?? []))];
}

/** Каталог перечисляет модели от выбора по умолчанию, как и у Codex. */
export function defaultModelId(
  models: { id: string }[],
  current: string,
): string {
  return models.some((item) => item.id === current)
    ? current
    : (models[0]?.id ?? "");
}

/** У модели без вариантов усилие одно: выбирать нечего. Иначе выбор остаётся за владельцем. */
export function soleEffort(efforts: string[], current: string): string {
  return efforts.length === 1 ? (efforts[0] ?? current) : current;
}

/** Размер истории для списка: байты, килобайты, мегабайты. */
export function historySize(bytes: number): string {
  if (bytes < 1024) return `${bytes} Б`;
  if (bytes < 1024 * 1024) {
    const value = bytes / 1024;
    const text = (value < 10 ? value.toFixed(1) : value.toFixed(0)).replace(
      ".",
      ",",
    );
    return `${text} КБ`;
  }
  return `${(bytes / (1024 * 1024)).toFixed(1).replace(".", ",")} МБ`;
}

export function submittedWorkdir(path: string): string {
  return path.trim().replace(/(?<=.)\/+$/, "");
}

export function machineProblem(
  machine: MachineRecord | undefined,
): string | null {
  if (!machine) return "Выберите машину";
  if (machine.role === "runner") return RUNNER_PROBLEM;
  if (
    machine.availability === "unavailable" ||
    machine.availability === "degraded"
  ) {
    return `Машина недоступна: ${availabilityLabel(machine.availability).toLocaleLowerCase("ru-RU")}`;
  }
  if (!(machine.capabilities ?? []).includes("pilot_v1"))
    return "Машина не готова к пилоту";
  return null;
}

/** Создание сняли из журнала до ответа хаба: владелец отменил его сам. */
export class CreateCancelled extends Error {
  constructor() {
    super("create_cancelled");
    this.name = "CreateCancelled";
  }
}

/**
 * Создание сессии, которое ещё не дошло до хаба. Журнал повторяет его без срока и переносит через
 * перезагрузку, поэтому форма смотрит в журнал, а не в свою модель: закрытая и открытая заново форма
 * видит то же создание и не заводит второе.
 */
export function pendingCreate(ops: Iterable<Op>): Op | null {
  for (const op of ops) {
    if (
      (op.kind === "create_conversation" || nativeCreate(op.kind)) &&
      (op.state === "saving" || op.state === "unknown")
    )
      return op;
  }
  return null;
}

type CreationResult = { conversationId: string; receipt?: components["schemas"]["NativeAutoReceipt"] };

export class NewSessionModel {
  machineId = "";
  workdir = "";
  harness = "";
  model = "";
  effort = "";
  /** Тип задачи и уровень маршрута: действуют, когда `harness` — «Авто». */
  taskType = "";
  level = "medium";
  permission = "";
  profile = "clean";
  resumeNativeId = "";
  /** «Ветка отсюда»: с ним создание идёт как ветка, историю и коммит берёт хаб. */
  branch: components["schemas"]["BranchFrom"] | null = null;
  crunch = false;
  resumeText: string;
  /** Намерение OpenCode Go: пустое поле — прежний путь, не Авто. */
  goChoice: GoChoice = { kind: "absent" };
  autoBody: components["schemas"]["NativeAutoBody"] | null = null;
  nativeSelection: NativeSelection | "native_auto" | "stale" | null = null;
  /** Объединённые усилия выбранной модели (каталог машины и объявления Go). */
  effortsOverride: string[] | null = null;
  recent: string[] = [];
  #server: Partial<Record<Field, string>> = {};
  #refusedForm = "";
  #key = "";
  #keyForm = "";
  #inflight: Promise<CreationResult> | null = null;

  constructor(
    private machines: MachinesStore,
    readonly config: Config,
    private ops: OpJournal,
  ) {
    this.resumeText = config.defaults?.crunch_resume_text ?? "";
  }

  /** Отказ хаба относится ко всей форме: `capability_missing` снимает и смена пресета. */
  get #form(): string {
    return JSON.stringify([
      this.machineId,
      this.workdir,
      this.harness,
      this.model,
      this.effort,
      this.taskType,
      this.level,
      this.permission,
      this.profile,
      this.resumeNativeId,
      this.branch,
      this.goChoice.kind === "explicit"
        ? `explicit:${this.goChoice.account}`
        : this.goChoice.kind,
      this.nativeSelection && [this.nativeSelection, this.crunch, this.autoBody],
    ]);
  }

  get errors(): Partial<Record<Field, string>> {
    const machine = this.machines.items.get(this.machineId);
    const out: Partial<Record<Field, string>> =
      this.#form === this.#refusedForm ? { ...this.#server } : {};
    const machineError = this.machineId ? machineProblem(machine) : null;
    if (machineError) out.machine = machineError;
    if (this.workdir) {
      const work = workdirProblem(this.workdir.trim());
      if (work) out.workdir = work;
    }
    return out;
  }

  get efforts(): string[] {
    if (this.effortsOverride !== null) return this.effortsOverride;
    const machine = this.machines.items.get(this.machineId);
    const harness = machine?.harnesses.find((item) => item.id === this.harness);
    return (
      harness?.models.find((item) => item.id === this.model)?.efforts ?? []
    );
  }

  get permissions(): string[] {
    const machine = this.machines.items.get(this.machineId);
    if (this.harness === AUTO_HARNESS)
      return autoPermissions(machine?.harnesses ?? []);
    return (
      machine?.harnesses.find((item) => item.id === this.harness)
        ?.permission_modes ?? []
    );
  }

  /** Для профиля Go годится только тот режим, который показан в форме и ещё есть в каталоге. */
  get permissionMode(): string {
    const modes = this.permissions;
    if (modes.includes(this.permission)) return this.permission;
    if (this.nativeSelection) return "";
    return modes.includes(DEFAULT_PERMISSION_MODE)
      ? DEFAULT_PERMISSION_MODE
      : (modes[0] ?? "");
  }

  /** Продолжение готовой истории: только Claude Code на машине с новой возможностью. */
  get canResumeHistory(): boolean {
    const machine = this.machines.items.get(this.machineId);
    if (!(machine?.capabilities ?? []).includes("claude_histories_v1"))
      return false;
    const harness = machine?.harnesses.find((item) => item.id === this.harness);
    return harness?.id === "claude_code" || harness?.provider === "claude";
  }

  get canSubmit(): SendGate {
    const errors = this.errors;
    if (!this.machineId) return { ok: false, reason: "Выберите машину" };
    if (errors.machine) return { ok: false, reason: errors.machine };
    if (!this.workdir) return { ok: false, reason: "Укажите рабочую папку" };
    if (errors.workdir) return { ok: false, reason: errors.workdir };
    if (!this.harness) return { ok: false, reason: "Выберите агента" };
    if (this.nativeSelection) return this.#nativeGate(this.nativeSelection);
    if (this.harness === AUTO_HARNESS) {
      if (!this.taskType) return { ok: false, reason: "Выберите тип задачи" };
    } else {
      if (!this.model) return { ok: false, reason: "Выберите модель" };
      if (!this.effort || !this.efforts.includes(this.effort))
        return { ok: false, reason: "Выберите усилие" };
    }
    // Хаб отклоняет пустую ветку: история сама по себе сообщением не считается.
    if (this.branch && !this.branch.text.trim() && !this.branch.attachment_ids?.length)
      return { ok: false, reason: "Напишите сообщение или оставьте вложение" };
    return { ok: true };
  }

  #nativeGate(selection: NonNullable<NewSessionModel["nativeSelection"]>): SendGate {
    const body = this.autoBody;
    const stale = selection === "native_auto"
      ? !body || body.machine_id !== this.machineId || body.workdir !== submittedWorkdir(this.workdir) ||
        body.permission_mode !== this.permissionMode ||
        (this.harness === AUTO_HARNESS
          ? !this.taskType || body.task_type !== this.taskType || body.level !== this.level
          : body.harness !== this.harness || body.model !== this.model || body.effort !== this.effort)
      : selection === "stale" || selection.machine_id !== this.machineId ||
        selection.harness !== this.harness || selection.model !== this.model || selection.effort !== this.effort;
    if (stale) {
      return { ok: false, reason: "Выбор профиля устарел. Сбросьте его или выберите профиль заново." };
    }
    if (this.profile !== "clean") {
      return { ok: false, reason: "Выберите чистые инструкции «Без инструкций» для запуска с профилем Go." };
    }
    if (this.crunch) {
      return { ok: false, reason: "Отключите кранч для запуска с профилем Go." };
    }
    if (this.resumeNativeId || this.branch || this.goChoice.kind !== "absent") {
      return { ok: false, reason: "Профиль Go доступен для новой пустой сессии." };
    }
    if (!this.permissionMode.trim()) {
      return {
        ok: false,
        reason: this.permissions.some((mode) => mode?.trim())
          ? "Список изменился. Выберите режим разрешений заново."
          : "Нет доступных режимов разрешений для профиля Go.",
      };
    }
    return { ok: true };
  }

  async refreshRecent(): Promise<void> {
    const machineId = this.machineId;
    if (!machineId) {
      this.recent = [];
      return;
    }
    const response = await recentWorkdirs(machineId).catch(() => null);
    if (this.machineId !== machineId) return;
    this.recent = response?.data.workdirs.slice(0, 3) ?? [];
  }

  /** Повторное нажатие до исхода ждёт ту же операцию: одна сессия на одно намерение. */
  submit(): Promise<CreationResult> {
    if (this.#inflight) return this.#inflight;
    const flight = this.#submit().finally(() => {
      this.#inflight = null;
    });
    this.#inflight = flight;
    return flight;
  }

  async #submit(): Promise<CreationResult> {
    const gate = this.canSubmit;
    if (!gate.ok) throw new Error(gate.reason);
    // Ключ назначается до первого await: второе нажатие не может получить другой.
    // Другой выбор или изменённая форма — новое намерение; одинаковый повтор ждёт тот же ключ.
    const formKey = this.#form;
    if (this.#key && this.#keyForm !== formKey) {
      this.#key = "";
      this.#keyForm = "";
    }
    if (!this.#key) {
      this.#key = crypto.randomUUID();
      this.#keyForm = formKey;
    }
    const selection = this.nativeSelection;
    const native = selection !== null && selection !== "stale";
    const request = selection === "native_auto" ? this.autoBody : native ? {
      machine_id: selection.machine_id,
      label: selection.label,
      revision: selection.revision,
      harness: selection.harness,
      model: selection.model,
      effort: selection.effort,
      permission_mode: this.permissionMode,
      workdir: submittedWorkdir(this.workdir),
    } satisfies components["schemas"]["NativeStartBody"] : withGoIntent(
      {
        machine_id: this.machineId,
        // Пробел с клавиатуры телефона дал бы сессию с несуществующей папкой, а косая
        // черта после выбранной подсказки завела бы вторую запись в недавних папках.
        workdir: submittedWorkdir(this.workdir),
        ...(this.harness === AUTO_HARNESS
          ? { route: { task_type: this.taskType, level: this.level } }
          : { harness: this.harness, model: this.model, effort: this.effort }),
        ...(this.permissionMode ? { permission_mode: this.permissionMode } : {}),
        instruction_profile: this.profile || "clean",
        ...(this.canResumeHistory && this.resumeNativeId
          ? { resume_native_id: this.resumeNativeId }
          : {}),
        crunch: {
          enabled: this.crunch,
          resume_text: this.crunch ? this.resumeText : null,
        },
        ...(this.branch ? { branch_from: this.branch } : {}),
        start: true,
      },
      this.goChoice,
    );
    const kind = selection === "native_auto" ? "create_go_native_auto" : native ? "create_go_native" : "create_conversation";
    const op = await this.ops.begin(kind, request, {
      persist: true,
      key: this.#key,
    });
    try {
      await this.ops.run(op);
    } catch (err) {
      if (err instanceof ApiError) {
        const field = FIELD_OF[err.code];
        if (field) {
          this.#server = { [field]: MESSAGE[err.code] ?? err.message };
          this.#refusedForm = this.#form;
        }
      }
      // Отказ хаба — законченное намерение: изменённый выбор должен получить новый ключ.
      if (op.state === "refused") {
        this.#key = "";
        this.#keyForm = "";
      }
      throw err;
    }
    // Без исхода журнал возвращается только у снятой операции: это отмена, а не отказ хаба,
    // и следующее нажатие — новое намерение со своим ключом.
    if (op.state !== "committed") {
      this.#key = "";
      this.#keyForm = "";
      throw new CreateCancelled();
    }
    this.#key = "";
    this.#keyForm = "";
    const result = op.result as { conversation_id?: string } | undefined;
    const conversationId = result?.conversation_id ?? "";
    if (!conversationId) throw new Error("empty_conversation");
    if (selection === "native_auto") {
      return { conversationId, receipt: op.result as components["schemas"]["NativeAutoReceipt"] };
    }
    return { conversationId };
  }
}
