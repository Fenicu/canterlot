interface SampleTime {
	observed_at?: string | null;
	received_at?: string | null;
}

// Как на хабе, допускаем пять секунд погрешности сверки часов.
// Обе отметки в часах хаба. Отставание телефона не портит достоверный замер.
export function sampleAgeMs(sample: SampleTime, now: number): number | null {
	if (!sample.observed_at) return null;
	const observed = Date.parse(sample.observed_at);
	const received = sample.received_at == null ? now : Date.parse(sample.received_at);
	if (!Number.isFinite(observed) || !Number.isFinite(received) || observed > received + 5_000) return null;
	return Math.max(0, Math.max(received, now) - observed);
}
