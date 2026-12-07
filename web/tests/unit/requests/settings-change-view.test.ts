import { describe, expect, it } from 'vitest';
import {
  presetDiff,
  routingDiff,
  settingsChangeView,
  settingsOutcome,
  whitelistDiff,
  type Policy,
  type WhitelistEntry
} from '#lib/requests/settingsChangeView.js';

const candidate = (harness: string, model: string, extra: Record<string, unknown> = {}) => ({
  harness,
  model,
  ...extra
});

const task = (title: string, candidates: unknown[], extra: Record<string, unknown> = {}) => ({
  title,
  candidates,
  ...extra
});

const policy = (taskTypes: Record<string, unknown>, extra: Record<string, unknown> = {}): Policy =>
  ({
    task_types: taskTypes,
    providers: {},
    max_parallel: {},
    unlimited_models: [],
    unknown_limits: 'allow',
    ...extra
  }) as Policy;

describe('routingDiff', () => {
  it('пустая политика → политика с типом задачи и кандидатом', () => {
    const result = routingDiff(null, policy({ one: task('Тип один', [candidate('h1', 'm1')]) }));
    expect(result.lines.map((line) => line.text)).toEqual([
      'Тип задачи «Тип один» добавлен',
      'Добавлен кандидат h1/m1'
    ]);
    expect(result.lines.every((line) => line.mark === 'added')).toBe(true);
  });

  it('политика → пустая политика', () => {
    const result = routingDiff(policy({ one: task('Тип один', [candidate('h1', 'm1')]) }), null);
    expect(result.lines.map((line) => line.text)).toEqual([
      'Тип задачи «Тип один» удалён',
      'Удалён кандидат h1/m1'
    ]);
    expect(result.lines.every((line) => line.mark === 'removed')).toBe(true);
  });

  it('только перестановка кандидатов: одна строка о новом порядке', () => {
    const before = policy({ one: task('Тип один', [candidate('h1', 'm1'), candidate('h2', 'm2')]) });
    const after = policy({ one: task('Тип один', [candidate('h2', 'm2'), candidate('h1', 'm1')]) });
    const result = routingDiff(before, after);
    expect(result.lines).toHaveLength(2);
    expect(result.lines[0]).toEqual({ mark: 'context', text: 'Тип задачи «Тип один»' });
    expect(result.lines[1]).toMatchObject({ mark: 'changed' });
    expect(result.lines[1]!.text).toContain('Порядок кандидатов');
    expect(result.lines[1]!.text).toContain('h2/m2 → h1/m1');
  });

  it('только смена усилия: human-readable старое и новое значение', () => {
    const before = policy({ one: task('Тип один', [candidate('h1', 'm1', { effort: 'low' })]) });
    const after = policy({ one: task('Тип один', [candidate('h1', 'm1', { effort: 'high' })]) });
    const result = routingDiff(before, after);
    expect(result.lines).toHaveLength(2);
    expect(result.lines[1]!.text).toContain('Усилие');
    expect(result.lines[1]!.text).toContain('низкое');
    expect(result.lines[1]!.text).toContain('высокое');
  });

  it('автопинг, сторож и порог провайдера описаны по отдельности', () => {
    const before = policy(
      { one: task('Тип один', [candidate('h1', 'm1', { nudge: false, watchdog_minutes: 30 })]) },
      { providers: { p1: { max_weekly_percent: 70 } } }
    );
    const after = policy(
      { one: task('Тип один', [candidate('h1', 'm1', { nudge: { max_nudges: 5 }, watchdog_minutes: 45 })]) },
      { providers: { p1: { max_weekly_percent: 80 } } }
    );
    const texts = routingDiff(before, after).lines.map((line) => line.text);
    expect(texts.some((text) => text.includes('Автопинг') && text.includes('5'))).toBe(true);
    expect(texts.some((text) => text.includes('Сторож') && text.includes('30') && text.includes('45'))).toBe(true);
    expect(texts.some((text) => text.includes('Порог') && text.includes('70') && text.includes('80'))).toBe(true);
  });

  it('изменения нескольких типов задач идут под заголовком своего типа', () => {
    const before = policy({
      one: task('Тип один', [candidate('h1', 'm1')]),
      two: task('Тип два', [candidate('h3', 'm3')])
    });
    const after = policy({
      one: task('Тип один', [candidate('h1', 'm1'), candidate('h2', 'm2')]),
      two: task('Тип два', [])
    });
    const lines = routingDiff(before, after).lines;
    expect(lines.map((line) => [line.mark, line.text])).toEqual([
      ['context', 'Тип задачи «Тип один»'],
      ['added', 'Добавлен кандидат h2/m2'],
      ['context', 'Тип задачи «Тип два»'],
      ['removed', 'Удалён кандидат h3/m3']
    ]);
  });

  it('тип задачи добавлен и удалён', () => {
    const before = policy({ gone: task('Удалённый', [candidate('h1', 'm1')]) });
    const after = policy({ fresh: task('Новый', [candidate('h2', 'm2')]) });
    const texts = routingDiff(before, after).lines.map((line) => line.text);
    expect(texts).toContain('Тип задачи «Новый» добавлен');
    expect(texts).toContain('Тип задачи «Удалённый» удалён');
  });

  it('идентичные политики не дают изменений, но считают без изменений', () => {
    const value = policy({ one: task('Тип один', [candidate('h1', 'm1', { effort: 'medium' })]) });
    const result = routingDiff(value, value);
    expect(result.lines).toEqual([]);
    expect(result.unchanged).toBeGreaterThan(0);
  });

  it('неизвестные поля не ломают разбор', () => {
    const result = routingDiff({ task_types: { one: { title: 'Тип один', candidates: [{}] } } }, null);
    expect(result.lines.length).toBeGreaterThan(0);
  });
});

describe('whitelistDiff', () => {
  it('записи добавлены и удалены', () => {
    const before: WhitelistEntry[] = [{ harness: 'h1', model: 'm1' }];
    const after: WhitelistEntry[] = [{ harness: 'h2', model: 'm2' }];
    expect(whitelistDiff(before, after).lines.map((line) => line.text)).toEqual([
      'Удалена запись h1/m1',
      'Добавлена запись h2/m2'
    ]);
  });

  it('пустой список → записи', () => {
    expect(whitelistDiff(null, [{ harness: 'h1', model: 'default' }]).lines.map((line) => line.text)).toEqual([
      'Добавлена запись h1/модель по умолчанию'
    ]);
  });

  it('идентичные списки не дают изменений', () => {
    const entries = [{ harness: 'h1', model: 'm1' }];
    expect(whitelistDiff(entries, entries).lines).toEqual([]);
  });
});

describe('presetDiff', () => {
  it('добавленные и удалённые строки отмечены знаком в тексте', () => {
    const result = presetDiff('первая\nвторая', 'первая\nтретья\nчетвёртая');
    expect(result.lines.map((line) => line.mark)).toEqual(['context', 'removed', 'added', 'added']);
    expect(result.lines.map((line) => line.text)).toEqual([
      '  первая',
      '− вторая',
      '+ третья',
      '+ четвёртая'
    ]);
  });

  it('пустой текст → непустой', () => {
    expect(presetDiff('', 'первая строка\nвторая строка').lines.map((line) => line.mark)).toEqual(['added', 'added']);
  });

  it('непустой текст → пустой', () => {
    expect(presetDiff('первая\nвторая', '').lines.map((line) => line.mark)).toEqual(['removed', 'removed']);
  });

  it('идентичный текст — только строки без изменений', () => {
    const result = presetDiff('один\nдва', 'один\nдва');
    expect(result.lines.every((line) => line.mark === 'context')).toBe(true);
    expect(result.lines).toHaveLength(2);
  });

  it('очень длинный текст обрабатывается без квадратичного взрыва', () => {
    const before = Array.from({ length: 4000 }, (_, n) => `строка ${n}`).join('\n');
    const after = Array.from({ length: 4000 }, (_, n) => (n === 2000 ? 'новая строка' : `строка ${n}`)).join('\n');
    const result = presetDiff(before, after);
    expect(result.lines).toHaveLength(4001);
    expect(result.lines.filter((line) => line.mark === 'added')).toHaveLength(1);
    expect(result.lines.filter((line) => line.mark === 'removed')).toHaveLength(1);
  });
});

describe('settingsChangeView', () => {
  it('разбирает три вида предложения', () => {
    const base = { reason: 'Причина', base_revision: 7 };
    expect(settingsChangeView({ ...base, setting: 'routing', before: null, after: policy({}) }).setting).toBe('routing');
    expect(settingsChangeView({ ...base, setting: 'whitelist', before: [], after: [{ harness: 'h1', model: 'm1' }] }).setting).toBe('whitelist');
    const preset = settingsChangeView({
      ...base,
      setting: 'preset',
      preset_id: 'p1',
      title: 'Название пресета',
      before: 'старый текст',
      after: 'новый текст'
    });
    expect(preset.setting).toBe('preset');
    expect(preset.title).toContain('Название пресета');
    expect(preset.presetName).toBe('Название пресета');
    expect(preset.baseRevision).toBe(7);
    expect(preset.reason).toBe('Причина');
  });

  it('неизвестный вид и битые данные не ломают карточку', () => {
    const view = settingsChangeView({ setting: 'something', reason: 'Причина', base_revision: 1 });
    expect(view.lines).toEqual([]);
    expect(view.title).toBeTruthy();
    expect(settingsChangeView(null).lines).toEqual([]);
  });
});

describe('settingsChangeView для открытых настроек', () => {
  it('называет каждую настройку по-русски', () => {
    const base = { reason: 'Причина', base_revision: 1, before: {}, after: {} };
    for (const [setting, title] of [
      ['provider_billing', 'Оплата подписок'],
      ['limit_display', 'Главный экран'],
      ['limit_thresholds', 'Пороги предупреждений'],
      ['owner_reserve', 'Резерв владельца'],
      ['hibernate', 'Усыпление сессий'],
      ['prompt_suggestions', 'Подсказки следующего сообщения'],
      ['agent_reminders', 'Напоминания агентам'],
      ['claude_auto_memory', 'Встроенная память Claude'],
      ['dictation_terms', 'Словарь диктовки'],
      ['snippet', 'Заготовка сообщения'],
      ['schedule', 'Расписание'],
      ['cloud_budget', 'Облачный бюджет'],
      ['cloud_block', 'Блок облака']
    ]) {
      expect(settingsChangeView({ ...base, setting }).title).toBe(title);
    }
  });

  it('оплата подписок: только изменённые дни', () => {
    const view = settingsChangeView({
      setting: 'provider_billing',
      reason: 'x',
      base_revision: 1,
      before: { claude: 5, codex: null },
      after: { claude: 12, codex: null }
    });
    expect(view.lines).toEqual([{ mark: 'changed', text: 'Оплата Claude Max: день 5 → день 12' }]);
    expect(view.unchanged).toBe(1);
  });

  it('пороги и резерв: проценты и предупреждение об уменьшении', () => {
    const thresholds = settingsChangeView({
      setting: 'limit_thresholds',
      reason: 'x',
      base_revision: 1,
      before: { warn_remaining_pct: 20, danger_remaining_pct: 5 },
      after: { warn_remaining_pct: 25, danger_remaining_pct: 5 }
    });
    expect(thresholds.lines.map((line) => line.text)).toEqual(['Жёлтый порог: 20 % → 25 %']);
    const reserve = settingsChangeView({
      setting: 'owner_reserve',
      reason: 'x',
      base_revision: 1,
      before: { reserve_remaining_pct: 20 },
      after: { reserve_remaining_pct: 15 }
    });
    expect(reserve.lines.map((line) => [line.mark, line.text])).toEqual([
      ['changed', 'Резерв владельца: 20 % → 15 %'],
      ['warning', 'Резерв уменьшится на 5 п. п.']
    ]);
  });

  it('усыпление и переключатели читаются словами', () => {
    const hibernate = settingsChangeView({
      setting: 'hibernate',
      reason: 'x',
      base_revision: 1,
      before: { idle_minutes: 60 },
      after: { idle_minutes: null }
    });
    expect(hibernate.lines[0]!.text).toBe('Усыпление: 60 мин → выключено');
    const memory = settingsChangeView({
      setting: 'claude_auto_memory',
      reason: 'x',
      base_revision: 1,
      before: { claude_auto_memory: 'on' },
      after: { claude_auto_memory: 'off' }
    });
    expect(memory.lines[0]!.text).toBe('Встроенная память Claude: включена → выключена');
  });

  it('словарь диктовки: добавленные и удалённые пары', () => {
    const view = settingsChangeView({
      setting: 'dictation_terms',
      reason: 'x',
      base_revision: 1,
      before: { terms: [{ pattern: 'мейн', replacement: 'main' }] },
      after: { terms: [{ pattern: 'ветка', replacement: 'branch' }] }
    });
    expect(view.lines.map((line) => [line.mark, line.text])).toEqual([
      ['removed', 'Удалена пара мейн → main'],
      ['added', 'Добавлена пара ветка → branch']
    ]);
  });

  it('заготовка: название строкой и текст до/после блоками', () => {
    const edit = settingsChangeView({
      setting: 'snippet',
      reason: 'x',
      base_revision: 2,
      before: { title: 'Старое', body: 'первая' },
      after: { title: 'Новое', body: 'первая\nвторая' }
    });
    expect(edit.lines[0]!.text).toBe('Название: Старое → Новое');
    expect(edit.lines.some((line) => line.mark === 'added' && line.text.includes('вторая'))).toBe(true);
    const create = settingsChangeView({
      setting: 'snippet',
      reason: 'x',
      base_revision: 0,
      before: null,
      after: { title: 'Новая', body: 'текст' }
    });
    expect(create.lines[0]).toEqual({ mark: 'added', text: 'Название: Новая' });
    expect(create.lines.some((line) => line.mark === 'added' && line.text.includes('текст'))).toBe(true);
  });

  it('неизвестный вид показывает сырые значения нейтрально', () => {    const view = settingsChangeView({
      setting: 'future_setting',
      reason: 'x',
      base_revision: 1,
      before: { mode: 'a' },
      after: { mode: 'b' }
    });
    expect(view.setting).toBe('unknown');
    expect(view.title).toBe('Изменение настройки');
    expect(view.lines.length).toBeGreaterThan(0);
  });
});

describe('settingsChangeView для расписания', () => {
  const scheduleValue = (extra: Record<string, unknown> = {}) => ({
    name: 'Ночная проверка',
    enabled: true,
    cron: '0 3 * * *',
    timezone: 'Europe/Moscow',
    target: {
      kind: 'new_session',
      machine_id: 'm1',
      workdir: '/tmp/w',
      route: { task_type: 'bugfix' },
      permission_mode: 'ask'
    },
    prompt: 'прогони тесты',
    precheck: null,
    precheck_timeout_seconds: 60,
    catch_up_minutes: 30,
    overlap: 'skip',
    title_template: '{name} · {date}',
    machine_name: 'test',
    workdir: '/tmp/w',
    next_fires: ['2026-12-07T00:00:00.000Z', '2026-12-08T00:00:00.000Z', '2026-12-09T00:00:00.000Z'],
    parent_title: null,
    group_name: null,
    ...extra
  });

  it('новое расписание показывает все поля и ближайшие запуски', () => {
    const view = settingsChangeView({
      setting: 'schedule',
      reason: 'нужно по ночам',
      base_revision: 0,
      before: null,
      after: scheduleValue()
    });
    const texts = view.lines.map((line) => line.text);
    expect(view.title).toBe('Расписание');
    expect(texts).toContain('Название: Ночная проверка');
    expect(texts).toContain('Когда: Каждый день в 03:00 (0 3 * * *)');
    expect(texts).toContain('Машина: test');
    expect(texts).toContain('Рабочий каталог: /tmp/w');
    expect(texts).toContain('Окно догона: 30 мин');
    expect(texts.some((text) => text.startsWith('Ближайшие запуски:'))).toBe(true);
    expect(texts).toContain('Подсказка');
    expect(view.lines.some((line) => line.mark === 'added' && line.text.includes('прогони тесты'))).toBe(true);
  });

  it('правка показывает изменённые поля, но машину, каталог и режим — всегда', () => {
    const before = scheduleValue({ name: 'Старое имя', prompt: 'старый текст' });
    const after = scheduleValue({ name: 'Новое имя', prompt: 'новый текст', enabled: false });
    const view = settingsChangeView({
      setting: 'schedule',
      reason: 'x',
      base_revision: 4,
      before,
      after
    });
    const texts = view.lines.map((line) => [line.mark, line.text]);
    expect(texts).toContainEqual(['changed', 'Название: Старое имя → Новое имя']);
    expect(texts).toContainEqual(['context', 'Машина: test']);
    expect(texts).toContainEqual(['context', 'Рабочий каталог: /tmp/w']);
    expect(texts).toContainEqual(['context', 'Режим разрешений: Спрашивать']);
    expect(texts).toContainEqual(['changed', 'Состояние: включено → на паузе']);
    expect(view.lines.some((line) => line.mark === 'removed' && line.text.includes('старый текст'))).toBe(true);
    expect(view.lines.some((line) => line.mark === 'added' && line.text.includes('новый текст'))).toBe(true);
  });

  it('отчёт показывает родителя и помечен только для чтения', () => {
    const report = scheduleValue({
      target: { kind: 'session_report', conversation_id: 'c1' },
      parent_title: 'Разговор владельца',
      prompt: 'сделай отчёт'
    });
    const view = settingsChangeView({
      setting: 'schedule',
      reason: 'x',
      base_revision: 0,
      before: null,
      after: report
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Маршрут: отчёт из сессии (только чтение)');
    expect(texts.some((text) => text.includes('Разговор владельца') && text.includes('c1'))).toBe(true);
  });
});

describe('settingsChangeView для облака', () => {
  it('бюджет в рублях и предупреждение о росте', () => {
    const view = settingsChangeView({
      setting: 'cloud_budget',
      reason: 'x',
      base_revision: 1,
      before: { monthly_budget_kopecks: 100_000, auto_mode: false },
      after: { monthly_budget_kopecks: 250_000, auto_mode: false }
    });
    expect(view.title).toBe('Облачный бюджет');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Бюджет в месяц: 1 000,00 ₽ → 2 500,00 ₽');
    expect(texts.some((text) => text.startsWith('Лимит расходов вырастет на') && text.endsWith('в месяц'))).toBe(true);
    expect(texts.join(' ')).not.toContain('коп.');
  });

  it('уменьшение бюджета без предупреждения, включение авторежима с предупреждением', () => {
    const lower = settingsChangeView({
      setting: 'cloud_budget',
      reason: 'x',
      base_revision: 1,
      before: { monthly_budget_kopecks: 250_000, auto_mode: false },
      after: { monthly_budget_kopecks: 100_000, auto_mode: true }
    });
    const texts = lower.lines.map((line) => line.text);
    expect(texts.some((text) => text.startsWith('Лимит расходов вырастет'))).toBe(false);
    expect(texts).toContain('Автоматические окна: выключены → включены');
    expect(texts).toContain('Облако будет само открывать окна в пределах бюджета');
  });

  it('показывает расход и предупреждает, что новый лимит уже превышен', () => {
    const view = settingsChangeView({
      setting: 'cloud_budget',
      reason: 'x',
      base_revision: 1,
      before: { monthly_budget_kopecks: 250_000, auto_mode: false },
      after: { monthly_budget_kopecks: 100_000, auto_mode: false, spent_kopecks: 150_000 }
    });
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Израсходовано в этом месяце: 1 500,00 ₽');
    expect(texts.some((text) => text.startsWith('Новый лимит ниже уже израсходованного на'))).toBe(true);
  });

  it('снятие блока показывает код, время и разрешение снова открывать окна', () => {
    const view = settingsChangeView({
      setting: 'cloud_block',
      reason: 'квота снята',
      base_revision: 1,
      before: { code: 'quota', at: '2026-12-07T09:30:00Z' },
      after: null
    });
    expect(view.title).toBe('Блок облака');
    const texts = view.lines.map((line) => line.text);
    expect(texts).toContain('Блок провайдера: quota');
    expect(texts.some((text) => text.startsWith('Заблокировано '))).toBe(true);
    expect(texts).toContain('Облако снова сможет открывать окна');
  });
});

describe('settingsOutcome', () => {
  it('покрывает все исходы хаба', () => {
    expect(settingsOutcome('allowed')).toMatchObject({ word: 'применено', tone: 'done' });
    expect(settingsOutcome('applied')).toMatchObject({ word: 'применено', tone: 'done' });
    expect(settingsOutcome('declined')).toMatchObject({ word: 'отклонено', tone: 'danger' });
    expect(settingsOutcome('setting_changed')).toMatchObject({ word: 'настройка изменилась', tone: 'warning' });
    expect(settingsOutcome('expired')).toMatchObject({ word: 'истекло', tone: 'quiet' });
    expect(settingsOutcome('invalid_value').word).toContain('некоррект');
    expect(settingsOutcome('invalid_payload').word).toContain('неверн');
    expect(settingsOutcome('job_failed').word).toContain('сбой');
    expect(settingsOutcome('conversation_trashed').word).toContain('удален');
    expect(settingsOutcome('not_applied').word).toContain('не применено');
    expect(settingsOutcome('something_new').word).toBeTruthy();
    expect(settingsOutcome(undefined).word).toBeTruthy();
  });
});

describe('opencode_catalog', () => {
  const local = { providers: ['openrouter'], provider_models: {}, only_free: false, default_model: null };
  const payload = (extra: Record<string, unknown>) => ({
    setting: 'opencode_catalog',
    machine_id: '00000000-0000-0000-0000-000000000001',
    machine_name: 'workstation',
    before: null,
    local,
    after: { providers: ['openrouter'], provider_models: { openrouter: ['*:free'] }, only_free: true, default_model: null },
    models_before: 214,
    models_after: 12,
    reason: 'только бесплатные',
    base_revision: 3,
    ...extra
  });

  it('показывает машину, было → станет и число моделей', () => {
    const view = settingsChangeView(payload({}));
    expect(view.title).toBe('Модели OpenCode');
    expect(view.lines.map((line) => line.text)).toEqual([
      'Машина workstation',
      'Моделей: 214 → 12',
      'Только бесплатные: нет → да',
      'Фильтр openrouter: все модели → *:free'
    ]);
  });

  it('провайдеры и модель по умолчанию', () => {
    const view = settingsChangeView(
      payload({
        before: { ...local, providers: ['openrouter', 'anthropic'], default_model: 'anthropic/claude' },
        after: { ...local, providers: ['openrouter', 'groq'] },
        models_after: null
      })
    );
    expect(view.lines.map((line) => line.text)).toEqual([
      'Машина workstation',
      'Моделей станет неизвестно: машина не на связи',
      'Провайдер anthropic убран',
      'Провайдер groq добавлен',
      'Модель по умолчанию: anthropic/claude → по выбору OpenCode'
    ]);
  });

  it('сброс возвращает значения worker.toml', () => {
    const view = settingsChangeView(
      payload({ before: { ...local, only_free: true }, after: null, models_before: 1, models_after: 214 })
    );
    expect(view.lines.map((line) => line.text)).toEqual([
      'Машина workstation',
      'Моделей: 1 → 214',
      'Настройка из приложения снимается: действуют значения worker.toml',
      'Только бесплатные: да → нет'
    ]);
  });

  it('без значений worker.toml перечисляет новое целиком', () => {
    const view = settingsChangeView(payload({ local: null, models_before: null, models_after: null }));
    expect(view.lines.map((line) => line.text)).toEqual([
      'Машина workstation',
      'Моделей станет неизвестно: машина не на связи',
      'Провайдер openrouter добавлен',
      'Только бесплатные: нет → да',
      'Фильтр openrouter: все модели → *:free'
    ]);
  });
});
