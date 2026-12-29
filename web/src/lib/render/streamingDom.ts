import { blockquoteSources, decorateCode, decorateQuotes, listenForCopy, makeCodeFocusable } from './copy';
import { highlightWithin } from './highlight';
import { caretInTail, markRevealWords } from './reveal';
import { preserveSelection } from './selection';
import type { StreamingResult } from './streamingMarkdown';

interface View {
  rendered: StreamingResult;
  streaming: boolean;
  source?: string;
  animate: boolean;
  newWords: number;
  finished: (word: HTMLElement) => void;
}

// Сюда попадает только очищенная разметка Markdown. Сырой хвост дописывается текстом.
function parse(html: string): HTMLElement {
  const body = new DOMParser().parseFromString(`<body>${html}</body>`, 'text/html').body;
  makeCodeFocusable(body);
  decorateCode(body);
  return body;
}

function patch(current: ChildNode, next: ChildNode): ChildNode {
  if (current.isEqualNode(next)) return current;
  if (current instanceof Text && next instanceof Text && next.data.startsWith(current.data)) {
    current.appendData(next.data.slice(current.length));
    return current;
  }
  if (current instanceof Element && next instanceof Element) {
    // Уведомление о копировании живёт до конца своего таймера на прежней кнопке.
    if (current instanceof HTMLButtonElement && next instanceof HTMLButtonElement &&
        current.dataset.copy === 'code' && next.dataset.copy === 'code') return current;
    // Край прокрутки принадлежит самому pre и не входит в разметку Markdown.
    if (current instanceof HTMLPreElement && next instanceof HTMLPreElement && current.dataset.fade) {
      next.dataset.fade = current.dataset.fade;
    }
    if (current.cloneNode(false).isEqualNode(next.cloneNode(false))) {
      const update = () => reconcile(current, current.firstChild, next);
      if (current.textContent === next.textContent) preserveSelection(current, update);
      else update();
      return current;
    }
  }
  current.replaceWith(next);
  return next;
}

// Статус кнопки не входит в текст кода. Саму разметку в любом случае проверяет patch.
function blockKey(node: Element): string {
  const content = node.classList.contains('code-block') ? node.querySelector('pre') : node;
  return `${node.tagName}:${content?.textContent}`;
}

// У простого хвоста пробелы могут прийти отдельными дельтами. Удаляем их
// по краям на месте: браузер сам сдвинет обе границы выделения в тексте.
function trimPlainEdges(plain: HTMLParagraphElement): void {
  while (plain.firstChild instanceof Text) {
    const node = plain.firstChild;
    node.deleteData(0, node.length - node.data.trimStart().length);
    if (node.length) break;
    node.remove();
  }
  while (plain.lastChild instanceof Text) {
    const node = plain.lastChild;
    node.deleteData(node.data.trimEnd().length, node.length);
    if (node.length) break;
    node.remove();
  }
}

function reconcile(
  host: Element, first: ChildNode | null, fragment?: Element,
  tail?: { plain: HTMLParagraphElement | null; whole?: boolean }
): void {
  let cursor = first;
  function discard(): void {
    const extra = cursor!;
    cursor = extra.nextSibling;
    extra.remove();
  }
  // В финале вставка и удаление могут компенсировать друг друга по числу блоков.
  const align = tail?.whole && first && fragment;
  const plain = tail?.plain;
  // В дельте хвост закрывается первым блоком нового фрагмента. В финале
  // сверяем его на прежнем месте, даже если за ним уже появились абзацы.
  // Каретка идёт отдельным элементом и в число блоков не входит.
  const slot = align && plain
    ? align.children[host.childElementCount - (plain.nextElementSibling ? 2 : 1)]
    : first === plain ? fragment?.firstElementChild : null;
  const keep = plain && slot instanceof HTMLParagraphElement && plain.textContent.trim() === slot.textContent;
  if (keep) trimPlainEdges(plain);
  const blocks = new Map<string, Element[]>();
  if (align) {
    for (const node of Array.from(host.children).reverse()) {
      // Не отдаём этот узел соседнему одинаковому абзацу.
      if (keep && node === plain) continue;
      const key = blockKey(node);
      if (!blocks.has(key)) blocks.set(key, []);
      blocks.get(key)!.push(node);
    }
  }
  for (const child of Array.from(fragment?.childNodes ?? [])) {
    if (align && (cursor instanceof Element || child instanceof Element)) {
      const match = keep && child === slot ? plain
        : child instanceof Element ? blocks.get(blockKey(child))?.pop() : undefined;
      if (match?.parentNode === host) {
        while (cursor !== match) discard();
      } else {
        host.insertBefore(child, cursor);
        continue;
      }
    }
    if (cursor) cursor = patch(cursor, child).nextSibling;
    else host.append(child);
  }
  while (cursor) discard();
}

function appendPlain(paragraph: HTMLElement, text: string, animate: boolean): void {
  if (!animate) {
    paragraph.append(text);
    return;
  }
  for (const part of text.match(/(\s+|\S+)/g) ?? []) {
    if (/^\s+$/.test(part) || part.length > 600) {
      paragraph.append(part);
      continue;
    }
    const word = document.createElement('span');
    word.className = 'reveal-word';
    word.textContent = part;
    paragraph.append(word);
  }
}

/** В потоке закрытые куски больше не обходим. При замене снимка или финале
 * движок отдаёт новый массив, и сверка начинается с начала документа. */
export function streamingDom(host: HTMLElement, initial: View) {
  let previous: View | undefined;
  let closed = 0;
  let boundary: ChildNode | null = null;
  let plain: HTMLParagraphElement | null = null;
  let stopHighlight: (() => void) | undefined;
  const stopCopy = listenForCopy(host);
  const onEnd = (event: AnimationEvent) => {
    const word = event.target;
    if (word instanceof HTMLElement && word.classList.contains('reveal-word')) previous?.finished(word);
  };
  host.addEventListener('animationend', onEnd, true);

  function update(view: View): void {
    const { rendered, streaming, source, animate, newWords } = view;
    const { chunks, tail } = rendered;
    if (rendered === previous?.rendered && streaming === previous.streaming && source === previous.source) return;
    stopHighlight?.();
    const same = chunks === previous?.rendered.chunks;
    const before = previous?.rendered.tail.text ?? '';
    previous = view;
    if (plain && same && closed === chunks.length && tail.text?.startsWith(before)) {
      appendPlain(plain, tail.text.slice(before.length), animate);
      if (!streaming) plain.nextSibling?.remove();
      return;
    }

    const previousPlain = plain;
    plain = null;
    if (!same) {
      closed = 0;
      boundary = null;
    }
    const first = boundary ? boundary.nextSibling : host.firstChild;
    const count = animate ? newWords : 0;
    if (source !== undefined) {
      const html = markRevealWords(chunks[0]!.html, count);
      reconcile(host, host.firstChild, parse(html), { plain: previousPlain, whole: true });
      decorateQuotes(host, blockquoteSources(source));
      stopHighlight = highlightWithin(host);
      return;
    }
    if (closed < chunks.length) {
      const html = chunks.slice(closed).map(chunk => chunk.html).join('');
      reconcile(host, first, parse(html), { plain: previousPlain });
      boundary = host.lastChild;
      closed = chunks.length;
    }

    const start = boundary ? boundary.nextSibling : host.firstChild;
    if (tail.plain) {
      reconcile(host, start);
      plain = document.createElement('p');
      appendPlain(plain, tail.text ?? '', animate);
      host.append(plain);
    } else if (tail.html) {
      const html = markRevealWords(tail.html, count);
      reconcile(host, start, parse(streaming ? caretInTail(html) : html), { plain: previousPlain });
      return;
    } else {
      reconcile(host, start);
    }
    if (streaming) {
      const caret = document.createElement('span');
      caret.className = 'caret';
      caret.setAttribute('aria-hidden', 'true');
      host.append(caret);
    }
  }

  update(initial);
  return {
    update,
    destroy() {
      stopHighlight?.();
      stopCopy();
      host.removeEventListener('animationend', onEnd, true);
    }
  };
}
