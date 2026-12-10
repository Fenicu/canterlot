import type { components } from '#lib/api/generated/openapi.js';

/** Незавершённые задачи на месте разговора: сводка приходит снимком и событием. */
export type SessionJobs = components['schemas']['SessionJobsView'];

/** Сколько задач ждёт, готовится, идёт или завершается; ноль — индикатора нет. */
export function sessionJobsTotal(jobs: SessionJobs | null | undefined): number {
  if (!jobs) return 0;
  return jobs.waiting + jobs.preparing + jobs.running + jobs.collecting;
}

/**
 * Короткая подпись фоновых задач для шапки и строки списка. Название задачи — только
 * её display title от `job_run`, никогда не команда оболочки или вывод. Терминальные
 * состояния в сводку не входят: после последней задачи подпись гаснет.
 */
export function sessionJobsText(jobs: SessionJobs | null | undefined): string | null {
  const total = sessionJobsTotal(jobs);
  if (!jobs || total === 0) return null;
  if (total === 1 && jobs.running === 1) {
    const title = jobs.title?.trim();
    return title ? `В фоне: ${title}` : 'Выполняется задание';
  }
  const parts: string[] = [];
  if (jobs.running > 0) parts.push(`Выполняется: ${jobs.running}`);
  if (jobs.waiting > 0) parts.push(`В очереди: ${jobs.waiting}`);
  if (jobs.preparing > 0) parts.push(`Готовится: ${jobs.preparing}`);
  if (jobs.collecting > 0) parts.push(`Завершается: ${jobs.collecting}`);
  return parts.join(' · ');
}
