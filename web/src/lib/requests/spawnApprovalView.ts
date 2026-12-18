import { modelLabel, permissionHint, permissionLabel } from '#lib/format/labels.js';
import { parsePinnedGo, pinnedGoScopeText } from '#lib/routing/goText.js';

export interface SpawnApprovalView {
  facts: { label: string; value: string }[];
  brief: string;
  /** Предупреждение о повреждённом назначении Go: его нельзя показывать как успешный выбор. */
  warning: string | null;
}

type MachineLookup = ReadonlyMap<string, string> | ((id: string) => string | undefined);

const HARNESS_TITLES: Record<string, string> = {
  claude_code: 'Claude Code',
  claude: 'Claude Code',
  codex: 'Codex',
  opencode: 'OpenCode',
  pi: 'Pi'
};

function text(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function machineName(
  top: Record<string, unknown>,
  goMachineId: string,
  lookup: MachineLookup | undefined,
): string {
  const named = text(top.machine_name) || text(top.machine);
  if (named) return named;
  const id = text(top.machine_id) || goMachineId;
  if (!id) return '';
  if (typeof lookup === 'function') return text(lookup(id));
  return text(lookup?.get(id));
}

/** Поля `request_payload` карточки одобрения: запуск, уже проверенный хабом. */
export function spawnApprovalView(payload: unknown, machines?: MachineLookup): SpawnApprovalView {
  const top = record(payload);
  const rawGo = top.go;
  const hasGo = rawGo !== undefined && rawGo !== null;
  const go = hasGo ? parsePinnedGo(rawGo) : null;
  const warning =
    hasGo && !go
      ? 'Назначение подписки Go в заявке не подтверждено: запросите новый запуск'
      : null;
  const harness = go?.harness || text(top.harness);
  const model = go?.model || text(top.model);
  const base = text(top.base);
  const mode = text(top.permission_mode);
  const wider = top.wider_than_parent === true ? 'Права шире, чем у родителя.' : '';
  // Доступ Codex называем всегда; чужим харнессам не подставляем подсказку Claude.
  const access = harness === 'codex' && mode ? permissionHint(mode, 'codex') : '';
  const rights = [access, wider].filter(Boolean).join(' ');
  const machine = machineName(top, go?.machineId ?? '', machines);
  const facts = [
    { label: 'Харнесс', value: HARNESS_TITLES[harness] ?? harness },
    { label: 'Модель', value: model ? modelLabel(model) : '' },
    ...(go
      ? [
          { label: 'Подписка Go', value: go.account },
          { label: 'Цена', value: go.priceFact },
          { label: 'Согласие Go', value: pinnedGoScopeText(go) },
        ]
      : []),
    { label: 'Режим', value: mode ? permissionLabel(mode) : '' },
    {
      label: 'Права',
      value: rights
    },
    { label: 'Машина', value: machine },
    { label: 'Каталог', value: text(top.workdir) },
    { label: 'Отдельная рабочая копия', value: top.isolated === true ? (base ? `да, от ${base}` : 'да') : 'нет' }
  ];
  return { facts: facts.filter((fact) => fact.value), brief: text(top.brief), warning };
}

/** Короткая строка карточки и дерева делегирования без голых идентификаторов. */
export function spawnApprovalSummary(view: SpawnApprovalView): string {
  const value = (label: string) => view.facts.find((fact) => fact.label === label)?.value ?? '';
  return [
    value('Харнесс'),
    value('Модель'),
    value('Подписка Go') ? `Подписка Go: ${value('Подписка Go')}` : '',
    value('Цена'),
  ]
    .filter(Boolean)
    .join(' · ');
}
