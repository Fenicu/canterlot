import { ApiError, NetworkError } from '#lib/api/http.js';
import type {
  GoAccountView,
  GoAccountsView,
  GoConversionConfirmBody,
  GoConversionPreviewBody,
  GoConversionPreviewView,
  GoConversionExpectedView,
} from './types.js';

export const GO_PREVIEW_STALE_NOTICE =
  'Данные изменились после предпросмотра. Постройте предпросмотр заново, прежде чем подтверждать.';
export const GO_CONFIRM_STALE_NOTICE =
  'Подтверждение устарело: данные изменились. Постройте предпросмотр заново и подтвердите ещё раз.';

/** Уже именованная пара не переводится; прежние области требуют перевода, иначе новая регистрация. */
export function goConversionKind(account: GoAccountView): 'fresh' | 'conversion' | null {
  if (account.lifecycle.mode === 'named') return null;
  return account.legacy_scopes.length > 0 ? 'conversion' : 'fresh';
}

export function goConversionPreviewBody(
  account: GoAccountView,
  pollingMachineId: string,
): GoConversionPreviewBody {
  const kind = goConversionKind(account);
  if (!kind) throw new Error('account_already_named');
  if (kind === 'conversion') {
    return {
      kind: 'conversion',
      account: account.account,
      polling_machine_id: pollingMachineId,
      legacy_scopes: account.legacy_scopes.map((scope) => ({
        machine_id: scope.machine_id,
        harness: scope.harness,
      })),
    };
  }
  return {
    kind: 'fresh',
    account: account.account,
    polling_machine_id: pollingMachineId,
  };
}

function cloneExpected(expected: GoConversionExpectedView): GoConversionExpectedView {
  return JSON.parse(JSON.stringify(expected)) as GoConversionExpectedView;
}

/** Тело подтверждения берёт ровно ответ предпросмотра, а не пересобранные догадки. */
export function goConversionConfirmBody(preview: GoConversionPreviewView): GoConversionConfirmBody {
  return {
    preview_id: preview.preview_id,
    confirmation_id: preview.confirmation_id,
    kind: preview.kind,
    account: preview.account,
    expected: cloneExpected(preview.expected),
  };
}

export function goConversionCanConfirm(preview: GoConversionPreviewView): boolean {
  return preview.status === 'ready' && preview.blockers.length === 0;
}

export function goViewSignature(view: GoAccountsView): string {
  return JSON.stringify(view);
}

export function goErrorText(error: unknown, fallback: string): string {
  if (error instanceof NetworkError) {
    return 'Связь прервалась. Повторите действие в ближайшее время — запрос уйдёт с тем же ключом.';
  }
  if (error instanceof ApiError) {
    switch (error.code) {
      case 'go_accounts_conflict':
        return 'Настройки подписок Go уже изменились. Данные обновлены — повторите действие.';
      case 'capability_missing':
        return 'Управление подписками Go пока недоступно на этом хабе.';
      case 'go_accounts_invalid':
        return 'Проверьте данные подписки Go и повторите.';
      case 'too_many_requests':
        return 'Слишком много запросов, повторите позже.';
      case 'not_found':
      case 'method_not_allowed':
        return 'Хаб не поддерживает управление подписками Go.';
      default:
        return fallback;
    }
  }
  return fallback;
}
