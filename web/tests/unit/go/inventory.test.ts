import { describe, expect, it } from 'vitest';
import {
  goDeclaredEfforts,
  goDeclaredModels,
  goMachineOptions,
  goOfferFor,
  goOffersFor,
} from '#lib/go/inventory.js';
import {
  M1,
  M2,
  MODEL,
  MODEL_ALT,
  makeAccount,
  makeConsumer,
  makeModel,
  makeView,
} from './fixtures.js';

const primary = makeAccount('go-primary', {
  permissions: { auto_enabled: true, delegates_allowed: false, revision: 3 },
});
const piOnly = makeAccount('go-second', {
  sources: [
    {
      machine_id: M1,
      machine_name: 'workstation',
      profile_id: '00000000-0000-4000-8000-000000000202',
      binding_revision: '00000000-0000-4000-8000-000000000302',
      source_state: 'ready',
      account_revision: 1,
    },
  ],
  consumers: [
    makeConsumer({
      harness: 'pi',
      models: [
        makeModel(MODEL, ['medium', 'high'], 'medium'),
        makeModel(MODEL_ALT, ['high'], 'high'),
      ],
    }),
  ],
});
const legacy = makeAccount('owner', {
  status: 'conflicted',
  evidence: 'trial',
  lifecycle: {
    mode: 'legacy',
    origin: 'legacy',
    polling_machine_id: M1,
    polling_machine_name: 'workstation',
    converted_at: null,
    updated_at: '2026-12-17T09:00:00.000Z',
  },
  consumers: [],
  legacy_scopes: [{ machine_id: M1, machine_name: 'workstation', harness: 'opencode' }],
  blockers: [{ code: 'pair_not_named', message: 'RAW_SERVER_BLOCKER' }],
});
const lowEffort = makeAccount('go-low', {
  consumers: [makeConsumer({ harness: 'opencode', models: [makeModel(MODEL, ['low'], 'low')] })],
});
const otherMachine = makeAccount('go-other', {
  sources: [
    {
      machine_id: M2,
      machine_name: 'machine-b',
      profile_id: '00000000-0000-4000-8000-000000000203',
      binding_revision: '00000000-0000-4000-8000-000000000303',
      source_state: 'ready',
      account_revision: 1,
    },
  ],
  consumers: [makeConsumer({ machine_id: M2, machine_name: 'machine-b', harness: 'opencode' })],
});
const stale = makeAccount('go-stale', {
  consumers: [
    makeConsumer({
      harness: 'opencode',
      catalog_state: 'stale',
      models: [],
    }),
  ],
});
const otherModel = makeAccount('go-other-model', {
  consumers: [makeConsumer({ harness: 'opencode', models: [makeModel(MODEL_ALT)] })],
});

const view = makeView([
  primary,
  piOnly,
  legacy,
  lowEffort,
  otherMachine,
  stale,
  otherModel,
]);

describe('go inventory offers', () => {
  it('constrains accounts by declared machine, harness, exact model and effort', () => {
    const opencode = goOffersFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    });
    expect(opencode.map((offer) => offer.account)).toEqual(['go-primary']);

    const pi = goOffersFor(view, {
      machineId: M1,
      harness: 'pi',
      model: MODEL,
      effort: 'high',
    });
    expect(pi.map((offer) => offer.account)).toEqual(['go-primary', 'go-second']);

    const wrongEffort = goOffersFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'max',
    });
    expect(wrongEffort).toEqual([]);

    const wrongModel = goOffersFor(view, {
      machineId: M1,
      harness: 'pi',
      model: MODEL_ALT,
      effort: 'medium',
    });
    expect(wrongModel).toEqual([]);

    const wrongMachine = goOffersFor(view, {
      machineId: M2,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    });
    expect(wrongMachine.map((offer) => offer.account)).toEqual(['go-other']);
    expect(goOfferFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    }, 'go-second')).toBeNull();
  });

  it('keeps legacy and stale declarations out of the picker without inventing another account', () => {
    const offers = goOffersFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    });
    expect(offers.map((offer) => offer.account)).not.toContain('owner');
    expect(offers.map((offer) => offer.account)).not.toContain('go-stale');
    expect(goOfferFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    }, 'owner')).toBeNull();
  });

  it('allows explicit owner when delegate rights are off while gating Auto separately', () => {
    const ownerOffer = goOfferFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    }, 'go-primary', 'owner');
    expect(ownerOffer).toMatchObject({
      account: 'go-primary',
      explicit: true,
      auto: true,
      delegatesAllowed: false,
    });
    expect(ownerOffer?.explicit).toBe(true);

    const delegateOffer = goOfferFor(view, {
      machineId: M1,
      harness: 'opencode',
      model: MODEL,
      effort: 'high',
    }, 'go-primary', 'delegate');
    expect(delegateOffer).toMatchObject({
      explicit: true,
      auto: false,
      delegatesAllowed: false,
    });

    const noAuto = goOffersFor(view, {
      machineId: M1,
      harness: 'pi',
      model: MODEL,
      effort: 'high',
    }, 'delegate');
    expect(noAuto.find((offer) => offer.account === 'go-second')?.auto).toBe(false);
  });

  it('lists declared models and efforts for Pi-only and shared accounts', () => {
    const piModels = goDeclaredModels(view, M1, 'pi');
    expect(piModels.map((item) => item.model).toSorted()).toEqual([MODEL, MODEL_ALT].toSorted());
    expect(piModels.find((item) => item.model === MODEL)).toEqual({
      model: MODEL,
      efforts: ['medium', 'high'],
      defaultEffort: 'medium',
      accounts: ['go-primary', 'go-second'],
    });
    expect(piModels.find((item) => item.model === MODEL_ALT)).toEqual({
      model: MODEL_ALT,
      efforts: ['high'],
      defaultEffort: 'high',
      accounts: ['go-second'],
    });
    expect(goDeclaredEfforts(view, M1, 'pi', MODEL_ALT)).toEqual(['high']);

    const opencodeModels = goDeclaredModels(view, M1, 'opencode');
    expect(opencodeModels.find((item) => item.model === MODEL)?.accounts).toEqual([
      'go-primary',
      'go-low',
    ]);
    expect(opencodeModels.find((item) => item.model === MODEL_ALT)?.accounts).toEqual([
      'go-other-model',
    ]);
  });

  it('keeps trial, legacy and pre-conversion declarations out of the catalog', () => {
    const trial = makeAccount('go-trial', {
      evidence: 'trial',
      lifecycle: {
        mode: 'legacy',
        origin: 'legacy',
        polling_machine_id: M1,
        polling_machine_name: 'workstation',
        converted_at: null,
        updated_at: '2026-12-17T09:00:00.000Z',
      },
      legacy_scopes: [{ machine_id: M1, machine_name: 'workstation', harness: 'opencode' }],
      consumers: [
        makeConsumer({ harness: 'opencode', models: [makeModel(MODEL)] }),
        makeConsumer({ harness: 'pi', models: [makeModel(MODEL_ALT)] }),
      ],
      blockers: [{ code: 'pair_not_named', message: 'RAW' }],
    });
    expect(goDeclaredModels(makeView([trial]), M1, 'opencode')).toEqual([]);
    expect(goDeclaredModels(makeView([trial]), M1, 'pi')).toEqual([]);
    expect(goDeclaredEfforts(makeView([trial]), M1, 'opencode', MODEL)).toEqual([]);
    expect(goDeclaredEfforts(makeView([trial]), M1, 'pi', MODEL_ALT)).toEqual([]);
    const shared = goDeclaredModels(makeView([primary, trial]), M1, 'opencode');
    expect(shared.find((item) => item.model === MODEL)?.accounts).toEqual(['go-primary']);
  });

  it('names polling machines from public labels only', () => {
    const options = goMachineOptions(legacy);
    expect(options).toEqual([{ id: M1, name: 'workstation' }]);
    expect(goMachineOptions(legacy, [{ id: M1, name: 'Станция' }])).toEqual([
      { id: M1, name: 'Станция' },
    ]);
  });
});
