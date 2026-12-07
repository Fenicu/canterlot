import type { BlockModel } from './blocks';
import type { InputView } from './inputs';
import type { RequestItem } from './requests.svelte';
import type { SecretRequestView } from '#lib/requests/secretRequest.js';
import { untrack } from 'svelte';
import type { ModelDirection } from '#lib/format/modelResolution.js';
import type { RewindModel } from './rewinds.svelte';
import { rawCell } from './cell.svelte';

export interface CompactionModel {
	id: string;
	trigger: string;
	preTokens: number | null;
	ok: boolean | null;
	createdAt: number;
	finishedAt: number | null;
	/** Откат, скрывший строку; пусто у видимой. */
	rewoundBy?: string | null;
}

export interface ModelChangeModel {
	id: string;
	previous: string;
	resolved: string;
	direction: ModelDirection;
	createdAt: number;
	rewoundBy?: string | null;
}

/** Эта сессия — ветка другой: первая строка её ленты. */
export interface BranchModel {
	id: string;
	/** Пусто, когда исходная сессия окончательно удалена. */
	sourceConversationId: string | null;
	sourceInputId: string | null;
	sourceTitle: string;
	/** Первый ввод ветки: в нём история и сообщение. */
	inputId: string;
	baseCommit: string | null;
	createdAt: number;
	rewoundBy?: string | null;
}

export type TimelineEntry =
	| { kind: 'input'; key: string; seq: string; input: InputView }
	| { kind: 'block'; key: string; seq: string; block: BlockModel }
	| { kind: 'request'; key: string; seq: string; request: RequestItem }
	| { kind: 'secret_request'; key: string; seq: string; view: SecretRequestView }
	| { kind: 'compaction'; key: string; seq: string; compaction: CompactionModel }
	| { kind: 'model_change'; key: string; seq: string; change: ModelChangeModel }
	| { kind: 'branch'; key: string; seq: string; branch: BranchModel }
	| { kind: 'rewind'; key: string; seq: string; rewind: RewindModel };

/** Откуда лента берёт записи и как подгружает старые: у разговора это его окно, у субагента своя ветка. */
export interface TimelineSource {
	readonly entries: TimelineEntry[];
	readonly hasOlder: boolean;
	loadOlder(): Promise<void>;
}

/** Порядковый номер сообщения, которого хаб ещё не принял в ленту: оно стоит в самом конце. */
export const LOCAL_SEQ = '9223372036854775807';

export function isLocalEntry(entry: TimelineEntry): boolean {
	return entry.seq === LOCAL_SEQ;
}

export function cmpSeq(a: string, b: string): number {
	const left = BigInt(a);
	const right = BigInt(b);
	if (left < right) return -1;
	if (left > right) return 1;
	return 0;
}

export class TimelineModel {
	readonly maxLoaded = 3000;
	#entries = rawCell<TimelineEntry[]>([]);
	#hasOlder = rawCell(false);
	#tailDetached = rawCell(false);
	#newerCount = rawCell(0);
	/** Окно выбросило записи: блоки, на которые они ссылались, можно освободить. */
	readonly #onTrim: () => void;
	/** Номер окна: страницы, запрошенные до его замены, уже не про него. */
	#window = 0;

	constructor(onTrim: () => void = () => undefined) {
		this.#onTrim = onTrim;
	}

	/** Окно ушло от хвоста: новые записи считаются, но в ленту не встают, пока его не вернут. */
	get tailDetached(): boolean {
		return this.#tailDetached.get();
	}
	set tailDetached(value: boolean) {
		this.#tailDetached.set(value);
	}

	get newerCount(): number {
		return this.#newerCount.get();
	}
	set newerCount(value: number) {
		this.#newerCount.set(value);
	}

	// Лента кэширует признак в $derived: без сигнала она навсегда запоминала значение до первой страницы.
	get hasOlder(): boolean {
		return this.#hasOlder.get();
	}
	set hasOlder(value: boolean) {
		this.#hasOlder.set(value);
	}

	get entries(): TimelineEntry[] {
		return this.#entries.get();
	}
	clear(): void { this.#window += 1; this.#entries.set([]); this.hasOlder = false; this.tailDetached = false; this.newerCount = 0; }

	/** Окно собирается заново: ответы на страницы прежнего окна пора выбросить. */
	get windowVersion(): number {
		return this.#window;
	}

	markReplaced(): void {
		this.#window += 1;
	}

	applyHistoryPage(items: TimelineEntry[], dir: 'older' | 'newer' | 'tail'): void {
		const locals = this.entries.filter(isLocalEntry);
		const secrets = this.entries.filter((entry) => entry.kind === 'secret_request');
		this.#applyPage(items, dir);
		this.#restorePersistent(secrets, locals);
	}

	/**
	 * Секретные запросы не приходят страницами истории: их место в ленте держится
	 * отдельно и не должно пропадать при перечитывании окна.
	 */
	#restorePersistent(secrets: TimelineEntry[], locals: TimelineEntry[]): void {
		if (secrets.length === 0 && locals.length === 0) return;
		const present = new Set(this.entries.map((entry) => entry.key));
		const missingSecrets = secrets.filter((entry) => !present.has(entry.key));
		const missingLocals = locals.filter((entry) => !present.has(entry.key));
		if (missingSecrets.length === 0 && missingLocals.length === 0) return;
		const merged = [...this.entries.filter((entry) => !isLocalEntry(entry)), ...missingSecrets, ...missingLocals];
		merged.sort((a, b) => {
			const localA = isLocalEntry(a);
			const localB = isLocalEntry(b);
			if (localA !== localB) return localA ? 1 : -1;
			return cmpSeq(a.seq, b.seq);
		});
		this.#entries.set(merged);
	}

	#applyPage(items: TimelineEntry[], dir: 'older' | 'newer' | 'tail'): void {
		this.#entries.set(this.entries.filter((entry) => !isLocalEntry(entry)));
		const incoming = items.toSorted((a, b) => cmpSeq(a.seq, b.seq));
		if (dir === 'tail') {
			const oldest = incoming[0]?.seq;
			const kept = oldest ? this.entries.filter((entry) => cmpSeq(entry.seq, oldest) < 0) : [];
			const combined = dedupe([...kept, ...incoming]);
			const trimmed = combined.length > this.maxLoaded;
			if (trimmed) {
				combined.splice(0, combined.length - this.maxLoaded);
				this.hasOlder = true;
			}
			this.#entries.set(combined);
			this.tailDetached = false;
			this.newerCount = 0;
			// Хвост заменён целиком: даже без обрезки окна блоки вне его больше не нужны.
			this.#onTrim();
			return;
		}
		const merged =
			dir === 'older' ? dedupe([...incoming, ...this.entries]) : dedupe([...this.entries, ...incoming]);
		const trimmed = merged.length > this.maxLoaded;
		if (trimmed) {
			if (dir === 'newer') {
				merged.splice(0, merged.length - this.maxLoaded);
				this.hasOlder = true;
			} else {
				merged.splice(this.maxLoaded);
				this.tailDetached = true;
			}
		}
		this.#entries.set(merged);
		if (trimmed) this.#onTrim();
	}

	trimNewestEnd(): void {
		if (this.entries.length <= this.maxLoaded) return;
		this.#entries.set(this.entries.slice(0, this.maxLoaded));
		this.tailDetached = true;
		this.#onTrim();
	}

	/** Прыжок вдаль заменяет окно куском вокруг цели: между ним и хвостом остаётся дыра. */
	replaceWindow(items: TimelineEntry[], hasOlder: boolean, tailDetached: boolean): void {
		this.#window += 1;
		const locals = this.entries.filter(isLocalEntry);
		const secrets = this.entries.filter((entry) => entry.kind === 'secret_request');
		const incoming = dedupe(items.toSorted((a, b) => cmpSeq(a.seq, b.seq)));
		const present = new Set(incoming.map((entry) => entry.key));
		const keptSecrets = secrets.filter((entry) => !present.has(entry.key));
		const keptLocals = locals.filter((entry) => !present.has(entry.key));
		const merged = [...incoming, ...keptSecrets];
		merged.sort((a, b) => cmpSeq(a.seq, b.seq));
		this.#entries.set([...merged, ...keptLocals]);
		this.hasOlder = hasOlder;
		this.tailDetached = tailDetached;
		this.newerCount = 0;
		this.#onTrim();
	}

	upsert(entry: TimelineEntry): void {
		if (this.tailDetached) {
			untrack(() => (this.newerCount += 1));
			return;
		}
		const current = this.entries.find((item) => item.key === entry.key);
		// Новый массив пересобирает все строки ленты: повтор той же записи (accepted после transmitting) его не создаёт.
		if (current && sameEntry(current, entry)) return;
		const without = current ? this.entries.filter((item) => item !== current) : [...this.entries];
		const last = without[without.length - 1];
		without.push(entry);
		if (last && cmpSeq(last.seq, entry.seq) > 0) without.sort((a, b) => cmpSeq(a.seq, b.seq));
		const trimmed = without.length > this.maxLoaded;
		if (trimmed) {
			without.splice(0, without.length - this.maxLoaded);
			this.hasOlder = true;
		}
		this.#entries.set(without);
		if (trimmed) this.#onTrim();
	}

	/** Записи без собственной реактивности меняются заменой: лента видит новый объект. */
	replace(change: (entry: TimelineEntry) => TimelineEntry): void {
		let changed = false;
		const next = this.entries.map((entry) => {
			const replaced = change(entry);
			changed ||= replaced !== entry;
			return replaced;
		});
		if (changed) this.#entries.set(next);
	}

	remove(key: string): void {
		if (!this.entries.some((item) => item.key === key)) return;
		this.#entries.set(this.entries.filter((item) => item.key !== key));
	}

	newestSeq(): string | null {
		return this.entries.findLast((entry) => !isLocalEntry(entry))?.seq ?? null;
	}

	oldestSeq(): string | null {
		return this.entries.find((entry) => !isLocalEntry(entry))?.seq ?? null;
	}
}

function sameEntry(a: TimelineEntry, b: TimelineEntry): boolean {
	if (a.seq !== b.seq) return false;
	if (a.kind === 'block') return b.kind === 'block' && a.block === b.block;
	if (a.kind === 'request') return b.kind === 'request' && a.request === b.request;
	if (a.kind === 'secret_request') return b.kind === 'secret_request' && a.view === b.view;
	if (a.kind === 'compaction') return b.kind === 'compaction' && a.compaction === b.compaction;
	// Строка смены не меняется: повтор события и история несут то же самое.
	if (a.kind === 'model_change') return b.kind === 'model_change' && a.change.id === b.change.id;
	// У ветки меняется только ссылка: исходную сессию могли окончательно удалить.
	if (a.kind === 'branch')
		return b.kind === 'branch' && a.branch.id === b.branch.id && a.branch.sourceConversationId === b.branch.sourceConversationId;
	if (a.kind === 'rewind') return b.kind === 'rewind' && a.rewind === b.rewind;
	return b.kind === 'input' && a.input === b.input;
}

function dedupe(items: TimelineEntry[]): TimelineEntry[] {
	const seen = new Set<string>();
	const out: TimelineEntry[] = [];
	for (const item of items) {
		if (seen.has(item.key)) continue;
		seen.add(item.key);
		out.push(item);
	}
	return out;
}
