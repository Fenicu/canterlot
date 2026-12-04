import { SvelteMap } from 'svelte/reactivity';
import type { components } from '#lib/api/generated/openapi.js';

export type TodoList = components['schemas']['TodoListView'];
export type TodoItem = TodoList['items'][number];
export type TodoStatus = TodoItem['status'];

const MAIN_LANE = '';

/** Зеркало плана агента по дорожкам: ключ — блок вызова субагента, основной агент отдельно. */
export class TodosModel {
	readonly lists = new SvelteMap<string, TodoList>();
	/** Откат → ревизия списка основного агента на тот момент: такой список текущим не показывается. */
	readonly #retired = new SvelteMap<string, number>();

	apply(list: TodoList): void {
		const key = list.lane_block_id ?? MAIN_LANE;
		const known = this.lists.get(key);
		if (known && known.revision >= list.revision) return;
		this.lists.set(key, list);
	}

	/** Событие могло обогнать снимок: сравниваем ревизии, а не заменяем целиком. */
	ingestSnapshot(lists: TodoList[]): void {
		for (const list of lists) this.apply(list);
	}

	lane(id: string | null): TodoList | undefined {
		const list = this.lists.get(id ?? MAIN_LANE);
		if (!list || id !== null) return list;
		return list.revision > Math.max(0, ...this.#retired.values()) ? list : undefined;
	}

	/** Откат: список писал прежний процесс. Свежая сессия покажет свой, когда запишет новую ревизию. */
	retire(rewindId: string): void {
		const list = this.lists.get(MAIN_LANE);
		if (list && !this.#retired.has(rewindId)) this.#retired.set(rewindId, list.revision);
	}

	/** Отмена снимает только своё: спрятанное прежним откатом остаётся спрятанным. */
	restore(rewindId: string): void {
		this.#retired.delete(rewindId);
	}

	clear(): void {
		this.lists.clear();
		this.#retired.clear();
	}
}
