import { listConversations } from "#lib/api/client.js";
import type { ListRow } from "#lib/stores/list.svelte.js";

export async function readListPage(filter: string, cursor?: string) {
  const { data } = await listConversations({ filter, cursor, compact: true, limit: 200 });
  return { items: data.items as unknown as ListRow[], next_cursor: data.next_cursor };
}
