import type { components } from '#lib/api/generated/openapi.js';
import { fmt } from '#lib/format/ru.js';

export type MaintenanceStatusView = components['schemas']['MaintenanceStatusView'];
export type MaintenanceMachineView = components['schemas']['MaintenanceMachineView'];
export type MaintenanceQueuedJobView = components['schemas']['MaintenanceQueuedJobView'];

export const MAINTENANCE_WAITING_TITLE = 'Ожидает завершения обновления';
export const MAINTENANCE_CHECK_TITLE = 'Требуется проверка обновления';
export const MAINTENANCE_DRIFT_LINE =
  'Состав затронутых машин изменился после начала обновления; показаны прежние и текущие машины.';
export const MAINTENANCE_KEEPS_WORKING =
  'Продолжают работать: идущие сессии и уже выданные задачи, отмена задач, отчёты и ответы владельца. Другие машины не затронуты. Жёсткие сроки задач не продлеваются.';

function queuedCount(status: MaintenanceStatusView): number {
  return status.queued_jobs?.length ?? 0;
}

function roleLabel(role: string): string {
  if (role === 'carrier') return 'несущая';
  if (role === 'runner') return 'раннер';
  return role;
}

export function maintenanceTitle(status: MaintenanceStatusView): string {
  return status.handoff_unknown ? MAINTENANCE_CHECK_TITLE : MAINTENANCE_WAITING_TITLE;
}

export function maintenanceSummary(status: MaintenanceStatusView): string {
  const queued = queuedCount(status);
  if (status.handoff_unknown) {
    return queued > 0
      ? `Результат обновления не подтверждён; задачи в очереди (${queued}) ждут проверки. Идущие сессии и другие машины продолжают работу.`
      : 'Результат обновления не подтверждён; новые задачи на затронутых машинах ждут проверки. Идущие сессии продолжают работу.';
  }
  return queued > 0
    ? `Задачи в очереди (${queued}) ждут завершения обновления. Идущие сессии и другие машины продолжают работу.`
    : 'Очередь пуста; новые задачи на затронутых машинах ждут завершения обновления. Идущие сессии продолжают работу.';
}

export function maintenanceScopeLine(status: MaintenanceStatusView): string {
  const machines = status.machines ?? [];
  if (machines.length === 0) return 'Затронутые машины уточняются.';
  return `Затронуты: ${machines
    .map((machine) => `${machine.name || machine.id} (${roleLabel(machine.role)})`)
    .join(', ')}.`;
}

export function maintenanceQueueLine(status: MaintenanceStatusView): string {
  const queued = queuedCount(status);
  if (queued === 0) return 'Очередь на затронутых машинах пуста.';
  return `В очереди на затронутых машинах: ${queued} — ожидают завершения обновления.`;
}

export function maintenanceNextAction(status: MaintenanceStatusView): string {
  if (status.handoff_unknown) {
    return 'Проверьте результат обновления на хабе; до явной сверки выдача новых задач остаётся закрытой. Автоматического снятия и таймера нет.';
  }
  return 'Действий не требуется: после обновления выдача возобновится сама. Если обновление отменено до передачи, выдача возобновится.';
}

export function maintenanceStaleLine(fetchedAt: number, now: number): string {
  return `Данные устарели: получены ${fmt.ago(fetchedAt, now)} в ${fmt.clock(fetchedAt)}.`;
}
