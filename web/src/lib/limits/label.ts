import { resetPhrase } from '#lib/format/countdown.js';
import type { Pair } from './subscriptions.js';

/** Всё, что значок, карточка и стопка знаков говорят глазами, — одной фразой для чтения вслух. */
export function pairLabel(pair: Pair): string {
  const tight = pair.tight;
  return [
    pair.name,
    tight ? `осталось ${tight.meter.text}, ${tight.label.toLocaleLowerCase('ru-RU')}` : 'нет данных',
    tight ? resetPhrase(tight.meter.resetLong) : '',
    tight?.meter.forecast?.before ? tight.meter.forecast.long : '',
    pair.reserve ? 'резерв недели' : '',
    pair.estimated ? 'оценка' : '',
    pair.status ? `${pair.status.company}: ${pair.status.text}` : '',
    pair.poll?.failure ? `ошибка опроса: ${pair.poll.failure}` : ''
  ].filter(Boolean).join(', ');
}
