import { leaveAttachmentNotice } from "#lib/composer/attachmentNotice.js";
import type { DraftAttachment, DraftStore } from "#lib/drafts/store.js";
import type { Op } from "#lib/ops/journal.js";
import { inputOfBody } from "#lib/stores/inputs.js";

export interface Returned {
  text: string;
  attachments: DraftAttachment[];
  notice?: string;
}

interface MountedComposer {
  take(returned: Returned): void;
  /** Пусты ли поле и лоток: только такое поле заполняется без спроса. */
  empty(): boolean;
}

const composers = new Map<string, MountedComposer>();

export function bindReturned(
  conversationId: string,
  take: (returned: Returned) => void,
  empty: () => boolean = () => false,
): () => void {
  const composer = { take, empty };
  composers.set(conversationId, composer);
  return () => {
    if (composers.get(conversationId) === composer) composers.delete(conversationId);
  };
}

/** Смонтированный композер принимает сообщение сам, иначе оно ждёт в черновике разговора. */
export async function returnToComposer(
  conversationId: string,
  returned: Returned,
  drafts: DraftStore,
): Promise<void> {
  const composer = composers.get(conversationId);
  if (composer) {
    composer.take(returned);
    return;
  }
  await drafts.prepend(conversationId, returned.text, returned.attachments);
  if (returned.notice) leaveAttachmentNotice(conversationId, returned.notice);
}

/**
 * Сообщение, которое вернул сам хаб без просьбы владельца (откат): набранное им не трогается.
 * `false` — поле занято, и сообщение осталось только там, откуда его взяли.
 */
export async function fillComposerIfEmpty(
  conversationId: string,
  returned: Returned,
  drafts: DraftStore,
): Promise<boolean> {
  const composer = composers.get(conversationId);
  if (composer) {
    if (!composer.empty()) return false;
  } else {
    const draft = await drafts.load(conversationId);
    if (draft?.text || draft?.attachments?.length) return false;
  }
  await returnToComposer(conversationId, returned, drafts);
  return true;
}

/** Строка журнала уже удалена: после перезагрузки это единственная копия сообщения. */
export async function returnRefused(op: Op, drafts: DraftStore): Promise<void> {
  if (!op.conversationId) return;
  if (op.kind !== "input" && op.kind !== "scheduled") return;
  // Удалённая сессия: возвращать некуда, а текст не должен пережить её на устройстве.
  if (op.refusal?.code === "conversation_deleted") {
    await drafts.clear(op.conversationId);
    return;
  }
  const { text, attachmentIds } = inputOfBody(op.body);
  const reason = op.refusal?.message ?? "отклонено хабом";
  await returnToComposer(
    op.conversationId,
    {
      text,
      attachments: attachmentIds.map((id) => ({ id })),
      notice: `Сообщение не доставлено и возвращено в поле ввода: ${reason}`,
    },
    drafts,
  );
}
