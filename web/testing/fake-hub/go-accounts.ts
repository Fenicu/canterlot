import type { components } from '../../src/lib/api/generated/openapi.js';

type View = components['schemas']['GoAccountsView'];
type Account = components['schemas']['GoAccountView'];
type Preview = components['schemas']['GoConversionPreviewView'];
type PreviewBody = components['schemas']['GoConversionPreviewBody'];
type ConfirmBody = components['schemas']['GoConversionConfirmBody'];
type PermissionsBody = components['schemas']['GoAccountPermissionsBody'];
type PermissionsView = components['schemas']['GoAccountPermissionsView'];
type TurnCostBody = components['schemas']['GoTurnCostBody'];
type TurnCostView = components['schemas']['GoTurnCostView'];
type Blocker = components['schemas']['GoAccountBlockerView'];
type Failure = 'network' | 'conflict' | 'invalid';
type FailureKind = 'permissions' | 'turnCost' | 'preview' | 'confirm';

export class FakeGoAccountsError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly details?: Record<string, unknown>,
  ) {
    super(message);
    this.name = 'FakeGoAccountsError';
  }
}

export const FAKE_GO_MACHINES = {
  workstation: '00000000-0000-4000-8000-000000000101',
  machineB: '00000000-0000-4000-8000-000000000102',
} as const;

const SCENARIO_CHAT = '00000000-0000-4000-8000-000000000501';
const SCENARIO_SCHEDULE = '00000000-0000-4000-8000-000000000701';
const MODEL = 'opencode-go/deepseek-v4.1-flash';

function iso(offsetMs: number): string {
  return new Date(Date.now() + offsetMs).toISOString();
}

function model() {
  return {
    model: MODEL,
    efforts: ['medium', 'high'],
    default_effort: 'medium',
  };
}

function consumer(machineId: string, machineName: string, harness: string, patch: Record<string, unknown> = {}) {
  return {
    machine_id: machineId,
    machine_name: machineName,
    harness,
    profile_id: '00000000-0000-4000-8000-000000000201',
    binding_revision: '00000000-0000-4000-8000-000000000301',
    account_revision: 1,
    catalog_state: 'ready',
    catalog_generation: 2,
    models: [model()],
    ...patch,
  };
}

function poll(extra: Record<string, unknown> = {}) {
  return {
    started_at: iso(-180_000),
    fetched_at: iso(-120_000),
    received_at: iso(-90_000),
    age_seconds: 180,
    last_failure_at: null,
    last_failure: null,
    retry_after_seconds: null,
    in_flight: false,
    last_good_retained: false,
    ...extra,
  };
}

function fixtureAccount(account: string, patch: Partial<Account> = {}): Account {
  return {
    account,
    status: 'ready',
    evidence: 'published',
    blockers: [],
    permissions: { auto_enabled: false, delegates_allowed: false, revision: 1 },
    lifecycle: {
      mode: 'named',
      origin: 'fresh',
      polling_machine_id: FAKE_GO_MACHINES.workstation,
      polling_machine_name: 'workstation',
      converted_at: iso(-3_600_000),
      updated_at: iso(-3_600_000),
    },
    sources: [
      {
        machine_id: FAKE_GO_MACHINES.workstation,
        machine_name: 'workstation',
        profile_id: '00000000-0000-4000-8000-000000000201',
        binding_revision: '00000000-0000-4000-8000-000000000301',
        source_state: 'ready',
        account_revision: 1,
      },
    ],
    consumers: [
      consumer(FAKE_GO_MACHINES.workstation, 'workstation', 'opencode'),
      consumer(FAKE_GO_MACHINES.workstation, 'workstation', 'pi'),
    ],
    legacy_scopes: [],
    windows: null,
    poll: poll(),
    ...patch,
  };
}

function initialView(): View {
  return {
    turn_cost: { turn_cost: 5, revision: 4 },
    notice: 'Обзор показывает проверенные объявления и режим пары; ключи и пути профилей не раскрываются.',
    accounts: [
      fixtureAccount('owner', {
        status: 'conflicted',
        evidence: 'trial',
        permissions: { auto_enabled: false, delegates_allowed: false, revision: 2 },
        lifecycle: {
          mode: 'legacy',
          origin: 'legacy',
          polling_machine_id: FAKE_GO_MACHINES.workstation,
          polling_machine_name: 'workstation',
          converted_at: null,
          updated_at: iso(-3_600_000),
        },
        consumers: [],
        legacy_scopes: [
          { machine_id: FAKE_GO_MACHINES.workstation, machine_name: 'workstation', harness: 'opencode' },
          { machine_id: FAKE_GO_MACHINES.workstation, machine_name: 'workstation', harness: 'pi' },
        ],
        blockers: [{ code: 'pair_not_named', message: 'pair is not named yet' }],
        poll: poll({
          last_failure_at: iso(-60_000),
          last_failure: 'unauthorized',
          retry_after_seconds: 600,
          last_good_retained: true,
        }),
      }),
      fixtureAccount('go-primary', {
        permissions: { auto_enabled: false, delegates_allowed: false, revision: 3 },
      }),
      fixtureAccount('go-pi', {
        permissions: { auto_enabled: true, delegates_allowed: true, revision: 1 },
        consumers: [consumer(FAKE_GO_MACHINES.workstation, 'workstation', 'pi')],
      }),
      fixtureAccount('go-new', {
        evidence: 'none',
        lifecycle: {
          mode: 'legacy',
          origin: null,
          polling_machine_id: FAKE_GO_MACHINES.workstation,
          polling_machine_name: 'workstation',
          converted_at: null,
          updated_at: null,
        },
        legacy_scopes: [],
        consumers: [consumer(FAKE_GO_MACHINES.workstation, 'workstation', 'opencode')],
        poll: {
          started_at: null,
          fetched_at: null,
          received_at: null,
          age_seconds: null,
          last_failure_at: null,
          last_failure: null,
          retry_after_seconds: null,
          in_flight: false,
          last_good_retained: false,
        },
      }),
    ],
  };
}

function clone<T>(value: T): T {
  return structuredClone(value);
}

function exactKeys(value: unknown, keys: readonly string[]): boolean {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false;
  const actual = Object.keys(value);
  return actual.length === keys.length && keys.every((key) => actual.includes(key));
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

export class FakeGoAccounts {
  viewState: View = initialView();
  readonly calls: {
    kind: 'get' | 'permissions' | 'turnCost' | 'preview' | 'confirm';
    account?: string;
    body?: unknown;
    key?: string;
  }[] = [];
  readonly failNext: Partial<Record<FailureKind, Failure>> = {};
  previewBlockersNext: Blocker[] | null = null;
  private previewCounter = 0;
  private lastPreview: { body: PreviewBody; preview: Preview } | null = null;

  view(): View {
    this.calls.push({ kind: 'get' });
    return clone(this.viewState);
  }

  private machineName(id: string): string {
    if (id === FAKE_GO_MACHINES.workstation) return 'workstation';
    if (id === FAKE_GO_MACHINES.machineB) return 'machine-b';
    return 'Машина вне каталога';
  }

  private consumeFailure(kind: FailureKind, bump?: () => void): void {
    const failure = this.failNext[kind];
    if (!failure) return;
    delete this.failNext[kind];
    if (failure === 'network') throw new FakeGoAccountsError(0, 'network', 'network');
    if (failure === 'invalid') throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    bump?.();
    throw new FakeGoAccountsError(409, 'go_accounts_conflict', 'conflict', {
      detail: 'revision_conflict',
    });
  }

  putPermissions(accountName: string, body: unknown, key: string): PermissionsView {
    this.calls.push({ kind: 'permissions', account: accountName, body: clone(body), key });
    if (!exactKeys(body, ['auto_enabled', 'delegates_allowed', 'base_revision'])) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    const parsed = body as PermissionsBody;
    if (
      typeof parsed.auto_enabled !== 'boolean' ||
      typeof parsed.delegates_allowed !== 'boolean' ||
      !Number.isInteger(parsed.base_revision)
    ) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    const account = this.viewState.accounts.find((item) => item.account === accountName);
    if (!account) throw new FakeGoAccountsError(404, 'not_found', 'not_found');
    this.consumeFailure('permissions', () => {
      account.permissions = { ...account.permissions, revision: account.permissions.revision + 1 };
    });
    if (parsed.base_revision !== account.permissions.revision) {
      throw new FakeGoAccountsError(409, 'go_accounts_conflict', 'conflict', {
        detail: 'revision_conflict',
      });
    }
    const saved: PermissionsView = {
      auto_enabled: parsed.auto_enabled,
      delegates_allowed: parsed.delegates_allowed,
      revision: parsed.base_revision + 1,
    };
    account.permissions = saved;
    return clone(saved);
  }

  putTurnCost(body: unknown, key: string): TurnCostView {
    this.calls.push({ kind: 'turnCost', body: clone(body), key });
    if (!exactKeys(body, ['turn_cost', 'base_revision'])) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    const parsed = body as TurnCostBody;
    if (
      !Number.isInteger(parsed.turn_cost) ||
      parsed.turn_cost < 0 ||
      parsed.turn_cost > 100 ||
      !Number.isInteger(parsed.base_revision)
    ) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    this.consumeFailure('turnCost', () => {
      this.viewState.turn_cost = {
        ...this.viewState.turn_cost,
        revision: this.viewState.turn_cost.revision + 1,
      };
    });
    if (parsed.base_revision !== this.viewState.turn_cost.revision) {
      throw new FakeGoAccountsError(409, 'go_accounts_conflict', 'conflict', {
        detail: 'revision_conflict',
      });
    }
    const saved: TurnCostView = {
      turn_cost: parsed.turn_cost,
      revision: parsed.base_revision + 1,
    };
    this.viewState.turn_cost = saved;
    return clone(saved);
  }

  previewConversion(body: unknown): Preview {
    this.calls.push({ kind: 'preview', body: clone(body) });
    if (!isRecord(body) || (body.kind !== 'fresh' && body.kind !== 'conversion')) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    const parsed = body as PreviewBody;
    if (typeof parsed.account !== 'string' || typeof parsed.polling_machine_id !== 'string') {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    this.consumeFailure('preview');
    const account = this.viewState.accounts.find((item) => item.account === parsed.account);
    if (!account) throw new FakeGoAccountsError(404, 'not_found', 'not_found');
    const blockers: Blocker[] = this.previewBlockersNext
      ? clone(this.previewBlockersNext)
      : [];
    this.previewBlockersNext = null;
    if (account.lifecycle.mode === 'named') {
      blockers.push({ code: 'already_named', message: 'already named' });
    }
    const legacyScopes =
      parsed.kind === 'conversion'
        ? (parsed.legacy_scopes ?? account.legacy_scopes).map((scope) => ({
            machine_id: scope.machine_id,
            harness: scope.harness,
            machine_name: this.machineName(scope.machine_id),
          }))
        : [];
    this.previewCounter += 1;
    const confirmationId = `00000000-0000-4000-8000-${(0x400 + this.previewCounter)
      .toString(16)
      .padStart(12, '0')}`;
    const preview: Preview = {
      preview_id: `preview-${this.previewCounter}`,
      confirmation_id: confirmationId,
      kind: parsed.kind,
      account: parsed.account,
      status: blockers.length > 0 ? 'conflicted' : 'ready',
      blockers,
      polling_machine_id: parsed.polling_machine_id,
      polling_machine_name: this.machineName(parsed.polling_machine_id),
      legacy_scopes: legacyScopes,
      required_legacy_scopes: legacyScopes,
      expected: {
        polling_machine_id: parsed.polling_machine_id,
        legacy_scopes: legacyScopes,
        lifecycle_updated_at: account.lifecycle.updated_at,
        source_profile_id: account.sources[0]?.profile_id ?? null,
        source_binding_revision: account.sources[0]?.binding_revision ?? null,
        source_account_revision: account.sources[0]?.account_revision ?? null,
        snapshot_attempt: 7,
        snapshot_hub_started_at: account.poll.started_at,
        launches: account.consumers.map((item) => ({
          harness: item.harness,
          generation: item.catalog_generation,
        })),
        permission_revision: account.permissions.revision,
        turn_cost_revision: this.viewState.turn_cost.revision,
      },
      affected:
        parsed.kind === 'conversion'
          ? {
              chats: [
                {
                  conversation_id: SCENARIO_CHAT,
                  title: 'Синтетический чат Go',
                  machine_id: FAKE_GO_MACHINES.workstation,
                  machine_name: 'workstation',
                  harness: 'opencode',
                  model: MODEL,
                },
              ],
              rules: [
                {
                  machine_id: FAKE_GO_MACHINES.workstation,
                  harness: 'opencode',
                  group_kind: 'native',
                  provider_group: 'opencode-go',
                  target_kind: 'pair',
                  target_subscription: 'opencode',
                  target_account: parsed.account,
                  revision: 2,
                },
              ],
              schedules: [
                {
                  schedule_id: SCENARIO_SCHEDULE,
                  name: 'Синтетическое расписание',
                  enabled: true,
                  revision: 3,
                },
              ],
            }
          : { chats: [], rules: [], schedules: [] },
      notice: 'Предпросмотр ничего не меняет и показывает точные условия подтверждения.',
    };
    this.lastPreview = { body: clone(parsed), preview: clone(preview) };
    return preview;
  }

  confirmConversion(body: unknown, key: string): View {
    this.calls.push({ kind: 'confirm', body: clone(body), key });
    if (!exactKeys(body, ['preview_id', 'confirmation_id', 'kind', 'account', 'expected'])) {
      throw new FakeGoAccountsError(422, 'go_accounts_invalid', 'invalid');
    }
    const parsed = body as ConfirmBody;
    this.consumeFailure('confirm');
    const last = this.lastPreview;
    if (
      !last ||
      last.preview.preview_id !== parsed.preview_id ||
      last.preview.confirmation_id !== parsed.confirmation_id ||
      last.preview.kind !== parsed.kind ||
      last.preview.account !== parsed.account ||
      JSON.stringify(last.preview.expected) !== JSON.stringify(parsed.expected)
    ) {
      throw new FakeGoAccountsError(409, 'go_accounts_conflict', 'conflict', {
        detail: 'preview_changed',
      });
    }
    if (last.preview.status !== 'ready' || last.preview.blockers.length > 0) {
      throw new FakeGoAccountsError(409, 'go_accounts_conflict', 'conflict', {
        detail: 'blocked',
      });
    }
    const account = this.viewState.accounts.find((item) => item.account === parsed.account);
    if (!account) throw new FakeGoAccountsError(404, 'not_found', 'not_found');
    account.lifecycle = {
      mode: 'named',
      origin: parsed.kind,
      polling_machine_id: last.preview.polling_machine_id,
      polling_machine_name: last.preview.polling_machine_name ?? null,
      converted_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
    };
    account.status = 'ready';
    account.evidence = 'published';
    account.blockers = [];
    if (parsed.kind === 'conversion') {
      account.legacy_scopes = [];
    }
    this.lastPreview = null;
    return clone(this.viewState);
  }
}
