// Проекция объявлений потребителей Go под один выбор: правило маршрута
// проверяет точные харнесс, модель и усилие, а расписание — готовые пары
// кандидатов выбранного типа задачи на выбранной машине. Общий каталог и
// вход OpenCode для этого не нужны.
import { nativeCatalog, selectable } from '#lib/go/native.js';
import type { GoAccountsView, GoConsumerScope, GoConsumerView } from '#lib/go/types.js';

const PROJECTED_MACHINE = '00000000-0000-4000-8000-00000000fe01';
const PROJECTED_MODEL = 'opencode-go/projected';
const PROJECTED_EFFORT = 'projected';

export interface GoScheduleCandidate {
  harness: string;
  model: string;
  effort?: string | null;
  levels?: readonly string[] | null;
}

export function isGoRouteTarget(harness: string, model: string): boolean {
  return (
    (harness === 'pi' || harness === 'opencode') &&
    model.trim().startsWith('opencode-go/')
  );
}

function project(
  view: GoAccountsView,
  filter: (consumer: GoConsumerView) => boolean,
): { view: GoAccountsView; scope: GoConsumerScope } {
  const scope: GoConsumerScope = {
    machineId: PROJECTED_MACHINE,
    harness: 'opencode',
    model: PROJECTED_MODEL,
    effort: PROJECTED_EFFORT,
  };
  const accounts = view.accounts.map((account) => ({
    ...account,
    consumers: account.consumers
      .filter((consumer) => consumer.catalog_state === 'ready' && filter(consumer))
      .slice(0, 1)
      .map(() => ({
        machine_id: scope.machineId,
        machine_name: '',
        harness: scope.harness,
        profile_id: '',
        binding_revision: '',
        account_revision: 1,
        catalog_state: 'ready' as const,
        catalog_generation: 1,
        models: [
          {
            model: scope.model,
            efforts: [scope.effort],
            default_effort: scope.effort,
          },
        ],
      })),
  }));
  return { view: { ...view, accounts }, scope };
}

function emptyProjection(): { view: null; scope: GoConsumerScope } {
  return {
    view: null,
    scope: {
      machineId: PROJECTED_MACHINE,
      harness: 'opencode',
      model: PROJECTED_MODEL,
      effort: PROJECTED_EFFORT,
    },
  };
}

/** Правило маршрутизации: точный харнесс, модель и непустое усилие кандидата. */
export function projectGoViewForRule(
  view: GoAccountsView | null,
  candidate: { harness: string; model: string; effort: string },
): { view: GoAccountsView | null; scope: GoConsumerScope } {
  if (!view) return emptyProjection();
  return project(view, (consumer) => {
    if (consumer.harness !== candidate.harness) return false;
    if (!isGoRouteTarget(candidate.harness, candidate.model)) return false;
    const model = consumer.models.find((item) => item.model === candidate.model);
    if (!model) return false;
    return !candidate.effort || model.efforts.includes(candidate.effort);
  });
}

function candidateApplies(candidate: GoScheduleCandidate, level: string): boolean {
  if (!isGoRouteTarget(candidate.harness, candidate.model)) return false;
  if (!level) return true;
  const levels = candidate.levels ?? [];
  return levels.length === 0 || levels.includes(level);
}

/** Несколько усилий одной подтверждённой пары дают один явный выбор.
 * Нативная пара не объявляет потребителя и не даёт разрешения на Авто. */
function nativeScheduleLabels(
  view: GoAccountsView,
  machineId: string,
  candidate: GoScheduleCandidate,
): string[] {
  if (!view.native_start_available) return [];
  const revisions = new Map<string, string | null>();
  for (const row of nativeCatalog(view, machineId, candidate.harness)) {
    if (row.model !== candidate.model || (candidate.effort && candidate.effort !== row.effort)) continue;
    const previous = revisions.get(row.label);
    revisions.set(row.label, selectable(row) && (previous === undefined || previous === row.revision)
      ? row.revision : null);
  }
  return [...revisions].filter(([, revision]) => revision !== null).map(([label]) => label);
}

/**
 * Расписание новой сессии по маршруту: только те аккаунты, чьи объявления на
 * выбранной машине дают модель, харнесс и точное усилие хотя бы одного
 * применимого кандидата выбранного типа задачи.
 */
export function projectGoViewForSchedule(
  view: GoAccountsView | null,
  machineId: string,
  candidates: readonly GoScheduleCandidate[] = [],
  level = '',
): { view: GoAccountsView | null; scope: GoConsumerScope; nativeLabels?: string[] } {
  if (!view || !machineId) return emptyProjection();
  const active = candidates.filter((candidate) => candidateApplies(candidate, level));
  const managed = project(view, (consumer) => {
    if (consumer.machine_id !== machineId) return false;
    if (consumer.harness !== 'pi' && consumer.harness !== 'opencode') return false;
    return active.some((candidate) => {
      if (candidate.harness !== consumer.harness) return false;
      const modelId = candidate.model.trim();
      const declared = consumer.models.find((model) => model.model === modelId);
      if (!declared) return false;
      const effort = candidate.effort?.trim() ?? '';
      return !effort || declared.efforts.includes(effort);
    });
  });
  const candidate = active[0];
  if (!candidate || candidates.length !== 1) return managed;
  return { ...managed, nativeLabels: nativeScheduleLabels(view, machineId, candidate) };
}
