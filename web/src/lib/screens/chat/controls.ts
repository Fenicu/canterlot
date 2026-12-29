import * as client from "#lib/api/client.js";
import type { components } from "#lib/api/generated/openapi.js";
import { intents, RETRY_WINDOW_MS } from "#lib/ops/intent.js";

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

// Карточки паузы и ленты знают только номер беседы. Все три кнопки сжатия
// должны делить один запрос и ключ повтора в пределах текущего исполнения.
const compactExecutions = new Map<string, () => string | undefined>();

export function bindCompactExecution(conversationId: string, current: () => string | undefined) {
  compactExecutions.set(conversationId, current);
  return () => {
    if (compactExecutions.get(conversationId) === current) compactExecutions.delete(conversationId);
  };
}

// forget сравнивает префиксы. Разделитель замыкает и пустой номер исполнения.
export function compactScope(conversationId: string, execution?: string | null): string {
  return `compact:${conversationId}:${execution ?? ""}:`;
}

export async function compactSessionContext(
  conversationId: string,
  key?: string,
) {
  const execution = compactExecutions.get(conversationId)?.();
  return once(compactScope(conversationId, execution), key, (used) =>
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

interface AutoResumeObservation {
  signature: string;
  revision?: string;
}

interface AutoResumeIntent {
  scope: string;
  observation?: AutoResumeObservation;
  flight?: Promise<unknown>;
  expiry?: ReturnType<typeof setTimeout>;
}

const autoResumeQueues = new Map<string, Partial<Record<AutoResumeAction, AutoResumeObservation>>>();
const autoResumeIntents = new Map<string, AutoResumeIntent>();
let autoResumeGeneration = 0;

function autoResumeScopeId(conversationId: string, action: AutoResumeAction): string {
  return JSON.stringify([conversationId, action]);
}

function retireAutoResumeIntent(id: string, intent: AutoResumeIntent): void {
  if (autoResumeIntents.get(id) !== intent) return;
  clearTimeout(intent.expiry);
  autoResumeIntents.delete(id);
  intents.forget(intent.scope);
}

function onceAutoResume<T>(
  conversationId: string,
  action: AutoResumeAction,
  key: string | undefined,
  call: (key: string) => Promise<T>,
): Promise<T> {
  if (key) return call(key);
  const id = autoResumeScopeId(conversationId, action);
  let intent = autoResumeIntents.get(id);
  if (intent === undefined) {
    intent = {
      scope: `one-shot-wake:${id}:${++autoResumeGeneration}:`,
      observation: autoResumeQueues.get(conversationId)?.[action],
    };
    autoResumeIntents.set(id, intent);
  }
  const active = intent;
  const flight = intents.run(active.scope, call);
  if (active.flight !== flight) {
    clearTimeout(active.expiry);
    active.flight = flight;
    // У ответа и таймера свой полёт. Старый исход не убирает область нового нажатия.
    void flight.then(
      () => {
        if (active.flight === flight) retireAutoResumeIntent(id, active);
      },
      () => {
        if (active.flight !== flight || autoResumeIntents.get(id) !== active) return;
        active.expiry = setTimeout(() => {
          if (active.flight === flight) retireAutoResumeIntent(id, active);
        }, RETRY_WINDOW_MS);
      },
    );
  }
  return flight;
}

function quotaObservation(reasons: readonly unknown[], action: AutoResumeAction): string {
  const tuples: string[] = [];
  for (const item of reasons) {
    if (typeof item !== "object" || item === null) continue;
    const reason = item as Partial<components["schemas"]["PauseReason"] | components["schemas"]["HoldView"]>;
    if (action === "arm" && reason.reason === "limit_reached") {
      tuples.push(JSON.stringify([
        reason.provider ?? null, reason.account ?? "owner", reason.window ?? null,
        reason.resets_at ?? null, reason.model ?? null, reason.unmetered ?? false,
      ]));
    } else if (action === "cancel" && reason.reason === "quota_exhausted") {
      // Снимок удержания не передаёт unmetered, а событие может его содержать.
      tuples.push(JSON.stringify([
        reason.provider, reason.account ?? "owner", reason.window, reason.wake_at,
      ]));
    }
  }
  return JSON.stringify(tuples.sort());
}

function quotaObservationChanged(
  baseline: AutoResumeObservation,
  signature: string,
  revision?: string,
): boolean {
  return baseline.signature !== signature ||
    (baseline.revision !== undefined && revision !== undefined && baseline.revision !== revision);
}

export function trackAutoResumeQueue(conversationId: string) {
  const observations: Partial<Record<AutoResumeAction, AutoResumeObservation>> = {};
  autoResumeQueues.set(conversationId, observations);

  function observe(action: AutoResumeAction, reasons: readonly unknown[], revision?: string): boolean {
    if (autoResumeQueues.get(conversationId) !== observations) return false;
    const id = autoResumeScopeId(conversationId, action);
    const intent = autoResumeIntents.get(id);
    const signature = quotaObservation(reasons, action);
    // Намерение переживает хранилище чата. Старое событие с теми же причинами не стирает ревизию.
    const previous = observations[action] ?? intent?.observation;
    const observation = {
      signature,
      revision: revision ?? (previous?.signature === signature ? previous.revision : undefined),
    };
    observations[action] = observation;
    if (intent) {
      const baseline = intent.observation;
      if (baseline && quotaObservationChanged(baseline, signature, revision)) {
        retireAutoResumeIntent(id, intent);
      } else {
        intent.observation = observation;
      }
    }
    return previous !== undefined && quotaObservationChanged(previous, signature, revision);
  }

  return {
    observe,
    dispose() {
      if (autoResumeQueues.get(conversationId) === observations)
        autoResumeQueues.delete(conversationId);
    },
  };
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
