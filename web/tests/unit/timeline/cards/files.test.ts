import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { resolveCard } from '../../../../src/lib/timeline/cards/registry';
import { cardCall } from '../../../../src/lib/timeline/cards/call';
import EditCard from '../../../../src/lib/timeline/cards/EditCard.svelte';
import { fileDir, fileName, type EditData } from '../../../../src/lib/timeline/cards/defs/files';
import { FeedFolds } from '../../../../src/lib/timeline/folds';
import type { CardEnv } from '../../../../src/lib/timeline/cards/types';
import { callBlock, made } from './helpers';

const NOW = Date.parse('2026-11-07T10:05:00Z');
const PATH = '/home/owner/canterlot/web/src/lib/timeline/cards/registry.ts';

function edit(call: ReturnType<typeof made>) {
  const resolved = resolveCard(call, NOW);
  return resolved as (NonNullable<typeof resolved> & { data: EditData }) | null;
}

describe('paths', () => {
  it('basename_and_a_short_directory', () => {
    expect(fileName(PATH)).toBe('registry.ts');
    expect(fileDir(PATH)).toBe('…/timeline/cards');
    expect(fileDir('web/src/a.ts')).toBe('web/src');
    expect(fileDir('a.ts')).toBe('');
  });
});

describe('edit card', () => {
  it('claude_edit_counts_lines_from_old_and_new_strings', () => {
    const card = edit(made('Edit', { file_path: PATH, old_string: 'a\nb\nc', new_string: 'a\nB\nB2\nc' }, 'The file has been updated.'))!;
    expect(card.def.label).toBe('Правка');
    expect(card.data.kind).toBe('edit');
    expect([card.data.added, card.data.removed]).toEqual([2, 1]);
    expect(card.line).toBe('Правка registry.ts · +2 −1');
    expect(card.word).toBeNull();
  });

  it('claude_multiedit_labels_each_edit', () => {
    const card = edit(made('MultiEdit', { file_path: PATH, edits: [{ old_string: 'x', new_string: 'y' }, { old_string: 'p', new_string: 'p\nq' }] }, 'ok'))!;
    expect([card.data.added, card.data.removed]).toEqual([2, 1]);
    expect(card.data.files[0]!.lines.filter((line) => line.kind === 'hunk').map((line) => line.text)).toEqual(['правка 1 из 2', 'правка 2 из 2']);
  });

  it('opencode_edit_uses_camel_case_fields', () => {
    const card = edit(made('edit', { filePath: '/w/src/app.py', oldString: 'x = 1', newString: 'x = 2' }, 'Edit applied successfully.'))!;
    expect(card.line).toBe('Правка app.py · +1 −1');
  });

  it('pi_edit_counts_lines_from_old_text_and_new_text', () => {
    const card = edit(made('edit', { path: '/srv/app.ts', edits: [{ oldText: 'a\nb\nc', newText: 'a\nB\nB2\nc' }] }, 'ok'))!;
    expect(card.data.kind).toBe('edit');
    expect([card.data.added, card.data.removed]).toEqual([2, 1]);
    expect(card.line).toBe('Правка app.ts · +2 −1');
    // Раскрытие получает строки разницы, а не пустоту.
    expect(card.data.files[0]!.lines.some((line) => line.kind === 'add' && line.text === 'B')).toBe(true);
    expect(card.data.files[0]!.lines.some((line) => line.kind === 'del' && line.text === 'b')).toBe(true);
  });

  it('pi_edit_supports_several_edits_with_counts_and_hunks', () => {
    const card = edit(
      made(
        'edit',
        {
          path: '/srv/app.ts',
          edits: [
            { oldText: 'x', newText: 'y' },
            { oldText: 'p', newText: 'p\nq' }
          ]
        },
        'ok'
      )
    )!;
    expect([card.data.added, card.data.removed]).toEqual([2, 1]);
    expect(card.line).toBe('Правка app.ts · +2 −1');
    expect(card.data.files[0]!.lines.filter((line) => line.kind === 'hunk').map((line) => line.text)).toEqual(['правка 1 из 2', 'правка 2 из 2']);
  });

  it('pi_edit_counts_an_empty_side_as_an_insertion_or_a_deletion', () => {
    const inserted = edit(made('edit', { path: '/srv/new.ts', edits: [{ oldText: '', newText: 'one\ntwo' }] }, 'ok'))!;
    expect([inserted.data.added, inserted.data.removed]).toEqual([2, 0]);
    expect(inserted.line).toBe('Правка new.ts · +2 −0');
    const deleted = edit(made('edit', { path: '/srv/old.ts', edits: [{ oldText: 'one\ntwo', newText: '' }] }, 'ok'))!;
    expect([deleted.data.added, deleted.data.removed]).toEqual([0, 2]);
    expect(deleted.line).toBe('Правка old.ts · +0 −2');
  });

  it('pi_edit_does_not_fabricate_counts_from_malformed_edits', () => {
    const missing = edit(made('edit', { path: '/srv/partial.ts', edits: [{ oldText: 'one' }] }, 'ok'))!;
    expect(missing.data.counted).toBe(false);
    expect(missing.line).toBe('Правка partial.ts');
    const mixed = edit(made('edit', { path: '/srv/mixed.ts', edits: [{ oldText: 'a', newText: 'b' }, { oldText: 'c' }] }, 'ok'))!;
    expect(mixed.data.counted).toBe(false);
    expect(mixed.line).toBe('Правка mixed.ts');
  });

  it('claude_write_tells_a_new_file_from_an_overwrite', () => {
    const created = edit(made('Write', { file_path: '/w/docs/new.md', content: '# T\n\ntext\n' }, 'File created successfully at: /w/docs/new.md'))!;
    expect(created.data.kind).toBe('add');
    expect(created.line).toBe('Новый файл new.md · +3 −0');
    const overwritten = edit(made('Write', { file_path: '/w/a.ts', content: 'x' }, 'The file /w/a.ts has been updated successfully.'))!;
    expect(overwritten.data.kind).toBe('overwrite');
    const opencode = edit(made('write', { filePath: '/w/b.ts', content: 'x\ny' }, 'Wrote file successfully.'))!;
    expect(opencode.data.kind).toBe('write');
    expect(opencode.line).toBe('Запись b.ts · +2 −0');
    const fresh = edit(made('write', { filePath: '/w/new.txt', content: 'x\n' }, 'Created file successfully: /w/new.txt'))!;
    expect(fresh.data.kind).toBe('add');
    expect(fresh.line).toBe('Новый файл new.txt · +1 −0');
  });

  it('codex_file_change_takes_paths_from_the_summary', () => {
    const update = cardCall(callBlock('apply_patch', '@@ -1,2 +1,2 @@\n keep\n-old\n+new\n', { summary: 'web/src/a.ts, completed' }), null, { root: true });
    expect(edit(update)!.line).toBe('Правка a.ts · +1 −1');
    const added = cardCall(callBlock('apply_patch', 'hello\nworld\n', { summary: 'docs/hello.md, completed' }), null, { root: true });
    expect(edit(added)!.data.kind).toBe('add');
    expect(edit(added)!.line).toBe('Новый файл hello.md · +2 −0');
    const failed = cardCall(callBlock('apply_patch', '@@ -1 +1 @@\n-a\n+b\n', { summary: 'a.ts, failed' }), null, { root: true });
    expect(edit(failed)!.word).toEqual({ word: 'ошибка', tone: 'danger' });
    const declined = cardCall(callBlock('apply_patch', '@@ -1 +1 @@\n-a\n+b\n', { summary: 'a.ts, declined' }), null, { root: true });
    expect(edit(declined)!.word).toEqual({ word: 'отклонено', tone: 'warning' });
  });

  it('codex_empty_new_file_is_a_create_without_a_diff_body', () => {
    const text = '--- /dev/null\n+++ b/empty.txt\n';
    const call = cardCall(callBlock('apply_patch', text, { summary: 'empty.txt, completed' }), null, { root: true });
    const card = edit(call)!;
    expect(card.data.kind).toBe('add');
    expect(card.data.files).toEqual([{ path: 'empty.txt', kind: 'add', lines: [], added: 0, removed: 0 }]);
    expect(card.line).toBe('Новый файл empty.txt · +0 −0');
  });

  it('codex_file_change_over_several_files_keeps_one_shared_diff', () => {
    const call = cardCall(callBlock('apply_patch', '@@ -1 +1 @@\n-a\n+b\n@@ -3 +3,2 @@\n c\n+d\n', { summary: 'a.ts, b.ts, completed' }), null, { root: true });
    const card = edit(call)!;
    expect(card.data.files.map((file) => file.path)).toEqual(['a.ts', 'b.ts']);
    expect(card.data.shared).toHaveLength(6);
    expect(card.line).toBe('Правка a.ts и ещё 1 · +2 −1');
  });

  it('a_running_codex_change_without_text_names_its_files_without_counts', () => {
    const call = cardCall(callBlock('apply_patch', '', { state: 'streaming', summary: 'a.ts' }), null, { root: true, working: true });
    const card = edit(call)!;
    expect(card.data.counted).toBe(false);
    expect(card.line).toBe('Правка a.ts');
    expect(card.word).toMatchObject({ word: 'идёт' });
  });

  it('apply_patch_envelope_reads_every_file', () => {
    const text = ['*** Begin Patch', '*** Add File: docs/a.md', '+one', '*** Update File: src/b.ts', '@@', '-x', '+y', '*** End Patch'].join('\n');
    const card = edit(made('apply_patch', { input: text }, 'Done!'))!;
    expect(card.data.files.map((file) => [file.path, file.kind])).toEqual([['docs/a.md', 'add'], ['src/b.ts', 'edit']]);
    expect(card.line).toBe('Правка a.md и ещё 1 · +2 −1');
  });

  it('notebook_replace_names_the_cell_without_inventing_a_diff_or_counts', () => {
    const card = edit(
      made(
        'NotebookEdit',
        { notebook_path: '/srv/proj/demo.ipynb', cell_id: 'cell-2', new_source: 'print(1)', cell_type: 'code', edit_mode: 'replace' },
        'Cell updated'
      )
    )!;
    expect(card.line).toBe('Замена ячейки demo.ipynb');
    expect(card.data.kind).toBe('edit');
    expect(card.data.counted).toBe(false);
    expect([card.data.added, card.data.removed]).toEqual([0, 0]);
    expect(card.data.files).toEqual([{ path: '/srv/proj/demo.ipynb', kind: 'edit', lines: [], added: 0, removed: 0 }]);
    expect(card.data.notebook).toEqual({ mode: 'replace', cellId: 'cell-2', source: 'print(1)' });
  });

  it('notebook_insert_and_delete_name_their_operation', () => {
    const inserted = edit(
      made('NotebookEdit', { notebook_path: '/srv/proj/demo.ipynb', cell_id: 'cell-1', new_source: 'x = 2', cell_type: 'code', edit_mode: 'insert' }, 'ok')
    )!;
    expect(inserted.line).toBe('Вставка ячейки demo.ipynb');
    expect(inserted.data.notebook).toEqual({ mode: 'insert', cellId: 'cell-1', source: 'x = 2' });
    expect(inserted.data.counted).toBe(false);
    const atStart = edit(made('NotebookEdit', { notebook_path: '/srv/proj/demo.ipynb', new_source: '# Title', cell_type: 'markdown', edit_mode: 'insert' }, 'ok'))!;
    expect(atStart.line).toBe('Вставка ячейки demo.ipynb');
    expect(atStart.data.notebook).toEqual({ mode: 'insert', source: '# Title' });
    const deleted = edit(made('NotebookEdit', { notebook_path: '/srv/proj/demo.ipynb', cell_id: 'cell-2', edit_mode: 'delete' }, 'ok'))!;
    expect(deleted.line).toBe('Удаление ячейки demo.ipynb');
    expect(deleted.data.notebook).toEqual({ mode: 'delete', cellId: 'cell-2' });
    expect(deleted.data.files[0]!.lines).toEqual([]);
    const defaulted = edit(made('NotebookEdit', { notebook_path: '/srv/proj/demo.ipynb', cell_id: 'cell-3', new_source: 'y' }, 'ok'))!;
    expect(defaulted.line).toBe('Замена ячейки demo.ipynb');
    expect(defaulted.data.notebook).toEqual({ mode: 'replace', cellId: 'cell-3', source: 'y' });
  });

  it('malformed_notebook_requests_fall_back_to_the_generic_block', () => {
    expect(resolveCard(made('NotebookEdit', { cell_id: 'c1', new_source: 'x', edit_mode: 'replace' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', new_source: 'x', edit_mode: 'replace' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', cell_id: 'c1', edit_mode: 'replace' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', edit_mode: 'delete' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', cell_id: 'c1', edit_mode: 'insert' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', cell_id: 'c1', new_source: 'x', edit_mode: 'move' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', cell_id: 'c1', new_source: 42, edit_mode: 'replace' }, 'ok'), NOW)).toBeNull();
  });

  it('malformed_input_falls_back_to_the_generic_block', () => {
    expect(resolveCard(made('Edit', { file_path: PATH }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('Write', { file_path: PATH }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('NotebookEdit', { notebook_path: '/w/a.ipynb', new_source: 'x' }, 'ok'), NOW)).toBeNull();
    expect(resolveCard(made('apply_patch', '', null), NOW)).toBeNull();
  });
});

describe('notebook edit card', () => {
  let instance: ReturnType<typeof mount> | undefined;

  afterEach(() => {
    if (instance) void unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  function render(call: ReturnType<typeof made>) {
    const resolved = resolveCard(call, NOW)!;
    const target = document.createElement('div');
    document.body.appendChild(target);
    const env: CardEnv = { open: true, onToggle: () => {}, icon: null, now: NOW, working: false, links: undefined, background: null, conversationId: '', folds: new FeedFolds(), load: async () => { throw new Error('unused'); }, requested: false } as unknown as CardEnv;
    instance = mount(EditCard, { target, props: { call, data: resolved.data as EditData, line: resolved.line, link: resolved.link, word: resolved.word, grows: false, quiet: false, env } });
    flushSync();
    return target;
  }

  it('mounted_replace_shows_the_notebook_and_keeps_the_new_source_accessible', () => {
    const target = render(
      made(
        'NotebookEdit',
        { notebook_path: '/srv/proj/demo.ipynb', cell_id: 'cell-2', new_source: 'print(42)', cell_type: 'code', edit_mode: 'replace' },
        'Cell updated'
      )
    );
    expect(target.querySelector('[data-card="file.edit"]')).not.toBeNull();
    expect(target.textContent).toContain('Замена ячейки');
    expect(target.textContent).toContain('demo.ipynb');
    expect(target.textContent).toContain('print(42)');
    expect(target.textContent).toContain('cell-2');
    expect(target.textContent).not.toContain('+1');
    expect(target.textContent).not.toContain('−0');
  });
});
