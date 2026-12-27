import { isGoCandidate } from '#lib/goBinding.js';
import type { GoAccountsView, GoConsumerScope, GoNativeChoice } from './types.js';

/** Хаб сверяет цель вместе с ревизией. Метка подписки не задаёт GoIntentInput. */
export type NativeSelection = GoNativeChoice & { status: 'measured' | 'known_free'; revision: string };

export function nativeCatalog(view: GoAccountsView | null, machineId: string, harness: string): GoNativeChoice[] {
  const rows = view?.native_choices;
  if (!machineId || !Array.isArray(rows)) return [];
  return rows.filter((row) =>
    row?.machine_id === machineId && row.harness === harness &&
    typeof row.model === 'string' && isGoCandidate(harness, row.model) &&
    typeof row.effort === 'string' && row.effort.length > 0 &&
    typeof row.label === 'string' && row.label.length > 0
  );
}

export function nativeChoicesFor(rows: GoNativeChoice[], scope: GoConsumerScope | null): GoNativeChoice[] {
  if (!scope) return [];
  return rows.filter((row) =>
    row.machine_id === scope.machineId && row.harness === scope.harness &&
    row.model === scope.model && row.effort === scope.effort
  );
}

export function selectable(row: GoNativeChoice): row is NativeSelection {
  return (row.status === 'measured' || row.status === 'known_free') &&
    typeof row.revision === 'string' && row.revision.trim() !== '';
}

export function nativeReason(row: GoNativeChoice): string {
  switch (row.status) {
    case 'unapproved': return 'Нет подтверждения владельца';
    case 'source_unavailable': return 'Источник лимитов недоступен';
    case 'awaiting_measurement': return 'Нужен свежий замер подтверждённой подписки';
    case 'unsupported': return 'Воркер не поддерживает запуск с профилем';
    default: return 'Нет данных о готовности профиля';
  }
}

export function selectionMatches(selection: NativeSelection, current: GoNativeChoice[]): boolean {
  return current.some((row) =>
    selectable(row) && row.status === selection.status && row.revision === selection.revision &&
    row.label === selection.label &&
    row.machine_id === selection.machine_id && row.harness === selection.harness &&
    row.model === selection.model && row.effort === selection.effort
  );
}
