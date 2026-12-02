import { describe, expect, it } from 'vitest';
import { openPermissionCommands } from '#lib/requests/pending.js';
import { createRequestItem } from '#lib/stores/requests.svelte.js';

describe('openPermissionCommands', () => {
  it('takes_commands_of_open_permission_requests_only', () => {
    const requests = [
      createRequestItem({
        id: 'req-perm',
        conversationId: 'conv-1',
        kind: 'permission',
        state: 'sending',
        payload: { tool_name: 'Bash', command: 'git pull' }
      }),
      createRequestItem({
        id: 'req-question',
        conversationId: 'conv-1',
        kind: 'question',
        state: 'open',
        payload: { questions: [{ id: 'q', text: 'Как?' }] }
      }),
      createRequestItem({
        id: 'req-closed',
        conversationId: 'conv-1',
        kind: 'permission',
        state: 'closed',
        payload: { tool_name: 'Bash', command: 'git push' }
      })
    ];

    expect([...openPermissionCommands(requests)]).toEqual(['git pull']);
  });
});
