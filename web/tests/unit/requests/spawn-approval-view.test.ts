import { describe, expect, it } from 'vitest';
import { spawnApprovalView } from '#lib/requests/spawnApprovalView.js';

function access(payload: Record<string, unknown>): string | undefined {
  const view = spawnApprovalView(payload);
  return view.facts.find((fact) => fact.label === 'Права')?.value;
}

const CODEX_ASK =
  'Codex работает без песочницы. Команды и правки могут выполняться без вопроса.';

describe('spawnApprovalView', () => {
  it('называет фактический доступ Codex и отдельно предупреждает о режиме шире родителя', () => {
    expect(access({ harness: 'codex', permission_mode: 'ask', wider_than_parent: true, brief: 'b' })).toBe(
      `${CODEX_ASK} Права шире, чем у родителя.`,
    );
  });

  it('без пометки всё равно называет доступ Codex', () => {
    const value = access({ harness: 'codex', permission_mode: 'ask', brief: 'b' });
    expect(value).toBe(CODEX_ASK);
    expect(value).not.toContain('шире, чем у родителя');
  });

  it('различает owner, bypass и read_only', () => {
    const owner = access({ harness: 'codex', permission_mode: 'owner', brief: 'b' });
    const bypass = access({ harness: 'codex', permission_mode: 'bypass', brief: 'b' });
    const readOnly = access({ harness: 'codex', permission_mode: 'read_only', brief: 'b' });

    expect(owner).toContain('config.toml');
    expect(bypass).toContain('без подтверждений');
    expect(readOnly).toContain('только для чтения');
    expect(new Set([owner, bypass, readOnly]).size).toBe(3);
  });

  it('не подставляет чужим харнессам подсказку Claude, но сохраняет предупреждение', () => {
    expect(access({ harness: 'claude_code', permission_mode: 'bypass', brief: 'b' })).toBeUndefined();
    expect(access({ harness: 'opencode', permission_mode: 'ask', brief: 'b' })).toBeUndefined();
    expect(access({ permission_mode: 'ask', brief: 'b' })).toBeUndefined();

    const wider = access({ harness: 'opencode', permission_mode: 'ask', wider_than_parent: true, brief: 'b' });
    expect(wider).toBe('Права шире, чем у родителя.');
    expect(wider).not.toContain('OpenCode');
    expect(wider).not.toContain('Claude');
    expect(access({ permission_mode: 'ask', wider_than_parent: true, brief: 'b' })).toBe(
      'Права шире, чем у родителя.',
    );
  });
});
