import { describe, expect, it } from 'vitest';
import { spawnApprovalView } from '#lib/requests/spawnApprovalView.js';

function access(payload: Record<string, unknown>): string | undefined {
  const view = spawnApprovalView(payload);
  return view.facts.find((fact) => fact.label === 'Права')?.value;
}

describe('spawnApprovalView', () => {
  it('называет фактический доступ Codex и предупреждает о режиме шире родителя', () => {
    const value = access({ harness: 'codex', permission_mode: 'ask', wider_than_parent: true, brief: 'b' });
    expect(value).toContain('шире, чем у родителя');
    expect(value).toContain('без песочницы');
    expect(value).toContain('без вопроса');
  });

  it('без пометки всё равно называет доступ выбранного режима', () => {
    const value = access({ harness: 'codex', permission_mode: 'ask', brief: 'b' });
    expect(value).toContain('без песочницы');
    expect(value).toContain('без вопроса');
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
});
