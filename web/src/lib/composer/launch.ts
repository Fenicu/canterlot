import { durationMs } from '#lib/motion.js';
import { onMotionStop } from '#lib/ui/motion-stop.js';

const flights = new WeakMap<SVGSVGElement, () => void>();

/**
 * Отправка с нажатия: стрелка улетает вверх из круглой кнопки, а новая поднимается снизу. Подтверждение
 * стоит на самой кнопке, до ответа хаба. Только прозрачность и сдвиг одного значка; кнопка обрезает его
 * своим кругом (`overflow: clip`). Без движения, системного или масштабом 0, стрелка стоит на месте.
 * Вызывается только с нажатия: отправка клавишей Enter остаётся мгновенной.
 */
export function launch(button: HTMLElement | null): void {
  const arrow = button?.querySelector('svg');
  if (!arrow || !button) return;
  flights.get(arrow)?.();
  if (document.hidden || !durationMs('--duration-press') || typeof arrow.animate !== 'function') return;
  const rise = `${button.getBoundingClientRect().height / 2}px`;
  const style = getComputedStyle(arrow);
  let flight = arrow.animate([{ opacity: 1, transform: 'none' }, { opacity: 0, transform: `translateY(-${rise}) scale(.8, 1.2)` }], {
    duration: durationMs('--duration-press'),
    easing: style.getPropertyValue('--ease-exit').trim(),
    fill: 'forwards'
  });
  const stop = () => {
    if (flights.get(arrow) !== stop) return;
    flights.delete(arrow);
    unwatch();
    flight.cancel();
  };
  flights.set(arrow, stop);
  const unwatch = onMotionStop(stop);
  flight.oncancel = stop;
  flight.onfinish = () => {
    if (flights.get(arrow) !== stop) return;
    if (!arrow.isConnected || !durationMs('--duration-enter') || document.hidden) return stop();
    flight.oncancel = null;
    flight.cancel();
    flight = arrow.animate([
      { opacity: 0, transform: `translateY(${rise}) scale(.85)` },
      { opacity: 1, transform: 'translateY(-8%) scale(1.06)', offset: .62 },
      { opacity: 1, transform: 'none' }
    ], { duration: durationMs('--duration-enter'), easing: style.getPropertyValue('--ease-label').trim() });
    flight.onfinish = flight.oncancel = stop;
  };
}
