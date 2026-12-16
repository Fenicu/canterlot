import type { LayoutMode } from '#lib/shell/layout.js';
import type { IconName } from '#lib/ui/icons.js';

export type SettingsCategory =
  | 'appearance'
  | 'home'
  | 'input'
  | 'limits'
  | 'cloud'
  | 'routing'
  | 'schedules'
  | 'memory'
  | 'security'
  | 'app'
  | 'updates';

export interface SettingsCategoryEntry {
  readonly id: SettingsCategory;
  readonly title: string;
  readonly hint: string;
  readonly icon: IconName;
  /** Поисковые синонимы из действий самого раздела, а не значения владельца. */
  readonly aliases: readonly string[];
}

export interface SettingsGroupEntry {
  readonly id: 'agents' | 'automation' | 'interface' | 'access';
  readonly title: string;
  readonly categories: readonly SettingsCategory[];
}

/**
 * Разделы настроек по порядку исторического списка; адрес раздела — `/settings?c=<id>`.
 * Показ в индексе задаёт SETTINGS_GROUPS: прежний порядок определений сохранён отдельно.
 */
export const SETTINGS_CATEGORIES = [
  {
    id: 'appearance',
    title: 'Внешний вид',
    hint: 'Режим, тема, анимации',
    icon: 'sun',
    aliases: ['тема', 'палитра', 'цвета', 'тёмная тема', 'светлая тема', 'режим', 'анимации', 'скорость анимаций', 'оформление']
  },
  {
    id: 'home',
    title: 'Главный экран',
    hint: 'Вид лимитов, подписки, напоминания',
    icon: 'home',
    aliases: ['главный экран', 'лимиты на главном', 'подписки', 'напоминания', 'строки под лимитами', 'названия подписок', 'скрыть лимиты']
  },
  {
    id: 'input',
    title: 'Ввод и чтение',
    hint: 'Enter, подсказки, рассуждения',
    icon: 'chats',
    aliases: ['enter', 'отправка', 'новая строка', 'подсказки', 'подсказки следующего сообщения', 'рассуждения', 'диктовка', 'распознавание речи', 'словарь замен', 'заготовки', 'сниппеты', 'напоминания агента', 'продолжение после ошибки', 'pi', 'codex', 'opencode']
  },
  {
    id: 'limits',
    title: 'Лимиты и делегирование',
    hint: 'Пороги, резерв, оплата, запуск без вопроса',
    icon: 'gauge',
    aliases: ['лимиты', 'пороги', 'резерв', 'оплата', 'оплата подписок', 'биллинг', 'провайдер', 'делегирование', 'белый список', 'white list', 'whitelist', 'запуск без вопроса', 'история лимитов', 'усыпление', 'простаивающие сессии', 'hibernate', 'предупреждения о лимитах', 'источники', 'источники лимитов', 'аккаунты', 'подписки', 'привязки', 'pi', 'chatgpt', 'opencode go', 'opencode-go']
  },
  {
    id: 'cloud',
    title: 'Облако',
    hint: 'Бюджет, автоматический режим, профили',
    icon: 'server',
    aliases: ['облако', 'бюджет', 'расходы', 'автоматический режим', 'профили', 'облачные окна', 'стоимость', 'окна']
  },
  {
    id: 'routing',
    title: 'Маршрутизация',
    hint: 'Кого брать для каждого типа задачи',
    icon: 'branch',
    aliases: ['маршрутизация', 'маршрут', 'типы задач', 'исполнители', 'модели', 'модели без лимитов', 'кандидаты', 'пороги провайдеров', 'параллельность', 'неизвестные лимиты', 'страж машины', 'проверить', 'routing', 'выбор исполнителя']
  },
  {
    id: 'schedules',
    title: 'Расписание',
    hint: 'Повторяющиеся запуски по cron',
    icon: 'clock',
    aliases: ['расписание', 'cron', 'крон', 'периодические запуски', 'повторяющиеся запуски', 'задачи по расписанию', 'запуск по времени', 'таймер', 'расписания']
  },
  {
    id: 'memory',
    title: 'Память',
    hint: 'Общая память агентов, личное и рабочее',
    icon: 'brain',
    aliases: ['память', 'личное', 'рабочее', 'общая память', 'встроенная память claude', 'claude memory', 'записи памяти', 'память агентов', 'поиск по памяти']
  },
  {
    id: 'security',
    title: 'Вход и безопасность',
    hint: 'Подключение, сеансы, ключи, выход',
    icon: 'shield',
    aliases: ['вход', 'безопасность', 'подключение', 'сеансы', 'Сканировать код', 'QR', 'ключи', 'ключи доступа', 'passkeys', 'пароль', 'выход', 'выйти', 'очистить данные', 'логин', 'синхронизация', 'связь с хабом', 'устройство']
  },
  {
    id: 'app',
    title: 'Приложение',
    hint: 'Версии, обновления, установка',
    icon: 'download',
    aliases: ['приложение', 'версия приложения', 'обновление приложения', 'установка', 'установить приложение', 'pwa', 'проверить обновления', 'обновить приложение', 'история изменений', 'машины', 'docker', 'compose']
  },
  {
    id: 'updates',
    title: 'Обновления и модели',
    hint: 'Лента CLI и каталогов моделей',
    icon: 'list',
    aliases: ['обновления', 'модели', 'лента', 'лента обновлений', 'каталог моделей', 'каталоги моделей', 'cli', 'события', 'модели добавлены', 'модели убраны']
  }
] as const satisfies readonly SettingsCategoryEntry[];

/** Порядок групп и разделов в индексе настроек; заголовки не кликабельны и не добавляют уровень. */
export const SETTINGS_GROUPS = [
  { id: 'agents', title: 'Агенты и расходы', categories: ['limits', 'routing', 'cloud'] },
  { id: 'automation', title: 'Автоматизация и память', categories: ['schedules', 'memory'] },
  { id: 'interface', title: 'Интерфейс', categories: ['appearance', 'input', 'home'] },
  { id: 'access', title: 'Приложение и доступ', categories: ['security', 'app', 'updates'] }
] as const satisfies readonly SettingsGroupEntry[];

export interface SettingsHit {
  entry: SettingsCategoryEntry;
  /** Короткая подсказка для вложенного совпадения, которого не видно в названии и подписи. */
  context: string | null;
}

export interface SettingsGroupHits {
  id: SettingsGroupEntry['id'];
  title: string;
  hits: SettingsHit[];
}

const entries = new Map<string, SettingsCategoryEntry>(SETTINGS_CATEGORIES.map((entry) => [entry.id, entry]));

function normalize(value: string): string {
  return value.toLocaleLowerCase('ru-RU').replace(/ё/g, 'е').replace(/\s+/g, ' ').trim();
}

/**
 * Поиск по статическим названиям, подписям и синонимам разделов.
 * Пустой запрос возвращает все группы; группы без совпадений не попадают в ответ.
 */
export function settingsGroups(query: string): SettingsGroupHits[] {
  const tokens = normalize(query).split(' ').filter(Boolean);
  const groups: SettingsGroupHits[] = [];
  for (const group of SETTINGS_GROUPS) {
    const hits: SettingsHit[] = [];
    for (const id of group.categories) {
      const entry = entries.get(id)!;
      if (tokens.length === 0) {
        hits.push({ entry, context: null });
        continue;
      }
      const visible = normalize(`${entry.title} ${entry.hint}`);
      const haystack = normalize(`${entry.title} ${entry.hint} ${entry.aliases.join(' ')}`);
      if (!tokens.every((token) => haystack.includes(token))) continue;
      const matched = entry.aliases
        .filter((alias) => {
          const normalized = normalize(alias);
          return tokens.some((token) => normalized.includes(token)) && !visible.includes(normalized);
        })
        .map((alias) => alias.trim())
        .filter((alias, index, list) => list.indexOf(alias) === index)
        .sort((a, b) => a.length - b.length);
      hits.push({ entry, context: matched.length > 0 ? matched.slice(0, 2).join(', ') : null });
    }
    if (hits.length > 0) groups.push({ id: group.id, title: group.title, hits });
  }
  return groups;
}

/**
 * Открытый раздел: запрошенный, если он есть; без выбора стол открывает первый раздел
 * рядом со списком, а телефон и планшет показывают сам список разделов.
 */
export function settingsCategory(requested: string | null, layout: LayoutMode): SettingsCategory | null {
  const known = SETTINGS_CATEGORIES.find((entry) => entry.id === requested);
  if (known) return known.id;
  return layout === 'desktop' ? 'appearance' : null;
}

export function categoryHref(id: SettingsCategory): `/settings?c=${SettingsCategory}` {
  return `/settings?c=${id}`;
}
