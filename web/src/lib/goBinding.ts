// Общие подписи и правила именованного OpenCode Go для формы новой сессии,
// списка и чата: назначенный аккаунт и подтверждение воркера не смешиваются.
import { modelLabel } from '#lib/format/labels.js';
import type {
  GoAccountsView,
  GoConsumerScope,
  GoDeclaredModel,
  GoModelEffortView
} from '#lib/go/types.js';

export interface GoBinding {
  account: string | null;
  confirmed: boolean;
}

export interface GoModelLike {
  id: string;
  title: string;
  efforts: string[];
}

export const GO_ISOLATION_NOTE =
  'Именованный профиль Go изолирован. Проектный конфиг OpenCode отключён, а MCP подключаются только по доверенной настройке владельца или профиля — проект не может добавить сервер или изменить его параметры.';

export const GO_PINNED_NOTE =
  'Чат закреплён за выбранной подпиской и профилем OpenCode Go: модель и усилие можно менять только среди объявленных моделей того же профиля. Другая подписка или провайдер — в новом чате.';

export const GO_BRANCH_REFUSAL =
  'В чате с закреплённой подпиской OpenCode Go нельзя создать ветку';

export const GO_SIDE_REFUSAL =
  'В чате с закреплённой подпиской OpenCode Go нельзя открыть боковой чат';

export const GO_ATTACHMENT_REFUSAL =
  'В чате с закреплённой подпиской OpenCode Go вложения не поддерживаются: файлы останутся в поле, отправьте текст или создайте новый чат';

/** Факты пришли от хаба: отсутствие поля — старый хаб, а не отказ запуска. */
export function goBindingOf(source: unknown): GoBinding {
  if (!source || typeof source !== 'object') return { account: null, confirmed: false };
  const record = source as { go_account?: unknown; go_confirmed?: unknown };
  const account =
    typeof record.go_account === 'string' && record.go_account.trim().length > 0
      ? record.go_account
      : null;
  if (!account) return { account: null, confirmed: false };
  return { account, confirmed: record.go_confirmed === true };
}

export function goNamedBinding(binding: GoBinding): boolean {
  return binding.account !== null;
}

export function goBindingShort(binding: GoBinding): string {
  if (!binding.account) return '';
  return binding.confirmed
    ? `Go ${binding.account} · подтверждено`
    : `Go ${binding.account} · ждёт подтверждения`;
}

export function goBindingLong(binding: GoBinding): string {
  if (!binding.account) return '';
  return binding.confirmed
    ? `OpenCode Go: ${binding.account} · воркер подтвердил запуск`
    : `OpenCode Go: ${binding.account} · назначена, ждёт подтверждения воркера`;
}

export function isGoCandidate(harness: string, model: string): boolean {
  return (harness === 'pi' || harness === 'opencode') && model.startsWith('opencode-go/');
}

export function goScopeFor(
  machineId: string,
  harness: string,
  model: string,
  effort: string
): GoConsumerScope | null {
  if (!machineId || !isGoCandidate(harness, model)) return null;
  return { machineId, harness, model, effort };
}

/** Объявленные именованные модели добавляются к каталогу и не теряют его усилия. */
export function mergeGoModels<T extends GoModelLike>(
  base: readonly T[],
  declared: readonly Pick<GoDeclaredModel, 'model' | 'efforts'>[]
): T[] {
  if (declared.length === 0) return [...base];
  const rows = base.map((item) => ({ ...item, efforts: [...item.efforts] }));
  for (const entry of declared) {
    const existing = rows.find((item) => item.id === entry.model);
    if (existing) {
      existing.efforts = [...new Set([...existing.efforts, ...entry.efforts])];
    } else {
      rows.push({
        id: entry.model,
        title: modelLabel(entry.model),
        efforts: [...entry.efforts]
      } as T);
    }
  }
  return rows;
}

/** Модели закреплённого именованного аккаунта для конкретной машины и харнесса. */
export function goNamedModels(
  view: GoAccountsView | null | undefined,
  machineId: string,
  harness: string,
  account: string | null | undefined
): GoModelEffortView[] | null {
  if (!view || !account) return null;
  const found = view.accounts.find(
    (item) => item.account === account && item.lifecycle.mode === 'named'
  );
  if (!found) return [];
  const consumer = found.consumers.find(
    (item) =>
      item.machine_id === machineId &&
      item.harness === harness &&
      item.catalog_state === 'ready'
  );
  return consumer?.models ?? [];
}
