<script lang="ts">
  import DilNodeView from './DilNodeView.svelte';
  import {
    alignClass,
    attrValue,
    backgroundClass,
    badgeVariant,
    boolAttr,
    colorClass,
    conditionHolds,
    gap,
    gridColumns,
    gridSpan,
    iconByName,
    numberAttr,
    numericText,
    padding,
    plainText,
    radiusClass,
    rowAlignClass,
    rowJustifyClass,
    safeViewBox,
    sizeClass,
    spacing,
    stringAttr,
    svgAccessibleLabel,
    svgHasLiteralColor,
    svgMaxHeight,
    svgMaxWidth,
    svgNumber,
    svgPaint,
    svgPaintClass,
    svgPaintStyle,
    svgPoints,
    svgTextAnchor,
    svgTextStyle,
    weightClass
  } from './presentation.js';
  import type { DilControls } from '../../timeline/dilSession.svelte.js';
  import { DIL_LIMITS, type DilNode } from './types.js';

  let {
    node,
    state: stateValues,
    controls = null,
    depth = 0,
    groupValue = null,
    groupName = undefined,
    groupVar = null,
    groupEditable = false,
    inSvg = false,
    parentColumns = 1
  }: {
    node: DilNode;
    state: ReadonlyMap<string, string>;
    /** Локальные управления сеанса; без них карточка — обычный отключённый предпросмотр. */
    controls?: DilControls | null;
    depth?: number;
    groupValue?: string | null;
    /** Имя группы радио-точек генерирует приложение, не модель. */
    groupName?: string | undefined;
    /** Объявленная переменная группы: радио пишет значение только в неё. */
    groupVar?: string | null;
    /** onChange самой группы называет setter её переменной: решает узел группы, не имя поля. */
    groupEditable?: boolean;
    inSvg?: boolean;
    /** Число колонок ближайшей сетки: span не должен создавать скрытые колонки. */
    parentColumns?: number;
  } = $props();
  const uid = $props.id();
  const interactive = $derived(controls?.interactive ?? false);
  let expanded = $state(false);

  // Замена узла в той же позиции не должна переносить раскрытие схемы.
  $effect(() => {
    void node;
    expanded = false;
  });
</script>

{#if node.kind === 'conditional'}
  {#if conditionHolds(node.condition, stateValues)}
    {#each node.consequent as child, index (index)}
      <DilNodeView controls={controls} node={child} state={stateValues} depth={depth} {groupValue} {groupName} {groupVar} {groupEditable} {inSvg} {parentColumns} />
    {/each}
  {:else}
    {#each node.alternate as child, index (index)}
      <DilNodeView controls={controls} node={child} state={stateValues} depth={depth} {groupValue} {groupName} {groupVar} {groupEditable} {inSvg} {parentColumns} />
    {/each}
  {/if}
{:else if node.kind === 'text'}
  {#if !inSvg && node.text.trim() !== ''}{node.text}{/if}
{:else if node.kind === 'element'}
  {@const element = node}
  {#if element.tag === 'box'}
    <div
      class="box {backgroundClass(stringAttr(element, 'background'))} {radiusClass(stringAttr(element, 'radius'))} {colorClass(stringAttr(element, 'color'))} {rowAlignClass(stringAttr(element, 'align'))} {rowJustifyClass(stringAttr(element, 'justify'))}"
      class:has-frame={boolAttr(element, 'border') || backgroundClass(stringAttr(element, 'background')) !== ''}
      data-dil="box"
      style:--dil-gap={gap(numberAttr(element, 'gap'))}
      style:--dil-pad={padding(numberAttr(element, 'padding'), depth)}
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </div>
  {:else if element.tag === 'row'}
    <div
      class="row {rowAlignClass(stringAttr(element, 'align'))} {rowJustifyClass(stringAttr(element, 'justify'))}"
      data-dil="row"
      style:--dil-gap={gap(numberAttr(element, 'gap'))}
      style:--dil-pad={padding(numberAttr(element, 'padding'), depth)}
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </div>
  {:else if element.tag === 'col'}
    <div
      class="col {rowAlignClass(stringAttr(element, 'align'))} {rowJustifyClass(stringAttr(element, 'justify'))}"
      data-dil="col"
      style:--dil-gap={gap(numberAttr(element, 'gap'))}
      style:--dil-pad={padding(numberAttr(element, 'padding'), depth)}
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </div>
  {:else if element.tag === 'grid'}
    {@const columns = gridColumns(element)}
    <div
      class="grid"
      data-dil="grid"
      style:--dil-gap={gap(numberAttr(element, 'gap'))}
      style:--dil-pad={padding(numberAttr(element, 'padding'), depth)}
      style:--dil-cols={String(columns)}
      style:--dil-cols-narrow={String(Math.min(columns, 2))}
      style:--dil-cols-tight="1"
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} parentColumns={columns} />
      {/each}
    </div>
  {:else if element.tag === 'grid-item'}
    {@const span = Math.min(gridSpan(element), Math.max(1, parentColumns))}
    <div
      class="grid-item"
      data-dil="grid-item"
      style:--dil-span={String(span)}
      style:--dil-span-narrow={String(Math.min(span, 2))}
      style:--dil-span-tight="1"
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </div>
  {:else if element.tag === 'divider'}
    {#if stringAttr(element, 'orientation') === 'vertical'}
      <span class="divider vertical" data-dil="divider" role="separator" aria-orientation="vertical"></span>
    {:else}
      <hr class="divider" data-dil="divider" aria-orientation="horizontal" />
    {/if}
  {:else if element.tag === 'title'}
    <h3
      class="title {sizeClass(stringAttr(element, 'size'))} {alignClass(stringAttr(element, 'align'))} {colorClass(stringAttr(element, 'color'))}"
      data-dil="title"
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </h3>
  {:else if element.tag === 'text'}
    {#if inSvg}
      {@const fill = svgPaint(element, 'fill')}
      {@const fontSize = svgNumber(element, 'font-size', 1, 256)}
      <text
        class="svg-text {svgPaintClass(fill, 'fill')}"
        class:numeric={boolAttr(element, 'tabularNums')}
        data-dil="svg-text"
        x={svgNumber(element, 'x')}
        y={svgNumber(element, 'y')}
        dx={svgNumber(element, 'dx', -128, 128)}
        dy={svgNumber(element, 'dy', -128, 128)}
        text-anchor={svgTextAnchor(element)}
        font-size={fontSize}
        style={svgTextStyle(fill, fontSize)}
      >{plainText(element.children)}</text>
    {:else}
      <span
        class="text {sizeClass(stringAttr(element, 'size'))} {weightClass(stringAttr(element, 'weight'))} {alignClass(stringAttr(element, 'align'))} {colorClass(stringAttr(element, 'color'))}"
        class:tabular={boolAttr(element, 'tabularNums')}
        class:wrap={boolAttr(element, 'wrap')}
        data-dil="text"
      >
        {#each element.children as child, index (index)}
          <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
        {/each}
      </span>
    {/if}
  {:else if element.tag === 'caption'}
    <small
      class="caption {sizeClass(stringAttr(element, 'size'))} {alignClass(stringAttr(element, 'align'))} {colorClass(stringAttr(element, 'color'))}"
      data-dil="caption"
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </small>
  {:else if element.tag === 'badge'}
    {@const variant = badgeVariant(stringAttr(element, 'variant'))}
    {@const text = plainText(element.children)}
    <span
      class="badge badge-{variant} {colorClass(stringAttr(element, 'color'))} {sizeClass(stringAttr(element, 'size'))}"
      class:numeric={numericText(text)}
      data-dil="badge"
      data-numeric={numericText(text) ? 'true' : undefined}
    >
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </span>
  {:else if element.tag === 'icon'}
    {@const icon = iconByName(stringAttr(element, 'name'))}
    {#if icon}
      <svg
        class="icon {sizeClass(stringAttr(element, 'size'))} {colorClass(stringAttr(element, 'color'))}"
        data-dil="icon"
        viewBox="0 0 24 24"
        role="img"
        aria-label={icon.label}
        focusable="false"
      ><path d={icon.path}></path></svg>
    {:else}
      <span
        class="icon-fallback {sizeClass(stringAttr(element, 'size'))} {colorClass(stringAttr(element, 'color'))}"
        data-dil="icon-fallback"
        role="img"
        aria-label="Значок недоступен"
      ><span aria-hidden="true">·</span></span>
    {/if}
  {:else if element.tag === 'bold'}
    <strong class="bold" data-dil="bold">
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </strong>
  {:else if element.tag === 'italic'}
    <em class="italic" data-dil="italic">
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </em>
  {:else if element.tag === 'code'}
    <code class="inline-code" data-dil="code">
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </code>
  {:else if element.tag === 'CodeBlock'}
    <pre class="code-block" data-dil="code-block" data-language={stringAttr(element, 'language')}><code>{plainText(element.children)}</code></pre>
  {:else if element.tag === 'radio-group'}
    {@const bound = attrValue(element, 'value')}
    {@const current = bound?.kind === 'variable' ? (stateValues.get(bound.name) ?? '') : ''}
    <div
      class="radio-group"
      class:horizontal={stringAttr(element, 'direction') === 'row'}
      data-dil="radio-group"
      role="radiogroup"
      aria-label={interactive ? 'Выбор' : 'Предпросмотр выбора'}
      style:--dil-gap={spacing(numberAttr(element, 'gap'))}
    >
      {#each element.children as child, index (index)}
        {@const change = attrValue(element, 'onChange')}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} groupValue={current} groupName={interactive ? `dil-${uid}` : undefined} groupVar={bound?.kind === 'variable' ? bound.name : null} groupEditable={interactive && bound?.kind === 'variable' && change?.kind === 'handler' && (controls?.setters.get(bound.name) === change.name)} {inSvg} />
      {/each}
    </div>
  {:else if element.tag === 'radio'}
    <label class="radio" data-dil="radio">
      <input
        type="radio"
        name={groupName}
        disabled={!interactive || !groupEditable}
        checked={groupValue !== null && stringAttr(element, 'value') === groupValue}
        onchange={() => {
          if (interactive && controls && groupVar !== null && groupEditable) {
            controls.onField(groupVar, stringAttr(element, 'value') ?? '');
          }
        }}
      />
      <span class="radio-label">
        {#each element.children as child, index (index)}
          <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {groupName} {groupVar} {groupEditable} {inSvg} />
        {/each}
      </span>
    </label>
  {:else if element.tag === 'label'}
    <span class="field-label" data-dil="label">
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
      {/each}
    </span>
  {:else if element.tag === 'textarea'}
    {@const bound = attrValue(element, 'value')}
    {@const ownChange = attrValue(element, 'onChange')}
    {@const editable = interactive && controls !== null && bound?.kind === 'variable' && ownChange?.kind === 'handler' && controls.setters.get(bound.name) === ownChange.name}
    {@const value = bound?.kind === 'variable' ? (stateValues.get(bound.name) ?? '') : ''}
    {@const rows = numberAttr(element, 'rows') ?? 3}
    <textarea
      class="preview-area"
      data-dil="textarea"
      disabled={!editable}
      maxlength={interactive ? DIL_LIMITS.maxFieldChars : undefined}
      rows={Math.min(12, Math.max(1, Math.round(rows)))}
      placeholder={stringAttr(element, 'placeholder') ?? ''}
      value={value}
      aria-label={editable ? 'Поле карточки' : 'Предпросмотр поля'}
      oninput={(event) => {
        if (editable && controls && bound?.kind === 'variable') {
          controls.onField(bound.name, event.currentTarget.value);
        }
      }}
    ></textarea>
  {:else if element.tag === 'button'}
    {@const handler = attrValue(element, 'onClick')}
    {@const template = handler?.kind === 'suggestion' ? handler.template : null}
    {#if interactive && controls && template}
      <button
        type="button"
        class="preview-button"
        data-dil="button"
        aria-label={`${plainText(element.children)} — Предпросмотр без отправки`}
        title="Показать предпросмотр без отправки"
        onclick={() => controls.onShowPreview(template)}
      >
        {#each element.children as child, index (index)}
          <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
        {/each}
      </button>
    {:else}
      <span
        class="preview-button"
        data-dil="button"
        role="button"
        aria-disabled="true"
        title="Действие появится позже"
      >
        {#each element.children as child, index (index)}
          <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} {inSvg} />
        {/each}
      </span>
    {/if}
  {:else if element.tag === 'svg'}
    {@const viewBox = safeViewBox(element)}
    {#if viewBox}
      <div class="svg-frame" data-dil="svg-frame">
        <!-- Прокручиваемая схема должна получать фокус: с клавиатуры её листают стрелками. -->
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div
          class="svg-scroll"
          class:expanded={expanded}
          data-dil="svg-scroll"
          role="region"
          aria-label="Прокрутка схемы"
          tabindex="0"
        >
          <svg
            class="svg"
            data-dil="svg"
            {viewBox}
            role="img"
            aria-label={svgAccessibleLabel(element)}
            preserveAspectRatio="xMidYMid meet"
            style:--dil-svg-max={svgMaxWidth(element)}
            style:--dil-svg-max-height={svgMaxHeight(element)}
          >
            {#each element.children as child, index (index)}
              <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} inSvg={true} />
            {/each}
          </svg>
        </div>
        <button
          type="button"
          class="svg-expand"
          data-dil="svg-expand"
          aria-expanded={expanded}
          onclick={() => {
            expanded = !expanded;
          }}
        >{expanded ? 'Свернуть схему' : 'Увеличить схему'}</button>
        {#if svgHasLiteralColor(element)}
          <p class="svg-color-note" data-dil="svg-color-note">Цвета схемы фиксированные и не следуют теме — детали могут сливаться с фоном.</p>
        {/if}
      </div>
    {/if}
  {:else if element.tag === 'g'}
    <g data-dil="g">
      {#each element.children as child, index (index)}
        <DilNodeView controls={controls} node={child} state={stateValues} depth={depth + 1} {groupValue} inSvg={true} />
      {/each}
    </g>
  {:else if element.tag === 'circle'}
    {@const fill = svgPaint(element, 'fill')}
    {@const stroke = svgPaint(element, 'stroke')}
    <circle
      class="shape {svgPaintClass(fill, 'fill')} {svgPaintClass(stroke, 'stroke')}"
      data-dil="circle"
      cx={svgNumber(element, 'cx')}
      cy={svgNumber(element, 'cy')}
      r={svgNumber(element, 'r', 0, 4096)}
      stroke-width={svgNumber(element, 'stroke-width', 0, 32)}
      style={svgPaintStyle(fill, stroke)}
    ></circle>
  {:else if element.tag === 'rect'}
    {@const fill = svgPaint(element, 'fill')}
    {@const stroke = svgPaint(element, 'stroke')}
    <rect
      class="shape {svgPaintClass(fill, 'fill')} {svgPaintClass(stroke, 'stroke')}"
      data-dil="rect"
      x={svgNumber(element, 'x')}
      y={svgNumber(element, 'y')}
      width={svgNumber(element, 'width', 0, 4096)}
      height={svgNumber(element, 'height', 0, 4096)}
      rx={svgNumber(element, 'rx', 0, 4096)}
      ry={svgNumber(element, 'ry', 0, 4096)}
      stroke-width={svgNumber(element, 'stroke-width', 0, 32)}
      style={svgPaintStyle(fill, stroke)}
    ></rect>
  {:else if element.tag === 'line'}
    {@const stroke = svgPaint(element, 'stroke')}
    <line
      class="shape line-shape {svgPaintClass(stroke, 'stroke')}"
      data-dil="line"
      x1={svgNumber(element, 'x1')}
      y1={svgNumber(element, 'y1')}
      x2={svgNumber(element, 'x2')}
      y2={svgNumber(element, 'y2')}
      stroke-width={svgNumber(element, 'stroke-width', 0, 32)}
      style={svgPaintStyle(null, stroke)}
    ></line>
  {:else if element.tag === 'polyline'}
    {@const fill = svgPaint(element, 'fill')}
    {@const stroke = svgPaint(element, 'stroke')}
    {@const points = svgPoints(element)}
    {#if points}
      <polyline
        class="shape line-shape {svgPaintClass(fill, 'fill')} {svgPaintClass(stroke, 'stroke')}"
        data-dil="polyline"
        {points}
        stroke-width={svgNumber(element, 'stroke-width', 0, 32)}
        style={svgPaintStyle(fill, stroke)}
      ></polyline>
    {/if}
  {:else if element.tag === 'polygon'}
    {@const fill = svgPaint(element, 'fill')}
    {@const stroke = svgPaint(element, 'stroke')}
    {@const points = svgPoints(element)}
    {#if points}
      <polygon
        class="shape {svgPaintClass(fill, 'fill')} {svgPaintClass(stroke, 'stroke')}"
        data-dil="polygon"
        {points}
        stroke-width={svgNumber(element, 'stroke-width', 0, 32)}
        style={svgPaintStyle(fill, stroke)}
      ></polygon>
    {/if}
  {/if}
{/if}

<style>
  .box,
  .row,
  .col,
  .grid,
  .grid-item,
  .text,
  .svg,
  .radio-group {
    min-width: 0;
    max-width: 100%;
  }

  .box {
    display: flex;
    flex-direction: column;
    gap: calc(var(--dil-gap, 0) * var(--s2));
    padding: calc(var(--dil-pad, 0) * var(--s2));
    overflow-wrap: anywhere;
  }
  .box.has-frame {
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-card);
    background: var(--surface);
  }
  .box.bg-surface { background: var(--surface); }
  .box.bg-secondary { background: var(--raised); }
  .box.bg-muted { background: var(--hover); }
  .box.bg-accent-soft { background: var(--accent-soft); }
  .box.bg-success-soft { background: var(--success-soft); }
  .box.bg-warning-soft { background: var(--warning-soft); }
  .box.bg-danger-soft { background: var(--danger-soft); }
  .box.radius-none { border-radius: var(--s0); }
  .box.radius-sm { border-radius: var(--radius-sm); }
  .box.radius-md { border-radius: var(--radius); }
  .box.radius-lg { border-radius: var(--radius-card); }
  .box.radius-full { border-radius: calc(var(--target) / 2); }

  .row,
  .col {
    display: flex;
    gap: calc(var(--dil-gap, 0) * var(--s2));
    padding: calc(var(--dil-pad, 0) * var(--s2));
  }
  .row {
    flex-direction: row;
    flex-wrap: wrap;
    align-items: center;
  }
  .col { flex-direction: column; }
  .row-align-start { align-items: flex-start; }
  .row-align-center { align-items: center; }
  .row-align-end { align-items: flex-end; }
  .row-justify-start { justify-content: flex-start; }
  .row-justify-center { justify-content: center; }
  .row-justify-end { justify-content: flex-end; }
  .row-justify-between { justify-content: space-between; }
  .row-justify-around { justify-content: space-around; }

  .grid {
    display: grid;
    grid-template-columns: repeat(var(--dil-cols, 1), minmax(0, 1fr));
    gap: calc(var(--dil-gap, 0) * var(--s2));
    padding: calc(var(--dil-pad, 0) * var(--s2));
  }
  .grid-item {
    grid-column: span var(--dil-span, 1);
    overflow-wrap: anywhere;
  }
  @container (max-width: 30rem) {
    .grid { grid-template-columns: repeat(var(--dil-cols-narrow, 1), minmax(0, 1fr)); }
    .grid-item { grid-column: span var(--dil-span-narrow, 1); }
  }
  @container (max-width: 18rem) {
    .grid { grid-template-columns: repeat(var(--dil-cols-tight, 1), minmax(0, 1fr)); }
    .grid-item { grid-column: span var(--dil-span-tight, 1); }
  }

  .divider {
    flex: none;
    height: var(--hairline);
    margin-block: var(--s2);
    border: var(--s0);
    background: var(--line);
  }
  .divider.vertical {
    align-self: stretch;
    width: var(--hairline);
    height: auto;
    min-height: var(--s12);
    margin-block: var(--s0);
    margin-inline: var(--s2);
  }

  .title {
    margin: var(--s0);
    color: var(--text);
    font-size: var(--fs-title);
    font-weight: var(--weight-semibold);
    line-height: var(--lh-tight);
    letter-spacing: var(--tracking-tight);
    overflow-wrap: anywhere;
  }
  .caption {
    display: block;
    color: var(--muted);
    font-size: var(--fs-sm);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
  .text {
    display: inline;
    overflow-wrap: anywhere;
  }
  .text.wrap { white-space: pre-wrap; }
  .text.tabular { font-variant-numeric: tabular-nums; }

  .size-xs { font-size: var(--fs-xs); }
  .size-sm { font-size: var(--fs-sm); }
  .size-md { font-size: var(--fs-body); }
  .size-lg { font-size: var(--fs-title); }
  .size-xl { font-size: var(--fs-symbol); }
  .size-2xl { font-size: var(--fs-heading); }
  .weight-normal { font-weight: var(--weight-normal); }
  .weight-medium { font-weight: var(--weight-medium); }
  .weight-semibold { font-weight: var(--weight-semibold); }
  .weight-bold { font-weight: var(--weight-bold); }
  .align-start { text-align: left; }
  .align-center { text-align: center; }
  .align-end { text-align: right; }

  .ink-default { color: var(--text); }
  .ink-muted { color: var(--muted); }
  .ink-subtle { color: var(--secondary); }
  .ink-accent { color: var(--accent); }
  .ink-success { color: var(--success); }
  .ink-warning { color: var(--warning); }
  .ink-danger { color: var(--danger); }
  .ink-info { color: var(--blue); }

  .badge {
    display: inline-flex;
    align-items: center;
    gap: var(--s2);
    max-width: 100%;
    padding: var(--s1) var(--s4);
    border-radius: var(--radius-sm);
    background: var(--chip);
    color: var(--chip-text);
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
    line-height: var(--lh-tight);
    overflow-wrap: anywhere;
  }
  .badge.numeric { font-variant-numeric: tabular-nums; }
  .badge-soft.ink-muted { background: var(--raised); color: var(--secondary); }
  .badge-soft.ink-subtle { background: var(--raised); color: var(--secondary); }
  .badge-soft.ink-accent { background: var(--accent-soft); color: var(--accent); }
  .badge-soft.ink-success { background: var(--success-soft); color: var(--success); }
  .badge-soft.ink-warning { background: var(--warning-soft); color: var(--warning); }
  .badge-soft.ink-danger { background: var(--danger-soft); color: var(--danger); }
  .badge-soft.ink-info { background: var(--accent-soft); color: var(--blue); }
  .badge-solid {
    border: var(--hairline) solid var(--transparent);
    background: var(--text);
    color: var(--bg);
  }
  .badge-solid.ink-default { background: var(--text); color: var(--bg); }
  .badge-solid.ink-muted { background: var(--muted); color: var(--bg); }
  .badge-solid.ink-subtle { background: var(--secondary); color: var(--bg); }
  .badge-solid.ink-accent { background: var(--accent); color: var(--accent-ink); }
  .badge-solid.ink-success { background: var(--success); color: var(--bg); }
  .badge-solid.ink-warning { background: var(--warning); color: var(--bg); }
  .badge-solid.ink-danger { background: var(--danger); color: var(--bg); }
  .badge-solid.ink-info { background: var(--blue); color: var(--bg); }
  .badge-outline {
    border: var(--hairline) solid var(--control-line);
    background: var(--transparent);
    color: var(--text);
  }
  .badge-outline.ink-accent { border-color: var(--accent); color: var(--accent); }
  .badge-outline.ink-success { border-color: var(--success); color: var(--success); }
  .badge-outline.ink-warning { border-color: var(--warning); color: var(--warning); }
  .badge-outline.ink-danger { border-color: var(--danger); color: var(--danger); }
  .badge-outline.ink-info { border-color: var(--blue); color: var(--blue); }
  .badge-ghost { background: var(--transparent); color: var(--text); }

  .icon {
    display: block;
    flex: none;
    width: var(--icon);
    height: var(--icon);
    fill: var(--transparent);
    stroke: currentColor;
    stroke-width: var(--focus-width);
  }
  .icon.size-xs,
  .icon.size-sm { width: var(--icon-small); height: var(--icon-small); }
  .icon.size-md { width: var(--icon); height: var(--icon); }
  .icon.size-lg { width: var(--s10); height: var(--s10); }
  .icon.size-xl { width: var(--s11); height: var(--s11); }
  .icon-fallback {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex: none;
    width: var(--icon-small);
    height: var(--icon-small);
    border: var(--hairline) dashed var(--control-line);
    border-radius: var(--radius-round);
    color: var(--muted);
    font-size: var(--fs-xs);
    line-height: var(--lh-tight);
  }
  .icon-fallback.size-md { width: var(--icon); height: var(--icon); }
  .icon-fallback.size-lg { width: var(--s10); height: var(--s10); }
  .icon-fallback.size-xl { width: var(--s11); height: var(--s11); }

  .bold { font-weight: var(--weight-semibold); }
  .italic { font-style: italic; }
  .inline-code {
    padding-inline: var(--s1);
    border-radius: var(--radius-sm);
    background: var(--raised);
    font-family: var(--font-mono);
    font-size: var(--fs-meta);
    overflow-wrap: anywhere;
  }
  .code-block {
    max-width: 100%;
    margin: var(--s0);
    padding: var(--s5) var(--s6);
    overflow-x: auto;
    overflow-wrap: normal;
    border-radius: var(--radius-sm);
    background: var(--code);
    color: var(--text);
    font-size: var(--fs-sm);
    line-height: var(--lh-code);
  }
  .code-block code { font-family: var(--font-mono); }

  .radio-group {
    display: flex;
    flex-direction: column;
    gap: calc(var(--dil-gap, 0) * var(--s2));
    overflow-wrap: anywhere;
  }
  .radio-group.horizontal {
    flex-direction: row;
    flex-wrap: wrap;
  }
  .radio {
    display: flex;
    align-items: flex-start;
    gap: var(--s3);
    min-width: 0;
    max-width: 100%;
    min-height: var(--target);
    padding-block: var(--s1);
    cursor: default;
  }
  .radio input {
    flex: none;
    width: var(--s8);
    height: var(--s8);
    margin: var(--s1) var(--s0) var(--s0);
    accent-color: var(--accent);
  }
  .radio-label { min-width: 0; overflow-wrap: anywhere; }
  .field-label {
    color: var(--secondary);
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
  }
  .preview-area {
    display: block;
    width: 100%;
    max-width: 100%;
    padding: var(--s4) var(--s5);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--secondary);
    font: inherit;
    font-size: var(--fs-body);
    line-height: var(--lh-body);
    resize: none;
  }
  .preview-button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    align-self: flex-start;
    min-height: var(--target);
    max-width: 100%;
    padding-inline: var(--s9);
    border: var(--hairline) dashed var(--control-line);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--secondary);
    font: inherit;
    font-weight: var(--weight-medium);
    overflow-wrap: anywhere;
    cursor: default;
  }
  button.preview-button { cursor: pointer; }

  .svg-frame {
    display: flex;
    flex-direction: column;
    gap: var(--s2);
    min-width: 0;
    max-width: 100%;
  }
  .svg-scroll {
    min-width: 0;
    max-width: 100%;
    overflow-x: auto;
    overflow-y: hidden;
  }
  .svg-scroll:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  .svg-scroll.expanded {
    max-height: min(70dvh, calc(var(--preview-height) * 3));
    overflow: auto;
  }
  .svg {
    display: block;
    width: 100%;
    max-width: var(--dil-svg-max, 100%);
    height: auto;
    max-height: min(var(--dil-svg-max-height, 60dvh), 60dvh);
    overflow: hidden;
    color: var(--text);
  }
  .svg-scroll.expanded .svg {
    width: 200%;
    max-width: var(--dil-svg-max, none);
    max-height: var(--dil-svg-max-height, none);
  }
  .svg-expand {
    align-self: flex-start;
    min-height: var(--target);
    padding-inline: var(--s6);
    border: var(--hairline) solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--raised);
    color: var(--secondary);
    font: inherit;
    font-size: var(--fs-sm);
    font-weight: var(--weight-medium);
    cursor: pointer;
  }
  .svg-expand:focus-visible {
    outline: var(--focus-width) solid var(--accent);
    outline-offset: var(--s1);
  }
  .svg-color-note {
    margin: var(--s0);
    color: var(--muted);
    font-size: var(--fs-xs);
    line-height: var(--lh-body);
    overflow-wrap: anywhere;
  }
  .svg-text {
    fill: var(--text);
    font-family: var(--font-sans);
  }
  .svg-text:not([font-size]) {
    font-size: var(--fs-sm);
  }
  .shape { fill: var(--text); stroke: none; }
  .line-shape { fill: none; stroke: var(--text); }
  .fill-default { fill: var(--text); }
  .fill-muted { fill: var(--muted); }
  .fill-subtle { fill: var(--secondary); }
  .fill-accent { fill: var(--accent); }
  .fill-success { fill: var(--success); }
  .fill-warning { fill: var(--warning); }
  .fill-danger { fill: var(--danger); }
  .fill-info { fill: var(--blue); }
  .fill-none { fill: none; }
  .fill-current { fill: currentColor; }
  .fill-rgb { --dil-fill: currentColor; fill: var(--dil-fill); }
  .stroke-default { stroke: var(--text); }
  .stroke-muted { stroke: var(--muted); }
  .stroke-subtle { stroke: var(--secondary); }
  .stroke-accent { stroke: var(--accent); }
  .stroke-success { stroke: var(--success); }
  .stroke-warning { stroke: var(--warning); }
  .stroke-danger { stroke: var(--danger); }
  .stroke-info { stroke: var(--blue); }
  .stroke-none { stroke: none; }
  .stroke-current { stroke: currentColor; }
  .stroke-rgb { --dil-stroke: currentColor; stroke: var(--dil-stroke); }
</style>
