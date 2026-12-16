import {
  DIL_LIMITS,
  type DilAttribute,
  type DilAttributeValue,
  type DilCard,
  type DilCondition,
  type DilConditional,
  type DilElement,
  type DilNode,
  type DilRejectReason,
  type DilStateDeclaration,
  type DilTag,
  type DilTemplate,
  type DilTemplatePart,
  type DilTextNode
} from './types';

/** Счётчики работы на весь ответ: не дают длинному потоку обойти пределы. */
export interface DilBudget {
  cards: number;
  nodes: number;
  fields: number;
  points: number;
}

export type DilCardParse =
  | { readonly status: 'card'; readonly card: DilCard }
  | { readonly status: 'reject'; readonly reason: DilRejectReason; readonly truncated: boolean };

class DilError extends Error {
  constructor(
    readonly reason: DilRejectReason,
    readonly truncated = false
  ) {
    super(reason);
  }
}

function truncated(reason: DilRejectReason): DilError {
  return new DilError(reason, true);
}

const ROOT_TAGS: ReadonlySet<string> = new Set(['box', 'row', 'col', 'grid']);

const NORMAL_TAGS: ReadonlySet<string> = new Set([
  'box',
  'row',
  'col',
  'grid',
  'grid-item',
  'divider',
  'title',
  'text',
  'caption',
  'badge',
  'icon',
  'bold',
  'italic',
  'code',
  'CodeBlock',
  'radio-group',
  'radio',
  'label',
  'textarea',
  'button',
  'svg'
]);

const SVG_CHILD_TAGS: ReadonlySet<string> = new Set([
  'g',
  'circle',
  'rect',
  'line',
  'polyline',
  'polygon',
  'text'
]);

const ALL_TAGS: ReadonlySet<string> = new Set([...NORMAL_TAGS, ...SVG_CHILD_TAGS]);

const VOID_TAGS: ReadonlySet<string> = new Set(['divider', 'textarea', 'icon']);
const FIELD_TAGS: ReadonlySet<string> = new Set(['radio', 'textarea', 'button']);
const CONTROL_TAGS: ReadonlySet<string> = new Set(['radio-group', 'radio', 'textarea', 'button']);
const STRUCTURAL_TAGS: ReadonlySet<string> = new Set(['box', 'row', 'col', 'grid', 'grid-item']);
const INLINE_TAGS: ReadonlySet<string> = new Set(['text', 'bold', 'italic', 'code', 'icon', 'badge']);
const GRID_CHILD_TAGS: ReadonlySet<string> = new Set(['grid-item']);
const RADIO_GROUP_CHILD_TAGS: ReadonlySet<string> = new Set(['radio']);
const SVG_VOID_TAGS: ReadonlySet<string> = new Set(['circle', 'rect', 'line', 'polyline', 'polygon']);

const COLOR_VALUES = ['default', 'muted', 'subtle', 'accent', 'success', 'warning', 'danger', 'info'] as const;
const ALIGN_VALUES = ['start', 'center', 'end'] as const;
const JUSTIFY_VALUES = ['start', 'center', 'end', 'between', 'around'] as const;
const SIZE_VALUES = ['xs', 'sm', 'md', 'lg', 'xl'] as const;
const SIZE_VALUES_2XL = [...SIZE_VALUES, '2xl'] as const;
const WEIGHT_VALUES = ['normal', 'medium', 'semibold', 'bold'] as const;
const VARIANT_VALUES = ['solid', 'soft', 'outline', 'primary', 'secondary', 'ghost'] as const;
const DIRECTION_VALUES = ['row', 'col'] as const;
const TEXT_ANCHOR_VALUES = ['start', 'middle', 'end'] as const;
const ORIENTATION_VALUES = ['horizontal', 'vertical'] as const;
const BACKGROUND_VALUES = [
  'surface',
  'surface-secondary',
  'surface-muted',
  'surface-accent',
  'surface-success',
  'surface-warning',
  'surface-danger',
  'transparent',
  'none'
] as const;
const RADIUS_VALUES = ['none', 'sm', 'md', 'lg', 'full'] as const;

type AttrKind = 'string' | 'number' | 'boolean' | 'variable' | 'handler' | 'suggestion' | 'points' | 'paint';

interface AttrSpec {
  readonly kind: AttrKind;
  readonly values?: readonly string[];
  readonly min?: number;
  readonly max?: number;
  readonly pattern?: RegExp;
}

const numberSpec = (min: number, max: number): AttrSpec => ({ kind: 'number', min, max });
const stringSpec = (values: readonly string[]): AttrSpec => ({ kind: 'string', values });
const patternSpec = (pattern: RegExp): AttrSpec => ({ kind: 'string', pattern });
const paintSpec = (): AttrSpec => ({ kind: 'paint' });
const HEX_PAINT_RE = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/;

const COLOR = stringSpec(COLOR_VALUES);
const FILL = paintSpec();
const STROKE = paintSpec();
const COLOR_SET = new Set<string>(COLOR_VALUES);

const TAG_ATTRS: Readonly<Record<DilTag, Readonly<Record<string, AttrSpec>>>> = {
  box: {
    gap: numberSpec(0, 64),
    padding: numberSpec(0, 64),
    align: stringSpec(ALIGN_VALUES),
    justify: stringSpec(JUSTIFY_VALUES),
    wrap: { kind: 'boolean' },
    border: { kind: 'boolean' },
    color: COLOR,
    background: stringSpec(BACKGROUND_VALUES),
    radius: stringSpec(RADIUS_VALUES)
  },
  row: {
    gap: numberSpec(0, 64),
    padding: numberSpec(0, 64),
    align: stringSpec(ALIGN_VALUES),
    justify: stringSpec(JUSTIFY_VALUES),
    wrap: { kind: 'boolean' }
  },
  col: {
    gap: numberSpec(0, 64),
    padding: numberSpec(0, 64),
    align: stringSpec(ALIGN_VALUES),
    justify: stringSpec(JUSTIFY_VALUES)
  },
  grid: {
    cols: numberSpec(1, 12),
    columns: numberSpec(1, 12),
    gap: numberSpec(0, 64),
    padding: numberSpec(0, 64)
  },
  'grid-item': {
    span: numberSpec(1, 12)
  },
  divider: {
    orientation: stringSpec(ORIENTATION_VALUES)
  },
  title: {
    color: COLOR,
    size: stringSpec(SIZE_VALUES_2XL),
    align: stringSpec(ALIGN_VALUES)
  },
  text: {
    color: COLOR,
    size: stringSpec(SIZE_VALUES_2XL),
    align: stringSpec(ALIGN_VALUES),
    weight: stringSpec(WEIGHT_VALUES),
    tabularNums: { kind: 'boolean' },
    wrap: { kind: 'boolean' }
  },
  caption: {
    color: COLOR,
    size: stringSpec(SIZE_VALUES_2XL),
    align: stringSpec(ALIGN_VALUES)
  },
  badge: {
    color: COLOR,
    size: stringSpec(SIZE_VALUES),
    variant: stringSpec(VARIANT_VALUES)
  },
  icon: {
    name: patternSpec(/^[a-z][a-z0-9-]{0,31}$/),
    size: stringSpec(SIZE_VALUES),
    color: COLOR
  },
  bold: {},
  italic: {},
  code: {},
  CodeBlock: {
    language: patternSpec(/^[A-Za-z0-9_+#.-]{0,24}$/)
  },
  'radio-group': {
    value: { kind: 'variable' },
    onChange: { kind: 'handler' },
    gap: numberSpec(0, 64),
    direction: stringSpec(DIRECTION_VALUES)
  },
  radio: {
    value: { kind: 'string' },
    onChange: { kind: 'handler' }
  },
  label: {},
  textarea: {
    value: { kind: 'variable' },
    onChange: { kind: 'handler' },
    placeholder: { kind: 'string' },
    rows: numberSpec(1, 12),
    wrap: { kind: 'boolean' },
    border: { kind: 'boolean' }
  },
  button: {
    onClick: { kind: 'suggestion' },
    variant: stringSpec(VARIANT_VALUES)
  },
  svg: {
    viewBox: patternSpec(/^0 0 [1-9][0-9]{0,3} [1-9][0-9]{0,3}$/),
    width: numberSpec(1, 4096),
    height: numberSpec(1, 4096)
  },
  g: {},
  circle: {
    cx: numberSpec(-4096, 4096),
    cy: numberSpec(-4096, 4096),
    r: numberSpec(0, 4096),
    fill: FILL,
    stroke: STROKE,
    'stroke-width': numberSpec(0, 32)
  },
  rect: {
    x: numberSpec(-4096, 4096),
    y: numberSpec(-4096, 4096),
    width: numberSpec(0, 4096),
    height: numberSpec(0, 4096),
    rx: numberSpec(0, 4096),
    ry: numberSpec(0, 4096),
    fill: FILL,
    stroke: STROKE,
    'stroke-width': numberSpec(0, 32)
  },
  line: {
    x1: numberSpec(-4096, 4096),
    y1: numberSpec(-4096, 4096),
    x2: numberSpec(-4096, 4096),
    y2: numberSpec(-4096, 4096),
    stroke: STROKE,
    'stroke-width': numberSpec(0, 32)
  },
  polyline: {
    points: { kind: 'points' },
    fill: FILL,
    stroke: STROKE,
    'stroke-width': numberSpec(0, 32)
  },
  polygon: {
    points: { kind: 'points' },
    fill: FILL,
    stroke: STROKE,
    'stroke-width': numberSpec(0, 32)
  }
};

const SVG_TEXT_ATTRS: Readonly<Record<string, AttrSpec>> = {
  x: numberSpec(-4096, 4096),
  y: numberSpec(-4096, 4096),
  dx: numberSpec(-128, 128),
  dy: numberSpec(-128, 128),
  fill: FILL,
  'font-size': numberSpec(1, 256),
  'text-anchor': stringSpec(TEXT_ANCHOR_VALUES)
};

const REQUIRED_ATTRS: Partial<Record<DilTag, readonly string[]>> = {
  icon: ['name'],
  radio: ['value'],
  textarea: ['value'],
  button: ['onClick'],
  svg: ['viewBox']
};

const NAME_RE = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;
const DECLARATION_RE =
  /^\{@body\s+const\s+\[\s*([A-Za-z_][A-Za-z0-9_]{0,63})\s*,\s*([A-Za-z_][A-Za-z0-9_]{0,63})\s*\]\s*=\s*DIL\.useState\(\s*"([^"]{0,4096})"\s*,\s*\{\s*key\s*:\s*"([A-Za-z0-9_-]{1,64})"\s*\}\s*\)\s*\}$/;
const CONDITION_RE = /^\s*([A-Za-z_][A-Za-z0-9_]{0,63})\s*(===|==)\s*"([^"<\n]{0,4096})"\s*$/;
const NUMBER_RE = /^-?\d{1,5}$/;
const POINT_RE = /^-?(?:0|[1-9]\d*)(?:\.\d+)?$/;

function isWhitespace(ch: string | undefined): boolean {
  return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r';
}

function isNameStart(ch: string | undefined): boolean {
  if (!ch) return false;
  const code = ch.charCodeAt(0);
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122);
}

function isNameChar(ch: string | undefined): boolean {
  if (!ch) return false;
  const code = ch.charCodeAt(0);
  return isNameStart(ch) || (code >= 48 && code <= 57) || code === 45;
}

function isDilTag(name: string): name is DilTag {
  return ALL_TAGS.has(name);
}

function addField(budget: DilBudget): void {
  budget.fields += 1;
  if (budget.fields > DIL_LIMITS.maxFields) throw new DilError('too-many-fields');
}

type TextPolicy = 'any' | 'whitespace';

class CardParser {
  private pos = 0;
  private usedCompatibility = false;
  private hasBehavior = false;

  constructor(
    private readonly text: string,
    private readonly budget: DilBudget,
    private readonly declarations: ReadonlyMap<string, DilStateDeclaration>,
    private readonly setters: ReadonlySet<string>
  ) {
    this.hasBehavior = declarations.size > 0;
  }

  get compatibilityUsed(): boolean {
    return this.usedCompatibility;
  }

  get behaviorUsed(): boolean {
    return this.hasBehavior;
  }

  private markCompatibility(): void {
    this.usedCompatibility = true;
  }

  private canonicalSvgName(name: string, tag: DilTag, svg: boolean): string {
    if (tag === 'svg' && name === 'viewbox') return 'viewBox';
    if (svg && tag === 'text') {
      if (name === 'fontSize') return 'font-size';
      if (name === 'textAnchor') return 'text-anchor';
    }
    if (
      svg &&
      (tag === 'circle' ||
        tag === 'rect' ||
        tag === 'line' ||
        tag === 'polyline' ||
        tag === 'polygon') &&
      name === 'strokeWidth'
    ) {
      return 'stroke-width';
    }
    return name;
  }

  parse(): DilElement {
    this.skipWhitespace();
    if (this.pos >= this.text.length) throw truncated('invalid-tree');
    const root = this.parseElement(ROOT_TAGS, 1, true, false, null, 0);
    this.skipWhitespace();
    if (this.pos < this.text.length) throw new DilError('unexpected');
    return root;
  }

  private skipWhitespace(): void {
    while (this.pos < this.text.length && isWhitespace(this.text[this.pos])) {
      this.pos += 1;
    }
  }

  private enterNode(): void {
    this.budget.nodes += 1;
    if (this.budget.nodes > DIL_LIMITS.maxNodes) throw new DilError('too-many-nodes');
  }

  private readName(): string {
    const start = this.pos;
    if (this.pos >= this.text.length) throw truncated('unclosed');
    if (!isNameStart(this.text[this.pos])) throw new DilError('invalid-attribute');
    this.pos += 1;
    while (this.pos < this.text.length && isNameChar(this.text[this.pos])) {
      this.pos += 1;
    }
    if (this.pos >= this.text.length) throw truncated('unclosed');
    return this.text.slice(start, this.pos);
  }

  private parseElement(
    allowed: ReadonlySet<string>,
    depth: number,
    isRoot: boolean,
    svg: boolean,
    parent: DilTag | null,
    controlDepth: number
  ): DilElement {
    if (depth > DIL_LIMITS.maxDepth) throw new DilError('too-deep');
    if (this.text[this.pos] !== '<') throw new DilError('unexpected');
    if (this.text.startsWith('</', this.pos)) throw new DilError('invalid-tree');
    this.pos += 1;

    const name = this.readName();
    if (!isDilTag(name)) throw new DilError('unknown-tag');
    if (!allowed.has(name)) throw new DilError('invalid-tree');

    const tag = name;
    this.validateControlPlacement(tag, parent, controlDepth);
    if (CONTROL_TAGS.has(tag)) this.hasBehavior = true;
    if (FIELD_TAGS.has(tag)) addField(this.budget);
    this.enterNode();

    const attrs = this.readAttributes(tag, svg);
    for (const required of REQUIRED_ATTRS[tag] ?? []) {
      if (!attrs.list.some(attr => attr.name === required)) throw new DilError('invalid-attribute');
    }
    this.validateReferenceAliases(tag, attrs.list);
    this.validateControlBinding(tag, attrs.list);

    if (attrs.selfClosing) {
      if (isRoot) throw new DilError('invalid-tree');
      return { kind: 'element', tag, attrs: attrs.list, children: [] };
    }
    if (VOID_TAGS.has(tag)) throw new DilError('invalid-tree');
    if (svg && SVG_VOID_TAGS.has(tag)) throw new DilError('invalid-tree');

    if (tag === 'CodeBlock') {
      const children = this.parseCodeBlock();
      return { kind: 'element', tag, attrs: attrs.list, children };
    }
    if (svg && tag === 'text') {
      const children = this.parseSvgText();
      return { kind: 'element', tag, attrs: attrs.list, children };
    }

    let allowedChildren: ReadonlySet<string>;
    let textPolicy: TextPolicy = 'any';
    let childSvg = false;

    if (svg || tag === 'svg') {
      childSvg = true;
      allowedChildren = SVG_CHILD_TAGS;
      textPolicy = 'whitespace';
    } else if (tag === 'grid') {
      allowedChildren = GRID_CHILD_TAGS;
      textPolicy = 'whitespace';
    } else if (tag === 'radio-group') {
      allowedChildren = RADIO_GROUP_CHILD_TAGS;
      textPolicy = 'whitespace';
    } else if (STRUCTURAL_TAGS.has(tag)) {
      allowedChildren = NORMAL_TAGS;
    } else {
      allowedChildren = INLINE_TAGS;
    }

    const childControlDepth = CONTROL_TAGS.has(tag) ? controlDepth + 1 : controlDepth;
    const result = this.parseChildren(
      allowedChildren,
      depth + 1,
      false,
      childSvg,
      tag,
      childControlDepth,
      textPolicy
    );
    if (result.stop === 'close') {
      this.expectClose(tag);
    } else {
      throw truncated('unclosed');
    }
    if (tag === 'radio-group') this.validateRadioValues(result.nodes);
    return { kind: 'element', tag, attrs: attrs.list, children: result.nodes };
  }

  private validateControlPlacement(
    tag: DilTag,
    parent: DilTag | null,
    controlDepth: number
  ): void {
    if (!CONTROL_TAGS.has(tag)) return;
    if (tag === 'radio') {
      if (parent !== 'radio-group') throw new DilError('invalid-tree');
      return;
    }
    if (controlDepth > 0) throw new DilError('invalid-tree');
  }

  private validateReferenceAliases(tag: DilTag, attrs: readonly DilAttribute[]): void {
    if (tag !== 'grid') return;
    const hasCols = attrs.some(attr => attr.name === 'cols');
    const hasColumns = attrs.some(attr => attr.name === 'columns');
    if (hasCols && hasColumns) throw new DilError('invalid-attribute');
  }

  private validateControlBinding(tag: DilTag, attrs: readonly DilAttribute[]): void {
    if (tag !== 'radio-group' && tag !== 'textarea') return;
    const value = attrs.find(attr => attr.name === 'value');
    const change = attrs.find(attr => attr.name === 'onChange');
    if (tag === 'radio-group' && (!value || !change)) throw new DilError('invalid-attribute');
    if (!value) throw new DilError('invalid-attribute');
    if (!change) return;
    if (value.value.kind !== 'variable' || change.value.kind !== 'handler') {
      throw new DilError('invalid-attribute');
    }
    const declaration = this.declarations.get(value.value.name);
    if (!declaration || declaration.setter !== change.value.name) {
      throw new DilError('invalid-attribute');
    }
  }

  private validateRadioValues(nodes: readonly DilNode[]): void {
    const values = new Set<string>();
    const visit = (entries: readonly DilNode[]): void => {
      for (const node of entries) {
        if (node.kind === 'conditional') {
          visit(node.consequent);
          visit(node.alternate);
          continue;
        }
        if (node.kind !== 'element' || node.tag !== 'radio') continue;
        const value = node.attrs.find(attr => attr.name === 'value');
        if (value?.value.kind !== 'string') continue;
        if (values.has(value.value.value)) throw new DilError('duplicate-value');
        values.add(value.value.value);
      }
    };
    visit(nodes);
  }

  /** Считает атрибуты до проверки значений: предел срабатывает раньше разбора. */
  private countAttributesAhead(): void {
    let index = this.pos;
    let count = 0;
    while (index < this.text.length) {
      while (index < this.text.length && isWhitespace(this.text[index])) index += 1;
      if (index >= this.text.length) break;
      const ch = this.text[index]!;
      if (ch === '>' || (ch === '/' && this.text[index + 1] === '>')) break;
      if (!isNameStart(ch)) {
        index += 1;
        continue;
      }
      index += 1;
      while (index < this.text.length && isNameChar(this.text[index])) index += 1;
      count += 1;
      if (count > DIL_LIMITS.maxAttributes) throw new DilError('too-many-attributes');
      while (index < this.text.length && isWhitespace(this.text[index])) index += 1;
      if (this.text[index] !== '=') continue;
      index += 1;
      while (index < this.text.length && isWhitespace(this.text[index])) index += 1;
      const valueStart = this.text[index];
      if (valueStart === '"') {
        index += 1;
        while (index < this.text.length && this.text[index] !== '"') index += 1;
        index += 1;
      } else if (valueStart === '{') {
        index = this.skipBracesAhead(index);
      } else if (valueStart !== undefined) {
        index += 1;
      }
    }
  }

  private skipBracesAhead(start: number): number {
    let index = start + 1;
    let depth = 1;
    let quote: '"' | "'" | '`' | null = null;
    while (index < this.text.length) {
      const ch = this.text[index]!;
      if (quote) {
        if (ch === quote) quote = null;
        else if (quote !== '`' && ch === '\\') index += 1;
        index += 1;
        continue;
      }
      if (ch === '"' || ch === "'" || ch === '`') {
        quote = ch;
      } else if (ch === '{') {
        depth += 1;
      } else if (ch === '}') {
        depth -= 1;
        if (depth === 0) return index + 1;
      }
      index += 1;
    }
    return index;
  }

  private readAttributes(
    tag: DilTag,
    svg: boolean
  ): { list: DilAttribute[]; selfClosing: boolean } {
    const specs =
      tag === 'text' && svg
        ? SVG_TEXT_ATTRS
        : (TAG_ATTRS[tag] as Readonly<Record<string, AttrSpec>>);
    const list: DilAttribute[] = [];
    this.countAttributesAhead();

    for (;;) {
      this.skipWhitespace();
      if (this.pos >= this.text.length) throw truncated('unclosed');
      if (this.text.startsWith('/>', this.pos)) {
        this.pos += 2;
        return { list, selfClosing: true };
      }
      if (this.text[this.pos] === '>') {
        this.pos += 1;
        return { list, selfClosing: false };
      }
      if (this.text[this.pos] === '<') throw new DilError('invalid-tree');
      if (list.length >= DIL_LIMITS.maxAttributes) throw new DilError('too-many-attributes');

      const originalName = this.readName();
      const name = this.canonicalSvgName(originalName, tag, svg);
      if (name !== originalName) this.markCompatibility();
      if (list.some(attr => attr.name === name)) throw new DilError('duplicate-attribute');
      const spec = Object.prototype.hasOwnProperty.call(specs, name)
        ? (specs[name] as AttrSpec | undefined)
        : undefined;
      if (!spec) throw new DilError('unknown-attribute');

      this.skipWhitespace();
      let value: DilAttributeValue;
      if (this.text[this.pos] === '=') {
        this.pos += 1;
        this.skipWhitespace();
        value = this.readAttributeValue(spec, tag, svg, name);
      } else {
        if (spec.kind !== 'boolean') throw new DilError('invalid-attribute');
        value = { kind: 'boolean', value: true };
      }
      list.push({ name, value });
    }
  }

  private readAttributeValue(
    spec: AttrSpec,
    tag: DilTag,
    svg: boolean,
    name: string
  ): DilAttributeValue {
    const ch = this.text[this.pos];
    if (ch === undefined) throw truncated('unclosed');
    if (ch === '"') {
      this.pos += 1;
      const start = this.pos;
      while (this.pos < this.text.length && this.text[this.pos] !== '"') {
        const current = this.text[this.pos];
        if (current === '<' || current === '\n') throw new DilError('invalid-attribute');
        this.pos += 1;
      }
      if (this.pos >= this.text.length) throw truncated('unclosed');
      const raw = this.text.slice(start, this.pos);
      this.pos += 1;
      if (raw.length > DIL_LIMITS.maxFieldChars) throw new DilError('invalid-attribute');
      return this.stringValue(spec, raw, tag, svg, name);
    }
    if (ch === '{') {
      const raw = this.readBraces();
      return this.expressionValue(spec, raw);
    }
    throw new DilError('invalid-attribute');
  }

  private numberValue(spec: AttrSpec, raw: string): number {
    if (!NUMBER_RE.test(raw)) throw new DilError('invalid-attribute');
    const value = Number(raw);
    if (!Number.isFinite(value)) throw new DilError('invalid-attribute');
    if (spec.min !== undefined && value < spec.min) throw new DilError('invalid-attribute');
    if (spec.max !== undefined && value > spec.max) throw new DilError('invalid-attribute');
    return value;
  }

  private stringValue(
    spec: AttrSpec,
    raw: string,
    tag: DilTag,
    svg: boolean,
    name: string
  ): DilAttributeValue {
    if (spec.kind === 'points') {
      this.addPoints(raw);
      return { kind: 'string', value: raw };
    }
    if (spec.kind === 'paint') {
      if (raw === 'none' || COLOR_SET.has(raw)) return { kind: 'string', value: raw };
      if (raw === 'currentColor') {
        this.markCompatibility();
        return { kind: 'currentColor' };
      }
      if (HEX_PAINT_RE.test(raw)) {
        this.markCompatibility();
        const hex = raw.slice(1);
        const expanded = hex.length === 3 ? hex.split('').map(char => char + char).join('') : hex;
        return { kind: 'rgb', value: Number.parseInt(expanded, 16) };
      }
      throw new DilError('invalid-attribute');
    }
    if (spec.kind === 'number') {
      if (tag === 'svg' && name === 'width' && raw === '100%') {
        this.markCompatibility();
        return { kind: 'string', value: '100%' };
      }
      if (tag !== 'svg' && !svg) throw new DilError('invalid-attribute');
      this.markCompatibility();
      return { kind: 'number', value: this.numberValue(spec, raw) };
    }
    if (spec.kind !== 'string') throw new DilError('invalid-attribute');
    if (spec.values && !spec.values.includes(raw)) throw new DilError('invalid-attribute');
    if (
      raw === '2xl' &&
      !svg &&
      (tag === 'title' || tag === 'text' || tag === 'caption')
    ) {
      this.markCompatibility();
    }
    if (spec.pattern && !spec.pattern.test(raw)) throw new DilError('invalid-attribute');
    return { kind: 'string', value: raw };
  }

  private expressionValue(spec: AttrSpec, raw: string): DilAttributeValue {
    if (spec.kind === 'number') {
      return { kind: 'number', value: this.numberValue(spec, raw) };
    }
    if (spec.kind === 'variable' || spec.kind === 'handler') {
      if (!NAME_RE.test(raw)) throw new DilError('invalid-attribute');
      if (spec.kind === 'variable') {
        if (!this.declarations.has(raw)) throw new DilError('invalid-attribute');
        return { kind: 'variable', name: raw };
      }
      if (!this.setters.has(raw)) throw new DilError('invalid-attribute');
      return { kind: 'handler', name: raw };
    }
    if (spec.kind === 'suggestion') {
      return { kind: 'suggestion', template: this.parseSuggestion(raw) };
    }
    throw new DilError('invalid-attribute');
  }

  private addPoints(raw: string): void {
    const trimmed = raw.trim();
    if (!trimmed) throw new DilError('invalid-attribute');
    const tokens = trimmed.split(/[\s,]+/);
    if (tokens.length % 2 !== 0) throw new DilError('invalid-attribute');
    const count = tokens.length / 2;
    if (count > DIL_LIMITS.maxPointsPerElement) throw new DilError('too-many-points');
    for (const token of tokens) {
      if (!POINT_RE.test(token)) throw new DilError('invalid-attribute');
      const value = Number(token);
      if (!Number.isFinite(value) || Math.abs(value) > 4096) {
        throw new DilError('invalid-attribute');
      }
    }
    this.budget.points += count;
    if (this.budget.points > DIL_LIMITS.maxPoints) throw new DilError('too-many-points');
  }

  private readBraces(): string {
    const start = this.pos + 1;
    let index = start;
    let depth = 1;
    let quote: '"' | "'" | '`' | null = null;

    while (index < this.text.length) {
      const ch = this.text[index]!;
      if (quote) {
        if (ch === quote) {
          quote = null;
        } else if (quote !== '`' && ch === '\\') {
          index += 1;
        }
        index += 1;
        continue;
      }
      if (ch === '"' || ch === "'" || ch === '`') {
        quote = ch;
        index += 1;
        continue;
      }
      if (ch === '{') {
        depth += 1;
      } else if (ch === '}') {
        depth -= 1;
        if (depth === 0) {
          const raw = this.text.slice(start, index);
          this.pos = index + 1;
          return raw;
        }
      }
      index += 1;
    }
    throw truncated('unexpected');
  }

  private parseSuggestion(raw: string): DilTemplate {
    const trimmed = raw.trim();
    const prefix = /^\(\s*\)\s*=>\s*GenUI\.issueNewTurn\s*\(/.exec(trimmed);
    if (!prefix) throw new DilError('invalid-attribute');
    const open = prefix[0].length - 1;
    let depth = 1;
    let quote: '"' | "'" | '`' | null = null;
    let index = open + 1;
    let close = -1;
    while (index < trimmed.length) {
      const ch = trimmed[index]!;
      if (quote) {
        if (ch === quote) quote = null;
        else if (quote !== '`' && ch === '\\') index += 1;
        index += 1;
        continue;
      }
      if (ch === '"' || ch === "'" || ch === '`') {
        quote = ch;
        index += 1;
        continue;
      }
      if (ch === '(') depth += 1;
      else if (ch === ')') {
        depth -= 1;
        if (depth === 0) {
          close = index;
          break;
        }
      }
      index += 1;
    }
    if (close < 0 || trimmed.slice(close + 1).trim() !== '') {
      throw new DilError('invalid-attribute');
    }

    const argument = trimmed.slice(open + 1, close).trim();
    if (argument.length > DIL_LIMITS.maxSuggestionChars) throw new DilError('invalid-attribute');
    if (argument.includes('\\')) throw new DilError('invalid-attribute');
    if (argument.startsWith('"') && argument.endsWith('"')) {
      const text = argument.slice(1, -1);
      if (text.includes('"') || text.includes('`')) throw new DilError('invalid-attribute');
      return { parts: text ? [{ kind: 'text', text }] : [] };
    }
    if (!argument.startsWith('`') || !argument.endsWith('`')) {
      throw new DilError('invalid-attribute');
    }
    const body = argument.slice(1, -1);
    if (body.length > DIL_LIMITS.maxSuggestionChars || body.includes('`')) {
      throw new DilError('invalid-attribute');
    }
    const parts: DilTemplatePart[] = [];
    let cursor = 0;
    while (cursor < body.length) {
      const at = body.indexOf('${', cursor);
      if (at < 0) {
        parts.push({ kind: 'text', text: body.slice(cursor) });
        break;
      }
      if (at > cursor) parts.push({ kind: 'text', text: body.slice(cursor, at) });
      const end = body.indexOf('}', at + 2);
      if (end < 0) throw new DilError('invalid-attribute');
      const name = body.slice(at + 2, end).trim();
      if (!NAME_RE.test(name) || !this.declarations.has(name)) {
        throw new DilError('invalid-attribute');
      }
      parts.push({ kind: 'value', name });
      cursor = end + 1;
    }
    return { parts };
  }

  private parseChildren(
    allowed: ReadonlySet<string>,
    depth: number,
    stopAtBranch: boolean,
    svg: boolean,
    parent: DilTag,
    controlDepth: number,
    textPolicy: TextPolicy
  ): { nodes: DilNode[]; stop: 'else' | 'endif' | 'close' | null } {
    const nodes: DilNode[] = [];

    while (this.pos < this.text.length) {
      if (this.text.startsWith('</', this.pos)) {
        return { nodes, stop: 'close' };
      }
      if (this.text.startsWith('{#if', this.pos)) {
        this.checkIfMarker();
        nodes.push(
          this.parseConditional(allowed, depth, svg, parent, controlDepth, textPolicy)
        );
        continue;
      }
      if (this.text.startsWith('{:else', this.pos) || this.text.startsWith('{/if', this.pos)) {
        if (!stopAtBranch) throw new DilError('unexpected');
        const marker = this.text.slice(this.pos, this.pos + 6);
        return { nodes, stop: marker.startsWith('{:') ? 'else' : 'endif' };
      }
      if (this.text[this.pos] === '<') {
        nodes.push(this.parseElement(allowed, depth, false, svg, parent, controlDepth));
        continue;
      }
      if (this.text[this.pos] === '{') throw new DilError('unexpected');

      const start = this.pos;
      while (
        this.pos < this.text.length &&
        this.text[this.pos] !== '<' &&
        this.text[this.pos] !== '{'
      ) {
        this.pos += 1;
      }
      if (this.pos > start) {
        const text = this.text.slice(start, this.pos);
        if (textPolicy === 'whitespace' && text.trim() !== '') {
          throw new DilError('invalid-tree');
        }
        this.enterNode();
        const node: DilTextNode = { kind: 'text', text };
        nodes.push(node);
      }
    }

    return { nodes, stop: null };
  }

  private checkIfMarker(): void {
    const next = this.text[this.pos + 4];
    if (!isWhitespace(next)) throw new DilError('unexpected');
  }

  private parseConditional(
    allowed: ReadonlySet<string>,
    depth: number,
    svg: boolean,
    parent: DilTag,
    controlDepth: number,
    textPolicy: TextPolicy
  ): DilConditional {
    if (depth > DIL_LIMITS.maxDepth) throw new DilError('too-deep');
    this.hasBehavior = true;
    this.pos += 4; // {#if
    const end = this.text.indexOf('}', this.pos);
    if (end < 0) throw truncated('unclosed');
    const condition = parseCondition(this.text.slice(this.pos, end), this.declarations);
    this.pos = end + 1;
    this.enterNode();

    const consequent = this.parseChildren(
      allowed,
      depth + 1,
      true,
      svg,
      parent,
      controlDepth,
      textPolicy
    );
    let alternate: DilNode[] = [];

    if (consequent.stop === 'else') {
      this.readBranchMarker('else');
      const result = this.parseChildren(
        allowed,
        depth + 1,
        true,
        svg,
        parent,
        controlDepth,
        textPolicy
      );
      alternate = result.nodes;
      if (result.stop !== 'endif') throw truncated('unclosed');
      this.readBranchMarker('endif');
    } else if (consequent.stop === 'endif') {
      this.readBranchMarker('endif');
    } else {
      throw truncated('unclosed');
    }

    return { kind: 'conditional', condition, consequent: consequent.nodes, alternate };
  }

  private readBranchMarker(kind: 'else' | 'endif'): void {
    const end = this.text.indexOf('}', this.pos);
    if (end < 0) throw truncated('unclosed');
    const raw = this.text.slice(this.pos, end + 1).trim();
    if (kind === 'else' && raw !== '{:else}') throw new DilError('unknown-condition');
    if (kind === 'endif' && raw !== '{/if}') throw new DilError('unexpected');
    this.pos = end + 1;
  }

  private expectClose(tag: DilTag): void {
    if (!this.text.startsWith('</', this.pos)) throw new DilError('invalid-tree');
    this.pos += 2;
    const name = this.readName();
    this.skipWhitespace();
    if (this.text[this.pos] !== '>') throw new DilError('invalid-tree');
    this.pos += 1;
    if (name !== tag) throw new DilError('invalid-tree');
  }

  private parseSvgText(): DilNode[] {
    const close = '</text>';
    const end = this.text.indexOf(close, this.pos);
    if (end < 0) throw truncated('unclosed');
    const content = this.text.slice(this.pos, end);
    if (content.includes('<') || content.includes('{')) {
      throw new DilError('invalid-tree');
    }
    this.pos = end + close.length;
    if (!content) return [];
    this.enterNode();
    return [{ kind: 'text', text: content }];
  }

  private parseCodeBlock(): DilNode[] {
    const close = '</CodeBlock>';
    const end = this.text.indexOf(close, this.pos);
    if (end < 0) throw truncated('unclosed');
    const content = this.text.slice(this.pos, end);
    this.pos = end + close.length;
    if (!content) return [];
    this.enterNode();
    return [{ kind: 'text', text: content }];
  }
}

function parseCondition(
  raw: string,
  declarations: ReadonlyMap<string, DilStateDeclaration>
): DilCondition {
  const match = CONDITION_RE.exec(raw);
  if (!match) throw new DilError('unknown-condition');
  const variable = match[1]!;
  if (!declarations.has(variable)) throw new DilError('unknown-condition');
  return {
    variable,
    operator: match[2] as '==' | '===',
    literal: match[3]!
  };
}

function parseDeclarations(
  lines: string[],
  budget: DilBudget,
  declarations: Map<string, DilStateDeclaration>,
  setters: Set<string>,
  keys: Set<string>
): number {
  let index = 0;
  while (index < lines.length) {
    const line = lines[index]!.trim();
    if (!line.startsWith('{@body')) break;
    const match = DECLARATION_RE.exec(line);
    if (!match) throw truncated('invalid-declaration');
    const name = match[1]!;
    const setter = match[2]!;
    const initial = match[3]!;
    const key = match[4]!;
    if (
      name === setter ||
      declarations.has(name) ||
      declarations.has(setter) ||
      setters.has(name) ||
      setters.has(setter) ||
      keys.has(key)
    ) {
      throw new DilError('duplicate-name');
    }
    addField(budget);
    declarations.set(name, { name, setter, initial, key });
    setters.add(setter);
    keys.add(key);
    index += 1;
  }
  return index;
}

function hasNumericAttr(element: DilElement, name: string): boolean {
  return element.attrs.some(attr => attr.name === name && attr.value.kind === 'number');
}

function validateCompatibilityGeometry(node: DilNode): void {
  if (node.kind === 'text') return;
  if (node.kind === 'conditional') {
    for (const child of node.consequent) validateCompatibilityGeometry(child);
    for (const child of node.alternate) validateCompatibilityGeometry(child);
    return;
  }
  if (node.tag === 'rect' && (!hasNumericAttr(node, 'width') || !hasNumericAttr(node, 'height'))) {
    throw new DilError('incomplete-diagram');
  }
  if (node.tag === 'circle' && !hasNumericAttr(node, 'r')) {
    throw new DilError('incomplete-diagram');
  }
  if (node.tag === 'polyline' || node.tag === 'polygon') {
    const value = node.attrs.find(attr => attr.name === 'points')?.value;
    if (!value || value.kind !== 'string') throw new DilError('incomplete-diagram');
    const trimmed = value.value.trim();
    const tokenCount = trimmed ? trimmed.split(/[\s,]+/).length : 0;
    const minimum = node.tag === 'polyline' ? 2 : 3;
    if (tokenCount % 2 !== 0 || tokenCount / 2 < minimum) {
      throw new DilError('incomplete-diagram');
    }
  }
  for (const child of node.children) validateCompatibilityGeometry(child);
}

/**
 * Разбирает одну карточку. Возвращает типизированное дерево, отказ или
 * признак обрыва, по которому документ решает, показать буквальный исходник
 * или нейтральную заглушку потока.
 */
export function parseDilCard(raw: string, budget: DilBudget): DilCardParse {
  try {
    if (budget.cards > DIL_LIMITS.maxCards) {
      return { status: 'reject', reason: 'too-many-cards', truncated: false };
    }
    if (budget.nodes >= DIL_LIMITS.maxNodes) {
      return { status: 'reject', reason: 'too-many-nodes', truncated: false };
    }

    const text = raw.endsWith('\n') ? raw.slice(0, -1) : raw;
    const lines = text.split('\n');
    const declarations = new Map<string, DilStateDeclaration>();
    const setters = new Set<string>();
    const keys = new Set<string>();
    const firstBodyLine = parseDeclarations(lines, budget, declarations, setters, keys);
    const body = lines.slice(firstBodyLine).join('\n');
    if (!body.trim()) throw truncated('invalid-tree');

    const parser = new CardParser(body, budget, declarations, setters);
    const root = parser.parse();
    if (parser.compatibilityUsed && parser.behaviorUsed) {
      throw new DilError('compatibility-control');
    }
    if (parser.compatibilityUsed) validateCompatibilityGeometry(root);
    return { status: 'card', card: { root, declarations: [...declarations.values()] } };
  } catch (error) {
    if (error instanceof DilError) {
      return { status: 'reject', reason: error.reason, truncated: error.truncated };
    }
    return { status: 'reject', reason: 'unexpected', truncated: false };
  }
}

/** Дешёвая проверка перед тяжёлым разбором: есть ли вообще похожий корень. */
export function hasDilCandidate(source: string): boolean {
  if (source.includes('{@body')) return true;
  for (const name of ROOT_TAGS) {
    if (source.includes(`<${name}`)) return true;
  }
  return false;
}
