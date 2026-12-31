/**
 * Одно имя инструмента на все харнессы. Claude Code зовёт MCP `mcp__сервер__инструмент`,
 * OpenCode — `сервер_инструмент`, Codex — `сервер.инструмент`; встроенные инструменты
 * у каждого свои. Карточки ленты знают только канонический id.
 */

import { BROWSER_ACTIONS, BROWSER_READS } from './browserTools';

/** Инструменты MCP-сервера canterlot: имя в схеме воркера → каноническое имя. */
const CANTERLOT_TOOLS: Record<string, string> = {
  canterlot_limits: 'limits',
  share_file: 'share_file',
  approve: 'approve',
  canterlot_presets_list: 'presets_list',
  canterlot_preset_save: 'preset_save',
  canterlot_preset_apply: 'preset_apply',
  canterlot_routing_policy: 'routing_policy',
  canterlot_spawn_whitelist: 'spawn_whitelist',
  settings_propose_routing: 'settings_propose_routing',
  settings_propose_whitelist: 'settings_propose_whitelist',
  settings_propose_preset: 'settings_propose_preset',
  canterlot_settings: 'settings',
  settings_propose: 'settings_propose',
  canterlot_opencode_catalog: 'opencode_catalog',
  settings_propose_opencode: 'settings_propose_opencode',
  machine_diagnostics: 'machine_diagnostics',
  machine_config_preflight: 'machine_config_preflight',
  sessions_list: 'sessions_list',
  session_inspect: 'session_inspect',
  session_send: 'session_send',
  session_spawn: 'session_spawn',
  session_subscribe: 'session_subscribe',
  session_unsubscribe: 'session_unsubscribe',
  session_wait: 'session_wait',
  session_accept: 'session_accept',
  session_interrupt: 'session_interrupt',
  session_stop: 'session_stop',
  alarm_set: 'alarm_set',
  alarm_cancel: 'alarm_cancel',
  alarm_list: 'alarm_list',
  nudge_set: 'nudge_set',
  nudge_clear: 'nudge_clear',
  route_preview: 'route_preview',
  spawn_cancel: 'spawn_cancel',
  plan_list: 'plan_list',
  plan_add: 'plan_add',
  plan_update: 'plan_update',
  plan_adopt: 'plan_adopt',
  plan_archive: 'plan_archive',
  release_create: 'release_create',
  release_list: 'release_list',
  release_get: 'release_get',
  release_update: 'release_update',
  release_stage: 'release_stage',
  release_evidence: 'release_evidence',
  release_readiness: 'release_readiness',
  history_search: 'history_search',
  memory_search: 'memory_search',
  memory_get: 'memory_get',
  memory_write: 'memory_write',
  memory_update: 'memory_update',
  memory_delete: 'memory_delete',
  secret_request: 'secret_request',
  // Команды на месте: карточек пока нет, id нужен, чтобы лента знала инструмент.
  job_run: 'job_run',
  job_status: 'job_status',
  job_log: 'job_log',
  job_cancel: 'job_cancel',
  jobs_list: 'jobs_list',
  // Раннеры несущей: список с доступностью и местами.
  runners_list: 'runners_list',
  runner_propose: 'runner_propose'
};

/** Все имена инструментов canterlot, как их объявляет воркер. */
export const CANTERLOT_MCP_NAMES = Object.keys(CANTERLOT_TOOLS);

/** Встроенные инструменты харнессов. Ключ — имя в нижнем регистре. */
const BUILTIN: Record<string, string> = {
  todowrite: 'todo.write',
  // Pi: встроенный инструмент ближнего списка задач из расширения canterlot.
  todo_write: 'todo.write',
  update_plan: 'todo.write',
  todoread: 'todo.read',
  agent: 'agent.task',
  task: 'agent.task',
  spawn_agent: 'agent.task',
  askuserquestion: 'question.ask',
  question: 'question.ask',
  websearch: 'web.search',
  web_search: 'web.search',
  webfetch: 'web.fetch',
  web_fetch: 'web.fetch',
  skill: 'skill',
  toolsearch: 'meta.tool_search',
  monitor: 'meta.monitor',
  taskstop: 'meta.task_stop',
  killshell: 'meta.task_stop',
  taskoutput: 'meta.task_output',
  bashoutput: 'meta.task_output',
  listagents: 'meta.list_agents',
  sendmessage: 'meta.send_message',
  pushnotification: 'meta.push_notification',
  bash: 'shell.exec',
  shell: 'shell.exec',
  exec_command: 'shell.exec',
  read: 'file.read',
  view_image: 'file.read',
  edit: 'file.edit',
  multiedit: 'file.edit',
  write: 'file.write',
  apply_patch: 'file.patch',
  notebookedit: 'file.edit',
  grep: 'file.search',
  glob: 'file.search',
  list: 'file.search',
  // Pi: JavaScript, из которого модель зовёт другие инструменты.
  codemode: 'script.run',
  // OpenCode Code Mode: тот же скрипт; вложенные вызовы дают счёт в строке и карточки под ней.
  execute: 'script.code',
  // OpenCode запускает субагента своим инструментом с описанием задачи.
  subagent: 'agent.task',
  // Pi спрашивает владельца через гейт; форма та же, что у вопроса Claude Code.
  ask_user: 'question.ask',
  // Codex рисует картинку и кладёт её медиа на блок вызова.
  image_generation: 'image.generation',
  imagegeneration: 'image.generation'
};

function canterlot(tool: string): string | null {
  // Только собственные ключи: имя от внешнего MCP не должно читать прототип объекта.
  if (!Object.hasOwn(CANTERLOT_TOOLS, tool)) return null;
  const name = CANTERLOT_TOOLS[tool];
  return name ? `canterlot.${name}` : null;
}

/**
 * Суффикс сервера в плагинной форме, когда сам сервер многосегментный: доказанные
 * семейства `meeting[-_]pipeline` и `agent[-_]f` с возможной меткой. Произвольный
 * суффикс не угадываем: для него остаётся прежний последний сегмент.
 */
const PLUGIN_KNOWN_SUFFIX = /^.+_(meeting[-_]pipeline|agent[-_]f(?:[-_][a-z0-9_-]+)?)$/i;

/** Сервер и инструмент из имени MCP любого харнесса; `null`, если это не MCP. */
function mcpParts(raw: string): { server: string; tool: string } | null {
  const claude = /^mcp__(.+?)__(.+)$/.exec(raw);
  if (claude) {
    const server = claude[1] ?? '';
    if (server.startsWith('plugin_')) {
      const rest = server.slice('plugin_'.length);
      const known = PLUGIN_KNOWN_SUFFIX.exec(rest);
      if (known?.[1]) return { server: known[1], tool: claude[2] ?? '' };
      // Плагин Claude Code называет сервер `plugin_<плагин>_<сервер>`.
      const plugin = /^plugin_(.+)_([^_]+)$/.exec(server);
      return { server: plugin?.[2] ?? server, tool: claude[2] ?? '' };
    }
    return { server, tool: claude[2] ?? '' };
  }
  // Codex пишет сервер как есть, включая подчёркивания (`agent_f_blue7.click`);
  // карточку такой сервер получит только через `fromServer`, чужие остаются общими.
  const codex = /^([a-z0-9_-]+)\.(.+)$/i.exec(raw);
  if (codex) return { server: codex[1] ?? '', tool: codex[2] ?? '' };
  return null;
}

/** Известные серверы, чьё имя OpenCode склеивает с инструментом через `_`. */
const OPENCODE_SERVERS = ['canterlot', 'taiga', 'context7', 'forgejo', 'meeting-pipeline', 'meeting_pipeline', 'GitLab', 'gitlab', 'wiki'];

/** Сервер Agent F: `agent-f` или `agent_f`, за которым может идти метка второго браузера. */
const AGENT_F_SERVER = /^agent[-_]f(?:[-_][a-z0-9_-]+)?$/i;
const AGENT_F_TOOLS = new Set<string>([...BROWSER_ACTIONS, ...BROWSER_READS]);

function isAgentFServer(server: string): boolean {
  return AGENT_F_SERVER.test(server);
}

/**
 * OpenCode склеивает имя сервера с инструментом через `_`; у `agent-f-<метка>` граница
 * неоднозначна, поэтому инструмент ищем по известному списку Agent F.
 */
function splitAgentF(raw: string): { server: string; tool: string } | null {
  if (!/^agent[-_]f/i.test(raw)) return null;
  for (const tool of AGENT_F_TOOLS) {
    const suffix = `_${tool}`;
    if (!raw.endsWith(suffix)) continue;
    const server = raw.slice(0, -suffix.length);
    if (isAgentFServer(server)) return { server, tool };
  }
  return null;
}

/** Имя сервера Agent F из имени инструмента любого харнесса; `null` — это не он. */
export function agentFServer(toolName: string | null | undefined): string | null {
  const raw = (toolName ?? '').trim();
  if (!raw) return null;
  const mcp = mcpParts(raw);
  if (mcp && isAgentFServer(mcp.server)) return mcp.server;
  return splitAgentF(raw)?.server ?? null;
}

function fromServer(server: string, tool: string): string | null {
  const name = server.toLowerCase();
  if (name === 'canterlot') return canterlot(tool) ?? `canterlot.${tool}`;
  if (name === 'taiga') return `taiga.${tool.replace(/^taiga_/, '')}`;
  if (name === 'context7') return `context7.${tool}`;
  if (name === 'forgejo') return `forgejo.${tool}`;
  if (name === 'gitlab') return `gitlab.${tool}`;
  if (name === 'wiki') return `wiki.${tool}`;
  if (name === 'meeting-pipeline' || name === 'meeting_pipeline') return `meeting.${tool}`;
  if (name === 'solidcraft' || name === 'solidcraft-live' || name === 'solidcraft_live') return `solidcraft.${tool}`;
  if (name === 'orcaslicer') return `orcaslicer.${tool}`;
  if (isAgentFServer(name)) return `browser.${tool}`;
  return null;
}

/**
 * OpenCode склеивает сервер и инструмент через `_`. У SolidCraft есть несколько
 * допустимых имён сервера, поэтому длинные префиксы проверяются первыми, а точечная
 * форма и чужие серверы вроде `solidcraftx` или `orcaslicer_extra.slice` сюда не попадают.
 */
function openCodeVendor(raw: string): string | null {
  if (raw.includes('.')) return null;
  for (const server of ['solidcraft_live', 'solidcraft-live', 'solidcraft', 'orcaslicer']) {
    if (!raw.startsWith(`${server}_`)) continue;
    const tool = raw.slice(server.length + 1);
    if (!tool) return null;
    const known = fromServer(server, tool);
    if (known) return known;
  }
  return null;
}

/** Канонический id инструмента: `canterlot.session_spawn`, `todo.write`, `taiga.userstory_get` … */
export function toolId(toolName: string | null | undefined): string {
  const raw = (toolName ?? '').trim();
  if (!raw) return 'other.unknown';
  const bare = canterlot(raw);
  if (bare) return bare;
  const mcp = mcpParts(raw);
  if (mcp) {
    const known = fromServer(mcp.server, mcp.tool);
    if (known) return known;
    if (raw.startsWith('mcp__')) return `mcp.${mcp.server}.${mcp.tool}`;
  }
  const agentF = splitAgentF(raw);
  if (agentF) {
    const known = fromServer(agentF.server, agentF.tool);
    if (known) return known;
  }
  const vendor = openCodeVendor(raw);
  if (vendor) return vendor;
  for (const server of OPENCODE_SERVERS) {
    if (!raw.startsWith(`${server}_`)) continue;
    const known = fromServer(server, raw.slice(server.length + 1));
    if (known) return known;
  }
  const builtinKey = raw.toLowerCase();
  const builtin = Object.hasOwn(BUILTIN, builtinKey) ? BUILTIN[builtinKey] : undefined;
  if (builtin) return builtin;
  return `other.${raw}`;
}

/** Семейство id: `taiga.userstory_get` → `taiga`. */
export function toolFamily(id: string): string {
  const dot = id.indexOf('.');
  return dot < 0 ? id : id.slice(0, dot);
}
