import type { components } from '#lib/api/generated/openapi.js';
import { fmt } from '#lib/format/ru.js';

export type LoginView = components['schemas']['LoginView'];

/** Пометка потерянного входа OpenCode на машине и её особая причина. */
export interface LoginMark {
  required: boolean;
  sso: boolean;
}

type HarnessMark = {
  id: string;
  auth?: string | null;
  auth_reason?: string | null;
};

/**
 * Пометка живёт только на харнессе OpenCode: вход `opencode` и `opencode-go` общий,
 * а пометка ставится обоим провайдерам одной строкой харнесса.
 */
export function opencodeAuthMark(
  machine: { harnesses?: readonly HarnessMark[] } | null | undefined,
): LoginMark {
  const harness = machine?.harnesses?.find((item) => item.id === 'opencode');
  return {
    required: harness?.auth === 'required',
    sso: harness?.auth_reason === 'sso_required',
  };
}

export function bannerTitle(machineName: string): string {
  return `OpenCode на ${machineName} потерял вход`;
}

/** SSO кодом устройства не лечится: вход идёт через браузер поставщика удостоверений. */
export const SSO_HINT =
  'Вход OpenCode идёт через SSO: код устройства не поможет, войдите на самой машине';

export const UNSUPPORTED_COMMAND =
  'canterlot-worker opencode auth login --config <путь к worker.toml>';

export const UNSUPPORTED_HINT =
  'Воркер этой машины старой версии: войдите в OpenCode командой в терминале на машине';

const FAILED_REASONS: Record<string, string> = {
  not_ready: 'OpenCode на машине ещё не готов ко входу. Попробуйте ещё раз',
  unexpected_flow: 'OpenCode предложил неожиданный способ входа',
  denied: 'Вход отклонили',
  expired: 'Срок входа истёк',
  server_error: 'OpenCode не смог начать вход',
  cancelled: 'Вход отменён',
  machine_offline: 'Машина не в сети',
};

/** Короткая причина для неудачной или законченной попытки; для текущей — пусто. */
export function loginReasonText(
  state: string | null | undefined,
  reason: string | null | undefined,
  unavailableReason: string | null | undefined = null,
): string {
  if (unavailableReason === 'machine_unavailable') return 'Машина не в сети';
  if (unavailableReason === 'capability_missing')
    return 'Воркер этой машины старой версии';
  if (state === 'expired') return 'Срок входа истёк';
  if (state === 'cancelled') return 'Вход отменён';
  if (state !== 'failed') return '';
  return (reason && FAILED_REASONS[reason]) || 'Вход не удался';
}

/** Оставшееся до `expires_at` время; на исходе — «Срок истёк». */
export function loginCountdown(
  expiresAt: string | null | undefined,
  now: number,
): string {
  if (!expiresAt) return '';
  const left = Date.parse(expiresAt) - now;
  if (!Number.isFinite(left) || left <= 0) return 'Срок истёк';
  return `Осталось ${fmt.duration(left)}`;
}

export function accountLine(label: string | null | undefined): string {
  const name = label?.trim();
  return name ? `Подключено: ${name}` : 'Подключено';
}

export function resumeLabel(count: number): string {
  return `Продолжить ${count} ${fmt.plural(count, ['упавшую сессию', 'упавшие сессии', 'упавших сессий'])}`;
}

/**
 * Модель принадлежит провайдерам, чей вход OpenCode общий: пометка харнесса относится
 * и к `opencode`, и к `opencode-go`. Неизвестная модель не прячет плашку.
 */
export function modelOnLostProvider(model: string | null | undefined): boolean {
  const provider = model?.split('/')[0];
  return !provider || provider === 'opencode' || provider === 'opencode-go';
}

/** Строка продолжения нужна после удачного входа и уже во время него, когда есть что продолжать. */
export function showResumeRow(
  view: Pick<LoginView, 'state' | 'resumable_count'>,
): boolean {
  return (view.state === 'pending' || view.state === 'complete') && view.resumable_count > 0;
}
