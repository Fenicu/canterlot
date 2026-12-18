import { consoleBadge, type ProviderStatus } from '#lib/stores/limits.js';

export const GO_MISSING_WARNING = 'opencode_go_missing';
export const GO_MISSING_HINT =
  'Проверьте каталог моделей OpenCode и настройку провайдеров на машине.';

/** Машина и её предупреждения из снимка машин. */
export interface MachineCatalogSource {
  id: string;
  name: string;
  warnings?: readonly string[] | null;
}

export interface GoCatalogWarning {
  key: string;
  machine_id: string;
  machine_name: string;
  text: string;
}

export function goMissingText(machineName: string): string {
  return `OpenCode Go пропал из каталога машины ${machineName}`;
}

/** Машины, где принятый каталог потерял все модели Go; порядок устойчив к переподключению. */
export function goMissingMachines(
  machines: Iterable<MachineCatalogSource> = [],
): GoCatalogWarning[] {
  const found = new Map<string, GoCatalogWarning>();
  for (const machine of machines) {
    if (!machine.warnings?.includes(GO_MISSING_WARNING) || found.has(machine.id)) continue;
    found.set(machine.id, {
      key: `catalog:${machine.id}`,
      machine_id: machine.id,
      machine_name: machine.name,
      text: goMissingText(machine.name),
    });
  }
  return [...found.values()].sort(
    (a, b) => a.machine_name.localeCompare(b.machine_name, 'ru') || a.machine_id.localeCompare(b.machine_id),
  );
}

export type WarningKind = 'console' | 'catalog' | 'poll' | 'window' | 'stale';

/** Отдельное предупреждение в полосе и подробностях лимитов. */
export interface WarningView {
  key: string;
  /** Провайдер/подписка, к которой относится предупреждение. */
  subscription: string;
  /** Конкретная пара лимитов, когда предупреждение относится к строке учётной записи. */
  pairKey?: string;
  kind: WarningKind;
  text: string;
  detail: string;
  hint?: string;
  tone: 'warning' | 'danger';
  url?: string;
  incidents?: { name: string; url: string | null }[];
}

/** Предупреждение о Console API из статуса OpenCode; поколение Go остаётся отдельным. */
export function consoleWarning(
  subscription: string,
  label: string,
  status: ProviderStatus | null | undefined,
): WarningView | null {
  if (subscription !== 'opencode') return null;
  const badge = consoleBadge(status);
  if (!badge) return null;
  const detail = [badge.description, ...badge.incidents.map((incident) => incident.name)]
    .filter(Boolean)
    .join('; ');
  return {
    key: `console:${subscription}`,
    subscription,
    kind: 'console',
    text: `${label}: ${badge.text}`,
    detail,
    tone: badge.tone,
    url: badge.url,
    incidents: badge.incidents,
  };
}

/** Предупреждения о потере OpenCode Go по машинам владельца. */
export function catalogWarnings(
  machines: Iterable<MachineCatalogSource> = [],
  subscription = 'opencode',
): WarningView[] {
  return goMissingMachines(machines).map((item) => ({
    key: item.key,
    subscription,
    kind: 'catalog',
    text: item.text,
    detail: '',
    hint: GO_MISSING_HINT,
    tone: 'warning',
  }));
}
