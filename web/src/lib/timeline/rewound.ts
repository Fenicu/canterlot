// Свёртка откаченного в ленте: строки остаются на месте и раскрываются по «показать».
import { fmt } from '#lib/format/ru.js';
import type { RewindsModel } from '#lib/stores/rewinds.svelte.js';
import type { TimelineEntry } from '#lib/stores/timeline.js';
import { isMainAgent } from './present';
import type { Row } from './rows';

/** Откат, скрывший запись ленты; у карточки секрета хаб отметки не присылает, она по месту. */
export function rewoundMark(entry: TimelineEntry, rewinds: RewindsModel): string | null {
	switch (entry.kind) {
		case 'block':
			return entry.block.rewoundBy;
		case 'input':
			return entry.input.rewoundBy ?? null;
		case 'request':
			return entry.request.rewoundBy ?? null;
		case 'compaction':
			return entry.compaction.rewoundBy ?? null;
		case 'model_change':
			return entry.change.rewoundBy ?? null;
		case 'branch':
			return entry.branch.rewoundBy ?? null;
		case 'rewind':
			return entry.rewind.rewoundBy;
		case 'secret_request':
			return rewinds.covering(entry.seq);
	}
}

export interface FoldedRows {
	rows: Row[];
	/** Ключи раскрытых откаченных строк: приглушены и только для чтения. */
	dimmed: ReadonlySet<string>;
	/** Ключ записи → ключ свёртки, которая её держит: прыжок к записи раскрывает свёртку. */
	groupOf: ReadonlyMap<string, string>;
}

export function foldLabel(count: number): string {
	if (count === 0) return 'Откачено: записи агента';
	return `Откачено: ${count} ${fmt.plural(count, ['сообщение', 'сообщения', 'сообщений'])}`;
}

/** Считаются сообщения и ответы, как в «Скроется N» листа: шаги инструментов в счёт не идут. */
function counted(entry: TimelineEntry): boolean {
	if (entry.kind === 'input') return true;
	return entry.kind === 'block' && entry.block.kind === 'text' && !entry.block.parentId && isMainAgent(entry.block.agent);
}

export function foldRewound(
	rows: Row[],
	options: {
		isOpen: (key: string) => boolean;
		markOf: (entry: TimelineEntry) => string | null;
		/** Полный счёт от нового хаба; без него остаётся число загруженных записей. */
		hiddenOf?: (rewind: string) => number | undefined;
	}
): FoldedRows {
	const rowMark = (row: Row): string | null => {
		if (row.entries.length === 0) return null;
		const marks = row.entries.map(options.markOf);
		return marks.every((mark) => mark !== null) ? marks[0]! : null;
	};
	const marks = rows.map(rowMark);
	const dimmed = new Set<string>();
	const groupOf = new Map<string, string>();
	if (marks.every((mark) => mark === null)) return { rows, dimmed, groupOf };

	const out: Row[] = [];
	const seen = new Map<string, number>();
	let at = 0;
	while (at < rows.length) {
		const mark = marks[at];
		if (!mark) {
			out.push(rows[at]!);
			at += 1;
			continue;
		}
		// Подпись дня между строками одного отката уходит в свёртку вместе с ними.
		let end = at + 1;
		for (let next = end; next < rows.length; next++) {
			if (rows[next]!.kind === 'day') continue;
			if (marks[next] !== mark) break;
			end = next + 1;
		}
		const group = rows.slice(at, end);
		// Второй кусок того же отката бывает у запоздалых записей после его строки.
		const nth = seen.get(mark) ?? 0;
		seen.set(mark, nth + 1);
		const key = nth === 0 ? `rewound:${mark}` : `rewound:${mark}:${nth}`;
		const open = options.isOpen(key);
		const entries = group.flatMap((row) => row.entries);
		for (const entry of entries) groupOf.set(entry.key, key);
		const count = options.hiddenOf?.(mark) ?? entries.filter(counted).length;
		out.push({ key, kind: 'rewound', entries: [], fold: { rewind: mark, count, open } });
		if (open) {
			for (const row of group) {
				out.push(row);
				dimmed.add(row.key);
			}
		}
		at = end;
	}
	return { rows: out, dimmed, groupOf };
}
