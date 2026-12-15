/**
 * Когда поле ввода на телефоне может стоять одной строкой («в покое»).
 * Любая причина развёрнутого вида выключает покой: фокус, живой текст, IME,
 * вложения (включая неудавшиеся), подсказка и меню, диктовка, отправка,
 * предупреждение и активное нажатие внутри капсулы.
 */
export interface RestingInput {
	/** Компактный телефонный вид разрешён владельцем и окно сейчас телефонное. */
	enabled: boolean;
	/** Фокус внутри капсулы: поле получило фокус раньше первого символа. */
	focused: boolean;
	/** Нажатие, начавшееся в развёрнутом виде, ещё не завершено кликом или отменой. */
	pressing: boolean;
	hasText: boolean;
	composing: boolean;
	dictating: boolean;
	/** Видимое вложение в лотке, включая сбой загрузки. */
	hasAttachments: boolean;
	suggestion: boolean;
	slashOpen: boolean;
	snippetsOpen: boolean;
	laterOpen: boolean;
	editorOpen: boolean;
	receiving: boolean;
	sending: boolean;
	/** Видимая причина или служебная строка, которую нельзя прятать в покой. */
	warning: boolean;
	/** Нажатие по нижнему ряду ещё не отпущено: поле держит размер, пока ряд не уедет из-под пальца. */
	hold?: boolean;
}

export function restingCompact(input: RestingInput): boolean {
	return (
		input.enabled &&
		!input.focused &&
		!input.pressing &&
		!input.hasText &&
		!input.composing &&
		!input.dictating &&
		!input.hasAttachments &&
		!input.suggestion &&
		!input.slashOpen &&
		!input.snippetsOpen &&
		!input.laterOpen &&
		!input.editorOpen &&
		!input.receiving &&
		!input.sending &&
		!input.warning &&
		!input.hold
	);
}
