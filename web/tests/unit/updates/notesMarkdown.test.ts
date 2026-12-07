import { describe, expect, it } from 'vitest';
import { notesBlocks, notesText } from '#lib/updates/notesMarkdown.js';

describe('заметки выпуска как текст', () => {
	it('notes_markdown_renders_text_only', () => {
		const markdown = [
			'# Что нового',
			'',
			'- пункт с `кодом`',
			'- [ссылка](https://example.com/release)',
			'',
			'<script>alert(1)</script>',
			'![картинка](https://example.com/a.png)',
			'Текст <b>жирный</b> и https://example.com/raw'
		].join('\n');
		const text = notesText(markdown);
		expect(text).not.toMatch(/[<>]/);
		expect(text).not.toContain('http');
		expect(text).not.toContain('alert');
		expect(text).toContain('Что нового');
		expect(text).toContain('пункт с кодом');
		expect(text).toContain('ссылка');
		expect(text).toContain('картинка');
		expect(text).toContain('Текст жирный');

		const blocks = notesBlocks(markdown);
		expect(blocks[0]).toEqual({ kind: 'heading', text: 'Что нового' });
		expect(blocks.filter((block) => block.kind === 'bullet').map((block) => block.text)).toEqual([
			'пункт с кодом',
			'ссылка'
		]);
		expect(blocks.every((block) => block.text.length > 0)).toBe(true);
	});

	it('plain_text_without_markup_stays_one_paragraph', () => {
		expect(notesText('Просто текст без разметки')).toBe('Просто текст без разметки');
		expect(notesBlocks('')).toEqual([]);
	});
});
