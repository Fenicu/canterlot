/**
 * Контракт ограниченного разбора DIL. Данные здесь только описывают разметку:
 * ни одно значение не исполняется, не превращается в CSS и не попадает в HTML
 * без отдельного разрешённого рендера.
 */

export type DilPartKind = 'markdown' | 'card' | 'literal' | 'pending';

export interface DilDocument {
  /** Исходный текст без преобразований. */
  readonly source: string;
  readonly final: boolean;
  /** Участки идут по порядку и покрывают `source` без пропусков. */
  readonly parts: readonly DilPart[];
}

export type DilPart = DilMarkdownPart | DilCardPart | DilLiteralPart | DilPendingPart;

export interface DilMarkdownPart {
  readonly kind: 'markdown';
  readonly start: number;
  readonly end: number;
  /** Уже санитизированный HTML обычного Markdown. */
  readonly html: string;
}

export interface DilCardPart {
  readonly kind: 'card';
  readonly start: number;
  readonly end: number;
  readonly card: DilCard;
}

export interface DilLiteralPart {
  readonly kind: 'literal';
  readonly start: number;
  readonly end: number;
  /** Экранированный исходник карточки: без повторного разбора и без тегов. */
  readonly html: string;
  readonly reason: DilRejectReason;
}

export interface DilPendingPart {
  readonly kind: 'pending';
  readonly start: number;
  readonly end: number;
  /** Нейтральная заглушка: экранированный исходник, без дорисованных закрытий. */
  readonly html: string;
  readonly reason: DilPendingReason;
}

export type DilPendingReason = 'incomplete';

export type DilRejectReason =
  | 'too-many-cards'
  | 'too-many-nodes'
  | 'too-deep'
  | 'too-many-attributes'
  | 'too-many-fields'
  | 'too-many-points'
  | 'unknown-tag'
  | 'unknown-attribute'
  | 'invalid-attribute'
  | 'duplicate-attribute'
  | 'duplicate-name'
  | 'duplicate-value'
  | 'unknown-condition'
  | 'invalid-declaration'
  | 'invalid-tree'
  | 'unclosed'
  | 'unexpected'
  | 'compatibility-control'
  | 'incomplete-diagram';

export interface DilCard {
  readonly root: DilElement;
  /** Объявления `{@body ...}` в порядке появления. */
  readonly declarations: readonly DilStateDeclaration[];
}

export interface DilStateDeclaration {
  readonly name: string;
  readonly setter: string;
  readonly initial: string;
  readonly key: string;
}

export type DilNode = DilElement | DilTextNode | DilConditional;

export interface DilElement {
  readonly kind: 'element';
  readonly tag: DilTag;
  readonly attrs: readonly DilAttribute[];
  readonly children: readonly DilNode[];
}

export interface DilTextNode {
  readonly kind: 'text';
  readonly text: string;
}

export interface DilConditional {
  readonly kind: 'conditional';
  readonly condition: DilCondition;
  readonly consequent: readonly DilNode[];
  readonly alternate: readonly DilNode[];
}

export interface DilCondition {
  readonly variable: string;
  readonly operator: '==' | '===';
  readonly literal: string;
}

export type DilAttributeValue =
  | { readonly kind: 'string'; readonly value: string }
  | { readonly kind: 'number'; readonly value: number }
  | { readonly kind: 'boolean'; readonly value: true }
  | { readonly kind: 'variable'; readonly name: string }
  | { readonly kind: 'handler'; readonly name: string }
  | { readonly kind: 'suggestion'; readonly template: DilTemplate }
  /** Проверенный RGB как целое 0…0xffffff; в CSS попадает только через renderer. */
  | { readonly kind: 'rgb'; readonly value: number }
  | { readonly kind: 'currentColor' };

export interface DilAttribute {
  readonly name: string;
  readonly value: DilAttributeValue;
}

/** Строка предложения: литералы и подстановки объявленных полей. */
export interface DilTemplate {
  readonly parts: readonly DilTemplatePart[];
}

export type DilTemplatePart =
  | { readonly kind: 'text'; readonly text: string }
  | { readonly kind: 'value'; readonly name: string };

export type DilTag =
  | 'box'
  | 'row'
  | 'col'
  | 'grid'
  | 'grid-item'
  | 'divider'
  | 'title'
  | 'text'
  | 'caption'
  | 'badge'
  | 'icon'
  | 'bold'
  | 'italic'
  | 'code'
  | 'CodeBlock'
  | 'radio-group'
  | 'radio'
  | 'label'
  | 'textarea'
  | 'button'
  | 'svg'
  | 'g'
  | 'circle'
  | 'rect'
  | 'line'
  | 'polyline'
  | 'polygon';

/**
 * Верхние пределы первого профиля. Источник считается по UTF-8, глубина и
 * узлы — на карточку, карточки и поля — на ответ.
 */
export const DIL_LIMITS = Object.freeze({
  maxSourceBytes: 128 * 1024,
  maxCards: 16,
  maxNodes: 1024,
  maxDepth: 24,
  maxAttributes: 24,
  maxFields: 32,
  maxFieldChars: 4096,
  maxSuggestionChars: 8192,
  maxPointsPerElement: 128,
  maxPoints: 2048
});
