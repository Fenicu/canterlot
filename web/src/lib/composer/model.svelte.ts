import { SvelteDate, SvelteMap } from "svelte/reactivity";
import type { ChatStore } from "#lib/stores/chat.svelte.js";
import type { OpJournal, Op } from "#lib/ops/journal.js";
import type { DraftStore } from "#lib/drafts/store.js";
import { DraftSync, type DraftRecord, type DraftSyncApi } from "#lib/drafts/sync.js";
import type { Returned } from "#lib/composer/returned.js";
import type { Upload, UploadManager } from "#lib/uploads/manager.js";
import type { ConnectionStatus } from "#lib/sync/connection.js";
import type { LimitsView } from "#lib/api/config.js";
import type { AttachmentRef } from "#lib/stores/inputs.js";
import { freshInput } from "#lib/stores/inputs.js";
import { utf8Length } from "#lib/stores/blocks.js";
import { attachmentKind } from "#lib/timeline/attachments.js";
import { UploadLimitError } from "#lib/uploads/uploader.js";
import { validateScheduleTime } from "#lib/composer/schedule.js";
import { appendDilDraft } from "#lib/composer/dilDraft.js";
import { sendNow } from "#lib/timeline/QueueActions.js";
import { setGoal } from "#lib/api/client.js";
import { errorText } from "#lib/api/errors.js";
import { intents } from "#lib/ops/intent.js";
import { imageSize } from "#lib/composer/imageEdit/decode.js";
import { EDITABLE_MIMES, editableSize, type Size } from "#lib/composer/imageEdit/model.js";

const MAX_GOAL_OBJECTIVE_BYTES = 2048;

/** Хаб отвечает SubmittedInput: идентификатор ввода бывает и в конверте, и наверху. */
function submittedInputId(result: unknown): string | null {
  if (!result || typeof result !== "object") return null;
  const body = result as Record<string, unknown>;
  const nested = body.data && typeof body.data === "object" ? (body.data as Record<string, unknown>) : null;
  const id = body.input_id ?? body.id ?? nested?.input_id ?? nested?.id;
  return typeof id === "string" ? id : null;
}

export const EMPTY_DRAFT_REASON = "Введите сообщение или прикрепите файл";

export type SendGate = { ok: true } | { ok: false; reason: string };

export type Limits =
  | LimitsView
  | {
      max_attachment_bytes?: number;
      max_attachments_per_input?: number;
      max_input_text_bytes?: number;
      queue_limit?: number;
      upload_chunk_bytes?: number;
    };

export interface ComposerDeps {
  conversationId: string;
  chat: ChatStore;
  ops: OpJournal;
  drafts: DraftStore;
  uploads: UploadManager;
  config(): Limits;
  canSend(): Promise<"ok" | "offline">;
  connection(): ConnectionStatus;
  probe?: { mark(name: string): void };
  serverNow?(): number;
  /** Общий черновик на хабе; без него остаётся только локальный буфер. */
  serverDrafts?: DraftSyncApi;
  /** Идентификатор установки для отбрасывания эха своей записи. */
  deviceId?: string;
  /** Метаданные готового вложения для лотка на другом устройстве. */
  attachmentInfo?(id: string): Promise<{
    id: string;
    name: string;
    size: number;
  }>;
  now?(): number;
  schedule?(fn: () => void, ms: number): () => void;
  online?(): boolean;
  /** Размер решает, показывать ли карандаш: слишком большие картинки не правятся. */
  decodeImage?(file: File): Promise<Size | null>;
  /** Окно правки открывает композер; null — правка отменена или окно не открылось. */
  editImage?(file: File): Promise<File | null>;
}

interface Accepted {
  op: Op;
  key: string;
  text: string;
  detached: Upload[];
}

export class ComposerModel {
  readonly deps: ComposerDeps;
  text = $state("");
  errorMessage = $state<string | null>(null);
  /** Нажатие в работе: повторное во время проверки сети не создаёт второе сообщение. */
  sending = $state(false);
  /** Номер изменения применённого чужого черновика: по нему экран ставит курсор в конец. */
  draftApplied = $state(0);
  /** Номер изменения состояния синхронизации: реактивно будит проверки готовности поля. */
  draftEpoch = $state(0);
  /** Поколение содержимого поля: растёт на каждой локальной или чужой правке, но не на записи без изменений. */
  draftMutation = $state(0);
  #draft: DraftSync | null = null;
  #attachmentsInFlight = 0;
  #draftAttachmentIds: string[] = [];
  #reconcileToken = 0;
  /** Поколение адресата для штампа DIL: растёт на каждой правке, штамп не воскресает.
   * Реактивно: карточка, прочитавшая его, сразу видит устаревание предпросмотра. */
  dilGeneration = $state(0);
  /** Исходник каждой правимой картинки лотка: менеджер загрузок отпускает файл после загрузки. */
  #editable = new SvelteMap<string, File>();

  constructor(deps: ComposerDeps) {
    this.deps = deps;
    if (deps.serverDrafts) {
      this.#draft = new DraftSync({
        deviceId: deps.deviceId ?? "local",
        api: deps.serverDrafts,
        current: () => this.text,
        currentAttachments: () => this.#draftAttachmentIds,
        apply: (text, attachmentIds) => {
          this.dilGeneration += 1;
          this.text = text;
          this.#draftAttachmentIds = [...attachmentIds];
          this.draftApplied += 1;
          void this.#reconcileAttachments(attachmentIds);
        },
        local: {
          load: () => deps.drafts.load(deps.conversationId),
          set: (text, edit) =>
            deps.drafts.set(deps.conversationId, {
              text,
              ...(edit?.baseRevision !== undefined
                ? { baseRevision: edit.baseRevision }
                : {}),
              ...(edit?.unsynced !== undefined
                ? { unsynced: edit.unsynced }
                : {}),
              ...(edit?.attachments !== undefined
                ? { attachments: edit.attachments }
                : {}),
            }),
          clear: () => deps.drafts.clear(deps.conversationId),
        },
        now: deps.now ?? (() => Date.now()),
        schedule:
          deps.schedule ??
          ((fn, ms) => {
            const timer = setTimeout(fn, ms);
            return () => clearTimeout(timer);
          }),
        online: deps.online ?? (() => true),
      });
    }
  }

  /** Готовые вложения лотка в порядке показа. */
  #readyAttachmentIds(): string[] {
    return this.deps.uploads
      .list(this.deps.conversationId)
      .filter((item) => item.phase === "ready" && item.attachmentId)
      .map((item) => item.attachmentId!);
  }

  /** Загружает общий черновик и локальный буфер; возвращённые вложения встают в лоток. */
  async startDraft(server: DraftRecord | null): Promise<void> {
    if (!this.#draft) return;
    const attachments = await this.#draft.start(server);
    this.draftEpoch += 1;
    this.draftMutation += 1;
    if (attachments.length > 0) {
      this.deps.uploads.restore(this.deps.conversationId, attachments);
      this.deps.drafts.set(this.deps.conversationId, { attachments: [] });
    }
  }

  typed(): void {
    this.dilGeneration += 1;
    this.draftEpoch += 1;
    this.draftMutation += 1;
    this.#draft?.typed();
  }

  /**
   * Штамп адресата для предпросмотра DIL: поколение правок, ревизия черновика,
   * его точный текст и готовые вложения. Снимается при показе предпросмотра и сверяется при
   * присоединении, поэтому печать владельца или чужая правка после
   * предпросмотра делают согласие недействительным.
   */
  dilDraftSnapshot(): string | null {
    const draft = this.#draft;
    if (!draft || !draft.hydrated || draft.hasPendingRemote || draft.saving) return null;
    if (this.sending || this.#attachmentsInFlight > 0) return null;
    if (this.deps.chat.rewinding || this.deps.chat.deleted) return null;
    return JSON.stringify({
      generation: this.dilGeneration,
      revision: draft.revision,
      text: this.text,
      attachments: this.#readyAttachmentIds()
    });
  }

  /**
   * Явное присоединение текста карточки DIL к черновику этого редактора.
   * Допустимо только со штампом, снятым при показе предпросмотра, и только
   * пока адресат в точности тот же. Текст проходит повторную проверку
   * помощника (команды, лимиты в UTF-8, управляющие символы), вложения не
   * трогаются, отправки нет — дальше работает обычная синхронизация черновика.
   */
  appendDilSuggestion(preview: string, token: string | null): boolean {
    if (token === null || this.dilDraftSnapshot() !== token) return false;
    const result = appendDilDraft(this.text, preview);
    if (!result.ok) return false;
    this.text = result.text;
    this.typed();
    return true;
  }

  remoteDraft(record: DraftRecord | null): void {
    const before = this.#draft?.revision ?? null;
    this.#draft?.remote(record);
    this.draftEpoch += 1;
    if ((this.#draft?.revision ?? null) !== before) this.draftMutation += 1;
  }

  /** Снимок: пустой черновик очищает поле, если владелец ничего не набрал после синхронизации. */
  snapshotDraft(record: DraftRecord | null): void {
    const before = this.#draft?.revision ?? null;
    this.#draft?.snapshot(record);
    this.draftEpoch += 1;
    if ((this.#draft?.revision ?? null) !== before) this.draftMutation += 1;
  }

  flushDraft(): Promise<void> {
    const flushing = this.#draft?.flush() ?? Promise.resolve();
    return flushing.finally(() => {
      this.draftEpoch += 1;
    });
  }

  /** Ревизия общего черновика, на которой стоит поле; `null`, пока гидратация не закончена. */
  get draftRevision(): number | null {
    void this.draftEpoch;
    return this.#draft?.hydrated ? this.#draft.revision : null;
  }

  /** Поле синхронизировано и не ждёт чужой правки или собственной записи. */
  get draftIdle(): boolean {
    void this.draftEpoch;
    return (
      !!this.#draft &&
      this.#draft.hydrated &&
      !this.#draft.hasPendingRemote &&
      !this.#draft.saving &&
      !this.#draft.dirty
    );
  }

  /**
   * Подстановка подсказки вернулась с хаба: обновляет базу черновика и только
   * при неизменённом поле ставит саму фразу, не затирая новых правок владельца.
   */
  adoptInserted(text: string, revision: number, applied: boolean): boolean {
    const adopted = this.#draft?.adoptInserted(text, revision, applied) ?? false;
    this.draftEpoch += 1;
    if (adopted) this.draftMutation += 1;
    return adopted;
  }

  /** Авторитетная сверка после неопределённого исхода: только состояние сервера, без вывода об успехе. */
  reconcileDraft(record: DraftRecord | null, preserveLocal = false): boolean {
    const applied = this.#draft?.reconcile(record, preserveLocal) ?? false;
    this.draftEpoch += 1;
    if (applied) this.draftMutation += 1;
    return applied;
  }

  leaveDraft(): Promise<void> {
    const leaving = this.#draft?.leave() ?? Promise.resolve();
    return leaving.finally(() => {
      this.draftEpoch += 1;
    });
  }

  /** Смена лотка: готовые вложения и удаление должны попасть в общий черновик. */
  attachmentsChanged(): void {
    if (this.#attachmentsInFlight > 0) return;
    this.#draftAttachmentIds = this.#readyAttachmentIds();
    this.typed();
  }

  async #reconcileAttachments(ids: string[]): Promise<void> {
    const token = ++this.#reconcileToken;
    this.#attachmentsInFlight += 1;
    try {
      const ready = this.deps.uploads
        .list(this.deps.conversationId)
        .filter((item) => item.phase === "ready" && item.attachmentId);
      for (const item of ready) {
        if (!ids.includes(item.attachmentId!)) {
          await this.deps.uploads.cancel(item.id).catch(() => undefined);
        }
      }
      const known = this.deps.uploads
        .list(this.deps.conversationId)
        .filter((item) => item.phase === "ready" && item.attachmentId)
        .map((item) => item.attachmentId!);
      const missing = ids.filter((id) => !known.includes(id));
      if (missing.length > 0 && this.deps.attachmentInfo) {
        const found = await Promise.all(
          missing.map((id) =>
            this.deps.attachmentInfo!(id).catch(() => null),
          ),
        );
        this.deps.uploads.restore(
          this.deps.conversationId,
          found.filter(
            (item): item is { id: string; name: string; size: number } =>
              item !== null,
          ),
        );
      }
      if (token !== this.#reconcileToken) return;
      this.#draftAttachmentIds = this.#readyAttachmentIds();
      this.deps.drafts.set(this.deps.conversationId, {
        attachments: this.deps.uploads
          .list(this.deps.conversationId)
          .filter((item) => item.phase === "ready" && item.attachmentId)
          .map((item) => ({
            id: item.attachmentId!,
            name: item.name,
            size: item.size,
          })),
      });
    } finally {
      this.#attachmentsInFlight -= 1;
    }
  }

  /** Ни текста, ни файлов в лотке: поле можно заполнить, ничего не потеряв. */
  get empty(): boolean {
    return (
      !this.text &&
      this.deps.uploads.list(this.deps.conversationId).every((item) => item.phase === "cancelled")
    );
  }

  get gate(): SendGate {
    return this.#gateFor(this.text);
  }

  #gateFor(text: string): SendGate {
    const trimmed = text.trim();
    const uploadsList = this.deps.uploads.list(this.deps.conversationId);
    const activeUploads = uploadsList.filter(
      (u) => u.phase !== "cancelled" && u.phase !== "failed",
    );

    // 0. Файл не загрузился: без него сообщение ушло бы молча неполным.
    if (uploadsList.some((u) => u.phase === "failed")) {
      return { ok: false, reason: "Файл не загрузился: повторите или уберите его" };
    }

    // 1. Пустой ввод без вложений
    if (trimmed.length === 0 && activeUploads.length === 0) {
      return { ok: false, reason: EMPTY_DRAFT_REASON };
    }

    // 2. Вложения ещё загружаются
    const pending = activeUploads.filter((u) => u.phase !== "ready");
    if (pending.length > 0) {
      return {
        ok: false,
        reason: `Файлы ещё загружаются (${pending.length} из ${activeUploads.length})`,
      };
    }

    // 3. Текст превышает лимит в 256 КиБ (проверяется UTF-8 только если длина * 3 может превысить лимит)
    const maxBytes = this.deps.config()?.max_input_text_bytes ?? 262_144;
    if (text.length * 3 > maxBytes) {
      if (utf8Length(text) > maxBytes) {
        return { ok: false, reason: "Текст длиннее 256 КиБ" };
      }
    }

    // 4. Очередь заполнена
    const queueLimit = this.deps.config()?.queue_limit ?? 100;
    if (this.deps.chat.queue.queued >= queueLimit) {
      return {
        ok: false,
        reason: `Очередь заполнена (${queueLimit}): дождитесь выполнения`,
      };
    }

    return { ok: true };
  }

  async send(): Promise<void> {
    if (this.sending || !this.gate.ok) return;
    await this.#press(() => this.#accept());
  }

  /**
   * «Отправить как цель»: текст поля становится целью вместо обычного сообщения.
   * Ответа в ленте нет — состояние приходит живым событием goal_changed.
   */
  async sendAsGoal(): Promise<void> {
    const objective = this.text.trim();
    if (this.sending || !objective || utf8Length(objective) > MAX_GOAL_OBJECTIVE_BYTES) return;
    this.sending = true;
    this.errorMessage = null;
    try {
      await intents.run(`goal-set:${this.deps.conversationId}`, (key) =>
        setGoal(this.deps.conversationId, { action: "set", objective }, key),
      );
    } catch (err) {
      // Текст остаётся в поле: цель не поставлена, и владелец видит почему.
      this.errorMessage = errorText(err, "Не удалось поставить цель");
      return;
    } finally {
      this.sending = false;
    }
    this.text = "";
    void this.deps.drafts.clear(this.deps.conversationId).catch(() => undefined);
    // Общий черновик хаб чистит только при приёме сообщения, цель его не трогает: без пустой записи
    // текст цели вернулся бы в поле при следующем открытии чата и на других устройствах.
    this.typed();
    await this.flushDraft();
  }

  /**
   * «Влить в ход»: сообщение идёт обычным путём в очередь, и сразу после приёма
   * хаб получает ту же команду send-now, что и кнопка «Влить» в полосе очереди.
   */
  async sendSteer(): Promise<void> {
    if (this.sending || !this.gate.ok) return;
    this.sending = true;
    let accepted: Accepted | null = null;
    try {
      accepted = await this.#accept();
    } finally {
      this.sending = false;
    }
    if (!accepted) return;
    await this.#deliver(accepted);
    if (accepted.op.state !== "committed") return;
    const inputId = submittedInputId(accepted.op.result);
    if (!inputId) return;
    const input = this.deps.chat.inputs.get(accepted.key);
    if (input && !input.id) input.id = inputId;
    const outcome = await sendNow({ id: inputId }, this.deps.conversationId);
    if (input) input.steer = outcome === "requested" ? "pending" : "returned";
  }

  async #press(accept: () => Promise<Accepted | null>): Promise<void> {
    this.sending = true;
    let accepted: Accepted | null;
    try {
      accepted = await accept();
    } finally {
      // Флаг держат только проверка сети и запись в журнал: доставка может идти сколько угодно.
      this.sending = false;
    }
    if (accepted) await this.#deliver(accepted);
  }

  async #accept(): Promise<Accepted | null> {
    const sendText = this.text;
    const readyUploads = this.deps.uploads
      .list(this.deps.conversationId)
      .filter((u) => u.phase === "ready");

    // Поле свободно с нажатия: текст, набранный за время проверки сети, не прилипнет к этому сообщению.
    this.text = "";
    if (!this.#mayGo(sendText, await this.deps.canSend())) return null;
    const attachmentIds = readyUploads
      .map((u) => u.attachmentId!)
      .filter(Boolean);
    const attachmentRefs: AttachmentRef[] = readyUploads.map((u) => ({
      attachment_id: u.attachmentId ?? u.id,
      name: u.name,
      mime: u.mime || "application/octet-stream",
      size: u.size,
      sha256: "",
      image: attachmentKind({ name: u.name, mime: u.mime ?? "", image: false, size: u.size }) === "image",
    }));

    const key = crypto.randomUUID();
    const createdAt = this.deps.serverNow ? this.deps.serverNow() : Date.now();

    // Шаг 1: локальный элемент: пузырь в ленте, если сообщению ничто не мешает, иначе плашка. Текст остаётся в черновике, пока операция не легла в журнал.
    this.deps.probe?.mark("send_pressed");
    const localInput = freshInput(key, sendText, createdAt, attachmentRefs);
    this.deps.chat.admitLocal(localInput);
    this.errorMessage = null;
    this.deps.probe?.mark("input_painted");

    // Шаг 2: сохранение операции в журнал (IndexedDB)
    let op: Op<{
      content: Array<{ type: "text"; text: string }>;
      attachment_ids?: string[];
    }>;
    try {
      const body = {
        content: [{ type: "text" as const, text: sendText }],
        attachment_ids: attachmentIds.length > 0 ? attachmentIds : undefined,
        device_id: this.deps.deviceId,
      };
      op = await this.deps.ops.begin("input", body, {
        conversationId: this.deps.conversationId,
        persist: true,
        key,
      });
    } catch (err) {
      this.deps.chat.discardLocal(key);
      this.#giveBack(sendText);
      this.errorMessage = "Не удалось сохранить на устройстве";
      throw err;
    }

    // Шаг 3: файлы уходят из лотка, запрос удаления черновика отправку не задерживает.
    // Текст, набранный после нажатия, живёт в черновике, поэтому его не трогаем.
    const detached = this.deps.uploads.detach(readyUploads.map((u) => u.id));
    if (!this.text) {
      this.#draft?.sent();
      void this.deps.drafts.clear(this.deps.conversationId).catch(() => undefined);
    } else {
      this.typed();
    }
    return { op, key, text: sendText, detached };
  }

  /** Шаг 4: доставка. Отказ хаба возвращает текст и файлы, остальное журнал повторяет сам. */
  async #deliver({ op, key, text, detached }: Accepted): Promise<void> {
    await this.deps.ops.run(op).catch(() => undefined);
    if (op.state !== "refused") return;
    this.#restore(key, text, detached);
    this.errorMessage = op.refusal?.message ?? "Отклонено";
  }

  /** После проверки сети: нажатие либо идёт дальше, либо текст возвращается в поле. */
  #mayGo(text: string, reach: "ok" | "offline"): boolean {
    if (reach === "ok" && this.#gateFor(text).ok) return true;
    this.#giveBack(text);
    if (reach === "offline") {
      this.errorMessage =
        "Нет связи: сообщение сохранено как черновик и не отправлено";
      this.deps.drafts.set(this.deps.conversationId, { text: this.text });
      this.typed();
    }
    return false;
  }

  #giveBack(text: string): void {
    this.text = this.text ? `${text}\n${this.text}` : text;
    this.typed();
  }

  #restore(key: string, text: string, detached: Upload[]): void {
    this.#giveBack(text);
    this.deps.drafts.set(this.deps.conversationId, { text: this.text });
    this.typed();
    this.deps.chat.discardLocal(key);
    this.deps.uploads.reattach(detached);
  }

  /** Сообщение вернулось не из этого нажатия: например, хаб отказал после перезагрузки. */
  takeBack({ text, attachments, notice }: Returned): void {
    if (text) this.#giveBack(text);
    this.deps.drafts.set(this.deps.conversationId, { text: this.text });
    this.typed();
    this.deps.uploads.restore(this.deps.conversationId, attachments);
    if (notice) this.errorMessage = notice;
  }

  async sendLater(at: number): Promise<void> {
    if (this.sending) return;
    await this.#press(() => this.#acceptLater(at));
  }

  async #acceptLater(at: number): Promise<Accepted | null> {
    const now = this.deps.serverNow ? this.deps.serverNow() : Date.now();
    const valid = validateScheduleTime(at, now);
    if (valid !== "ok") {
      this.errorMessage =
        valid === "too_soon"
          ? "Слишком близкое время отправки"
          : "Слишком далёкое время отправки";
      return null;
    }

    if (!this.gate.ok) return null;

    const sendText = this.text;
    const readyUploads = this.deps.uploads
      .list(this.deps.conversationId)
      .filter((u) => u.phase === "ready");

    this.text = "";
    if (!this.#mayGo(sendText, await this.deps.canSend())) return null;
    const attachmentIds = readyUploads
      .map((u) => u.attachmentId!)
      .filter(Boolean);

    const key = crypto.randomUUID();
    let op: Op;
    try {
      op = await this.deps.ops.begin(
        "scheduled",
        {
          content: [{ type: "text" as const, text: sendText }],
          attachment_ids: attachmentIds.length > 0 ? attachmentIds : undefined,
          run_at: new SvelteDate(at).toISOString(),
          device_id: this.deps.deviceId,
        },
        { conversationId: this.deps.conversationId, persist: true, key },
      );
    } catch (err) {
      this.#giveBack(sendText);
      this.errorMessage = "Не удалось сохранить на устройстве";
      throw err;
    }

    const detached = this.deps.uploads.detach(readyUploads.map((u) => u.id));
    this.errorMessage = null;
    if (!this.text) {
      this.#draft?.sent();
      void this.deps.drafts.clear(this.deps.conversationId).catch(() => undefined);
    } else {
      this.typed();
    }
    return { op, key, text: sendText, detached };
  }

  attach(files: FileList | File[]): void {
    const list = this.deps.uploads.list(this.deps.conversationId);
    let count = list.filter(
      (u) => u.phase !== "cancelled" && u.phase !== "failed",
    ).length;
    for (const file of Array.from(files)) {
      try {
        const upload = this.deps.uploads.add(this.deps.conversationId, file, count);
        count += 1;
        this.#checkEditable(upload.id, file);
      } catch (err) {
        this.#limitMessage(err);
      }
    }
  }

  /** Карандаш у вложения: есть только у картинки, которую редактор сможет открыть. */
  canEdit(id: string): boolean {
    return this.#editable.has(id);
  }

  /** «Готово» ставит правленый файл на место старого; «Отмена» оставляет вложение как есть. */
  async edit(id: string): Promise<void> {
    const source = this.#editable.get(id);
    if (!source || !this.deps.editImage) return;
    const edited = await this.deps.editImage(source);
    // Вложение могли убрать, пока окно было открыто: возвращать его нельзя.
    if (!edited || !this.#present(id)) return;
    try {
      const upload = this.deps.uploads.replace(id, edited);
      this.#editable.delete(id);
      // Правленый файл — обрезка исходника: он заведомо помещается в редактор.
      this.#editable.set(upload.id, edited);
    } catch (err) {
      this.#limitMessage(err);
    }
  }

  /** Размер узнаётся в фоне: загрузка не ждёт декодирования. */
  #checkEditable(id: string, file: File): void {
    if (!this.deps.editImage || !EDITABLE_MIMES.has(file.type)) return;
    const decode = this.deps.decodeImage ?? imageSize;
    void decode(file)
      .then((size) => {
        if (size && editableSize(size) && this.#present(id)) this.#editable.set(id, file);
      })
      .catch(() => undefined);
  }

  #present(id: string): boolean {
    return this.deps.uploads
      .list(this.deps.conversationId)
      .some((item) => item.id === id && item.phase !== "cancelled");
  }

  #limitMessage(err: unknown): void {
    if (!(err instanceof UploadLimitError)) return;
    if (err.reason === "too_large") this.errorMessage = "Файл больше 100 МиБ";
    else if (err.reason === "too_many")
      this.errorMessage = "Не более 10 файлов в одном сообщении";
  }
}
