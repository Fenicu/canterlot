import type { GoChoice, GoIntentInput, GoIntentPayload } from './types.js';

/** Сохранённое намерение из ответа или запроса; пустое поле — прежний путь, не Авто. */
export function goChoiceFromIntent(input: GoIntentInput | null | undefined): GoChoice {
  if (!input) return { kind: 'absent' };
  if (input.kind === 'auto') return { kind: 'auto' };
  if (input.kind === 'explicit' && typeof input.account === 'string' && input.account.length > 0) {
    return { kind: 'explicit', account: input.account };
  }
  return { kind: 'absent' };
}

/** Проводная форма: отсутствие выбора не шлёт поле, Авто не шлёт account. */
export function toGoIntentPayload(choice: GoChoice): GoIntentPayload | null {
  if (choice.kind === 'absent') return null;
  if (choice.kind === 'auto') return { kind: 'auto' };
  return { kind: 'explicit', account: choice.account };
}

/**
 * В тело запроса с намерением: пустое удаляет прежнее поле, чтобы не превратить
 * его в явный выбор или Авто. Возвращается новый объект.
 */
export function withGoIntent<T extends Record<string, unknown>>(
  body: T,
  choice: GoChoice,
): Omit<T, 'go_intent'> & { go_intent?: GoIntentPayload } {
  const rest: Record<string, unknown> = { ...body };
  delete rest.go_intent;
  const payload = toGoIntentPayload(choice);
  if (!payload) return rest as Omit<T, 'go_intent'> & { go_intent?: GoIntentPayload };
  return { ...rest, go_intent: payload } as Omit<T, 'go_intent'> & { go_intent?: GoIntentPayload };
}

/** Значение для select: absent, auto или explicit:<публичное имя>. */
export function goChoiceValue(choice: GoChoice): string {
  if (choice.kind === 'absent') return 'absent';
  if (choice.kind === 'auto') return 'auto';
  return `explicit:${choice.account}`;
}

export function goChoiceFromValue(value: string): GoChoice {
  if (value === 'auto') return { kind: 'auto' };
  if (value.startsWith('explicit:')) {
    const account = value.slice('explicit:'.length);
    if (account.length > 0) return { kind: 'explicit', account };
  }
  return { kind: 'absent' };
}
