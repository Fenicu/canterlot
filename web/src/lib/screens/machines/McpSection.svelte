<script lang="ts">
  import { untrack } from 'svelte';
  import {
    addMachineMcpServer,
    editMachineMcpServer,
    getMachineMcpServers,
    putMachineMcpDelegation,
    removeMachineMcpServer,
    setMachineMcpServerEnabled,
  } from '#lib/api/client.js';
  import ConfirmDialog from '#lib/ui/ConfirmDialog.svelte';

  type Server = {
    name: string;
    scope: string;
    transport: string;
    command: string;
    host: string;
    enabled: boolean;
    needs_auth: boolean;
    env_keys: string[];
    header_keys: string[];
  };
  type Cli = { harness: string; installed: boolean; source: string; error: string; servers: Server[]; digest: string };
  type View = { delegate_mcp_servers: string[] | null; delegate_defaults: string[]; clis: Cli[] };
  type Pair = { key: string; value: string; keep: boolean };
  type Form = {
    mode: 'add' | 'edit';
    name: string;
    transport: string;
    command: string;
    url: string;
    env: Pair[];
    headers: Pair[];
    harnesses: string[];
    keepCommand: boolean;
    keepUrl: boolean;
  };

  let { machineId }: { machineId: string } = $props();
  let data = $state<View | null>(null);
  let error = $state('');
  let notice = $state('');
  let busy = $state(false);
  let form = $state<Form | null>(null);
  /** Сервер, удаление которого владелец подтверждает: секреты восстановить неоткуда. */
  let confirming = $state<Server | null>(null);

  const titles: Record<string, string> = {
    claude_code: 'Claude Code',
    codex: 'Codex',
    opencode: 'OpenCode',
    pi: 'Pi',
  };

  function serverMeta(server: Server): string {
    return [server.scope, server.transport, server.command, server.host].filter(Boolean).join(' · ');
  }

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

  function delegateList(): string[] {
    return data?.delegate_mcp_servers ?? data?.delegate_defaults ?? [];
  }

  function installedHarnesses(): Cli[] {
    return (data?.clis ?? []).filter((cli) => cli.installed);
  }

  function openAdd() {
    if (busy || installedHarnesses().length === 0) return;
    const transports = installedHarnesses().map((cli) => cli.harness);
    form = {
      mode: 'add',
      name: '',
      transport: 'stdio',
      command: '',
      url: '',
      env: [],
      headers: [],
      harnesses: transports,
      keepCommand: false,
      keepUrl: false,
    };
    notice = '';
    error = '';
  }

  function clisWith(name: string): Cli[] {
    return installedHarnesses().filter((cli) => cli.servers.some((server) => server.name === name));
  }

  function openEdit(server: Server) {
    const holders = clisWith(server.name);
    const keys = (kind: 'env_keys' | 'header_keys') =>
      [...new Set(holders.flatMap((cli) => cli.servers.find((s) => s.name === server.name)?.[kind] ?? []))];
    form = {
      mode: 'edit',
      name: server.name,
      transport: server.transport,
      command: '',
      url: '',
      keepCommand: true,
      keepUrl: true,
      env: keys('env_keys').map((key) => ({ key, value: '', keep: true })),
      headers: keys('header_keys').map((key) => ({ key, value: '', keep: true })),
      harnesses: holders.map((cli) => cli.harness),
    };
    notice = '';
    error = '';
  }

  function splitCommand(text: string): string[] {
    return text.split('\n').map((line) => line.trim()).filter(Boolean);
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (!form || busy || !form.name.trim() || form.harnesses.length === 0) return;
    busy = true;
    error = '';
    notice = '';
    try {
      const body = {
        name: form.name.trim(),
        harnesses: form.harnesses,
        transport: form.transport,
        command:
          form.transport === 'stdio' && !form.keepCommand ? splitCommand(form.command) : [],
        url: form.transport === 'stdio' || form.keepUrl ? '' : form.url.trim(),
        env:
          form.transport === 'stdio'
            ? form.env
                .filter((pair) => pair.key.trim())
                .map((pair) => ({ ...pair, keep: pair.keep && pair.value === '' }))
            : [],
        headers:
          form.transport === 'stdio'
            ? []
            : form.headers
                .filter((pair) => pair.key.trim())
                .map((pair) => ({ ...pair, keep: pair.keep && pair.value === '' })),
        keep_command: form.transport === 'stdio' && form.keepCommand,
        keep_url: form.transport !== 'stdio' && form.keepUrl,
        digests: (data?.clis ?? []).map((cli) => ({ harness: cli.harness, digest: cli.digest })),
      };
      const { data: value } =
        form.mode === 'add'
          ? await addMachineMcpServer(machineId, body)
          : await editMachineMcpServer(machineId, form.name, body);
      const failed = value.results.filter((item) => item.code !== 'ok');
      if (failed.length) {
        error = `Не удалось: ${failed.map((item) => `${titles[item.harness] ?? item.harness} — ${item.code}`).join(', ')}`;
      } else {
        form = null;
        notice = 'Сохранено. Новые сессии увидят изменения; идущим нужен перезапуск';
      }
      await load(machineId);
    } catch {
      error = 'Не удалось сохранить сервер. Повторите при восстановлении связи';
    } finally {
      busy = false;
    }
  }

  async function remove() {
    const server = confirming;
    confirming = null;
    if (!server || busy) return;
    busy = true;
    error = '';
    notice = '';
    try {
      const { data: value } = await removeMachineMcpServer(
        machineId,
        server.name,
        clisWith(server.name).map((cli) => cli.harness),
      );
      const failed = value.results.filter((item) => item.code !== 'ok');
      if (failed.length) error = `Не удалось удалить: ${failed.map((item) => item.code).join(', ')}`;
      else notice = 'Сервер удалён';
      await load(machineId);
    } catch {
      error = 'Не удалось удалить сервер. Повторите при восстановлении связи';
    } finally {
      busy = false;
    }
  }

  async function toggle(cli: Cli, server: Server, checked: boolean) {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const { data: value } = await setMachineMcpServerEnabled(
        machineId,
        server.name,
        cli.harness,
        checked,
      );
      if (value.results.some((item) => item.code !== 'ok')) {
        error = `Не удалось изменить выключатель: ${value.results.map((item) => item.code).join(', ')}`;
      }
      await load(machineId);
    } catch {
      error = 'Не удалось изменить выключатель. Повторите при восстановлении связи';
    } finally {
      busy = false;
    }
  }

  async function toggleDelegate(name: string, checked: boolean) {
    if (!data || busy) return;
    busy = true;
    try {
      const current = delegateList();
      const next = checked ? [...current, name] : current.filter((item) => item !== name);
      const { data: value } = await putMachineMcpDelegation(machineId, { servers: next }, crypto.randomUUID());
      data = value as View;
    } catch {
      error = 'Не удалось сохранить выбор. Повторите при восстановлении связи';
    } finally {
      busy = false;
    }
  }

  function addPair(kind: 'env' | 'headers') {
    form?.[kind].push({ key: '', value: '', keep: false });
  }

  function removePair(kind: 'env' | 'headers', index: number) {
    form?.[kind].splice(index, 1);
  }
</script>

<section class="mcp" aria-labelledby="mcp-servers-title" data-mcp-servers>
  <div class="head">
    <h3 id="mcp-servers-title">MCP-серверы</h3>
    <button type="button" class="add" onclick={openAdd}>Добавить</button>
  </div>
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  {#if notice}<p class="notice">{notice}</p>{/if}
  {#if form}
    <form class="form" onsubmit={submit}>
      <h4>{form.mode === 'add' ? 'Новый сервер' : `Правка ${form.name}`}</h4>
      <label>Имя <input bind:value={form.name} disabled={form.mode === 'edit'} placeholder="docs" autocomplete="off" /></label>
      <label>Транспорт
        <select bind:value={form.transport} onchange={() => { if (form) { form.keepCommand = false; form.keepUrl = false; } }}>
          <option value="stdio">локальная команда</option>
          <option value="http">HTTP</option>
          <option value="sse">SSE</option>
        </select>
      </label>
      {#if form.transport === 'stdio'}
        <label>Команда и аргументы, по одному в строке
          <textarea bind:value={form.command} rows="3"
            placeholder={form.keepCommand ? 'оставить команду и аргументы как есть' : ''}
            oninput={() => { if (form) form.keepCommand = false; }}></textarea>
        </label>
        <fieldset><legend>Переменные окружения</legend>
          {#each form.env as pair, index (index)}
            <div class="pair">
              <input bind:value={pair.key} placeholder="KEY" aria-label="Ключ" />
              <input bind:value={pair.value} placeholder={pair.keep ? '' : 'значение'} aria-label="Значение"
                aria-describedby={pair.keep ? `env-secret-${index}` : undefined}
                oninput={() => { pair.keep = pair.keep && pair.value === ''; }} />
              <button type="button" onclick={() => removePair('env', index)}>Убрать</button>
              {#if pair.keep}<span class="hidden" id={`env-secret-${index}`}>значение скрыто</span>{/if}
            </div>
          {/each}
          <button type="button" onclick={() => addPair('env')}>Добавить переменную</button>
        </fieldset>
      {:else}
        <label>URL <input bind:value={form.url} autocomplete="off"
          placeholder={form.keepUrl ? 'оставить URL как есть' : 'https://mcp.example/mcp'}
          oninput={() => { if (form) form.keepUrl = false; }} /></label>
        <fieldset><legend>Заголовки</legend>
          {#each form.headers as pair, index (index)}
            <div class="pair">
              <input bind:value={pair.key} placeholder="Authorization" aria-label="Ключ" />
              <input bind:value={pair.value} placeholder={pair.keep ? '' : 'значение'} aria-label="Значение"
                aria-describedby={pair.keep ? `headers-secret-${index}` : undefined}
                oninput={() => { pair.keep = pair.keep && pair.value === ''; }} />
              <button type="button" onclick={() => removePair('headers', index)}>Убрать</button>
              {#if pair.keep}<span class="hidden" id={`headers-secret-${index}`}>значение скрыто</span>{/if}
            </div>
          {/each}
          <button type="button" onclick={() => addPair('headers')}>Добавить заголовок</button>
        </fieldset>
      {/if}
      <fieldset><legend>Куда записать</legend>
        {#each installedHarnesses() as cli (cli.harness)}
          <label class="check"><input type="checkbox" bind:group={form.harnesses} value={cli.harness} /> {titles[cli.harness] ?? cli.harness}</label>
        {/each}
      </fieldset>
      <div class="actions">
        <button type="submit">Сохранить</button>
        <button type="button" onclick={() => (form = null)}>Отмена</button>
      </div>
      <p class="note">Изменения увидят новые сессии; идущим нужен перезапуск. Секреты хранятся только в конфигурации CLI</p>
    </form>
  {/if}
  {#if data}
    {#if data.delegate_mcp_servers === null}
      <p class="note">Пока действует список из worker.toml. Первое переключение задаст свой список для делегатов на этой машине</p>
    {/if}
    {#each data.clis.filter((cli) => cli.installed) as cli (cli.harness)}
      {#if cli.error}
        <p class="error" data-mcp-error={cli.harness}>Не удалось прочитать настройки {titles[cli.harness] ?? cli.harness}</p>
      {:else if cli.servers.length}
        <h4>{titles[cli.harness] ?? cli.harness}</h4>
        {#if cli.harness === 'claude_code'}<p class="note">Claude Code не имеет выключателя на уровне пользователя: только добавить, изменить или удалить</p>{/if}
        <ul>
          {#each cli.servers as server (server.name)}
            <li>
              <div class="row">
                <span class="name">{server.name}</span>
                <span class="meta">{serverMeta(server)}</span>
                {#if server.needs_auth}<span class="warn">нужен вход</span>{/if}
              </div>
              <div class="controls">
                {#if cli.harness === 'claude_code' && server.scope === 'local'}
                  <span class="note">Локальный сервер проекта: правится в проекте, не здесь</span>
                {:else}
                {#if !server.needs_auth}<button type="button" onclick={() => openEdit(server)} disabled={busy}>Изменить</button>{/if}
                <button type="button" onclick={() => (confirming = server)} disabled={busy}>Удалить</button>
                {#if cli.harness !== 'claude_code' && !server.needs_auth}
                  <label class="check"><input type="checkbox" role="switch" checked={server.enabled} disabled={busy} onchange={(event) => void toggle(cli, server, event.currentTarget.checked)} /> включён</label>
                {/if}
                <label class="delegate"><input type="checkbox" role="switch" checked={delegateList().includes(server.name)} disabled={busy || !server.enabled} onchange={(event) => void toggleDelegate(server.name, event.currentTarget.checked)} /> Давать делегатам</label>
                {/if}
              </div>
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

<ConfirmDialog
  open={Boolean(confirming)}
  title="Удалить MCP-сервер"
  body={`Удалить «${confirming?.name ?? ''}»? Секреты из его настройки восстановить будет неоткуда.`}
  confirmLabel="Удалить"
  danger
  onconfirm={() => void remove()}
  onclose={() => (confirming = null)}
/>

<style>
  .mcp { min-width: 0; background: var(--surface); border-radius: var(--radius-card); padding: var(--s5) var(--s6); margin-block: var(--s4); }
  .mcp .head { display: flex; align-items: center; justify-content: space-between; gap: var(--s3); }
  .mcp h3 { margin: 0 0 var(--s3); }
  .mcp h4 { margin: var(--s4) 0 var(--s2); font-size: var(--fs-meta); color: var(--muted); }
  .mcp ul { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--s3); }
  .mcp li { display: grid; gap: var(--s2); padding-block: var(--s2); border-top: var(--hairline) solid var(--line); }
  .mcp li:first-child { border-top: 0; }
  .mcp .row { display: grid; gap: var(--s1); }
  .mcp .name { font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  .mcp .meta { color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .mcp .controls { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); }
  .mcp .delegate, .mcp .check { display: flex; align-items: center; gap: var(--s2); min-height: var(--s10); }
  .mcp .note { margin: var(--s3) 0 0; color: var(--muted); font-size: var(--fs-meta); }
  .mcp .error { margin: var(--s3) 0 0; color: var(--danger); font-size: var(--fs-meta); }
  .mcp .notice { margin: var(--s3) 0 0; color: var(--muted); font-size: var(--fs-meta); }
  .mcp .warn { color: var(--danger); font-size: var(--fs-meta); }
  /* Подсказка о скрытом значении стоит отдельной строкой пары: в третьей колонке она сжималась до буквы. */
  .mcp .hidden { grid-column: 1 / -1; color: var(--muted); font-size: var(--fs-meta); overflow-wrap: anywhere; }
  .mcp .form { display: grid; grid-template-columns: minmax(0, 1fr); gap: var(--s3); min-width: 0; margin-block: var(--s3); }
  .mcp .form > * { min-width: 0; }
  .mcp .form label { display: grid; gap: var(--s1); }
  /* Поле не диктует ширину формы своим размером по умолчанию — иначе при крупном тексте оно распирает карточку. */
  .mcp .form label > input:not([type='checkbox']), .mcp .form label > select { width: 100%; min-width: 0; }
  .mcp .form fieldset { display: grid; grid-template-columns: minmax(0, 1fr); gap: var(--s2); min-width: 0; border: var(--hairline) solid var(--line); padding: var(--s3); }
  /* Поля пары ужимаются вместе с карточкой: без minmax(0) собственный размер поля распирал сетку. */
  .mcp .pair { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) auto; gap: var(--s2); align-items: center; }
  .mcp .pair input { min-width: 0; width: 100%; }
  /* На телефоне ключ занимает свою строку, значение делит её с кнопкой: при крупном тексте поля не сжимаются до пары букв. */
  @media (max-width: 30rem) {
    .mcp .pair { grid-template-columns: minmax(0, 1fr) auto; }
    .mcp .pair input:first-child { grid-column: 1 / -1; }
  }
  .mcp .actions { display: flex; gap: var(--s2); flex-wrap: wrap; }
  .mcp input, .mcp textarea, .mcp select { font: inherit; min-height: var(--s10); }
  .mcp textarea { min-height: var(--s10); resize: vertical; width: 100%; }
</style>
