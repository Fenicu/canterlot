import { http, type HttpResponse, type RequestOptions } from '#lib/api/http.js';
import type { GoAccountsView } from './types.js';

// Главному экрану нужен только снимок, без команд изменения настроек Go.
export const GO_BASE = '/api/v1/go-accounts';

export function getGoAccounts(opts?: RequestOptions): Promise<HttpResponse<GoAccountsView>> {
  return http('GET', GO_BASE, undefined, opts);
}
