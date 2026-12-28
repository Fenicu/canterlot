import type { components } from '#lib/api/generated/openapi.js';

export type GoAccountsView = components['schemas']['GoAccountsView'];
export type GoLegacyDecision = components['schemas']['GoLegacyDecision'];
export type GoNativePairView = components['schemas']['GoNativePairView'];
export type GoNativePairDecision = components['schemas']['GoNativePairDecision'];
export type GoNativeChoice = components['schemas']['GoNativeChoice'];
export type GoAccountView = components['schemas']['GoAccountView'];
export type GoAccountStatus = components['schemas']['GoAccountStatus'];
export type GoAccountEvidenceView = components['schemas']['GoAccountEvidenceView'];
export type GoAccountBlockerView = components['schemas']['GoAccountBlockerView'];
export type GoAccountPermissionsBody = components['schemas']['GoAccountPermissionsBody'];
export type GoAccountPermissionsView = components['schemas']['GoAccountPermissionsView'];
export type GoTurnCostBody = components['schemas']['GoTurnCostBody'];
export type GoTurnCostView = components['schemas']['GoTurnCostView'];
export type GoConsumerView = components['schemas']['GoConsumerView'];
export type GoModelEffortView = components['schemas']['GoModelEffortView'];
export type GoPairLifecycleMode = components['schemas']['GoPairLifecycleMode'];
export type GoPollFailureView = components['schemas']['GoPollFailureView'];
export type GoLegacyScopeView = components['schemas']['GoLegacyScopeView'];
export type GoConversionKind = components['schemas']['GoConversionKind'];
export type GoConversionPreviewBody = components['schemas']['GoConversionPreviewBody'];
export type GoConversionConfirmBody = components['schemas']['GoConversionConfirmBody'];
export type GoConversionPreviewView = components['schemas']['GoConversionPreviewView'];
export type GoConversionExpectedView = components['schemas']['GoConversionExpectedView'];
export type GoIntentInput = components['schemas']['GoIntentInput'];
export type GoIntentKind = components['schemas']['GoIntentKind'];

/** Выбор владельца до проводной формы: пустое поле не равно Авто. */
export type GoChoice =
  | { kind: 'absent' }
  | { kind: 'explicit'; account: string }
  | { kind: 'auto' };

export type ScheduleChoice = GoChoice | { kind: 'native_auto' };

/** Проводная форма намерения: у Auto нет поля account даже null. */
export type GoIntentPayload =
  | { kind: 'explicit'; account: string }
  | { kind: 'auto' };

export interface GoConsumerScope {
  machineId: string;
  harness: string;
  model: string;
  effort: string;
}

export interface GoAccountOffer {
  account: string;
  status: GoAccountStatus;
  evidence: GoAccountEvidenceView;
  lifecycle: GoPairLifecycleMode;
  explicit: boolean;
  auto: boolean;
  autoEnabled: boolean;
  delegatesAllowed: boolean;
  selectedConsumer: GoConsumerView | null;
  models: GoModelEffortView[];
  blockers: GoAccountBlockerView[];
  reasons: string[];
}

export interface GoDeclaredModel {
  model: string;
  efforts: string[];
  defaultEffort: string;
  accounts: string[];
}

export interface GoMachineOption {
  id: string;
  name: string;
}
