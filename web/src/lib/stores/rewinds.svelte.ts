import { SvelteMap } from 'svelte/reactivity';
import type { components } from '#lib/api/generated/openapi.js';

export type RewindState = components['schemas']['RewindState'];
export type RewindView = components['schemas']['RewindView'];
export type RewindDetail = components['schemas']['RewindDetail'];

/** Откат разговора: строка ленты, всё от `fromSeq` до неё скрыто. */
export interface RewindModel {
	id: string;
	/** Сообщение, на котором нажали «Откатить сюда». */
	inputId: string;
	fromSeq: string;
	createdSeq: string;
	createdAt: number;
	state: RewindState;
	/** Полный счёт снят хабом при создании; у прежнего хаба его нет. */
	hiddenItems: number | null;
	excerptBytes: number;
	truncated: boolean;
	restoreTextBytes: number;
	restoreAttachments: RewindView['restore_attachments'];
	/** Более новый откат, скрывший эту строку. */
	rewoundBy: string | null;
}

/** Поля отката, общие для строки истории, события и ответа на создание. */
export type RewindFacts = Pick<
	RewindView,
	'id' | 'input_id' | 'from_seq' | 'state' | 'excerpt_bytes' | 'truncated' | 'restore_text_bytes' | 'restore_attachments'
> & { hidden_items?: number };

/** Состояния идут только вперёд: запоздавшая страница не возвращает прежнее. */
const RANK: Record<RewindState, number> = { pending: 0, dispatched: 1, seeded: 2, undone: 3 };

const later = (a: string, b: string): boolean => BigInt(a) > BigInt(b);

/** «Вернуть» хаб принимает, только пока история не ушла агенту. */
export function canUndoRewind(rewind: Pick<RewindModel, 'state' | 'rewoundBy'>): boolean {
	return rewind.state === 'pending' && !rewind.rewoundBy;
}

export class RewindsModel {
	readonly items = new SvelteMap<string, RewindModel>();

	ingest(facts: RewindFacts, createdSeq: string, createdAt: number, rewoundBy: string | null = null): RewindModel {
		const known = this.items.get(facts.id);
		if (known) {
			known.rewoundBy = rewoundBy ?? known.rewoundBy;
			known.hiddenItems = facts.hidden_items ?? known.hiddenItems;
			this.advance(facts.id, facts.state, facts);
			return known;
		}
		const model = $state<RewindModel>({
			id: facts.id,
			inputId: facts.input_id,
			fromSeq: facts.from_seq,
			createdSeq,
			createdAt,
			state: facts.state,
			hiddenItems: facts.hidden_items ?? null,
			excerptBytes: facts.excerpt_bytes,
			truncated: facts.truncated,
			restoreTextBytes: facts.restore_text_bytes,
			restoreAttachments: facts.restore_attachments,
			rewoundBy
		});
		this.items.set(facts.id, model);
		return model;
	}

	advance(id: string, state: RewindState, facts: { excerpt_bytes?: number; truncated?: boolean } = {}): void {
		const known = this.items.get(id);
		if (!known || RANK[state] < RANK[known.state]) return;
		known.state = state;
		known.excerptBytes = facts.excerpt_bytes ?? known.excerptBytes;
		known.truncated = facts.truncated ?? known.truncated;
	}

	undone(id: string): boolean {
		return this.items.get(id)?.state === 'undone';
	}

	/** Новейший действующий откат, в чей промежуток попадает это место ленты. */
	covering(seq: string): string | null {
		let found: RewindModel | null = null;
		for (const rewind of this.items.values()) {
			if (rewind.state === 'undone') continue;
			if (later(rewind.fromSeq, seq) || !later(rewind.createdSeq, seq)) continue;
			if (!found || later(rewind.createdSeq, found.createdSeq)) found = rewind;
		}
		return found?.id ?? null;
	}

	/**
	 * Отметка записи: названная хабом, если тот откат не отменён, иначе по промежуткам известных.
	 * Второе нужно записям, прочитанным до отката, и снятию отменённого с пересекающихся.
	 */
	markOf(seq: string, claimed: string | null | undefined): string | null {
		if (claimed && !this.undone(claimed)) return claimed;
		return this.covering(seq);
	}

	/** Отметка уже загруженной записи после нового отката или отмены: из пересекающихся действует новейший. */
	remark(seq: string, current: string | null | undefined): string | null {
		const cover = this.covering(seq);
		if (!current || this.undone(current)) return cover;
		if (!cover || cover === current) return current;
		const held = this.items.get(current);
		return held && later(held.createdSeq, this.items.get(cover)!.createdSeq) ? current : cover;
	}

	/** Последний действующий откат разговора. */
	get latest(): RewindModel | null {
		let found: RewindModel | null = null;
		for (const rewind of this.items.values()) {
			if (rewind.state === 'undone' || rewind.rewoundBy) continue;
			if (!found || later(rewind.createdSeq, found.createdSeq)) found = rewind;
		}
		return found;
	}
}
