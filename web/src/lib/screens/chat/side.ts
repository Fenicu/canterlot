/** Харнессы, у которых хаб держит боковой чат до простоя родителя. */
const IDLE_PARENT_HARNESSES = new Set(["opencode", "pi"]);

export const SIDE_WAIT_HINT = "Доступно, когда сессия остановится";

/**
 * Подсказка у входа в боковой чат: харнесс принимает форк только на простое.
 * `null` — сессия не ждёт простоя или ждать нечему.
 */
export function sideHint(
	harnessId: string | null | undefined,
	state: unknown,
): string | null {
	return IDLE_PARENT_HARNESSES.has(harnessId ?? "") && state !== "idle"
		? SIDE_WAIT_HINT
		: null;
}
