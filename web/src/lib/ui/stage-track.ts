import { swapOn } from './swap';

export type Stage = { id: string; label: string; kind?: 'pulse' | 'spin' | 'ring' };
export type StageState = 'active' | 'held' | 'done' | 'error';

export function swapLabel(node: HTMLElement, initial: string) {
  // Проценты и отсчёт обновляются на месте, как время в ленте.
  const word = (text: string) => ({ text, key: text.replace(/\d+(?:[.,:]\d+)*/g, '#') });
  const swap = swapOn(node, word(initial));
  return { update: (text: string) => swap.update(word(text)), destroy: swap.destroy };
}
