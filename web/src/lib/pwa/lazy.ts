/**
 * Необязательные панели грузятся куском. После выпуска старые файлы сборки исчезают,
 * и import() отвергается: молча не открывать панель нельзя, владельцу нужен баннер обновления.
 */
export const UPDATE_CHECK_EVENT = 'canterlot:update-check';

export function requestUpdateCheck(): void {
  if (typeof window !== 'undefined') window.dispatchEvent(new Event(UPDATE_CHECK_EVENT));
}

export async function loadLazy<T>(
  load: () => Promise<{ default: T }>,
  use: (value: T) => void,
): Promise<void> {
  try {
    use((await load()).default);
  } catch {
    requestUpdateCheck();
  }
}
