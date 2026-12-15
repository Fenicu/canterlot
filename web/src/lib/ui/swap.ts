import { durationMs } from '../motion';
import { onMotionStop } from './motion-stop';

export interface SwapWord {
  /** Слово как есть; пустое убирает элемент из документа. */
  text: string;
  /** Состояние, о котором слово. Движение только при смене ключа: слово при том же состоянии подменяется сразу. */
  key: string;
  /** Подпись при живых часах меняется вместе с ними, без ухода прежнего слова. */
  direct?: boolean;
}

/**
 * Слово состояния («идёт» → «2 записи»): прежнее уходит вверх, новое приходит снизу, как подпись этапа
 * в StageTrack. Действие Svelte: `<span use:swapOn={{ text, key }}></span>`.
 *
 * - Текст пишется в тот же текстовый узел: лента следит, чтобы тикающие подписи не пересоздавали узлы.
 * - Тикающий срок («12 мин» → «13 мин») держит тот же `key`: он подменяется на месте и не двигается.
 * - Опустевшее слово уходит из документа вместе с элементом, когда допроигран уход. На его месте
 *   остаётся пустой комментарий, а при возвращении слова элемент встаёт обратно. Поэтому элемент
 *   должен лежать внутри родительского элемента, а не быть единственным корнем блока шаблона.
 * - При выключенном движении (система или масштаб 0) анимаций нет: слово меняется и убирается сразу.
 */
export function swapOn(node: HTMLElement, initial: SwapWord) {
  let target = initial.text;
  let key = initial.key;
  let flight: Animation | undefined;
  let leaving = false;
  let unwatch: (() => void) | undefined;
  let hole: Comment | undefined;

  /** Текст пишется в существующий текстовый узел, а не заменяет его. */
  function write(text: string) {
    const first = node.firstChild;
    if (first instanceof Text && node.childNodes.length === 1) {
      if (first.data !== text) first.data = text;
    } else node.textContent = text;
  }
  function vanish() {
    if (hole) return;
    hole = document.createComment('');
    node.replaceWith(hole);
  }
  function appear() {
    if (!hole) return;
    hole.replaceWith(node);
    hole = undefined;
  }
  function settle() {
    if (target === '') {
      write('');
      vanish();
    } else {
      appear();
      write(target);
    }
  }
  function cancel() {
    const old = flight;
    flight = undefined;
    leaving = false;
    unwatch?.();
    unwatch = undefined;
    old?.cancel();
  }
  function finish() {
    cancel();
    settle();
  }
  function move(out: boolean, direct = false) {
    if (document.hidden || !node.animate || !durationMs('--duration-label-out')) return finish();
    const style = getComputedStyle(document.documentElement);
    const shift = style.getPropertyValue('--shift-label').trim();
    const easing = style.getPropertyValue(out ? '--ease-exit' : '--ease-label').trim();
    const rest = { opacity: 1, transform: 'none' };
    const edge = { opacity: direct ? 1 : 0, transform: `translateY(${out ? '-' : ''}${shift})` };
    const animation = out
      ? node.animate([rest, edge], { duration: durationMs('--duration-label-out'), easing, fill: 'forwards' })
      : node.animate([edge, rest], { duration: durationMs('--duration-label-in'), easing });
    flight = animation;
    leaving = out;
    unwatch = onMotionStop(finish);
    animation.oncancel = () => { if (animation === flight) finish(); };
    animation.onfinish = () => {
      if (animation !== flight) return;
      finish();
      if (out && target) move(false);
    };
  }

  settle();

  function update(next: SwapWord) {
    target = next.text;
    const changed = next.key !== key;
    key = next.key;
    // Идущий уход сам подхватит новое слово.
    if (leaving && !next.direct) return;
    if (!changed) return settle();
    cancel();
    if (hole || next.direct) {
      settle();
      if (target) move(false, next.direct);
      return;
    }
    move(true);
  }

  return {
    update,
    destroy() {
      cancel();
      hole?.remove();
      hole = undefined;
    }
  };
}
