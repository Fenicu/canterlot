import { describe, expect, it } from 'vitest';
import {
  UNSUPPORTED_COMMAND,
  accountLine,
  bannerTitle,
  loginCountdown,
  loginReasonText,
  modelOnLostProvider,
  opencodeAuthMark,
  resumeLabel,
  showResumeRow,
} from '#lib/screens/machines/login.js';

describe('machines screen: OpenCode sign-in', () => {
  it('shows the banner only for a lost OpenCode sign-in', () => {
    expect(opencodeAuthMark({ harnesses: [{ id: 'opencode', auth: 'required' }] })).toEqual({
      required: true,
      sso: false,
    });
    expect(opencodeAuthMark({ harnesses: [{ id: 'opencode', auth: 'ok' }] })).toEqual({
      required: false,
      sso: false,
    });
    expect(opencodeAuthMark({ harnesses: [{ id: 'claude', auth: 'required' }] })).toEqual({
      required: false,
      sso: false,
    });
    expect(opencodeAuthMark(null)).toEqual({ required: false, sso: false });
  });

  it('marks an SSO sign-in separately: a device code will not help', () => {
    expect(
      opencodeAuthMark({ harnesses: [{ id: 'opencode', auth: 'required', auth_reason: 'sso_required' }] }),
    ).toEqual({ required: true, sso: true });
  });

  it('keeps the session banner on the providers the lost sign-in belongs to', () => {
    expect(modelOnLostProvider('opencode-go/muse-spark')).toBe(true);
    expect(modelOnLostProvider('opencode/zen')).toBe(true);
    expect(modelOnLostProvider('claude-code/opus')).toBe(false);
    expect(modelOnLostProvider(null)).toBe(true);
  });

  it('names the machine in the banner', () => {
    expect(bannerTitle('dev-vm')).toBe('OpenCode на dev-vm потерял вход');
  });

  it('counts down the remaining time to expires_at', () => {
    const now = Date.parse('2026-12-09T12:00:00.000Z');
    expect(loginCountdown('2026-12-09T12:10:00.000Z', now)).toBe('Осталось 10 мин');
    expect(loginCountdown('2026-12-09T12:02:05.000Z', now)).toBe('Осталось 2 мин 5 с');
    expect(loginCountdown('2026-12-09T12:00:00.000Z', now)).toBe('Срок истёк');
    expect(loginCountdown(null, now)).toBe('');
  });

  it('names the account a completed sign-in is bound to', () => {
    expect(accountLine('owner@example.com')).toBe('Подключено: owner@example.com');
    expect(accountLine(null)).toBe('Подключено');
  });

  it('offers to continue failed sessions with a Russian plural', () => {
    expect(resumeLabel(1)).toBe('Продолжить 1 упавшую сессию');
    expect(resumeLabel(3)).toBe('Продолжить 3 упавшие сессии');
    expect(resumeLabel(5)).toBe('Продолжить 5 упавших сессий');
  });

  it('shows the resume row during and after the sign-in when there is what to continue', () => {
    expect(showResumeRow({ state: 'complete', resumable_count: 2 })).toBe(true);
    expect(showResumeRow({ state: 'pending', resumable_count: 2 })).toBe(true);
    expect(showResumeRow({ state: 'complete', resumable_count: 0 })).toBe(false);
    expect(showResumeRow({ state: 'pending', resumable_count: 0 })).toBe(false);
  });

  it('explains each failed and finished state in plain Russian', () => {
    expect(loginReasonText('failed', 'not_ready')).toContain('ещё не готов');
    expect(loginReasonText('failed', 'unexpected_flow')).toContain('неожиданный');
    expect(loginReasonText('failed', 'denied')).toBe('Вход отклонили');
    expect(loginReasonText('failed', 'expired')).toBe('Срок входа истёк');
    expect(loginReasonText('failed', 'server_error')).toContain('не смог');
    expect(loginReasonText('failed', 'machine_offline')).toBe('Машина не в сети');
    expect(loginReasonText('expired', 'expired')).toBe('Срок входа истёк');
    expect(loginReasonText('cancelled', 'cancelled')).toBe('Вход отменён');
    expect(loginReasonText('failed', 'unknown_reason')).toBe('Вход не удался');
    expect(loginReasonText('pending', null)).toBe('');
    expect(loginReasonText('complete', null)).toBe('');
  });

  it('tells an old worker to sign in in the terminal with a placeholder path', () => {
    expect(loginReasonText('pending', null, 'capability_missing')).toContain('старой версии');
    expect(loginReasonText('pending', null, 'machine_unavailable')).toBe('Машина не в сети');
    expect(UNSUPPORTED_COMMAND).toBe('canterlot-worker opencode auth login --config <путь к worker.toml>');
    expect(UNSUPPORTED_COMMAND).not.toContain('/home/');
  });
});
