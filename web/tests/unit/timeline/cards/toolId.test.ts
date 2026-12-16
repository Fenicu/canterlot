import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { CANTERLOT_MCP_NAMES, toolFamily, toolId } from '../../../../src/lib/timeline/cards/toolId';

/** Имена инструментов canterlot из воркера: реестр не должен отстать от схемы. */
function workerTools(): string[] {
  const file = readFileSync(resolve(process.cwd(), '../crates/canterlot-worker/src/adapter/canterlot_mcp/mcp.rs'), 'utf8');
  // Тестовый модуль нарочно зовёт несуществующие инструменты: они не часть схемы.
  const source = file.split('#[cfg(test)]')[0]!;
  const agent = [...source.matchAll(/^\s*\("([a-z_]+)", "[a-z_.]+"\),$/gm)].map((match) => match[1]!);
  const own = [...source.matchAll(/"name": "([a-z_]+)"/g)].map((match) => match[1]!);
  return [...new Set([...agent, ...own])];
}

describe('toolId', () => {
  it('every_canterlot_tool_of_the_worker_has_a_canonical_id_in_all_three_spellings', () => {
    const tools = workerTools();
    expect(tools).toEqual(expect.arrayContaining(['session_spawn', 'share_file', 'canterlot_limits', 'approve', 'alarm_set', 'spawn_cancel', 'canterlot_preset_apply', 'plan_list', 'plan_add', 'plan_update', 'plan_adopt']));
    expect(tools.length).toBeGreaterThanOrEqual(27);
    for (const tool of tools) {
      expect(CANTERLOT_MCP_NAMES).toContain(tool);
      const id = toolId(`mcp__canterlot__${tool}`);
      expect(id.startsWith('canterlot.')).toBe(true);
      // OpenCode: `сервер_инструмент`; Codex: `сервер.инструмент`; без сервера — так зовёт свои инструменты.
      expect(toolId(`canterlot_${tool}`)).toBe(id);
      expect(toolId(`canterlot.${tool}`)).toBe(id);
      expect(toolId(tool)).toBe(id);
    }
  });

  it.each([
    ['mcp__canterlot__session_spawn', 'canterlot.session_spawn'],
    ['canterlot_session_spawn', 'canterlot.session_spawn'],
    ['canterlot.session_spawn', 'canterlot.session_spawn'],
    ['share_file', 'canterlot.share_file'],
    ['mcp__canterlot__share_file', 'canterlot.share_file'],
    ['canterlot_share_file', 'canterlot.share_file'],
    ['mcp__canterlot__canterlot_limits', 'canterlot.limits'],
    ['canterlot_canterlot_limits', 'canterlot.limits'],
    ['canterlot.canterlot_limits', 'canterlot.limits'],
    ['canterlot_canterlot_presets_list', 'canterlot.presets_list'],
    ['mcp__canterlot__session_accept', 'canterlot.session_accept'],
    ['TodoWrite', 'todo.write'],
    ['todowrite', 'todo.write'],
    ['todo_write', 'todo.write'],
    ['update_plan', 'todo.write'],
    ['todoread', 'todo.read'],
    ['Agent', 'agent.task'],
    ['Task', 'agent.task'],
    ['task', 'agent.task'],
    ['spawn_agent', 'agent.task'],
    ['AskUserQuestion', 'question.ask'],
    ['question', 'question.ask'],
    ['WebSearch', 'web.search'],
    ['websearch', 'web.search'],
    ['web_search', 'web.search'],
    ['WebFetch', 'web.fetch'],
    ['webfetch', 'web.fetch'],
    ['Skill', 'skill'],
    ['skill', 'skill'],
    ['ToolSearch', 'meta.tool_search'],
    ['Monitor', 'meta.monitor'],
    ['TaskStop', 'meta.task_stop'],
    ['ListAgents', 'meta.list_agents'],
    ['SendMessage', 'meta.send_message'],
    ['PushNotification', 'meta.push_notification'],
    ['mcp__plugin_taiga_taiga__taiga_userstory_update', 'taiga.userstory_update'],
    ['mcp__plugin_taiga_taiga__taiga_comment_list', 'taiga.comment_list'],
    ['agent_f_blue7.click', 'browser.click'],
    ['agent_f_mini2.open_tab', 'browser.open_tab'],
    ['agent_f.set_dialog_policy', 'browser.set_dialog_policy'],
    ['agent-f-blue7.click', 'browser.click'],
    ['meeting_pipeline.list_runs', 'meeting.list_runs'],
    ['meeting_pipeline.search_meetings', 'meeting.search_meetings'],
    ['meeting-pipeline.list_runs', 'meeting.list_runs'],
    ['mcp__plugin_sample7_meeting_pipeline__list_runs', 'meeting.list_runs'],
    ['mcp__plugin_sample7_agent_f_blue7__open_tab', 'browser.open_tab'],
    ['mcp__plugin_sample7_agent_f__open_tab', 'browser.open_tab'],
    ['mcp__plugin_sample7_agent-f__open_tab', 'browser.open_tab'],
    ['unknown_server.some_tool', 'other.unknown_server.some_tool'],
    ['my_server.click', 'other.my_server.click'],
    ['solid_craft.find_commands', 'other.solid_craft.find_commands'],
    ['mcp__plugin_sample7_unknown_server__do_thing', 'mcp.server.do_thing'],
    ['constructor', 'other.constructor'],
    ['toString', 'other.toString'],
    ['__proto__', 'other.__proto__'],
    ['hasOwnProperty', 'other.hasOwnProperty'],
    ['mcp__canterlot__constructor', 'canterlot.constructor'],
    ['mcp__canterlot__toString', 'canterlot.toString'],
    ['mcp__taiga__taiga_task_get', 'taiga.task_get'],
    ['taiga_taiga_issue_get', 'taiga.issue_get'],
    ['taiga.taiga_search', 'taiga.search'],
    ['mcp__plugin_context7_context7__resolve-library-id', 'context7.resolve-library-id'],
    ['mcp__plugin_context7_context7__query-docs', 'context7.query-docs'],
    ['context7_get-library-docs', 'context7.get-library-docs'],
    ['context7.resolve-library-id', 'context7.resolve-library-id'],
    ['Bash', 'shell.exec'],
    ['bash', 'shell.exec'],
    ['Read', 'file.read'],
    ['Edit', 'file.edit'],
    ['Write', 'file.write'],
    ['apply_patch', 'file.patch'],
    ['mcp__github__create_issue', 'mcp.github.create_issue'],
    ['mcp__agent-f-mini2__open_tab', 'browser.open_tab'],
    ['agent-f-mini2_open_tab', 'browser.open_tab'],
    ['agent_f_mini2_open_tab', 'browser.open_tab'],
    ['mcp__agent-f__scroll', 'browser.scroll'],
    ['mcp__agent-f-mini2__open_window', 'browser.open_window'],
    ['SomethingNew', 'other.SomethingNew'],
    ['', 'other.unknown']
  ])('%s → %s', (raw, id) => {
    expect(toolId(raw)).toBe(id);
  });

  it('family_is_the_part_before_the_first_dot', () => {
    expect(toolFamily('taiga.userstory_get')).toBe('taiga');
    expect(toolFamily('skill')).toBe('skill');
  });
});

const SOLIDCRAFT_OPS = [
  'find_commands',
  'call_command',
  'batch',
  'inspect_design',
  'measure',
  'body_topology',
  'screenshot',
  'pending',
  'skill_reference'
] as const;

const ORCASLICER_OPS = [
  'get_status',
  'get_config',
  'set_config',
  'slice',
  'get_slice_status',
  'get_slice_warnings',
  'get_slice_breakdown',
  'cancel_slice',
  'slice_and_wait',
  'apply_and_slice',
  'compare_settings',
  'compare_slices',
  'list_objects',
  'set_object_config',
  'duplicate_object',
  'delete_object',
  'transform_object',
  'arrange_plate',
  'auto_orient',
  'list_plates',
  'get_printer_slots',
  'get_filament_slot_mapping',
  'set_filament_slot_mapping',
  'list_printers',
  'select_printer',
  'add_plate',
  'select_plate',
  'delete_plate',
  'move_object_to_plate',
  'get_project',
  'save_project',
  'open_project',
  'open_recent_project',
  'new_project',
  'list_recent_projects',
  'forget_recent_project',
  'browse_projects',
  'move_project_file',
  'delete_project_file',
  'get_job_status',
  'watch_events',
  'find_config_keys',
  'diagnose_plate',
  'check_placement',
  'consult',
  'check_profile_physics',
  'remember',
  'describe_setting',
  'search_settings',
  'load_model',
  'select_preset',
  'save_preset',
  'get_filament_slots',
  'set_filament_slot_preset',
  'list_presets',
  'set_layer_height',
  'set_height_range',
  'get_preset_config',
  'delete_preset',
  'edit_preset',
  'rename_preset',
  'get_gcode',
  'describe_plate',
  'save_gcode',
  'recall_prints',
  'render_plate',
  'get_printer_status',
  'wait_for_printer',
  'list_print_history',
  'check_printer_match'
] as const;

describe('SolidCraft and OrcaSlicer tool ids', () => {
  it('every_solidcraft_operation_is_recognized_in_all_harness_and_plugin_forms', () => {
    for (const op of SOLIDCRAFT_OPS) {
      const id = `solidcraft.${op}`;
      const forms = [
        `mcp__solidcraft__${op}`,
        `mcp__solidcraft-live__${op}`,
        `mcp__solidcraft_live__${op}`,
        `mcp__plugin_sample7_solidcraft__${op}`,
        `mcp__plugin_sample7_solidcraft-live__${op}`,
        `solidcraft.${op}`,
        `solidcraft-live.${op}`,
        `solidcraft_live.${op}`,
        `solidcraft_${op}`,
        `solidcraft-live_${op}`,
        `solidcraft_live_${op}`
      ];
      for (const raw of forms) expect(toolId(raw), raw).toBe(id);
    }
  });

  it('every_orcaslicer_operation_is_recognized_in_all_harness_and_plugin_forms', () => {
    for (const op of ORCASLICER_OPS) {
      const id = `orcaslicer.${op}`;
      const forms = [
        `mcp__orcaslicer__${op}`,
        `mcp__plugin_sample7_orcaslicer__${op}`,
        `orcaslicer.${op}`,
        `orcaslicer_${op}`
      ];
      for (const raw of forms) expect(toolId(raw), raw).toBe(id);
    }
  });

  it('keeps_lookalikes_bare_names_and_other_mcp_providers_unchanged', () => {
    const unchanged: [string, string][] = [
      ['solid_craft.find_commands', 'other.solid_craft.find_commands'],
      ['find_commands', 'other.find_commands'],
      ['slice', 'other.slice'],
      ['solidcraftx.find_commands', 'other.solidcraftx.find_commands'],
      ['my_solidcraft.find_commands', 'other.my_solidcraft.find_commands'],
      ['solidcraft-extra.find_commands', 'other.solidcraft-extra.find_commands'],
      ['mcp__solidcraftx__find_commands', 'mcp.solidcraftx.find_commands'],
      ['mcp__solidcraft_live_extra__find_commands', 'mcp.solidcraft_live_extra.find_commands'],
      ['mcp__plugin_sample7_solid_craft__find_commands', 'mcp.craft.find_commands'],
      ['orcaslicer_extra.slice', 'other.orcaslicer_extra.slice'],
      ['orcaslicer-extra.slice', 'other.orcaslicer-extra.slice'],
      ['mcp__orcaslicer_fake__slice', 'mcp.orcaslicer_fake.slice'],
      ['meeting_pipeline.list_runs', 'meeting.list_runs'],
      ['agent_f_blue7.click', 'browser.click'],
      ['mcp__plugin_context7_context7__query-docs', 'context7.query-docs'],
      ['mcp__taiga__taiga_task_get', 'taiga.task_get'],
      ['my_server.click', 'other.my_server.click']
    ];
    for (const [raw, id] of unchanged) expect(toolId(raw), raw).toBe(id);
    // Плагинная форма с подчёркиванием неоднозначна: это плагин sample7_solidcraft и сервер live.
    expect(toolId('mcp__plugin_sample7_solidcraft_live__find_commands').startsWith('solidcraft.')).toBe(false);
  });
});
