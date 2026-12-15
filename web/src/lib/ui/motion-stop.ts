// Один наблюдатель на все короткие переходы. CSS останавливается сам;
// у WAAPI и у ожидающих конца анимации компонентов нужно ещё снять временное состояние.
const active = new Set<() => void>();
let media: MediaQueryList | undefined;
let observer: MutationObserver | undefined;

function stopped() {
  return document.hidden || media?.matches || document.documentElement.dataset.motion === 'off';
}

function check() {
  if (stopped()) for (const stop of [...active]) stop();
}

/**
 * У Svelte длительность берётся в начале перехода, в том числе для обратного пути.
 * `finish`, а не `cancel`: нужен обычный конец перехода, чтобы снять уходящий узел.
 * Отмечаем только узлы переходов, не трогаем счётчики времени и другие анимации WAAPI.
 */
export function watchTransitions() {
  const moving = new WeakSet<EventTarget>();
  function finish(animation: Animation) {
    if (animation.playState !== 'running' || animation instanceof CSSAnimation || animation instanceof CSSTransition) return;
    const target = (animation.effect as KeyframeEffect | null)?.target;
    if (target && moving.has(target) && animation.effect?.getTiming().iterations !== Infinity) animation.finish();
  }
  function start(event: Event) {
    const node = event.target;
    if (!(node instanceof Element)) return;
    moving.add(node);
    // Смена настройки могла попасть между расчётом перехода и созданием его анимации.
    if (stopped()) queueMicrotask(() => node.getAnimations?.().forEach(finish));
  }
  function end(event: Event) {
    if (event.target) moving.delete(event.target);
  }
  const unwatch = onMotionStop(() => document.getAnimations?.().forEach(finish));
  for (const event of ['introstart', 'outrostart']) document.addEventListener(event, start, true);
  for (const event of ['introend', 'outroend']) document.addEventListener(event, end, true);
  return () => {
    unwatch();
    for (const event of ['introstart', 'outrostart']) document.removeEventListener(event, start, true);
    for (const event of ['introend', 'outroend']) document.removeEventListener(event, end, true);
  };
}

export function onMotionStop(stop: () => void): () => void {
  if (!active.size) {
    media = window.matchMedia?.('(prefers-reduced-motion: reduce)');
    media?.addEventListener?.('change', check);
    document.addEventListener('visibilitychange', check);
    observer = new MutationObserver(check);
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-motion'] });
  }
  active.add(stop);
  return () => {
    if (!active.delete(stop) || active.size) return;
    media?.removeEventListener?.('change', check);
    document.removeEventListener('visibilitychange', check);
    observer?.disconnect();
  };
}
