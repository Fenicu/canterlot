import type { components } from '../../src/lib/api/generated/openapi.js';
import type { FakeHubApi } from './api';

export type FakeMaintenanceStatus = components['schemas']['MaintenanceStatusView'];
export type FakeMaintenanceMachine = components['schemas']['MaintenanceMachineView'];
export type FakeMaintenanceQueuedJob = components['schemas']['MaintenanceQueuedJobView'];

export function emptyMaintenanceStatus(): FakeMaintenanceStatus {
	return {
		active: false,
		handoff_unknown: false,
		scope_changed: false,
		machines: [],
		queued_jobs: []
	};
}

export function seedMaintenance(
	api: FakeHubApi,
	patch: Partial<FakeMaintenanceStatus> = {}
): FakeMaintenanceStatus {
	api.maintenance = { ...emptyMaintenanceStatus(), ...patch };
	return api.maintenance;
}

export function changeMaintenance(
	api: FakeHubApi,
	patch: Partial<FakeMaintenanceStatus> = {}
): FakeMaintenanceStatus {
	api.maintenance = patch.active === false
		? { ...emptyMaintenanceStatus(), ...patch }
		: { ...api.maintenance, ...patch };
	return api.maintenance;
}
