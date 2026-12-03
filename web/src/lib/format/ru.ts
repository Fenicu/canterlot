const rules = new Intl.PluralRules('ru');
const clockFmt = new Intl.DateTimeFormat('ru-RU', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const dayFmt = new Intl.DateTimeFormat('ru-RU', { day: 'numeric', month: 'long' });
const shortDayFmt = new Intl.DateTimeFormat('ru-RU', { day: 'numeric', month: 'short' });
const shortDateFmt = new Intl.DateTimeFormat('ru-RU', { day: '2-digit', month: '2-digit' });
const numericDateFmt = new Intl.DateTimeFormat('ru-RU', { day: '2-digit', month: '2-digit', year: 'numeric' });
const weekdayFmt = new Intl.DateTimeFormat('ru-RU', { weekday: 'short' });
const numberFmt = new Intl.NumberFormat('ru-RU');
const fullStampFmts = new Map<string, Intl.DateTimeFormat>();

/** Полная подпись времени: дата, год и секунды. Форматтер кэшируется по часовому поясу. */
function fullStampFormat(timeZone?: string): Intl.DateTimeFormat {
	const key = timeZone ?? '';
	let format = fullStampFmts.get(key);
	if (!format) {
		format = new Intl.DateTimeFormat('ru-RU', {
			weekday: 'long',
			day: 'numeric',
			month: 'long',
			year: 'numeric',
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			hourCycle: 'h23',
			...(timeZone ? { timeZone } : {})
		});
		fullStampFmts.set(key, format);
	}
	return format;
}

function sameDay(a: Date, b: Date): boolean {
	return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

function dayBefore(now: Date, ts: Date): boolean {
	const prev = new Date(now);
	prev.setDate(prev.getDate() - 1);
	return sameDay(prev, ts);
}

function dayAfter(now: Date, ts: Date): boolean {
	const next = new Date(now);
	next.setDate(next.getDate() + 1);
	return sameDay(next, ts);
}

/** День перед часами: сегодня пусто, соседние дни словом, остальные короткой датой с чужим годом. */
function dayPrefix(ts: number, now: number): string {
	const date = new Date(ts);
	const today = new Date(now);
	if (sameDay(date, today)) return '';
	if (dayBefore(today, date)) return 'вчера';
	if (dayAfter(today, date)) return 'завтра';
	const label = shortDayFmt.format(date);
	return date.getFullYear() === today.getFullYear() ? label : `${label} ${date.getFullYear()}`;
}

function capitalize(value: string): string {
	return value.length === 0 ? value : value[0]!.toLocaleUpperCase('ru-RU') + value.slice(1);
}

function grouped(n: number): string {
	return numberFmt.format(n).replace(/[\u00a0\u202f]/g, ' ');
}

export const fmt = {
	duration(ms: number): string {
		const sign = ms < 0 ? '-' : '';
		const abs = Math.abs(ms);
		if (abs < 1000) {
			const seconds = abs / 1000;
			const text = seconds.toFixed(1).replace('.', ',');
			return `${sign}${text} с`;
		}
		const total = Math.floor(abs / 1000);
		const hours = Math.floor(total / 3600);
		const minutes = Math.floor((total % 3600) / 60);
		const seconds = total % 60;
		const parts: string[] = [];
		if (hours) parts.push(`${hours} ч`);
		if (minutes) parts.push(`${minutes} мин`);
		if (seconds) parts.push(`${seconds} с`);
		if (parts.length === 0) parts.push('0 с');
		return sign + parts.join(' ');
	},
	durationCoarse(ms: number): string {
		if (Math.abs(ms) < 60_000) return fmt.duration(ms);
		const total = Math.floor(Math.abs(ms) / 60_000);
		const hours = Math.floor(total / 60);
		const minutes = total % 60;
		return [hours ? `${hours} ч` : '', minutes ? `${minutes} мин` : ''].filter(Boolean).join(' ');
	},
	/** «1 ч 5 мин из 4 ч 19 мин»: работа внутри ходов против их общей длительности. */
	worked(workingMs: number, totalMs: number): string {
		const working = fmt.durationCoarse(Math.max(0, workingMs));
		const total = fmt.durationCoarse(Math.max(0, totalMs));
		return Math.abs(totalMs - workingMs) < 1000 ? total : `${working} из ${total}`;
	},
	clock(ts: number): string {
		return clockFmt.format(ts);
	},
	/** Дата без времени: «2 ноября», с годом, если он не текущий. */
	date(ts: number, now: number): string {
		const date = new Date(ts);
		const label = dayFmt.format(date);
		return date.getFullYear() === new Date(now).getFullYear() ? label : `${label} ${date.getFullYear()}`;
	},
	/**
	 * Время сообщения, события или строки списка: сегодня только часы, вчера с подписью,
	 * раньше — короткая дата и часы («5 нояб. 14:03»), с годом, если он не текущий.
	 */
	messageTime(ts: number, now: number): string {
		return fmt.whenTime(ts, now);
	},
	/** То же для любого направления: будущий срок читается как «завтра 09:00» или «12 нояб. 09:00». */
	whenTime(ts: number, now: number): string {
		return [dayPrefix(ts, now), clockFmt.format(ts)].filter(Boolean).join(' ');
	},
	/** Для фраз с предлогом: «в 14:03», «завтра в 09:00», «12 нояб. в 09:00». */
	whenAt(ts: number, now: number): string {
		return [dayPrefix(ts, now), `в ${clockFmt.format(ts)}`].filter(Boolean).join(' ');
	},
	/** Короткая дата без года: «12.12», как в подсказках о конце входа. */
	shortDate(ts: number): string {
		return shortDateFmt.format(ts);
	},
	/** Дата цифрами с годом: «02.12.2026», как у сгорающих сбросов. */
	numericDate(ts: number): string {
		return numericDateFmt.format(ts);
	},
	/** Дата и время: «28 октября, 15:00», с годом, если он не текущий. */
	stamp(ts: number, now: number): string {
		return `${fmt.date(ts, now)}, ${clockFmt.format(ts)}`;
	},
	/**
	 * Полная дата и точное время: «пятница, 6 ноября 2026, 16:35:12».
	 * Часовой пояс — местный, если не задан явно.
	 */
	fullStamp(ts: number, timeZone?: string): string {
		if (!Number.isFinite(ts)) return '';
		const parts = fullStampFormat(timeZone).formatToParts(ts);
		const value = (type: string): string => parts.find((part) => part.type === type)?.value ?? '';
		return `${value('weekday')}, ${value('day')} ${value('month')} ${value('year')}, ${value('hour')}:${value('minute')}:${value('second')}`;
	},
	/** Диапазон дат ISO: «24–30 октября» или «28 октября – 2 ноября». */
	dayRange(from: string | undefined, to: string | undefined): string {
		if (!from || !to) return from ?? to ?? '';
		const [first, last] = [new Date(`${from}T12:00:00`), new Date(`${to}T12:00:00`)];
		if (first.getMonth() === last.getMonth()) return `${first.getDate()}–${dayFmt.format(last)}`;
		return `${dayFmt.format(first)} – ${dayFmt.format(last)}`;
	},
	dayLabel(ts: number, now: number): string {
		const date = new Date(ts);
		const today = new Date(now);
		const label = dayFmt.format(date);
		if (sameDay(date, today)) return `Сегодня, ${label}`;
		if (dayBefore(today, date)) return `Вчера, ${label}`;
		return label;
	},
	resetAt(ts: number, now: number): string {
		if (!Number.isFinite(ts) || !Number.isFinite(now)) return '';
		const date = new Date(ts);
		const weekday = capitalize(weekdayFmt.format(date).replace('.', ''));
		return `${weekday}, ${dayFmt.format(date)} · ${clockFmt.format(date)}`;
	},
	pct(permille: number): string {
		const value = permille / 10;
		const rounded = Number.isInteger(value) ? String(value) : value.toFixed(1).replace('.', ',');
		return `${rounded}%`;
	},
	pctApprox(permille: number): string {
		const value = permille / 10;
		return `≈ ${value.toFixed(1).replace('.', ',')}%`;
	},
	tokens(n: number): string {
		return grouped(n);
	},
	/**
	 * Компактные токены для узких таблиц: до миллиона как есть, дальше «516,7 млн»
	 * и «1,32 млрд». Три значащие цифры, но не меньше одной после запятой.
	 * `short`: под миллионом короткая запись «237,9 тыс.» вместо «237 900».
	 */
	tokensCompact(n: number, opts?: { short?: boolean }): string {
		const abs = Math.abs(n);
		if (abs < 1_000_000) return opts?.short ? fmt.tokensShort(n) : grouped(n);
		const compact = (value: number, divisor: number, unit: string): string => {
			const scaled = value / divisor;
			const decimals = Math.abs(scaled) < 10 ? 2 : 1;
			const text = scaled.toFixed(decimals).replace('.', ',').replace(/(,\d*?)0+$/, '$1').replace(/,$/, '');
			return `${text} ${unit}`;
		};
		if (abs >= 1_000_000_000) return compact(n, 1_000_000_000, 'млрд');
		// 999 999 999 млн после округления становится «1000», а это уже миллиард.
		if (Math.abs(Number((n / 1_000_000).toFixed(1))) >= 1000) return compact(n, 1_000_000_000, 'млрд');
		return compact(n, 1_000_000, 'млн');
	},
	/** Число в русской записи: «50», «0,5». */
	number(value: number): string {
		return grouped(value);
	},
	/** Скорость генерации: «142 ток/с», медленнее десяти — с десятыми. */
	tokensPerSecond(value: number): string {
		const text = value < 10 ? value.toFixed(1).replace('.', ',') : grouped(Math.round(value));
		return `${text} ток/с`;
	},
	/** Время до первого токена: «1,8 с»; от минуты — как длительность. */
	firstToken(ms: number): string {
		if (ms >= 60_000) return fmt.duration(ms);
		if (ms < 50) return '< 0,1 с';
		const seconds = ms / 1000;
		return `${seconds < 10 ? seconds.toFixed(1).replace('.', ',') : Math.round(seconds)} с`;
	},
	/** «генерация 142 ток/с · первый токен 1,8 с»; неизвестная часть опускается. */
	speed(tokensPerSecond: number | null | undefined, firstTokenMs: number | null | undefined): string {
		const parts: string[] = [];
		if (tokensPerSecond != null) parts.push(`генерация ${fmt.tokensPerSecond(tokensPerSecond)}`);
		if (firstTokenMs != null) parts.push(`первый токен ${fmt.firstToken(firstTokenMs)}`);
		return parts.join(' · ');
	},
	/** Коротко для строк ленты: «980 тыс.», «1 млн», «28 млрд», «640». */
	tokensShort(n: number): string {
		const short = (value: number, unit: string): string => {
			const text = Number.isInteger(value) ? String(value) : value.toFixed(1).replace('.', ',');
			return `${text} ${unit}`;
		};
		const scaled = (divisor: number): number => Math.round(n / (divisor / 10)) / 10;
		if (n >= 1_000_000_000) return short(scaled(1_000_000_000), 'млрд');
		if (n >= 1_000_000) {
			const millions = scaled(1_000_000);
			// 999 950 000 округляется до «1000 млн», а это уже миллиард.
			return millions >= 1000 ? short(scaled(1_000_000_000), 'млрд') : short(millions, 'млн');
		}
		if (n >= 1_000) {
			const thousands = scaled(1_000);
			// 999 950 округляется до «1000 тыс.», а это уже миллион.
			return thousands >= 1000 ? short(scaled(1_000_000), 'млн') : short(thousands, 'тыс.');
		}
		return grouped(n);
	},
	bytes(n: number): string {
		const units = ['Б', 'КиБ', 'МиБ', 'ГиБ'];
		let value = n;
		let unit = 0;
		while (value >= 1024 && unit < units.length - 1) {
			value /= 1024;
			unit += 1;
		}
		const text = Number.isInteger(value) ? String(value) : value.toFixed(1).replace('.', ',');
		return `${text} ${units[unit]}`;
	},
	/** Свободное место в десятичных гигабайтах: «24 ГБ». */
	gb(n: number): string {
		return `${grouped(Math.round(n / 1_000_000_000))} ГБ`;
	},
	plural(n: number, forms: [string, string, string]): string {
		const category = rules.select(n);
		if (category === 'one') return forms[0];
		if (category === 'few') return forms[1];
		return forms[2];
	},
	ago(ts: number, now: number): string {
		const delta = Math.max(0, now - ts);
		const seconds = Math.floor(delta / 1000);
		if (seconds < 1) return 'только что';
		if (seconds < 60) return `${seconds} ${fmt.plural(seconds, ['секунду', 'секунды', 'секунд'])} назад`;
		const minutes = Math.floor(seconds / 60);
		if (minutes < 60) return `${minutes} ${fmt.plural(minutes, ['минуту', 'минуты', 'минут'])} назад`;
		const hours = Math.floor(minutes / 60);
		if (hours < 24) return `${hours} ${fmt.plural(hours, ['час', 'часа', 'часов'])} назад`;
		const days = Math.floor(hours / 24);
		return `${days} ${fmt.plural(days, ['день', 'дня', 'дней'])} назад`;
	}
};
