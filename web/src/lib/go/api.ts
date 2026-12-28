import { ApiError, http, type HttpResponse, type RequestOptions } from '#lib/api/http.js';
import type {
  GoAccountPermissionsBody,
  GoAccountPermissionsView,
  GoAccountsView,
  GoNativePairDecision,
  GoLegacyDecision,
  GoConversionConfirmBody,
  GoConversionPreviewBody,
  GoConversionPreviewView,
  GoTurnCostBody,
  GoTurnCostView,
} from './types.js';

const GO_BASE = '/api/v1/go-accounts';

function encodedAccount(account: string): string {
  return encodeURIComponent(account);
}

export function getGoAccounts(opts?: RequestOptions): Promise<HttpResponse<GoAccountsView>> {
  return http('GET', GO_BASE, undefined, opts);
}

export function putGoLegacyDecision(body: GoLegacyDecision, key: string): Promise<HttpResponse<void>> {
  return http('PUT', `${GO_BASE}/legacy-polling`, body, { idempotencyKey: key });
}

export function putGoNativePair(
  body: GoNativePairDecision,
  key: string,
): Promise<HttpResponse<void>> {
  return http('PUT', `${GO_BASE}/native-pair`, body, { idempotencyKey: key });
}

export function putGoPermissions(
  account: string,
  body: GoAccountPermissionsBody,
  key: string,
  opts?: RequestOptions,
): Promise<HttpResponse<GoAccountPermissionsView>> {
  return http(
    'PUT',
    `${GO_BASE}/${encodedAccount(account)}/permissions`,
    body,
    { ...opts, idempotencyKey: key },
  );
}

export function putGoSelectionSettings(
  body: GoTurnCostBody,
  key: string,
  opts?: RequestOptions,
): Promise<HttpResponse<GoTurnCostView>> {
  return http('PUT', '/api/v1/go-selection-settings', body, { ...opts, idempotencyKey: key });
}

/** Предпросмотр только читает и не требует ключа идемпотентности. */
export function previewGoConversion(
  body: GoConversionPreviewBody,
  opts?: RequestOptions,
): Promise<HttpResponse<GoConversionPreviewView>> {
  return http('POST', `${GO_BASE}/conversion/preview`, body, opts);
}

export function confirmGoConversion(
  body: GoConversionConfirmBody,
  key: string,
  opts?: RequestOptions,
): Promise<HttpResponse<GoAccountsView>> {
  return http('POST', `${GO_BASE}/conversion/confirm`, body, {
    ...opts,
    idempotencyKey: key,
  });
}

/** Старый хаб без управления подписками отвечает 404/405. */
export function goAccountsUnavailable(error: unknown): boolean {
  return error instanceof ApiError && (error.status === 404 || error.status === 405);
}
