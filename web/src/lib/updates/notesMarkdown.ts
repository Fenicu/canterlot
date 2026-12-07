/** Заметки выпуска: небольшой разбор Markdown в строки. HTML не проходит, ссылки не ведутся. */

export interface NoteBlock {
	kind: 'heading' | 'paragraph' | 'bullet' | 'code';
	text: string;
}

const SCRIPT_OR_STYLE = /<(script|style)\b[^>]*>[\s\S]*?<\/\1>/gi;
const HTML_COMMENT = /<!--[\s\S]*?-->/g;
const HTML_TAG = /<\/?[a-zA-Z][^>]*>/g;
const IMAGE = /!\[([^\]]*)\]\([^)]*\)/g;
const LINK = /\[([^\]]+)\]\([^)]*\)/g;
const AUTOLINK = /<(?:https?|mailto):[^>]+>/gi;
const BARE_URL = /\bhttps?:\/\/\S+/gi;
const INLINE_CODE = /`([^`]*)`/g;
const FENCE = /^\s*(```|~~~)/;

function cleanInline(value: string): string {
	let text = value;
	text = text.replace(SCRIPT_OR_STYLE, ' ');
	text = text.replace(HTML_COMMENT, ' ');
	text = text.replace(IMAGE, '$1');
	text = text.replace(LINK, '$1');
	text = text.replace(AUTOLINK, ' ');
	text = text.replace(HTML_TAG, ' ');
	text = text.replace(INLINE_CODE, '$1');
	// Начертание не нужно: заметки показываются простыми строками.
	text = text.replace(/(\*\*|__)(.*?)\1/g, '$2');
	text = text.replace(/(\*|_)(.*?)\1/g, '$2');
	text = text.replace(BARE_URL, ' ');
	return text.replace(/\s+/g, ' ').trim();
}

/** Разбирает заметки в блоки: заголовки, абзацы, плоские списки и блоки кода. */
export function notesBlocks(markdown: string): NoteBlock[] {
	const blocks: NoteBlock[] = [];
	let paragraph: string[] = [];
	let code: string[] | null = null;

	const flushParagraph = () => {
		const text = cleanInline(paragraph.join(' '));
		paragraph = [];
		if (text) blocks.push({ kind: 'paragraph', text });
	};

	for (const raw of markdown.replace(/\r\n?/g, '\n').split('\n')) {
		if (FENCE.test(raw)) {
			if (code) {
				const text = code.join('\n').trim();
				if (text) blocks.push({ kind: 'code', text });
				code = null;
			} else {
				flushParagraph();
				code = [];
			}
			continue;
		}
		if (code) {
			code.push(raw);
			continue;
		}
		const line = raw.trim();
		if (!line) {
			flushParagraph();
			continue;
		}
		if (/^(-{3,}|\*{3,}|_{3,})$/.test(line)) {
			flushParagraph();
			continue;
		}
		const heading = /^#{1,6}\s+(.*)$/.exec(line);
		if (heading) {
			flushParagraph();
			const text = cleanInline(heading[1] ?? '');
			if (text) blocks.push({ kind: 'heading', text });
			continue;
		}
		const bullet = /^(?:[-*+]|\d+[.)])\s+(.*)$/.exec(line);
		if (bullet) {
			flushParagraph();
			const text = cleanInline(bullet[1] ?? '');
			if (text) blocks.push({ kind: 'bullet', text });
			continue;
		}
		const quote = /^>\s*(.*)$/.exec(line);
		paragraph.push(quote?.[1] ?? line);
	}
	flushParagraph();
	if (code) {
		const text = code.join('\n').trim();
		if (text) blocks.push({ kind: 'code', text });
	}
	return blocks;
}

/** Заметки одной строкой: удобно для подписи и проверок. */
export function notesText(markdown: string): string {
	return notesBlocks(markdown)
		.map((block) => block.text)
		.join('\n');
}
