import { durationMs, easing, motionScale, prefersReducedMotion } from '#lib/motion.js';
import { onMotionStop } from '#lib/ui/motion-stop.js';

function now(): number {
  return typeof performance === 'undefined' ? Date.now() : performance.now();
}

function shiftPx(node: HTMLElement): number {
  if (typeof getComputedStyle !== 'function') return 0;
  const value = parseFloat(getComputedStyle(node).getPropertyValue('--shift-enter'));
  return Number.isFinite(value) ? value : 0;
}

/**
 * Мягкий вход новой карточки: прозрачность и малый подъём снизу токенами движения.
 * Действие висит на корне карточки и запускается только для живого появления; при
 * выключенном или уменьшенном движении ничего не пишет, а выключение посреди хода
 * сразу снимает стили, чтобы не осталось застывшего сдвига или прозрачности.
 */
export function enterCard(node: HTMLElement, fresh: boolean) {
  if (!fresh || prefersReducedMotion() || motionScale() <= 0) return;
  const duration = durationMs('--duration-expand');
  if (!(duration > 0)) return;
  const shift = shiftPx(node);
  const ease = easing('--ease-expand');
  const startedAt = now();
  let settled = false;
  let frame = 0;
  let unwatch: () => void = () => undefined;

  const clear = (): void => {
    node.style.opacity = '';
    node.style.transform = '';
  };
  const finish = (): void => {
    if (settled) return;
    settled = true;
    if (frame) cancelAnimationFrame(frame);
    frame = 0;
    unwatch();
    clear();
  };
  const step = (): void => {
    frame = 0;
    if (settled) return;
    if (
      !node.isConnected ||
      document.hidden ||
      prefersReducedMotion() ||
      motionScale() <= 0
    ) {
      finish();
      return;
    }
    const progress = Math.min(1, Math.max(0, (now() - startedAt) / duration));
    if (progress >= 1) {
      finish();
      return;
    }
    const eased = ease(progress);
    node.style.opacity = String(eased);
    node.style.transform = `translateY(${Number(((1 - eased) * shift).toFixed(3))}px)`;
    frame = requestAnimationFrame(step);
  };

  node.style.opacity = '0';
  node.style.transform = `translateY(${Number(shift.toFixed(3))}px)`;
  unwatch = onMotionStop(finish);
  frame = requestAnimationFrame(step);
  return { destroy: finish };
}
