import type { ListRow } from '#lib/stores/list.svelte.js';
import type { MachineRecord } from '#lib/stores/machines.svelte.js';
import { catalogModelTitle } from '#lib/format/modelResolution.js';
import { modelShortName } from '#lib/vendors/vendor.js';
import { fmt } from '#lib/format/ru.js';
import { waitFactsFromActivity } from '#lib/requests/waitCopy.js';
import { activityLine, type Activity, type Tone } from './activityText';
import { heldQueueLine } from './heldQueue';
import { sessionJobsText } from './sessionJobs';

export interface RowLine {
  /** Короткое имя модели, с машиной, когда владельцу доступны несколько машин. */
  who: string;
  text: string;
  tone: Tone;
  live: boolean;
  /** Строка показывает превью ответа, а не состояние. */
  preview: boolean;
  /** В тексте уже есть длительность: строка делегата не повторяет её справа. */
  timed?: boolean;
}

/** Название модели из каталога машины, на которой идёт сессия. */
export function catalogTitle(item: ListRow, machine: MachineRecord | null | undefined): string | null {
  return catalogModelTitle(item.harness.id, item.model, machine);
}

/** Сколько машин владельца на связи: при двух и больше строка называет машину. */
export function onlineMachines(machines: Iterable<MachineRecord>): number {
  let count = 0;
  for (const machine of machines) if (machine.availability === 'available' || machine.availability === 'ready' || machine.availability === 'degraded') count += 1;
  return count;
}

/**
 * Вторая строка сессии: «модель · состояние». Пока что-то идёт или ждёт владельца — состояние
 * в его цвете; в покое — начало последнего ответа агента, а без него — прежнее состояние.
 */
export function rowLine(
  item: ListRow,
  now: number,
  context: { title?: string | null; machines?: number; waitingUpdate?: number } = {}
): RowLine {
  const line = activityLine(item.activity as Activity, { now, pending: waitFactsFromActivity(item.activity) });
  const model = modelShortName(item.model, item.model_resolved, context.title);
  const who = (context.machines ?? 1) > 1 ? `${model} · ${item.machine.name}` : model;
  // Остановленная очередь важнее любого состояния процесса: сообщения ждут решения.
  // Для терминального отказа исход (billing, вход) точнее общего «ошибка агента».
  const failure = item.activity as Activity;
  const outcome = failure.state === 'failed' ? failure.evidence?.reason : null;
  const held = heldQueueLine(item.queue, outcome);
  if (held) return { who, text: held, tone: 'warning', live: false, preview: false };
  // Своя фоновая задача живёт после конца хода: она не делает сессию работающей,
  // но и «процесс не запущен» о ней молчит. Счёт харнесса остаётся рядом.
  const jobs = sessionJobsText(item.jobs, context.waitingUpdate ?? 0);
  const background = (item.activity as Activity).evidence?.background_work ?? 0;
  const jobLine = jobs
    ? background > 0
      ? `${jobs} · ${background} ${fmt.plural(background, ['фоновая', 'фоновые', 'фоновых'])}`
      : jobs
    : null;
  const idle = item.activity.state === 'idle';
  const calm = idle && line.tone === 'default';
  if (idle && jobLine) return { who, text: jobLine, tone: 'accent', live: false, preview: false };
  // Простой без процесса гаснет как остановленная сессия и говорит об этом словами, а не превью.
  if (calm && (item.activity as Activity).evidence?.process_alive === false) {
    const text = (item.activity as Activity).evidence?.last_turn_at ? 'Процесс не запущен' : 'Новая сессия';
    return { who, text, tone: 'default', live: false, preview: false };
  }
  const preview = item.preview?.trim() ?? '';
  if (calm && preview) return { who, text: preview, tone: 'default', live: false, preview: true };
  // Вопрос, сбой или идущий ход остаются первыми: задача лишь добавляет короткий хвост.
  if (jobLine) return { who, text: `${line.text} · ${jobLine}`, tone: line.tone, live: line.live, preview: false, timed: line.timed ?? false };
  return { who, text: line.text, tone: line.tone, live: line.live, preview: false, timed: line.timed ?? false };
}
