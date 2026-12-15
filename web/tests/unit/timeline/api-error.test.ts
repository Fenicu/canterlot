import { describe, expect, it } from 'vitest';
import { providerApiError, providerOf } from '#lib/timeline/apiError.js';

const VERIFY =
  "403: API Error: Your account can't receive replies from Claude right now. You can find the next step in the Anthropic Verification Portal: https://portal.anthropic.com/verify?org=01a1dfb1-10bc-7230-8b59-a74abd632567";

describe('timeline/apiError claude', () => {
  it('a 403 with the verification portal is an account error with the provider link', () => {
    expect(providerApiError(VERIFY, 'claude')).toMatchObject({
      provider: 'claude',
      kind: 'account',
      status: 403,
      href: 'https://portal.anthropic.com/verify?org=01a1dfb1-10bc-7230-8b59-a74abd632567',
      text: VERIFY
    });
  });

  it('a 401 asks for the login again', () => {
    expect(providerApiError('401: Please run /login', 'claude')).toMatchObject({
      provider: 'claude',
      kind: 'account',
      status: 401,
      href: null
    });
  });

  it('429 is a rate limit and 529 is overloaded', () => {
    expect(providerApiError('429: usage_limit_reached', 'claude')).toMatchObject({
      kind: 'rate_limit',
      status: 429
    });
    expect(providerApiError('529: API Error: Overloaded', 'claude')).toMatchObject({
      kind: 'overloaded',
      status: 529
    });
  });

  it('other 5xx is the provider side and 4xx is an API error', () => {
    expect(providerApiError('503: unavailable', 'claude')).toMatchObject({ kind: 'server', status: 503 });
    expect(
      providerApiError(
        '400: API Error: 400 Input prompt is too long: 200000 tokens exceeds the maximum of 200000.',
        'claude'
      )
    ).toMatchObject({ kind: 'api_other', status: 400 });
  });

  it('an API error without a status still belongs to the provider', () => {
    const text = 'API Error: Connection refused — a firewall or proxy may be blocking it (ECONNREFUSED)';
    expect(providerApiError(text, 'claude')).toMatchObject({ kind: 'api_other', status: null, text });
  });

  it('the provider is read from the harness when the text does not name it', () => {
    expect(providerApiError('401: Please run /login', null)).toBeNull();
    expect(providerApiError('403: API Error: Your account is blocked', null)).toMatchObject({
      provider: null,
      kind: 'account'
    });
    expect(providerApiError(VERIFY, null)?.provider).toBe('claude');
  });

  it('the adapter text of a missing model and its empty fallback are provider errors too', () => {
    expect(providerApiError('model not found', 'claude')).toMatchObject({
      provider: 'claude',
      kind: 'api_other',
      status: null
    });
    expect(providerApiError('API error', 'claude')).toMatchObject({ kind: 'api_other', status: null });
  });
});

describe('timeline/apiError codex', () => {
  it('an overloaded app server carries its status', () => {
    expect(providerApiError('Сервер перегружен (HTTP 503)', 'codex')).toMatchObject({
      provider: 'codex',
      kind: 'overloaded',
      status: 503
    });
  });

  it('the recorded error names are classified by meaning', () => {
    const cases: [string, string, number | null][] = [
      ['Внутренняя ошибка сервера (HTTP 500)', 'server', 500],
      ['Некорректный запрос (HTTP 400)', 'api_other', 400],
      ['Codex требует входа: выполните codex login на машине', 'account', null],
      ['Исчерпан лимит Codex', 'rate_limit', null],
      ['Codex ограничил частоту запросов', 'rate_limit', null],
      ['Слишком много неудачных попыток', 'api_other', null],
      ['Модель не найдена', 'api_other', null]
    ];
    for (const [text, kind, status] of cases) {
      expect(providerApiError(text, 'codex'), text).toMatchObject({ provider: 'codex', kind, status });
    }
  });

  it('the adapter fallback is not a provider API error', () => {
    expect(providerApiError('Ошибка Codex', 'codex')).toBeNull();
  });
});

describe('timeline/apiError opencode', () => {
  it('provider kinds from the recorded frames are classified', () => {
    const cases: [string, string][] = [
      ['Ошибка OpenCode (provider.auth): invalid api key', 'account'],
      ['Ошибка OpenCode (provider.rate-limit): slow down', 'rate_limit'],
      ['Ошибка OpenCode (provider.quota): Go usage limit reached', 'rate_limit'],
      ['Ошибка OpenCode (provider.internal): секрет провайдера', 'server'],
      [
        'Ошибка OpenCode (provider.invalid-request): Upstream request failed: Model is unavailable.',
        'api_other'
      ]
    ];
    for (const [text, kind] of cases) {
      expect(providerApiError(text, 'opencode'), text).toMatchObject({ provider: 'opencode', kind });
    }
  });

  it('an untyped failure stays a notice: the provider is not proven', () => {
    expect(
      providerApiError(
        'Ошибка OpenCode (unknown): effect/sql/SqlError/LockTimeoutError: database is locked',
        'opencode'
      )
    ).toBeNull();
  });
});

describe('timeline/apiError depleted API balance', () => {
  const CANONICAL =
    'credit_balance_exhausted: You have no credits remaining. Add credits to your OpenAI account at https://platform.openai.com/settings/organization/billing/ or choose another model.';
  const block = (message: string, kind = 'provider.quota') =>
    `Ошибка OpenCode (${kind}): ${message}`;

  it('the canonical provider.quota refusal with the official billing URL proves OpenAI', () => {
    const text = block(CANONICAL);
    expect(providerApiError(text, 'opencode')).toMatchObject({
      provider: 'opencode',
      kind: 'openai_balance',
      status: null,
      href: null,
      text
    });
    expect(
      providerApiError(block(`${CANONICAL} HTTP 429`), 'opencode'),
      'an explicit status does not turn the refusal into a rate limit'
    ).toMatchObject({ provider: 'opencode', kind: 'openai_balance', status: 429 });
    expect(
      providerApiError(text, null),
      'the OpenCode header proves the harness even without a hint'
    ).toMatchObject({ provider: 'opencode', kind: 'openai_balance' });
  });

  it('a standard official billing URL is accepted with its overview path or query', () => {
    for (const url of [
      'https://platform.openai.com/settings/organization/billing',
      'https://platform.openai.com/settings/organization/billing/overview?tab=plan'
    ]) {
      const message = `credit_balance_exhausted: You have no credits remaining. See ${url}.`;
      expect(providerApiError(block(message), 'opencode'), url).toMatchObject({
        kind: 'openai_balance'
      });
    }
  });

  it('without provider evidence the card stays a neutral depleted balance', () => {
    const text = block('credit_balance_exhausted: You have no credits remaining.');
    expect(providerApiError(text, 'opencode')).toMatchObject({
      provider: 'opencode',
      kind: 'balance_depleted',
      status: null,
      href: null,
      text
    });
  });

  it('the structured-only error block marker renders the same neutral card and keeps detail', () => {
    const text =
      'Ошибка OpenCode (provider.quota): credit_balance_exhausted: You have no credits remaining. Upstream request failed';
    expect(providerApiError(text, 'opencode')).toMatchObject({
      provider: 'opencode',
      kind: 'balance_depleted',
      status: null,
      href: null,
      text
    });
    expect(providerApiError(block('credit_balance_exhausted: You have no credits remaining.\nMore advice'), 'opencode')).toMatchObject({
      kind: 'balance_depleted'
    });
    expect(providerApiError(block('\ncredit_balance_exhausted: You have no credits remaining.'), 'opencode')).toMatchObject({
      kind: 'balance_depleted'
    });
  });

  it('a period glued to the next word is not the canonical refusal', () => {
    for (const suffix of ['.evil', '.more']) {
      const message = `credit_balance_exhausted: You have no credits remaining${suffix}`;
      expect(providerApiError(block(message), 'opencode'), message).toMatchObject({
        kind: 'rate_limit'
      });
    }
  });

  it('lookalike hosts, non-standard paths, insecure or other provider links never prove OpenAI', () => {
    for (const url of [
      'https://platform.openai.com.evil.example/settings/organization/billing/',
      'https://evil.example/platform.openai.com/settings/organization/billing/',
      'https://platform.openai.com@evil.example/settings/organization/billing/',
      'http://platform.openai.com/settings/organization/billing/',
      'https://platform.openai.com:8443/settings/organization/billing/',
      'https://chatgpt.com/settings/organization/billing/',
      'https://platform.openai.com/account',
      'https://platform.openai.com/settings/organization/billing.evil/',
      'https://opencode.ai/go?url=https://platform.openai.com/settings/organization/billing/'
    ]) {
      const message = `credit_balance_exhausted: You have no credits remaining. Pay at ${url} and choose a model.`;
      const parsed = providerApiError(block(message), 'opencode');
      expect(parsed, url).toMatchObject({
        provider: 'opencode',
        kind: 'balance_depleted',
        href: null
      });
    }
  });

  it('the canonical phrase must be the whole provider prefix, not a quote or later mention', () => {
    for (const message of [
      'Provider advised: "credit_balance_exhausted: You have no credits remaining."',
      '{"error":{"code":"credit_balance_exhausted","message":"You have no credits remaining."}}',
      'credit_balance_exhausted: You have no credits remaining',
      'credit_balance_exhausted: You have no credits remaining. More text',
      'You have no credits remaining.'
    ]) {
      const parsed = providerApiError(block(message), 'opencode');
      const expected = message.startsWith('credit_balance_exhausted: You have no credits remaining.')
        ? 'balance_depleted'
        : 'rate_limit';
      expect(parsed, message).toMatchObject({ kind: expected });
    }
  });

  it('only provider.quota carries the canonical refusal', () => {
    for (const kind of ['provider.rate-limit', 'provider.go-limit', 'provider.free-limit']) {
      expect(providerApiError(block(CANONICAL, kind), 'opencode'), kind).toMatchObject({
        kind: 'rate_limit'
      });
    }
  });

  it('ordinary text, tool output and untyped notices are not provider refusals', () => {
    for (const text of [
      'credit_balance_exhausted: You have no credits remaining. https://platform.openai.com/settings/organization/billing/',
      `Assistant: ${CANONICAL}`,
      '{"code":"credit_balance_exhausted"}',
      'Ошибка OpenCode (unknown): credit_balance_exhausted: You have no credits remaining.'
    ])
      expect(providerApiError(text, 'opencode'), text).toBeNull();
  });
});

describe('timeline/apiError region', () => {
  it('a region refusal is its own kind for any provider', () => {
    for (const text of [
      'Ошибка OpenCode (provider.auth): RegionError: This model is not available in your country',
      '403: API Error: User location is not supported for the API use',
      'unsupported_country'
    ]) {
      expect(providerApiError(text, null), text).toMatchObject({ kind: 'region' });
    }
  });

  it('an ordinary auth refusal stays an account problem', () => {
    expect(
      providerApiError('Ошибка OpenCode (provider.auth): invalid api key', 'opencode')
    ).toMatchObject({ kind: 'account' });
  });
});

describe('timeline/apiError account refusals', () => {
  const disabled =
    'unknown: API Error: 400 This organization has been disabled. An organization admin can appeal at https://console.anthropic.com/appeal';
  const billing =
    "oauth_org_not_allowed: Claude Code can't use your Claude subscription, usually because a payment is past due · Pay or renew at https://claude.ai/settings/billing (if you just paid, try again shortly), or use an Anthropic API key instead";

  it('a disabled organization is not a sign-in problem', () => {
    for (const text of [disabled, disabled.replace('unknown: ', '')]) {
      expect(providerApiError(text, 'claude'), text).toMatchObject({
        provider: 'claude',
        kind: 'account_disabled',
        href: 'https://console.anthropic.com/appeal'
      });
    }
  });

  it('a billing refusal is its own kind', () => {
    for (const text of [billing, `unknown: ${billing}`]) {
      expect(providerApiError(text, 'claude'), text).toMatchObject({
        provider: 'claude',
        kind: 'billing',
        href: 'https://claude.ai/settings/billing'
      });
    }
    for (const text of [
      'unknown: API Error: 400 Your credit balance is too low',
      '400: API Error: Your payment is past due'
    ])
      expect(providerApiError(text, 'claude'), text).toMatchObject({ kind: 'billing' });
  });

  it('an ordinary auth refusal stays an account problem', () => {
    expect(providerApiError('401: Please run /login', 'claude')).toMatchObject({
      kind: 'account'
    });
  });
});

describe('timeline/apiError non provider errors', () => {
  it('tool failures, adapter errors and owner stops are left alone', () => {
    for (const text of [
      'Запуск остановлен: делегированной сессии доступны чужие серверы MCP (x), а разрешены только canterlot.',
      'Ход не дождался ответа CLI',
      'invalid tool input',
      'boom',
      ''
    ])
      expect(providerApiError(text, 'claude'), text).toBeNull();
  });
});

describe('timeline/apiError links', () => {
  const account = (url: string) => `403: API Error: blocked. Details: ${url}`;

  it('only provider domains become the action link', () => {
    for (const url of [
      'https://portal.anthropic.com/verify?org=1',
      'https://claude.ai/settings',
      'https://claude.com/settings',
      'https://platform.openai.com/account',
      'https://chatgpt.com/help'
    ])
      expect(providerApiError(account(url), 'claude')?.href, url).toBe(url.replace(/\.$/, ''));
  });

  it('a lookalike or non-provider domain is never a link', () => {
    for (const url of [
      'https://anthropic.com.evil.example/verify',
      'https://evil.example/anthropic.com',
      'http://portal.anthropic.com/verify',
      'https://example.com/verify'
    ])
      expect(providerApiError(account(url), 'claude')?.href, url).toBeNull();
  });

  it('the first allowlisted url wins and trailing punctuation is dropped', () => {
    const text =
      '403: API Error: blocked at https://example.com/x, then https://portal.anthropic.com/verify?org=1).';
    expect(providerApiError(text, 'claude')?.href).toBe('https://portal.anthropic.com/verify?org=1');
  });
});

const CREDIT_MESSAGE =
  'This request requires more credits, or fewer max_tokens. You requested up to 64000 tokens, but can only afford 32000. To increase your limits, visit https://openrouter.ai/settings/credits.';

function creditEnvelope(
  patch: {
    message?: string;
    type?: string;
    errorType?: string;
    metadata?: Record<string, unknown>;
  } = {}
): Record<string, unknown> {
  return {
    error: {
      message: patch.message ?? CREDIT_MESSAGE,
      type: patch.type ?? 'billing_error',
      error_type: patch.errorType ?? 'payment_required',
      code: 402
    },
    metadata: patch.metadata ?? { limit_source: 'openrouter_credits' }
  };
}

function piError(payload: Record<string, unknown>): string {
  return `Ошибка Pi: 402 ${JSON.stringify(payload)}`;
}

describe('timeline/apiError openrouter credits', () => {
  it('a complete Pi refusal proves OpenRouter and keeps the authoritative limits', () => {
    const text = piError(creditEnvelope());
    expect(providerApiError(text, null)).toMatchObject({
      provider: null,
      kind: 'openrouter_credits',
      status: 402,
      href: null,
      limits: { requested: 64000, covered: 32000 },
      text
    });
  });

  it('a historical refusal truncated inside previous_errors is recovered narrowly', () => {
    const payload = creditEnvelope({
      metadata: {
        limit_source: 'openrouter_credits',
        previous_errors: Array.from({ length: 80 }, (_, index) => ({
          message: `This request requires more credits, or fewer max_tokens. You requested up to ${100000 + index} tokens, but can only afford ${1000 + index}.`
        }))
      }
    });
    const text = piError(payload).slice(0, 4096);
    expect(text).toHaveLength(4096);
    expect(() => JSON.parse(text.slice('Ошибка Pi: 402 '.length))).toThrow();
    expect(providerApiError(text, null)).toMatchObject({
      kind: 'openrouter_credits',
      limits: { requested: 64000, covered: 32000 }
    });
  });

  it('a complete previous_errors array does not make a broken envelope recoverable', () => {
    const full = piError(
      creditEnvelope({
        metadata: {
          limit_source: 'openrouter_credits',
          previous_errors: [{ message: 'older refusal' }]
        }
      })
    );
    const broken = `${full.slice(0, -1)},"tail":`;
    expect(providerApiError(broken, null)?.kind).not.toBe('openrouter_credits');
  });

  it('nested previous errors never supply the limits or the source', () => {
    const nested = piError({
      error: {
        message: CREDIT_MESSAGE,
        type: 'billing_error',
        error_type: 'payment_required',
        code: 402
      },
      metadata: {
        limit_source: 'openrouter_credits',
        previous_errors: [
          creditEnvelope({
            message:
              'This request requires more credits, or fewer max_tokens. You requested up to 128000 tokens, but can only afford 8000.',
            metadata: { limit_source: 'account_credits' }
          })
        ]
      }
    });
    expect(providerApiError(nested, null)).toMatchObject({
      kind: 'openrouter_credits',
      limits: { requested: 64000, covered: 32000 }
    });

    const onlyNested = piError({
      error: {
        message: CREDIT_MESSAGE,
        type: 'billing_error',
        error_type: 'payment_required',
        code: 402,
        metadata: {
          previous_errors: [{ metadata: { limit_source: 'openrouter_credits' } }]
        }
      }
    });
    expect(providerApiError(onlyNested, null)).toMatchObject({ kind: 'billing' });
  });

  it('reads an affordable count of zero as a fact, not as missing', () => {
    const message =
      'This request requires more credits, or fewer max_tokens. You requested up to 64000 tokens, but can only afford 0.';
    expect(providerApiError(piError(creditEnvelope({ message })), null)).toMatchObject({
      kind: 'openrouter_credits',
      limits: { requested: 64000, covered: 0 }
    });
  });

  it('does not promote an incomplete or malformed count', () => {
    for (const message of [
      'This request requires more credits, or fewer max_tokens. You requested up to 64000.5 tokens, but can only afford 32000.5.',
      'This request requires more credits, or fewer max_tokens. You requested up to 64000abc tokens, but can only afford 32000abc.',
      'This request requires more credits, or fewer max_tokens. You requested up to 6400'
    ])
      expect(providerApiError(piError(creditEnvelope({ message })), null), message).toMatchObject({
        kind: 'openrouter_credits',
        limits: { requested: null, covered: null }
      });
  });

  it('does not promote an incomplete limit_source string', () => {
    const full = piError(creditEnvelope());
    const cut = full.indexOf('openrouter_credits') + 'openrouter_cred'.length;
    const text = full.slice(0, cut);
    expect(() => JSON.parse(text.slice('Ошибка Pi: 402 '.length))).toThrow();
    expect(providerApiError(text, null)?.kind).not.toBe('openrouter_credits');
  });

  it('a quoted previous_errors key inside a message is not a structural array', () => {
    const full = piError({
      error: {
        type: 'billing_error',
        error_type: 'payment_required',
        message: `${CREDIT_MESSAGE} fake "previous_errors": [`
      }
    });
    const cut = full.indexOf('previous_errors') + 'previous_errors'.length;
    const text = full.slice(0, cut);
    expect(providerApiError(text, null)?.kind).not.toBe('openrouter_credits');
  });

  it('the action link is never the one from the error payload', () => {
    const message = CREDIT_MESSAGE.replace(
      'https://openrouter.ai/settings/credits',
      'https://openrouter.ai.evil.example/settings/credits'
    );
    expect(providerApiError(piError(creditEnvelope({ message })), null)?.href).toBeNull();
  });

  it('a bare 402 or another provider is not an OpenRouter refusal', () => {
    for (const text of [
      'Ошибка Pi: 402 Payment required',
      'Ошибка Pi: 402 {"error":{"message":"Payment required"}}'
    ])
      expect(providerApiError(text, null), text).toBeNull();
    expect(providerApiError('402: API Error: Payment required', 'claude')?.kind).not.toBe(
      'openrouter_credits'
    );
    expect(
      providerApiError(
        'Ошибка OpenCode (provider.budget-limit): 402 "limit_source":"openrouter_credits"',
        'opencode'
      )?.kind
    ).not.toBe('openrouter_credits');
    expect(
      providerApiError(
        piError(creditEnvelope({ metadata: { limit_source: 'account_credits' } })),
        null
      )
    ).toMatchObject({ kind: 'billing' });
  });
});

describe('timeline/apiError providerOf', () => {
  it('harness ids and providers of the worker map to the three providers', () => {
    expect(providerOf({ id: 'claude_code', provider: 'claude' })).toBe('claude');
    expect(providerOf({ id: 'claude', provider: 'anthropic' })).toBe('claude');
    expect(providerOf({ id: 'codex', provider: 'openai' })).toBe('codex');
    expect(providerOf({ id: 'synthetic-codex', provider: 'codex' })).toBe('codex');
    expect(providerOf({ id: 'synthetic-opencode', provider: 'opencode' })).toBe('opencode');
    expect(providerOf({ id: 'opencode', provider: '' })).toBe('opencode');
    expect(providerOf(null)).toBeNull();
  });
});
