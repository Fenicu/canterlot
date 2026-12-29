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

function finiteTime(value: number | null | undefined): value is number {
	return typeof value === 'number' && Number.isFinite(value);
}

function pickTime(primary: number | null | undefined, fallback: number | null | undefined): number | null {
	if (finiteTime(primary)) return primary;
	if (finiteTime(fallback)) return fallback;
	return null;
}

function pickStart(primary: number, fallback: number): number {
	if (finiteTime(primary)) return primary;
	if (finiteTime(fallback)) return fallback;
	return primary;
}

export function sameCompactionModel(a: CompactionModel, b: CompactionModel): boolean {
	return (
		a.id === b.id &&
		a.trigger === b.trigger &&
		(a.preTokens ?? null) === (b.preTokens ?? null) &&
		a.ok === b.ok &&
		Object.is(a.createdAt, b.createdAt) &&
		Object.is(a.finishedAt, b.finishedAt) &&
		(a.rewoundBy ?? null) === (b.rewoundBy ?? null)
	);
}

/**
 * Слияние сведений об одном эпизоде сжатия из событий и истории.
 * Завершённый эпизод не оживает от запоздалого старта или устаревшей страницы,
 * а авторитетная история может дополнить время и число токенов.
 */
export function mergeCompactionModel(a: CompactionModel, b: CompactionModel): CompactionModel {
	const aTerminal = a.ok !== null;
	const bTerminal = b.ok !== null;
	let next: CompactionModel;
	if (aTerminal && !bTerminal) {
		next = {
			...a,
			trigger: a.trigger || b.trigger,
			preTokens: a.preTokens ?? b.preTokens,
			createdAt: pickStart(a.createdAt, b.createdAt),
			finishedAt: a.finishedAt,
			rewoundBy: b.rewoundBy !== undefined ? b.rewoundBy : a.rewoundBy,
		};
	} else {
		const createdAt = pickStart(b.createdAt, a.createdAt);
		const finishedAt = bTerminal ? pickTime(b.finishedAt, a.finishedAt) : null;
		next = {
			id: a.id || b.id,
			trigger: b.trigger || a.trigger,
			preTokens: b.preTokens ?? a.preTokens,
			ok: bTerminal ? b.ok : aTerminal ? a.ok : null,
			createdAt,
			finishedAt,
			rewoundBy: b.rewoundBy !== undefined ? b.rewoundBy : a.rewoundBy,
		};
	}
	if (sameCompactionModel(a, next)) return a;
	if (sameCompactionModel(b, next)) return b;
	return next;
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

/** Положение начала записи относительно верхнего края ленты, даже внутри общего ответа. */
export interface ReadingPosition {
	key: string;
	seq: string;
	offset: number;
}

export function nearestPosition(entries: TimelineEntry[], position: ReadingPosition): ReadingPosition | null {
	let nearest: TimelineEntry | undefined;
	let distance: bigint | undefined;
	for (const entry of entries) {
		if (isLocalEntry(entry) || entry.kind === 'secret_request') continue;
		if (entry.key === position.key) return position;
		const delta = BigInt(entry.seq) - BigInt(position.seq);
		const gap = delta < 0n ? -delta : delta;
		// При одинаковом расстоянии оставляем первую (старшую) запись окна.
		if (distance === undefined || gap < distance) {
			nearest = entry;
			distance = gap;
		}
	}
	return nearest ? { key: nearest.key, seq: nearest.seq, offset: 0 } : null;
}

export class TimelineModel {
	reader?: {
		capture(): ReadingPosition | null;
		restore(position: ReadingPosition): void;
	};
	before: string | null = null;
	after: string | null = null;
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
	clear(): void {
		this.before = this.after = null;
		this.#window += 1;
		this.#entries.set([]);
		this.hasOlder = false;
		this.tailDetached = false;
		this.newerCount = 0;
	}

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
				this.before = null;
				this.hasOlder = true;
			}
			this.#entries.set(combined);
			this.after = null;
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
				this.before = null;
				this.hasOlder = true;
			} else {
				merged.splice(this.maxLoaded);
				this.after = null;
				this.tailDetached = true;
			}
		}
		this.#entries.set(merged);
		if (trimmed) this.#onTrim();
	}

	trimNewestEnd(): void {
		if (this.entries.length <= this.maxLoaded) return;
		this.#entries.set(this.entries.slice(0, this.maxLoaded));
		this.after = null;
		this.tailDetached = true;
		this.#onTrim();
	}

	/** Прыжок вдаль заменяет окно куском вокруг цели: между ним и хвостом остаётся дыра. */
	replaceWindow(items: TimelineEntry[], before?: string | null, after?: string | null): void {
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
		this.before = before ?? null;
		this.after = after ?? null;
		this.hasOlder = Boolean(before);
		this.tailDetached = Boolean(after);
		this.newerCount = 0;
		this.#onTrim();
	}

	upsert(entry: TimelineEntry): void {
		if (this.tailDetached) {
			// Знакомая строка сжатия оседает и в оторванном окне: владелец не должен видеть её идущей вечно.
			if (entry.kind === 'compaction') {
				const current = this.entries.find((item) => item.key === entry.key);
				if (current?.kind === 'compaction') {
					const merged = mergeCompactionModel(current.compaction, entry.compaction);
					if (merged !== current.compaction) {
						this.#entries.set(
							this.entries.map((item) =>
								item === current ? { ...current, compaction: merged } : item
							)
						);
					}
					return;
				}
			}
			untrack(() => (this.newerCount += 1));
			return;
		}
		const current = this.entries.find((item) => item.key === entry.key);
		if (current?.kind === 'compaction' && entry.kind === 'compaction') {
			const merged = mergeCompactionModel(current.compaction, entry.compaction);
			if (merged === current.compaction) return;
			this.#entries.set(
				this.entries.map((item) => (item === current ? { ...current, compaction: merged } : item))
			);
			return;
		}
		// Новый массив пересобирает все строки ленты: повтор той же записи (accepted после transmitting) его не создаёт.
		if (current && sameEntry(current, entry)) return;
		const without = current ? this.entries.filter((item) => item !== current) : [...this.entries];
		const last = without[without.length - 1];
		without.push(entry);
		if (last && cmpSeq(last.seq, entry.seq) > 0) without.sort((a, b) => cmpSeq(a.seq, b.seq));
		const trimmed = without.length > this.maxLoaded;
		if (trimmed) {
			without.splice(0, without.length - this.maxLoaded);
			this.before = null;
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
	const seen = new Map<string, number>();
	const out: TimelineEntry[] = [];
	for (const item of items) {
		const at = seen.get(item.key);
		if (at === undefined) {
			seen.set(item.key, out.length);
			out.push(item);
			continue;
		}
		const previous = out[at]!;
		if (previous.kind === 'compaction' && item.kind === 'compaction') {
			const merged = mergeCompactionModel(previous.compaction, item.compaction);
			if (merged !== previous.compaction)
				out[at] = { ...previous, compaction: merged };
		}
	}
	return out;
}
