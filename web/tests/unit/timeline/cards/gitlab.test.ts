import { describe, expect, it } from 'vitest';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { toolId } from '../../../../src/lib/timeline/cards/toolId';
import type { GitlabData } from '../../../../src/lib/timeline/cards/defs/gitlab';
import { made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');

function card(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: GitlabData }) | null;
}

const PIPELINES = [
  { id: 501, status: 'failed', ref: 'main', duration: 240, web_url: 'https://gitlab.example/group/proj/-/pipelines/501' },
  { id: 502, status: 'running', ref: 'canterlot/cards', web_url: 'https://gitlab.example/group/proj/-/pipelines/502' },
  { id: 503, status: 'success', ref: 'main', web_url: 'https://gitlab.example/group/proj/-/pipelines/503' }
];

describe('gitlab tool ids', () => {
  it('gitlab_is_a_family_in_every_harness', () => {
    expect(toolId('mcp__GitLab__list_pipelines')).toBe('gitlab.list_pipelines');
    expect(toolId('GitLab_list_pipelines')).toBe('gitlab.list_pipelines');
    expect(toolId('gitlab_list_pipelines')).toBe('gitlab.list_pipelines');
    expect(toolId('GitLab.list_pipelines')).toBe('gitlab.list_pipelines');
    expect(toolId('mcp__plugin_gitlab_GitLab__get_job')).toBe('gitlab.get_job');
  });
});

describe('gitlab card', () => {
  it('pipelines_list_states_branches_and_links', () => {
    const resolved = card(made('mcp__GitLab__list_pipelines', { project_id: 'group/proj' }, JSON.stringify(PIPELINES)))!;
    expect(resolved.line).toBe('GitLab group/proj · запуски: 3 · 1 сбой · 1 идёт');
    expect(resolved.data.rows.map((row) => [row.word, row.number, row.ref])).toEqual([
      ['сбой', '#501', 'main'],
      ['идёт', '#502', 'canterlot/cards'],
      ['успех', '#503', 'main']
    ]);
    expect(resolved.data.rows[0]!.url).toBe('https://gitlab.example/group/proj/-/pipelines/501');
  });

  it('a_pipeline_and_a_failed_job_name_their_stage', () => {
    const pipeline = card(made('mcp__GitLab__get_pipeline', { project_id: 42, pipeline_id: 501 }, JSON.stringify({ id: 501, status: 'failed', ref: 'main' })))!;
    expect(pipeline.line).toBe('GitLab 42 · запуск #501: сбой');
    const job = card(made('mcp__GitLab__get_job', { project_id: 'group/proj', job_id: 77 }, JSON.stringify({ id: 77, name: 'unit', stage: 'test', status: 'failed' })))!;
    expect(job.line).toBe('GitLab group/proj · задание unit, стадия test: сбой');
    expect(job.data.rows[0]).toMatchObject({ word: 'сбой', tone: 'danger', stage: 'test' });
  });

  it('merge_requests_branches_tags_and_projects', () => {
    const mrs = card(made('mcp__GitLab__list_merge_requests', { project_id: 'group/proj', state: 'opened' }, JSON.stringify([{ iid: 7, title: 'Карточки ленты', state: 'opened', source_branch: 'cards', target_branch: 'main', web_url: 'https://gitlab.example/group/proj/-/merge_requests/7' }])))!;
    expect(mrs.line).toBe('GitLab group/proj · запросы на слияние: 1');
    expect(mrs.data.rows[0]).toMatchObject({ word: 'открыт', number: '!7', ref: 'cards → main' });
    const read = card(made('mcp__GitLab__get_merge_request', { project_id: 'group/proj', merge_request_iid: 7 }, JSON.stringify({ iid: 7, title: 'Карточки ленты', state: 'merged' })))!;
    expect(read.line).toBe('GitLab group/proj · запрос !7: слит');
    const branches = card(made('mcp__GitLab__list_branches', { project_id: 'group/proj' }, JSON.stringify([{ name: 'main', commit: { short_id: 'a1b2c3d4' } }, { name: 'cards', commit: { short_id: 'e5f6a7b8' } }])))!;
    expect(branches.line).toBe('GitLab group/proj · ветки: 2');
    expect(branches.data.rows.map((row) => row.name)).toEqual(['main', 'cards']);
    const tags = card(made('mcp__GitLab__list_tags', { project_id: 'group/proj' }, JSON.stringify([{ name: 'v1.0.0', commit: { short_id: 'a1b2c3d4' } }])))!;
    expect(tags.line).toBe('GitLab group/proj · теги: 1');
    const projects = card(made('mcp__GitLab__list_projects', {}, JSON.stringify([{ name: 'canterlot', path_with_namespace: 'group/canterlot', web_url: 'https://gitlab.example/group/canterlot' }])))!;
    expect(projects.line).toBe('GitLab · проекты: 1');
  });

  it('search_a_repository_file_and_the_server_version', () => {
    const found = card(made('mcp__GitLab__search', { project_id: 'group/proj', query: 'timeline' }, JSON.stringify([{ title: 'Timeline.svelte', path: 'web/src/lib/timeline/Timeline.svelte' }])))!;
    expect(found.line).toBe('GitLab group/proj · поиск «timeline»: 1');
    const file = card(made('mcp__GitLab__get_repository_file', { project_id: 'group/proj', file_path: 'web/src/app.ts' }, JSON.stringify({ file_path: 'web/src/app.ts', content: 'export {}' })))!;
    expect(file.line).toBe('GitLab group/proj · файл web/src/app.ts');
    const version = card(made('mcp__GitLab__get_mcp_server_version', {}, '1.2.3'))!;
    expect(version.line).toBe('GitLab · версия 1.2.3');
  });

  it('list_operations_read_the_project_from_the_id_field', () => {
    const pipelines = card(made('mcp__GitLab__list_pipelines', { id: 'group/demo' }, JSON.stringify(PIPELINES.slice(0, 2))))!;
    expect(pipelines.line).toBe('GitLab group/demo · запуски: 2 · 1 сбой · 1 идёт');
    expect(pipelines.data.project).toBe('group/demo');
    const branches = card(made('mcp__GitLab__list_branches', { id: 'group/demo' }, JSON.stringify([{ name: 'main', commit: { short_id: 'a1b2c3d4' } }])))!;
    expect(branches.line).toBe('GitLab group/demo · ветки: 1');
  });

  it('get_pipeline_and_get_job_read_a_string_project_id_from_the_schema', () => {
    // Схема: id — строка проекта, pipeline_id/job_id — число сущности; пространства имён независимы.
    const pipeline = card(made('mcp__GitLab__get_pipeline', { id: 'group/demo', pipeline_id: 501 }, JSON.stringify({ id: 501, status: 'failed', ref: 'main' })))!;
    expect(pipeline.line).toBe('GitLab group/demo · запуск #501: сбой');
    const sameNumber = card(made('mcp__GitLab__get_pipeline', { id: '77', pipeline_id: 77 }, JSON.stringify({ id: 77, status: 'success', ref: 'main' })))!;
    expect(sameNumber.line).toBe('GitLab 77 · запуск #77: успех');
    const job = card(made('mcp__GitLab__get_job', { id: 'group/demo', job_id: 77 }, JSON.stringify({ id: 77, name: 'unit', stage: 'test', status: 'failed' })))!;
    expect(job.line).toBe('GitLab group/demo · задание unit, стадия test: сбой');
    const sameJob = card(made('mcp__GitLab__get_job', { id: '77', job_id: 77 }, JSON.stringify({ id: 77, name: 'unit', stage: 'test', status: 'failed' })))!;
    expect(sameJob.line).toBe('GitLab 77 · задание unit, стадия test: сбой');
  });

  it('a_project_id_without_the_entity_id_or_a_numeric_id_is_not_guessed', () => {
    const noEntity = card(made('mcp__GitLab__get_pipeline', { id: 'group/demo' }, JSON.stringify({ id: 501, status: 'failed', ref: 'main' })))!;
    expect(noEntity.line).toBe('GitLab · запуск #501: сбой');
    const numeric = card(made('mcp__GitLab__get_job', { id: 42, job_id: 77 }, JSON.stringify({ id: 77, name: 'unit', stage: 'test', status: 'failed' })))!;
    expect(numeric.line).toBe('GitLab · задание unit, стадия test: сбой');
    const blank = card(made('mcp__GitLab__get_job', { id: '  ', job_id: 77 }, JSON.stringify({ id: 77, name: 'unit', stage: 'test', status: 'failed' })))!;
    expect(blank.line).toBe('GitLab · задание unit, стадия test: сбой');
    const user = card(made('mcp__GitLab__get_user', { id: 123 }, JSON.stringify({ id: 123, username: 'ada' })))!;
    expect(user.line).toBe('GitLab · get user');
    const events = card(made('mcp__GitLab__list_user_events', { id: 123 }, JSON.stringify([{ id: 1 }])))!;
    expect(events.line).toBe('GitLab · list user events');
  });

  it('an_empty_version_has_no_dangling_space', () => {
    const resolved = card(made('mcp__GitLab__get_mcp_server_version', {}, ''))!;
    expect(resolved.line).toBe('GitLab · версия');
    expect(resolved.line).not.toMatch(/\s$/);
  });

  it('a_status_named_like_an_object_key_stays_a_plain_word', () => {
    const resolved = card(made('mcp__GitLab__list_pipelines', { id: 'group/demo' }, JSON.stringify([{ id: 1, status: 'constructor' }])))!;
    expect(resolved.line).toBe('GitLab group/demo · запуски: 1');
    expect(resolved.line).not.toContain('function');
    expect(resolved.data.rows[0]!.word).toBe('constructor');
  });

  it('an_error_result_and_an_unreadable_result', () => {
    const failed = made('mcp__GitLab__list_pipelines', { project_id: 'group/proj' }, 'API error: 401 Unauthorized');
    failed.state = 'error';
    expect(card(failed)!.line).toBe('GitLab group/proj · запуски');
    expect(card(failed)!.data.error).toContain('API error');
    expect(card(made('mcp__GitLab__list_pipelines', { project_id: 'group/proj' }, 'done'))).toBeNull();
  });
});
