import { icons, type IconName } from '../../ui/icons.js';
import type {
  DilAttributeValue,
  DilCard,
  DilCondition,
  DilElement,
  DilNode
} from './types.js';

export const AGENT_TAG = 'От агента';
export const CARD_LABEL = 'Карточка от агента';
export const FORM_PREVIEW_NOTE = 'Предпросмотр формы: без отправки';

const ALIGNS = new Set(['start', 'center', 'end']);
const JUSTIFIES = new Set(['start', 'center', 'end', 'between', 'around']);
const SIZES = new Set(['xs', 'sm', 'md', 'lg', 'xl', '2xl']);
const WEIGHTS = new Set(['normal', 'medium', 'semibold', 'bold']);
const COLORS = new Set([
  'default',
  'muted',
  'subtle',
  'accent',
  'success',
  'warning',
  'danger',
  'info'
]);

export function attrValue(element: DilElement, name: string): DilAttributeValue | undefined {
  return element.attrs.find((attr) => attr.name === name)?.value;
}

export function stringAttr(element: DilElement, name: string): string | undefined {
  const value = attrValue(element, name);
  return value?.kind === 'string' ? value.value : undefined;
}

export function numberAttr(element: DilElement, name: string): number | undefined {
  const value = attrValue(element, name);
  return value?.kind === 'number' && Number.isFinite(value.value) ? value.value : undefined;
}

export function boolAttr(element: DilElement, name: string): boolean {
  return attrValue(element, name)?.kind === 'boolean';
}

/** Начальные значения объявлений: только строки, без исполнения выражений. */
export function stateDefaults(card: DilCard): ReadonlyMap<string, string> {
  return new Map(card.declarations.map((declaration) => [declaration.name, declaration.initial]));
}

export function conditionHolds(
  condition: DilCondition,
  state: ReadonlyMap<string, string>
): boolean {
  const value = state.get(condition.variable);
  return value !== undefined && value === condition.literal;
}

/** Число шагов DIL (1 шаг = 4 px) в безопасных пределах. */
export function spacing(value: number | undefined, max = 16): string {
  if (value === undefined || !Number.isFinite(value)) return '0';
  return String(Math.min(max, Math.max(0, Math.round(value))));
}

/** Рамка есть у коробки с границей или видимой подложкой. */
export function hasFrame(element: DilElement): boolean {
  return boolAttr(element, 'border') || backgroundClass(stringAttr(element, 'background')) !== '';
}

/** Рамка без атрибута padding получает собственный отступ: два шага, --s4, в пределах предела глубины. */
const DEFAULT_FRAME_PADDING = 2;

/** Глубокие вложения не должны съедать ширину телефона отступами. */
export function padding(value: number | undefined, depth: number, framed = false): string {
  // Явный ноль и явные значения сохраняются; вложенной рамке тоже нужен зазор от скругления.
  const chosen = value === undefined && framed ? DEFAULT_FRAME_PADDING : value;
  // Сумма отступов по всем уровням не выше 28 px на сторону: 16 + 8 + 4.
  const cap = depth <= 0 ? 4 : depth === 1 ? 2 : depth === 2 ? 1 : 0;
  return spacing(chosen, cap);
}

export function gap(value: number | undefined): string {
  return spacing(value, 16);
}

export function gridColumns(element: DilElement): number {
  const value = numberAttr(element, 'columns') ?? numberAttr(element, 'cols') ?? 1;
  return Math.min(12, Math.max(1, Math.round(value)));
}

export function gridSpan(element: DilElement): number {
  const value = numberAttr(element, 'span') ?? 1;
  return Math.min(12, Math.max(1, Math.round(value)));
}

export function colorClass(value: string | undefined): string {
  return value && COLORS.has(value) ? `ink-${value}` : '';
}

export function alignClass(value: string | undefined): string {
  return value && ALIGNS.has(value) ? `align-${value}` : '';
}

export function rowAlignClass(value: string | undefined): string {
  return value && ALIGNS.has(value) ? `row-align-${value}` : '';
}

export function rowJustifyClass(value: string | undefined): string {
  return value && JUSTIFIES.has(value) ? `row-justify-${value}` : '';
}

export function sizeClass(value: string | undefined): string {
  return value && SIZES.has(value) ? `size-${value}` : '';
}

export function weightClass(value: string | undefined): string {
  return value && WEIGHTS.has(value) ? `weight-${value}` : '';
}

const BACKGROUNDS: Readonly<Record<string, string>> = {
  surface: 'bg-surface',
  'surface-secondary': 'bg-secondary',
  'surface-muted': 'bg-muted',
  'surface-accent': 'bg-accent-soft',
  'surface-success': 'bg-success-soft',
  'surface-warning': 'bg-warning-soft',
  'surface-danger': 'bg-danger-soft',
  transparent: '',
  none: ''
};

function ownValue<T>(record: Readonly<Record<string, T>>, key: string): T | undefined {
  return Object.prototype.hasOwnProperty.call(record, key) ? record[key] : undefined;
}

export function backgroundClass(value: string | undefined): string {
  if (!value) return '';
  return ownValue(BACKGROUNDS, value) ?? '';
}

const RADII: Readonly<Record<string, string>> = {
  none: 'radius-none',
  sm: 'radius-sm',
  md: 'radius-md',
  lg: 'radius-lg',
  full: 'radius-full'
};

export function radiusClass(value: string | undefined): string {
  if (!value) return '';
  return ownValue(RADII, value) ?? '';
}

export function badgeVariant(value: string | undefined): 'solid' | 'soft' | 'outline' | 'ghost' {
  switch (value) {
    case 'solid':
    case 'primary':
      return 'solid';
    case 'outline':
      return 'outline';
    case 'ghost':
      return 'ghost';
    default:
      return 'soft';
  }
}

export function plainText(nodes: readonly DilNode[]): string {
  return nodes
    .map((node) => {
      if (node.kind === 'text') return node.text;
      if (node.kind === 'element') return plainText(node.children);
      return '';
    })
    .join('');
}

export function numericText(text: string): boolean {
  return /\d/.test(text);
}

/** Повторная проверка viewBox: данные могли прийти и не из парсера. */
export function safeViewBox(element: DilElement): string | null {
  const value = stringAttr(element, 'viewBox');
  return value && /^0 0 [1-9]\d{0,3} [1-9]\d{0,3}$/.test(value) ? value : null;
}

export function svgNumber(
  element: DilElement,
  name: string,
  min = -4096,
  max = 4096
): number | undefined {
  const value = numberAttr(element, name);
  if (value === undefined) return undefined;
  return Math.min(max, Math.max(min, value));
}

export type SvgPaint =
  | { readonly kind: 'token'; readonly token: string }
  | { readonly kind: 'none' }
  | { readonly kind: 'currentColor' }
  | { readonly kind: 'rgb'; readonly css: string };

export function svgPaint(element: DilElement, name: 'fill' | 'stroke'): SvgPaint | null {
  const value = attrValue(element, name);
  if (!value) return null;
  if (value.kind === 'string') {
    if (value.value === 'none') return { kind: 'none' };
    return COLORS.has(value.value) ? { kind: 'token', token: value.value } : null;
  }
  if (value.kind === 'currentColor') return { kind: 'currentColor' };
  if (value.kind === 'rgb') {
    const rgb = value.value;
    if (!Number.isInteger(rgb) || rgb < 0 || rgb > 0xffffff) return null;
    return { kind: 'rgb', css: `#${rgb.toString(16).padStart(6, '0')}` };
  }
  return null;
}

export function svgPaintClass(
  paint: SvgPaint | null,
  property: 'fill' | 'stroke'
): string {
  if (!paint) return '';
  if (paint.kind === 'none') return `${property}-none`;
  if (paint.kind === 'currentColor') return `${property}-current`;
  if (paint.kind === 'rgb') return `${property}-rgb`;
  return `${property}-${paint.token}`;
}

export function svgPaintStyle(
  fill: SvgPaint | null,
  stroke: SvgPaint | null = null
): string | undefined {
  const parts: string[] = [];
  if (fill?.kind === 'rgb') parts.push(`--dil-fill: ${fill.css}`);
  if (stroke?.kind === 'rgb') parts.push(`--dil-stroke: ${stroke.css}`);
  return parts.length > 0 ? parts.join('; ') : undefined;
}

export function svgTextStyle(
  fill: SvgPaint | null,
  fontSize: number | undefined
): string | undefined {
  const parts: string[] = [];
  if (fill?.kind === 'rgb') parts.push(`--dil-fill: ${fill.css}`);
  if (
    fontSize !== undefined &&
    Number.isInteger(fontSize) &&
    fontSize >= 1 &&
    fontSize <= 256
  ) {
    parts.push(`font-size: ${fontSize}px`);
  }
  return parts.length > 0 ? parts.join('; ') : undefined;
}

export function svgHasLiteralColor(element: DilElement): boolean {
  const visit = (node: DilNode): boolean => {
    if (node.kind === 'text') return false;
    if (node.kind === 'conditional') {
      return (
        node.consequent.some(visit) ||
        node.alternate.some(visit)
      );
    }
    if (
      svgPaint(node, 'fill')?.kind === 'rgb' ||
      svgPaint(node, 'stroke')?.kind === 'rgb'
    ) {
      return true;
    }
    return node.children.some(visit);
  };
  return element.children.some(visit);
}

export function svgAccessibleLabel(element: DilElement): string {
  const labels: string[] = [];
  const visit = (node: DilNode): void => {
    if (node.kind === 'text') return;
    if (node.kind === 'conditional') {
      for (const child of node.consequent) visit(child);
      for (const child of node.alternate) visit(child);
      return;
    }
    if (node.tag === 'text') {
      const label = plainText(node.children).trim();
      if (label) labels.push(label);
      return;
    }
    for (const child of node.children) visit(child);
  };
  for (const child of element.children) visit(child);
  return labels.length > 0 ? `Схема: ${labels.join(' · ')}` : 'Схема';
}

export function svgTextAnchor(element: DilElement): string | undefined {
  const value = stringAttr(element, 'text-anchor');
  return value === 'start' || value === 'middle' || value === 'end' ? value : undefined;
}

export function svgPoints(element: DilElement): string | null {
  const value = stringAttr(element, 'points');
  if (!value) return null;
  const tokens = value.trim().split(/[\s,]+/);
  if (!tokens.length || tokens.length % 2 !== 0 || tokens.length / 2 > 128) return null;
  for (const token of tokens) {
    if (!/^-?(?:0|[1-9]\d*)(?:\.\d+)?$/.test(token)) return null;
    if (Math.abs(Number(token)) > 4096) return null;
  }
  return tokens.join(' ');
}

export function svgMaxWidth(element: DilElement): string | undefined {
  const value = svgNumber(element, 'width', 1, 4096);
  return value === undefined ? undefined : `${value}px`;
}

export function svgMaxHeight(element: DilElement): string | undefined {
  const value = svgNumber(element, 'height', 1, 4096);
  return value === undefined ? undefined : `${value}px`;
}

type IconEntry = { readonly key: IconName; readonly label: string } | { readonly path: string; readonly label: string };

/** Разрешённые значки по именам DIL; всё остальное — нейтральный текстовый запас. */
const ICON_ALLOWLIST: Readonly<Record<string, IconEntry>> = {
  'arrow-down': { key: 'down', label: 'Стрелка вниз' },
  'arrow-up': { key: 'up', label: 'Стрелка вверх' },
  'arrow-right': { key: 'arrowRight', label: 'Стрелка вправо' },
  'chevron-down': { key: 'down', label: 'Раскрыть' },
  'chevron-up': { key: 'up', label: 'Свернуть' },
  'chevron-right': { key: 'chevron', label: 'Вперёд' },
  check: { path: 'M20 6 9 17l-5-5', label: 'Готово' },
  close: { key: 'close', label: 'Закрыть' },
  info: { key: 'info', label: 'Сведения' },
  warning: { key: 'warning', label: 'Предупреждение' },
  clock: { key: 'clock', label: 'Время' },
  server: { key: 'server', label: 'Сервер' },
  shield: { key: 'shield', label: 'Защита' },
  star: { key: 'star', label: 'Звезда' },
  heart: { key: 'heart', label: 'Сердце' },
  user: { key: 'user', label: 'Пользователь' },
  users: { key: 'users', label: 'Пользователи' },
  folder: { key: 'folder', label: 'Папка' },
  doc: { key: 'doc', label: 'Документ' },
  code: { key: 'code', label: 'Код' },
  play: { key: 'play', label: 'Запуск' },
  stop: { key: 'stop', label: 'Стоп' },
  rocket: { key: 'rocket', label: 'Ракета' },
  book: { key: 'book', label: 'Книга' },
  brain: { key: 'brain', label: 'Мозг' },
  globe: { key: 'globe', label: 'Глобус' },
  wifi: { key: 'wifi', label: 'Сеть' },
  'wifi-off': { key: 'wifiOff', label: 'Нет сети' },
  download: { key: 'download', label: 'Скачать' },
  search: { key: 'search', label: 'Поиск' },
  settings: { key: 'settings', label: 'Настройки' },
  home: { key: 'home', label: 'Дом' },
  chat: { key: 'chats', label: 'Чат' },
  list: { key: 'list', label: 'Список' },
  gauge: { key: 'gauge', label: 'Показатель' },
  hammer: { key: 'hammer', label: 'Инструмент' },
  wrench: { key: 'wrench', label: 'Настройка' },
  flask: { key: 'flask', label: 'Эксперимент' },
  bookmark: { key: 'bookmark', label: 'Закладка' },
  retry: { key: 'retry', label: 'Повторить' },
  alarm: { key: 'alarm', label: 'Будильник' },
  bell: { key: 'bell', label: 'Уведомление' },
  pin: { key: 'pin', label: 'Закрепить' }
};

export interface DilIcon {
  readonly path: string;
  readonly label: string;
}

export function iconByName(name: string | undefined): DilIcon | null {
  if (!name) return null;
  const entry = ownValue(ICON_ALLOWLIST, name);
  if (!entry) return null;
  if ('path' in entry) return entry;
  return { path: icons[entry.key], label: entry.label };
}
