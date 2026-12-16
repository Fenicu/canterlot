import { describe, expect, it } from 'vitest';
import {
  SETTINGS_CATEGORIES,
  SETTINGS_GROUPS,
  categoryHref,
  settingsCategory,
  settingsGroups
} from '#lib/screens/settings/settingsNav.js';

describe('settingsCategory', () => {
  it('opens the requested category on any layout', () => {
    expect(settingsCategory('routing', 'desktop')).toBe('routing');
    expect(settingsCategory('security', 'phone')).toBe('security');
  });

  it('opens appearance on the desktop and the category list on the phone without a choice', () => {
    expect(settingsCategory(null, 'desktop')).toBe('appearance');
    expect(settingsCategory(null, 'phone')).toBeNull();
    expect(settingsCategory(null, 'tablet')).toBeNull();
  });

  it('treats an unknown category as no choice', () => {
    expect(settingsCategory('nope', 'desktop')).toBe('appearance');
    expect(settingsCategory('nope', 'phone')).toBeNull();
  });
});

describe('SETTINGS_CATEGORIES', () => {
  it('lists the sections in order with their addresses', () => {
    expect(SETTINGS_CATEGORIES.map((entry) => entry.title)).toEqual(['Внешний вид', 'Главный экран', 'Ввод и чтение', 'Лимиты и делегирование', 'Облако', 'Маршрутизация', 'Расписание', 'Память', 'Вход и безопасность', 'Приложение', 'Обновления и модели']);
    expect(SETTINGS_CATEGORIES.map((entry) => entry.id)).toContain('updates');
    expect(categoryHref('input')).toBe('/settings?c=input');
  });

  it('keeps a truthful hint, an icon and search aliases for every section', () => {
    for (const entry of SETTINGS_CATEGORIES) {
      expect(entry.title.trim(), entry.id).not.toBe('');
      expect(entry.hint.trim(), entry.id).not.toBe('');
      expect(entry.icon, entry.id).toBeTruthy();
      expect(entry.aliases.length, entry.id).toBeGreaterThan(0);
    }
  });
});

describe('SETTINGS_GROUPS', () => {
  const expected = [
    { title: 'Агенты и расходы', categories: ['limits', 'routing', 'cloud'] },
    { title: 'Автоматизация и память', categories: ['schedules', 'memory'] },
    { title: 'Интерфейс', categories: ['appearance', 'input', 'home'] },
    { title: 'Приложение и доступ', categories: ['security', 'app', 'updates'] }
  ];

  it('groups the sections in the approved order', () => {
    expect(SETTINGS_GROUPS.map((group) => ({ title: group.title, categories: [...group.categories] }))).toEqual(expected);
  });

  it('shows every category id exactly once across the groups', () => {
    const grouped = SETTINGS_GROUPS.flatMap((group) => [...group.categories]);
    expect(grouped).toHaveLength(SETTINGS_CATEGORIES.length);
    expect(new Set(grouped).size).toBe(SETTINGS_CATEGORIES.length);
    expect([...grouped].sort()).toEqual(SETTINGS_CATEGORIES.map((entry) => entry.id).sort());
  });
});

describe('settingsGroups', () => {
  const ids = (query: string) => settingsGroups(query).flatMap((group) => group.hits.map((hit) => hit.entry.id));
  const hit = (query: string, id: string) =>
    settingsGroups(query).flatMap((group) => group.hits).find((item) => item.entry.id === id);

  it('returns all groups in display order for an empty or blank query without match context', () => {
    for (const query of ['', '   ', '\t\n']) {
      expect(settingsGroups(query).map((group) => ({
        title: group.title,
        ids: group.hits.map((item) => item.entry.id),
        contexts: group.hits.map((item) => item.context)
      }))).toEqual([
        { title: 'Агенты и расходы', ids: ['limits', 'routing', 'cloud'], contexts: [null, null, null] },
        { title: 'Автоматизация и память', ids: ['schedules', 'memory'], contexts: [null, null] },
        { title: 'Интерфейс', ids: ['appearance', 'input', 'home'], contexts: [null, null, null] },
        { title: 'Приложение и доступ', ids: ['security', 'app', 'updates'], contexts: [null, null, null] }
      ]);
    }
  });

  it('finds sections by meaningful nested actions, not only by their titles', () => {
    const cases: [string, string][] = [
      ['оплата', 'limits'],
      ['оплата подписок', 'limits'],
      ['белый список', 'limits'],
      ['white list', 'limits'],
      ['усыпление', 'limits'],
      ['история лимитов', 'limits'],
      ['источники', 'limits'],
      ['источники лимитов', 'limits'],
      ['аккаунты', 'limits'],
      ['подписки', 'limits'],
      ['привязки', 'limits'],
      ['pi', 'limits'],
      ['chatgpt', 'limits'],
      ['opencode go', 'limits'],
      ['cron', 'schedules'],
      ['расписание', 'schedules'],
      ['версия', 'app'],
      ['установить приложение', 'app'],
      ['подсказки', 'input'],
      ['диктовка', 'input'],
      ['заготовки', 'input'],
      ['рассуждения', 'input'],
      ['маршрутизация', 'routing'],
      ['модели', 'routing'],
      ['бюджет', 'cloud'],
      ['профили', 'cloud'],
      ['модели', 'updates'],
      ['лента обновлений', 'updates'],
      ['ключи', 'security'],
      ['passkeys', 'security'],
      ['пароль', 'security'],
      ['встроенная память claude', 'memory'],
      ['тема', 'appearance']
    ];
    for (const [query, id] of cases) {
      expect(ids(query), `«${query}» должен находить ${id}`).toContain(id);
    }
  });

  it.each(['QR', 'Сканировать код', 'сеансы'])('finds the sign-in section by «%s»', (query) => {
    expect(ids(query)).toEqual(['security']);
  });

  it('ignores case, extra spaces and ё when matching', () => {
    expect(ids('  ОПЛАТА  ')).toContain('limits');
    expect(ids('тёмная   тема')).toContain('appearance');
    expect(ids('ТЕМНАЯ ТЕМА')).toContain('appearance');
    expect(ids('  CRON ')).toContain('schedules');
    expect(ids('  БЕЛЫЙ   СПИСОК ')).toEqual(['limits']);
  });

  it('shows visible context for a nested alias that is not obvious from title and hint', () => {
    expect(hit('белый список', 'limits')?.context).toContain('белый список');
    expect(hit('версия', 'app')?.context).toContain('версия');
    expect(hit('cron', 'schedules')?.context).toBeNull();
  });

  it('omits empty groups and returns nothing for no matches', () => {
    const found = settingsGroups('белый список');
    expect(found).toHaveLength(1);
    expect(found[0]?.title).toBe('Агенты и расходы');
    expect(found.every((group) => group.hits.length > 0)).toBe(true);
    expect(settingsGroups('нет такого раздела')).toEqual([]);
    expect(settingsGroups('белый облако')).toEqual([]);
  });

  it('keeps result order and returns every matching section once', () => {
    const models = settingsGroups('модели');
    expect(models.map((group) => group.title)).toEqual(['Агенты и расходы', 'Приложение и доступ']);
    expect(models.flatMap((group) => group.hits.map((item) => item.entry.id))).toEqual(['routing', 'updates']);
    for (const query of ['', 'оплата', 'белый список', 'модели', 'нет такого']) {
      const found = ids(query);
      expect(new Set(found).size, query).toBe(found.length);
    }
  });

  it('searches only static labels and aliases, never user values or state', () => {
    expect(ids('owner')).toEqual([]);
    expect(ids('workstation')).toEqual([]);
    const before = SETTINGS_CATEGORIES.map((entry) => ({ ...entry, aliases: [...entry.aliases] }));
    settingsGroups('оплата');
    settingsGroups('белый список');
    expect(SETTINGS_CATEGORIES).toEqual(before);
    expect(categoryHref('limits')).toBe('/settings?c=limits');
  });
});
