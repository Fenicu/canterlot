import * as client from "#lib/api/client.js";
import type { components } from "#lib/api/generated/openapi.js";
import { intents } from "#lib/ops/intent.js";

export type SpendOutcome = components["schemas"]["SpendOutcome"];
export type SettingsPatch = components["schemas"]["SettingsPatch"];
export type CrunchSetting = components["schemas"]["CrunchSetting"];

/**
 * Команда без ключа от вызывающего идёт через намерение: двойное нажатие ждёт тот же запрос,
 * а повтор после обрыва связи уходит тем же ключом.
 */
function once<T>(
  scope: string,
  key: string | undefined,
  call: (key: string) => Promise<T>,
): Promise<T> {
  return key ? call(key) : intents.run(scope, call);
}

/** Команда ещё в полёте: кнопку стоит показать занятой. */
export function controlBusy(scope: string): boolean {
  return intents.busy(scope);
}

export async function stopSession(
  conversationId: string,
  opts?: { force?: boolean; key?: string },
) {
  const force = opts?.force ?? false;
  return once(`stop:${conversationId}:${force}`, opts?.key, (key) =>
    client.stop(conversationId, { force }, key),
  );
}

/** Остановить цель: та же идемпотентная команда, что и у остальных действий шапки. */
export async function stopGoal(conversationId: string, key?: string) {
  return once(`goal-clear:${conversationId}`, key, (used) =>
    client.setGoal(conversationId, { action: "clear" }, used),
  );
}

export async function resumeSession(
  conversationId: string,
  opts?: { continue_queue?: boolean; key?: string },
) {
  const continueQueue = opts?.continue_queue ?? false;
  return once(`resume:${conversationId}:${continueQueue}`, opts?.key, (key) =>
    client.resume(conversationId, { continue_queue: continueQueue }, key),
  );
}

export async function continueSessionQueue(
  conversationId: string,
  key?: string,
) {
  return once(`continue:${conversationId}`, key, (used) =>
    client.continueQueue(conversationId, used),
  );
}

export async function resolveOwnerLost(conversationId: string, key?: string) {
  return once(`resolve:${conversationId}`, key, (used) =>
    client.resolveOwnerLost(conversationId, used),
  );
}

export async function compactSessionContext(
  conversationId: string,
  key?: string,
) {
  return once(`compact:${conversationId}`, key, (used) =>
    client.compact(conversationId, used),
  );
}

export type ReserveHoldView = components["schemas"]["ReserveHoldView"];
export type ReserveHoldProof = components["schemas"]["ReserveHoldProof"];

export async function loadReserveHold(
  conversationId: string,
): Promise<ReserveHoldView> {
  const res = await client.getReserveHold(conversationId);
  return res.data;
}

/** Явная подготовка старого резерва без расхода: повтор идёт тем же ключом. */
export async function prepareReserveHold(
  conversationId: string,
  key?: string,
): Promise<ReserveHoldView> {
  const res = await once(`reserve-prepare:${conversationId}`, key, (used) =>
    client.prepareReserveHold(conversationId, used),
  );
  return res.data;
}

function reserveProofScope(
  conversationId: string,
  proof: ReserveHoldProof,
): string {
  return [
    "spend",
    conversationId,
    proof.conversation_id,
    proof.subscription,
    proof.account,
    proof.episode_id,
    proof.conversation_generation,
    proof.hold_generation,
    proof.effective_model,
  ].join(":");
}

export async function spendSessionReserve(
  conversationId: string,
  proof: ReserveHoldProof,
  key?: string,
): Promise<{ outcome: SpendOutcome; message?: string }> {
  const res = await once(
    reserveProofScope(conversationId, proof),
    key,
    (used) => client.spendReserve(conversationId, proof, used),
  );
  const outcome = res.data;
  let message: string | undefined;
  if (outcome === "already_continued") {
    message = "Резерв уже потрачен в этой сессии";
  } else if (outcome === "not_held") {
    message = "Пауза уже снята";
  }
  return { outcome, message };
}

export async function snoozeSession(
  conversationId: string,
  until: Date,
  key?: string,
) {
  const body = { until: until.toISOString() };
  return once(`snooze:${conversationId}:${body.until}`, key, (used) =>
    client.setSnooze(conversationId, body, used),
  );
}

export async function clearSnooze(conversationId: string, key?: string) {
  return once(`unsnooze:${conversationId}`, key, (used) =>
    client.clearSnooze(conversationId, used),
  );
}

export async function setNotificationsMuted(
  conversationId: string,
  muted: boolean,
  key?: string,
) {
  return once(`notifications:${conversationId}:${muted}`, key, (used) =>
    client.setNotificationsMuted(conversationId, { muted }, used),
  );
}

type AutoResumeAction = "arm" | "cancel";

const autoResumeScopes = new Map<string, string>();
let autoResumeGeneration = 0;

function autoResumeScopeId(conversationId: string, action: AutoResumeAction): string {
  return JSON.stringify([conversationId, action]);
}

function onceAutoResume<T>(
  conversationId: string,
  action: AutoResumeAction,
  key: string | undefined,
  call: (key: string) => Promise<T>,
): Promise<T> {
  if (key) return call(key);
  const id = autoResumeScopeId(conversationId, action);
  let scope = autoResumeScopes.get(id);
  if (scope === undefined) {
    scope = `one-shot-wake:${id}:${++autoResumeGeneration}:`;
    autoResumeScopes.set(id, scope);
  }
  return intents.run(scope, call);
}

/** После смены карточки старый запрос может ещё ждать ответа. Новому нужна своя область. */
export function retireAutoResumeIntent(conversationId: string, action: AutoResumeAction): void {
  const id = autoResumeScopeId(conversationId, action);
  const scope = autoResumeScopes.get(id);
  if (scope === undefined) return;
  autoResumeScopes.delete(id);
  intents.forget(scope);
}

export async function resumeAtReset(conversationId: string, key?: string) {
  return onceAutoResume(conversationId, "arm", key, (used) =>
    client.resumeAtReset(conversationId, used),
  );
}

export async function cancelResumeAtReset(conversationId: string, key?: string) {
  return onceAutoResume(conversationId, "cancel", key, (used) =>
    client.cancelResumeAtReset(conversationId, used),
  );
}

export async function updateCrunch(
  conversationId: string,
  body: CrunchSetting,
  key?: string,
) {
  return once(`crunch:${conversationId}:${JSON.stringify(body)}`, key, (used) =>
    client.setCrunch(conversationId, body, used),
  );
}

export async function updateSettings(
  conversationId: string,
  body: SettingsPatch,
  key?: string,
) {
  return once(
    `settings:${conversationId}:${JSON.stringify(body)}`,
    key,
    (used) => client.patchSettings(conversationId, body, used),
  );
}

export async function acceptSession(
  conversationId: string,
  opts?: { force?: boolean; key?: string },
) {
  const force = opts?.force ?? false;
  return once(`accept:${conversationId}:${force}`, opts?.key, (key) =>
    client.accept(conversationId, { force }, key),
  );
}
