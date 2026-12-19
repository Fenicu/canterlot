import { GO_SUBSCRIPTIONS_ENABLED } from '#lib/release.js';

/** Выпускной рубильник новых элементов Go; явный `false` оставляет отрицательный путь. */
export function goControlsEnabled(released = GO_SUBSCRIPTIONS_ENABLED): boolean {
  return released;
}
