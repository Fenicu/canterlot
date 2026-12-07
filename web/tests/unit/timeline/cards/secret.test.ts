import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { SecretData } from '../../../../src/lib/timeline/cards/defs/secret';
import type { HubEvent } from '../../../../src/lib/timeline/hubEvent';
import { hub, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: SecretData }) | null;
}

function changed(id: string, state: string): HubEvent {
  return { kind: 'secret_request_changed', payload: { id, state } } as unknown as HubEvent;
}

describe('secret_request', () => {
  it('is_a_canterlot_tool_in_every_spelling', () => {
    expect(toolId('mcp__canterlot__secret_request')).toBe('canterlot.secret_request');
    expect(toolId('canterlot_secret_request')).toBe('canterlot.secret_request');
  });

  it('names_the_secret_and_its_purpose_and_waits', () => {
    const resolved = card(made('mcp__canterlot__secret_request', { name: 'GitLab token', purpose: 'Читать пайплайны проекта' }, hub({ request_id: 'req-1', status: 'requested' })))!;
    expect(resolved.line).toBe('Запрос секрета: «GitLab token» — Читать пайплайны проекта');
    expect(resolved.word).toEqual({ word: 'ждёт ответа', tone: 'warning' });
    expect(resolved.data).toEqual({ name: 'GitLab token', purpose: 'Читать пайплайны проекта', requestId: 'req-1', state: 'requested' });
  });

  it('the_feed_event_tells_granted_denied_and_expired', () => {
    const input = { name: 'token', purpose: 'why' };
    const answer = hub({ request_id: 'req-1', status: 'requested' });
    const granted = card(made('mcp__canterlot__secret_request', input, answer, { events: () => [changed('req-1', 'delivered')] }))!;
    expect(granted.word).toEqual({ word: 'выдан', tone: 'success' });
    const denied = card(made('canterlot_secret_request', input, answer, { events: () => [changed('req-1', 'declined')] }))!;
    expect(denied.word).toEqual({ word: 'отклонён', tone: 'danger' });
    const expired = card(made('canterlot_secret_request', input, answer, { events: () => [changed('other', 'delivered'), changed('req-1', 'expired')] }))!;
    expect(expired.word).toEqual({ word: 'истёк', tone: 'muted' });
  });

  it('an_error_and_an_unreadable_answer', () => {
    const failed = made('canterlot_secret_request', { name: 'token', purpose: 'why' }, 'too_many_secrets: The owner keeps at most 8 requests');
    failed.state = 'error';
    expect(card(failed)!.line).toBe('Запрос секрета: «token» — why');
    expect(card(failed)!.word).toMatchObject({ word: 'ошибка' });
    expect(card(made('canterlot_secret_request', { name: 'token', purpose: 'why' }, 'done'))).toBeNull();
  });
});
