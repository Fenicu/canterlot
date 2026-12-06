<script lang="ts">
  import { untrack } from 'svelte';
  import { getMachineMcpServers, putMachineMcpDelegation } from '#lib/api/client.js';

  type Server = { name: string; scope: string; transport: string; command: string; host: string; enabled: boolean };
  type Cli = { harness: string; installed: boolean; source: string; error: string; servers: Server[] };
  type View = { delegate_mcp_servers: string[] | null; clis: Cli[] };

  let { machineId }: { machineId: string } = $props();
  let data = $state<View | null>(null);
  let error = $state('');
  let busy = $state(false);

  function serverMeta(server: Server): string {
    return [server.scope, server.transport, server.command, server.host].filter(Boolean).join(' · ');
  }

  const titles: Record<string, string> = {
    claude_code: 'Claude Code',
    codex: 'Codex',
    opencode: 'OpenCode',
    pi: 'Pi',
  };

  $effect(() => {
    const id = machineId;
    untrack(() => void load(id));
  });

  async function load(id: string) {
    error = '';
    try {
      const { data: value } = await getMachineMcpServers(id);
      if (machineId === id) data = value as View;
    } catch {
      if (machineId === id) error = 'Не удалось прочитать MCP-серверы машины';
    }
  }

  async function toggle(name: string, checked: boolean) {
    if (!data || busy) return;
    const current = data.delegate_mcp_servers ?? [];
    const next = checked ? [...current, name] : current.filter((item) => item !== name);
    busy = true;
    try {
      const { data: value } = await putMachineMcpDelegation(
        machineId,
        { servers: next },
        crypto.randomUUID(),
      );
      data = value as View;
    } catch {
      error = 'Не удалось сохранить выбор. Повторите при восстановлении связи';
    } finally {
      busy = false;
    }
  }
</script>

<section class="mcp" aria-labelledby="mcp-servers-title" data-mcp-servers>
  <h3 id="mcp-servers-title">MCP-серверы</h3>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  {#if data}
    {#if data.delegate_mcp_servers === null}
      <p class="note">Пока действует список из worker.toml. Первое переключение задаст свой список для делегатов на этой машине</p>
    {/if}
    {#each data.clis.filter((cli) => cli.installed) as cli (cli.harness)}
      {#if cli.error}
        <p class="error" data-mcp-error={cli.harness}>Не удалось прочитать настройки {titles[cli.harness] ?? cli.harness}</p>
      {:else if cli.servers.length}
        <h4>{titles[cli.harness] ?? cli.harness}</h4>
        <ul>
          {#each cli.servers as server (server.name)}
            <li>
              <div class="row">
                <span class="name">{server.name}</span>
                <span class="meta">{serverMeta(server)}</span>
              </div>
              <label class="delegate">
                <input type="checkbox" role="switch" checked={(data?.delegate_mcp_servers ?? []).includes(server.name)}
                  disabled={busy || !server.enabled} onchange={(event) => void toggle(server.name, event.currentTarget.checked)} />
                <span>Давать делегатам</span>
              </label>
            </li>
          {/each}
        </ul>
      {/if}
    {/each}
    {#if !data.clis.some((cli) => cli.installed)}<p class="note">На этой машине нет настроенных MCP-серверов</p>{/if}
  {:else if !error}
    <p class="note">Читаю список MCP-серверов</p>
  {/if}
</section>

<style>
  .mcp { background: var(--surface); border-radius: var(--radius-card); padding: var(--s5) var(--s6); margin-block: var(--s4); }
  .mcp h3 { margin: 0 0 var(--s3); }
  .mcp h4 { margin: var(--s4) 0 var(--s2); font-size: var(--fs-meta); color: var(--muted); }
  .mcp ul { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--s3); }
  .mcp li { display: grid; gap: var(--s2); padding-block: var(--s2); border-top: var(--hairline) solid var(--line); }
  .mcp li:first-child { border-top: 0; }
  .mcp .row { display: grid; gap: var(--s1); }
  .mcp .name { font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  .mcp .meta { color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .mcp .delegate { display: flex; align-items: center; gap: var(--s2); min-height: var(--s10); }
  .mcp .note { margin: var(--s3) 0 0; color: var(--muted); font-size: var(--fs-meta); }
  .mcp .error { margin: var(--s3) 0 0; color: var(--danger); font-size: var(--fs-meta); }
</style>
