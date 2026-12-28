import type { components } from '#lib/api/generated/openapi.js';
import { nativeCatalog, selectable } from './native.js';
import type { GoAccountsView, GoNativeChoice } from './types.js';

export type AutoBody = components['schemas']['NativeAutoBody'];
export type AutoReceipt = components['schemas']['NativeAutoReceipt'];
export type AutoPreview = components['schemas']['NativeAutoPreview'];
export type PolicyTask = { title?: string; isolated?: boolean; preset?: string; candidates?: unknown[] };

export function autoAllowed(row: GoNativeChoice) {
  return row.owner_auto_allowed === true && selectable(row);
}

function parts(path: string) {
  const result: string[] = [];
  for (const part of path.split('/')) {
    if (part === '..') result.pop();
    else if (part && part !== '.') result.push(part);
  }
  return result;
}

// Показываем только первую применимую модель. Окончательный выбор и все проверки делает хаб.
export function nativeRoute(view: GoAccountsView | null, machine: string, task: PolicyTask | undefined,
  level: string, path: string) {
  if (!view?.native_start_available || task?.isolated !== false ||
      (task.preset != null && task.preset !== 'clean') || !Array.isArray(task.candidates)) return null;
  let model = '';
  const harnesses = new Set<string>();
  const profiles = new Set<string>();
  const here = parts(path.trim());
  for (const item of task.candidates) {
    if (!item || typeof item !== 'object') return null;
    const c = item as Record<string, unknown>;
    if (level && Array.isArray(c.levels) && !c.levels.includes(level)) continue;
    if (Array.isArray(c.exclude_workdirs) && c.exclude_workdirs.some((prefix) => {
      const want = typeof prefix === 'string' ? parts(prefix) : [];
      return want.length && want.every((part, i) => here[i] === part);
    })) continue;
    if (!model && typeof c.model === 'string') model = c.model;
    if (!model) return null;
    if (model !== c.model) continue;
    if ((c.harness !== 'opencode' && c.harness !== 'pi') || c.go_intent != null ||
        (c.nudge != null && c.nudge !== false) || c.watchdog_minutes != null || (c.preset != null && c.preset !== 'clean')) return null;
    harnesses.add(c.harness);
    for (const row of nativeCatalog(view, machine, c.harness)) {
      if (row.model === model && (c.effort == null || row.effort === c.effort) && autoAllowed(row)) {
        profiles.add(row.label);
      }
    }
  }
  return profiles.size ? { model, harnesses: [...harnesses], profiles: [...profiles] } : null;
}
