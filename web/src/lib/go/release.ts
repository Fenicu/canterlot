import { GO_SUBSCRIPTIONS_ENABLED } from '#lib/release.js';

/** Выпускной рубильник новых элементов Go: положительный путь проверяется прямым монтажом. */
export function goControlsEnabled(released = GO_SUBSCRIPTIONS_ENABLED): boolean {
  return released;
}
