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
		if (
			known &&
			(known.revision > list.revision ||
				(known.revision === list.revision && known.rewound_by === list.rewound_by))
		)
			return;
		this.lists.set(key, list);
	}

	/** Событие могло обогнать снимок: сравниваем ревизии, а не заменяем целиком. */
	ingestSnapshot(lists: TodoList[]): void {
		for (const list of lists) this.apply(list);
	}

	lane(id: string | null): TodoList | undefined {
		const list = this.lists.get(id ?? MAIN_LANE);
		if (!list) return undefined;
		// Новый хаб называет забор прямо; прежний клиент по-прежнему держит ревизию основной дорожки.
		if (list.rewound_by !== undefined) return list.rewound_by ? undefined : list;
		if (id !== null) return list;
		return list.revision > Math.max(0, ...this.#retired.values()) ? list : undefined;
	}

	/** Откат: список писал прежний процесс. Свежая сессия покажет свой, когда запишет новую ревизию. */
	retire(rewindId: string): void {
		this.retireRevision(rewindId);
		for (const [key, list] of this.lists)
			if (list.rewound_by === null)
				this.lists.set(key, { ...list, rewound_by: rewindId });
	}

	/**
	 * Только забор прежнего хаба: снимок уже несёт отметки задач, а ревизию основной
	 * дорожки хаб до этой версии не называет. Отмеченные списки не трогаем — среди них
	 * может быть план, записанный свежей сессией, пока откат ещё шёл.
	 */
	retireRevision(rewindId: string): void {
		const list = this.lists.get(MAIN_LANE);
		if (list && !this.#retired.has(rewindId)) this.#retired.set(rewindId, list.revision);
	}

	/** Отмена снимает только своё: спрятанное прежним откатом остаётся спрятанным. */
	restore(rewindId: string): void {
		this.#retired.delete(rewindId);
		for (const [key, list] of this.lists)
			if (list.rewound_by === rewindId) this.lists.set(key, { ...list, rewound_by: null });
	}

	clear(): void {
		this.lists.clear();
		this.#retired.clear();
	}
}
