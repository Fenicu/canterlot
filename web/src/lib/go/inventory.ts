import { goBlockerText } from './text.js';
import type {
  GoAccountOffer,
  GoAccountView,
  GoAccountsView,
  GoConsumerScope,
  GoConsumerView,
  GoDeclaredModel,
  GoMachineOption,
} from './types.js';

export type GoActor = 'owner' | 'delegate';

function matchingConsumer(
  account: GoAccountView,
  scope: GoConsumerScope,
): GoConsumerView | null {
  if (account.lifecycle.mode !== 'named') return null;
  if (scope.harness !== 'pi' && scope.harness !== 'opencode') return null;
  if (!scope.model.startsWith('opencode-go/')) return null;
  const consumer = account.consumers.find(
    (item) =>
      item.machine_id === scope.machineId &&
      item.harness === scope.harness &&
      item.catalog_state === 'ready' &&
      item.models.some(
        (model) => model.model === scope.model && model.efforts.includes(scope.effort),
      ),
  );
  return consumer ?? null;
}

function offerOf(account: GoAccountView, consumer: GoConsumerView, actor: GoActor): GoAccountOffer {
  const autoEnabled = account.permissions.auto_enabled;
  const delegatesAllowed = account.permissions.delegates_allowed;
  return {
    account: account.account,
    status: account.status,
    evidence: account.evidence,
    lifecycle: account.lifecycle.mode,
    // Явный выбор владельцем доступен и при выключенных правах делегатов;
    // сервер отдельно проверяет допуск и выдаёт точную причину отказа.
    explicit: true,
    auto: autoEnabled && (actor === 'owner' || delegatesAllowed),
    autoEnabled,
    delegatesAllowed,
    selectedConsumer: consumer,
    models: consumer.models,
    blockers: account.blockers,
    reasons: account.blockers.map((blocker) => goBlockerText(blocker.code)),
  };
}

/** Подписки, объявленные для конкретной машины, харнесса, точной модели и усилия. */
export function goOffersFor(
  view: GoAccountsView,
  scope: GoConsumerScope,
  actor: GoActor = 'owner',
): GoAccountOffer[] {
  const out: GoAccountOffer[] = [];
  for (const account of view.accounts) {
    const consumer = matchingConsumer(account, scope);
    if (consumer) out.push(offerOf(account, consumer, actor));
  }
  return out;
}

export function goOfferFor(
  view: GoAccountsView,
  scope: GoConsumerScope,
  accountName: string,
  actor: GoActor = 'owner',
): GoAccountOffer | null {
  const account = view.accounts.find((item) => item.account === accountName);
  if (!account) return null;
  const consumer = matchingConsumer(account, scope);
  return consumer ? offerOf(account, consumer, actor) : null;
}

/**
 * Модели и точные усилия из объявлений потребителей — без опроса общего
 * каталога машины и без фиктивного OpenCode ради Pi-only пары.
 */
export function goDeclaredModels(
  view: GoAccountsView,
  machineId: string,
  harness: string,
): GoDeclaredModel[] {
  const byModel = new Map<string, GoDeclaredModel>();
  for (const account of view.accounts) {
    if (account.lifecycle.mode !== 'named') continue;
    for (const consumer of account.consumers) {
      if (
        consumer.machine_id !== machineId ||
        consumer.harness !== harness ||
        consumer.catalog_state !== 'ready'
      ) {
        continue;
      }
      for (const model of consumer.models) {
        let entry = byModel.get(model.model);
        if (!entry) {
          entry = {
            model: model.model,
            efforts: [],
            defaultEffort: model.default_effort,
            accounts: [],
          };
          byModel.set(model.model, entry);
        }
        for (const effort of model.efforts) {
          if (!entry.efforts.includes(effort)) entry.efforts.push(effort);
        }
        if (!entry.accounts.includes(account.account)) entry.accounts.push(account.account);
      }
    }
  }
  return [...byModel.values()].sort((a, b) => a.model.localeCompare(b.model));
}

export function goDeclaredEfforts(
  view: GoAccountsView,
  machineId: string,
  harness: string,
  model: string,
): string[] {
  return goDeclaredModels(view, machineId, harness).find((item) => item.model === model)?.efforts ?? [];
}

/** Публичные имена машин для опроса: из объявлений источников, старых областей и потребителей. */
export function goMachineOptions(
  account: GoAccountView,
  machines: readonly GoMachineOption[] = [],
): GoMachineOption[] {
  const overrides = new Map(machines.map((machine) => [machine.id, machine.name]));
  const seen = new Set<string>();
  const out: GoMachineOption[] = [];
  const add = (id: string, declaredName: string | null | undefined): void => {
    if (!id || seen.has(id)) return;
    seen.add(id);
    const name = overrides.get(id) ?? declaredName ?? '';
    out.push({ id, name: name || 'Машина вне каталога' });
  };
  for (const source of account.sources) add(source.machine_id, source.machine_name);
  for (const scope of account.legacy_scopes) add(scope.machine_id, scope.machine_name);
  for (const consumer of account.consumers) add(consumer.machine_id, consumer.machine_name);
  return out;
}
