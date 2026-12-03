import { describe, expect, test } from 'vitest';
import { BUILTIN_SUBSCRIPTIONS, KIMI_DEFAULT_THRESHOLDS, type Subscription } from '#lib/limits/registry.js';
import {
  MAX_CANDIDATES,
  MAX_TASK_TYPES,
  addCandidate,
  addTask,
  allowedByWhitelist,
  fromPolicy,
  isDirty,
  issuesAt,
  move,
  moveCandidate,
  removeCandidate,
  toPolicy,
  validate,
  visibleWindows,
  type Draft,
  type Policy
} from '#lib/screens/settings/routingPolicy.js';

const policy: Policy = {
  task_types: {
    bugfix: {
      title: 'Исправление',
      isolated: true,
      candidates: [
        { harness: 'opencode', model: 'opencode-go/deepseek-v4.1-flash', effort: 'high', nudge: { max_nudges: 2 }, watchdog_minutes: 90, exclude_workdirs: [] },
        { harness: 'opencode', model: 'opencode-go/muse', nudge: true, watchdog_minutes: 120, exclude_workdirs: ['/srv/prod'] },
        { harness: 'claude_code', model: 'opus', effort: 'high', nudge: false, exclude_workdirs: [] }
      ]
    }
  },
  providers: { codex: { max_weekly_percent: 80, max_five_hour_percent: null, max_monthly_percent: null, max_weekly_fable_percent: null } },
  unlimited_models: ['opencode-go/beam-free'],
  max_parallel: { 'codex/default': 1 },
  unknown_limits: 'allow'
};

function draft(): Draft {
  return fromPolicy(policy);
}

describe('routing policy editor model', () => {
  test('round trip keeps the saved policy, is clean and writes the Kimi defaults', () => {
    const d = draft();
    expect(d.tasks[0]!.candidates.map((c) => c.nudge)).toEqual(['max', 'on', 'off']);
    expect(d.tasks[0]!.candidates[0]!.maxNudges).toBe(2);
    expect(d.providers.map((p) => p.provider)).toEqual(['claude', 'codex', 'opencode', 'kimi']);
    expect(isDirty(d, policy)).toBe(false);
    const saved = toPolicy(d);
    expect(saved.task_types!.bugfix!.candidates[0]).toMatchObject({ nudge: { max_nudges: 2 }, watchdog_minutes: 90, effort: 'high' });
    expect(saved.task_types!.bugfix!.candidates[1]).toMatchObject({ nudge: true, exclude_workdirs: ['/srv/prod'] });
    expect(saved.providers).toEqual({
      codex: { max_weekly_percent: 80, max_five_hour_percent: null, max_monthly_percent: null, max_weekly_fable_percent: null },
      kimi: { max_weekly_percent: null, max_five_hour_percent: 95, max_monthly_percent: 95, max_weekly_fable_percent: null }
    });
  });

  test('a stored pi entry is ignored and dropped, a pi candidate still validates', () => {
    const withPi: Policy = {
      ...policy,
      providers: {
        ...policy.providers,
        pi: { max_weekly_percent: 80, max_five_hour_percent: null, max_monthly_percent: null, max_weekly_fable_percent: null }
      }
    };
    const d = fromPolicy(withPi);
    expect(d.providers.map((p) => p.provider)).toEqual(['claude', 'codex', 'opencode', 'kimi']);
    expect(isDirty(d, withPi)).toBe(false);
    const added = addCandidate(d, d.tasks[0]!.uid, { harness: 'pi', model: 'mock/pi-1' });
    if (typeof added === 'string') throw new Error(added);
    const pi = added.tasks[0]!.candidates.at(-1)!;
    expect(pi.harness).toBe('pi');
    expect(issuesAt(validate(added), `candidate:${pi.uid}`)).toEqual([]);
    expect(validate(added)).toEqual([]);
    const saved = toPolicy(added);
    expect(saved.task_types!.bugfix!.candidates.at(-1)).toMatchObject({ harness: 'pi', model: 'mock/pi-1' });
    expect(saved.providers.pi).toBeUndefined();
  });

  test('providers come from the registry, in its order, and never include pi', () => {
    const registry: Subscription[] = [
      { id: 'kimi', label: 'Kimi', short_label: 'Kimi', vendor: 'kimi', windows: ['five_hour', 'monthly'], billing: true },
      { id: 'claude', label: 'Claude Max', short_label: 'Claude', vendor: 'anthropic', windows: ['five_hour', 'weekly', 'weekly_fable'], billing: true }
    ];
    const d = fromPolicy(
      {
        ...policy,
        providers: {
          claude: { max_weekly_percent: 70, max_five_hour_percent: null, max_monthly_percent: null, max_weekly_fable_percent: null },
          pi: { max_weekly_percent: 10, max_five_hour_percent: null, max_monthly_percent: null, max_weekly_fable_percent: null }
        }
      },
      registry
    );
    expect(d.providers.map((p) => p.provider)).toEqual(['kimi', 'claude']);
    expect(d.providers[1]).toMatchObject({ weekly: 70, defaulted: false });
    expect(d.providers.some((p) => p.provider === 'pi')).toBe(false);
  });

  test('only the windows of the subscription are offered: Kimi has no week', () => {
    const subscription = (id: string) => BUILTIN_SUBSCRIPTIONS.find((item) => item.id === id)!;
    expect(visibleWindows(subscription('kimi'))).toEqual(['five_hour', 'monthly']);
    expect(visibleWindows(subscription('codex'))).toEqual(['weekly', 'five_hour']);
    expect(visibleWindows(subscription('claude'))).toEqual(['weekly', 'five_hour', 'weekly_fable']);
    expect(visibleWindows(subscription('opencode'))).toEqual(['weekly', 'five_hour', 'monthly']);
  });

  test('a policy without Kimi shows the built-in 95/95 and saves the same thresholds', () => {
    const d = fromPolicy(policy);
    const kimi = d.providers.find((item) => item.provider === 'kimi')!;
    expect(kimi).toMatchObject({ fiveHour: 95, monthly: 95, weekly: null, weeklyFable: null, defaulted: true });
    expect(isDirty(d, policy)).toBe(false);
    const saved = toPolicy(d);
    expect(saved.providers.kimi).toEqual({
      max_weekly_percent: null,
      max_five_hour_percent: KIMI_DEFAULT_THRESHOLDS.five_hour,
      max_monthly_percent: KIMI_DEFAULT_THRESHOLDS.monthly,
      max_weekly_fable_percent: null
    });
    // После сохранения запись уже своя, но значения те же и правка не нужна.
    const reloaded = fromPolicy(saved).providers.find((item) => item.provider === 'kimi')!;
    expect(reloaded).toMatchObject({ fiveHour: 95, monthly: 95, defaulted: false });
    expect(isDirty(fromPolicy(saved), saved)).toBe(false);
  });

  test('clearing both Kimi thresholds saves an empty entry that switches checks off', () => {
    const d = fromPolicy(policy);
    const kimi = d.providers.find((item) => item.provider === 'kimi')!;
    kimi.fiveHour = null;
    kimi.monthly = null;
    expect(toPolicy(d).providers.kimi).toEqual({});
  });

  test('an explicit empty Kimi entry stays off and clean', () => {
    const off: Policy = {
      ...policy,
      providers: { ...policy.providers, kimi: {} as NonNullable<Policy['providers']>[string] }
    };
    const d = fromPolicy(off);
    const kimi = d.providers.find((item) => item.provider === 'kimi')!;
    expect(kimi).toMatchObject({ fiveHour: null, monthly: null, defaulted: false });
    expect(toPolicy(d).providers.kimi).toEqual({});
    expect(isDirty(d, off)).toBe(false);
  });

  test('reorder makes the draft dirty and moving back makes it clean', () => {
    const d = draft();
    const uidOf = d.tasks[0]!.uid;
    const moved = moveCandidate(d, uidOf, 2, 0);
    expect(moved.tasks[0]!.candidates.map((c) => c.model)).toEqual(['opus', 'opencode-go/deepseek-v4.1-flash', 'opencode-go/muse']);
    expect(isDirty(moved, policy)).toBe(true);
    expect(isDirty(moveCandidate(moved, uidOf, 0, 2), policy)).toBe(false);
  });

  test('move ignores positions outside the list', () => {
    expect(move([1, 2, 3], 0, -1)).toEqual([1, 2, 3]);
    expect(move([1, 2, 3], 2, 3)).toEqual([1, 2, 3]);
    expect(move([1, 2, 3], 0, 1)).toEqual([2, 1, 3]);
  });

  test('editing a threshold or the unknown-limits rule is a change', () => {
    const d = draft();
    d.providers[0]!.weekly = 90;
    expect(isDirty(d, policy)).toBe(true);
    const fable = draft();
    fable.providers[0]!.weeklyFable = 92;
    expect(isDirty(fable, policy)).toBe(true);
    expect(toPolicy(fable).providers.claude?.max_weekly_fable_percent).toBe(92);
    expect(toPolicy(fable).providers.codex?.max_weekly_fable_percent).toBeNull();
    const e = draft();
    e.unknownLimits = 'skip';
    expect(isDirty(e, policy)).toBe(true);
  });

  test('validation messages are Russian and point at the item', () => {
    const d = draft();
    const task = d.tasks[0]!;
    task.key = 'Bad Key';
    task.title = ' ';
    task.candidates[0]!.watchdog = 3;
    task.candidates[1]!.exclude = ['relative/path'];
    task.candidates[2]!.nudge = 'max';
    task.candidates[2]!.maxNudges = 11;
    d.providers[1]!.weekly = 120;
    const issues = validate(d);
    expect(issuesAt(issues, `task:${task.uid}`)).toEqual([
      'Ключ: строчные латинские буквы, цифры и «_», до 32 знаков',
      'Нужно название'
    ]);
    expect(issuesAt(issues, `candidate:${task.candidates[0]!.uid}`)).toEqual(['Сторож: от 5 до 1440 минут']);
    expect(issuesAt(issues, `candidate:${task.candidates[1]!.uid}`)).toEqual(['Каталог «relative/path» должен начинаться с /']);
    expect(issuesAt(issues, `candidate:${task.candidates[2]!.uid}`)).toEqual(['Толчков: от 1 до 10']);
    expect(issuesAt(issues, 'provider:codex')).toEqual(['Порог: от 0 до 100 %']);
  });

  test('duplicate keys and empty candidate lists are rejected', () => {
    let d = draft();
    const added = addTask(d, { harness: 'codex', model: 'default' });
    if (typeof added === 'string') throw new Error(added);
    d = added;
    d.tasks[1]!.key = 'bugfix';
    d = removeCandidate(d, d.tasks[1]!.uid, d.tasks[1]!.candidates[0]!.uid);
    const messages = issuesAt(validate(d), `task:${d.tasks[1]!.uid}`);
    expect(messages).toContain('Ключ «bugfix» уже занят');
    expect(messages).toContain('Нужен хотя бы один кандидат');
  });

  test('limits: 32 task types and 8 candidates', () => {
    let d = draft();
    for (let i = d.tasks.length; i < MAX_TASK_TYPES; i += 1) {
      const next = addTask(d, { harness: 'codex', model: 'default' });
      if (typeof next === 'string') throw new Error(next);
      d = next;
    }
    expect(addTask(d, { harness: 'codex', model: 'default' })).toBe('Не больше 32 типов задач');
    let e = draft();
    for (let i = e.tasks[0]!.candidates.length; i < MAX_CANDIDATES; i += 1) {
      const next = addCandidate(e, e.tasks[0]!.uid, { harness: 'codex', model: 'default' });
      if (typeof next === 'string') throw new Error(next);
      e = next;
    }
    expect(addCandidate(e, e.tasks[0]!.uid, { harness: 'codex', model: 'default' })).toBe('Не больше 8 кандидатов');
  });

  test('whitelist check mirrors the hub: default entry allows the first model', () => {
    const entries = [{ harness: 'codex', model: 'default' }, { harness: 'opencode', model: 'opencode-go/muse' }];
    expect(allowedByWhitelist(entries, 'codex', 'default')).toBe(true);
    expect(allowedByWhitelist(entries, 'codex', 'gpt-6', 'gpt-6')).toBe(true);
    expect(allowedByWhitelist(entries, 'codex', 'gpt-5', 'gpt-6')).toBe(false);
    expect(allowedByWhitelist(entries, 'opencode', 'opencode-go/muse')).toBe(true);
    expect(allowedByWhitelist(entries, 'claude_code', 'opus')).toBe(false);
  });

  test('parallel pairs must look like harness/model and be unique', () => {
    const d = draft();
    d.parallel.push({ uid: 'x1', pair: 'codex/default', limit: 2 }, { uid: 'x2', pair: 'nonsense', limit: 0 });
    const issues = validate(d);
    expect(issuesAt(issues, 'parallel:x1')).toEqual(['Пара «codex/default» уже есть']);
    expect(issuesAt(issues, 'parallel:x2')).toEqual(['Пара в виде агент/модель', 'Не меньше одной сессии']);
  });
});

describe('expected task length', () => {
  test('absent field stays absent, a set value round-trips', () => {
    const d = draft();
    expect(d.tasks[0]!.expectedMinutes).toBeNull();
    expect(toPolicy(d).task_types.bugfix!.expected_minutes).toBeUndefined();
    d.tasks[0]!.expectedMinutes = 90;
    expect(toPolicy(d).task_types.bugfix!.expected_minutes).toBe(90);
    expect(isDirty(d, policy)).toBe(true);
    const saved = toPolicy(d);
    expect(fromPolicy(saved).tasks[0]!.expectedMinutes).toBe(90);
    expect(isDirty(fromPolicy(saved), saved)).toBe(false);
  });

  test('validated like the hub: whole minutes from 5 to 1440', () => {
    const d = draft();
    const at = `task:${d.tasks[0]!.uid}`;
    const message = 'Ожидаемая длительность: от 5 до 1440 минут';
    for (const ok of [5, 60, 1440]) {
      d.tasks[0]!.expectedMinutes = ok;
      expect(issuesAt(validate(d), at)).not.toContain(message);
    }
    for (const bad of [4, 1441, 30.5, 0]) {
      d.tasks[0]!.expectedMinutes = bad;
      expect(issuesAt(validate(d), at)).toContain(message);
    }
  });

  test('a new task type starts with the hub default', () => {
    const next = addTask(draft(), { harness: 'claude_code', model: 'default' }) as Draft;
    expect(next.tasks.at(-1)!.expectedMinutes).toBeNull();
  });
});
