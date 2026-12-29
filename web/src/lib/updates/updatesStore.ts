/** Выпуск canterlot и ход обновления установки: ответы хаба, тексты и команды для хоста. */

import { http, NetworkError } from '#lib/api/http.js';
import type { components } from '#lib/api/generated/openapi.js';
import { composeUpdateCommand, RELEASES_URL, releaseNumber } from '#lib/updates/compose.js';
import { fmt } from '#lib/format/ru.js';
import { compareVersions } from '#lib/version.js';

export type UpdatesView = components['schemas']['UpdatesView'];
export type LatestRelease = components['schemas']['LatestRelease'];
export type ApplyState = components['schemas']['ApplyStateView'];
export type ApplyView = components['schemas']['ApplyView'];
export type RunView = components['schemas']['RunView'];

export const DISMISSED_KEY = 'canterlot.update-dismissed';

export interface DismissStorage {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

export interface HubReleaseApi {
	get(): Promise<UpdatesView>;
	check(): Promise<UpdatesView>;
	request(id: string): Promise<ApplyState>;
	version(): Promise<string>;
	apply(version: string, key: string): Promise<ApplyView>;
}

const fresh = { headers: { 'Cache-Control': 'no-cache' } };

/** Тонкая обёртка над сгенерированным клиентом: экраны не собирают адреса сами. */
export function hubReleaseApi(): HubReleaseApi {
	return {
		async get() {
			return (await http<UpdatesView>('GET', '/api/v1/hub-release', undefined, fresh)).data;
		},
		async check() {
			// Проверка не меняет данные хаба, но POST по общему правилу несёт ключ повтора.
			return (
				await http<UpdatesView>('POST', '/api/v1/hub-release/check', undefined, {
					idempotencyKey: crypto.randomUUID()
				})
			).data;
		},
		async request(id) {
			return (await http<ApplyState>('GET', '/api/v1/hub-release/requests/' + encodeURIComponent(id), undefined, fresh)).data;
		},
		async version() {
			const { data } = await http<components['schemas']['ConfigView']>('GET', '/api/v1/config', undefined, fresh);
			if (data.deployment !== 'compose' || !releaseNumber(data.version)) throw new NetworkError();
			return data.version;
		},
		async apply(version, key) {
			const response = await http<ApplyView>('POST', '/api/v1/hub-release/apply', { version }, { idempotencyKey: key });
			if (response.status !== 202 || !response.data?.run_id) throw new NetworkError();
			return response.data;
		}
	};
}

/** Выпуск новее установленного: назад кнопка не ведёт. */
export function isUpdateNewer(view: UpdatesView | null): boolean {
	return !!view?.latest && compareVersions(view.latest.version, view.current) > 0;
}

/** Готовая команда ручного обновления для последнего выпуска. */
export function updateCommand(view: UpdatesView | null): string {
	return composeUpdateCommand(view?.current ?? '', view?.latest?.version ?? null);
}

const UNAVAILABLE_REASONS: Record<string, string> = {
	not_enabled: 'Обновление кнопкой не включено в этой установке',
	docker_unavailable: 'Docker на хосте не отвечает',
	not_linux: 'Обновление кнопкой работает только на Linux',
	unsupported_arch: 'Обновление кнопкой работает только на x86_64',
	rootless_docker: 'Обновление кнопкой не работает с rootless Docker',
	userns_remap: 'Обновление кнопкой не работает с remap пользователей Docker',
	docker_desktop: 'Обновление кнопкой не работает с Docker Desktop',
	docker_version_unavailable: 'Не удалось узнать версию Docker на хосте',
	docker_api_unknown: 'Не удалось определить API Docker на хосте',
	docker_api_unsupported: 'Docker на хосте слишком старый',
	hostname_unknown: 'Обновлялка не знает имени своего контейнера',
	self_container_missing: 'Обновлялка не нашла свой контейнер в Docker',
	compose_labels_missing: 'У запущенных контейнеров нет меток compose',
	install_not_mounted: 'Каталог установки не смонтирован в обновлялку',
	working_dir_mismatch: 'Каталог установки не совпадает с запущенным стеком',
	config_files_outside_install: 'Файлы compose лежат вне каталога установки',
	host_home_missing: 'Обновлялка не знает домашний каталог владельца',
	unavailable: 'Обновлялка не отвечает'
};

/** Причина без машинного кода: владельцу показывается понятная строка. */
export function unavailableReasonText(reason: string | null | undefined): string {
	if (!reason) return 'Обновление кнопкой сейчас недоступно';
	return UNAVAILABLE_REASONS[reason] ?? 'Обновление кнопкой сейчас недоступно';
}

/** Подтверждение перед остановкой стека: число идущих сессий владелец видит заранее. */
export function applyConfirmation(runningSessions: number): string {
	const count = Math.max(0, Math.trunc(runningSessions));
	const impact = count === 0 ? 'Активных сессий нет.'
		: `Обновление прервёт ${count} ${fmt.plural(count, ['сессию', 'сессии', 'сессий'])}.`;
	return `Хаб будет недоступен несколько минут. ${impact}`;
}

/** Включение обновлялки: файл своей установленной версии и её же контрольные суммы. */
export function enableUpdaterCommand(installed: string): string {
	const version = releaseNumber(installed) ?? 'X.Y.Z';
	return [
		`V=${version}`,
		`url=${RELEASES_URL}/download/v$V`,
		'curl --fail-early -fsSL --remote-name-all "$url/compose.updater.yaml" "$url/SHA256SUMS" &&',
		'grep " [ *]compose.updater.yaml$" SHA256SUMS | sha256sum -c - &&',
		'if grep -q "^COMPOSE_FILE=" .env; then',
		'  grep -q "compose.updater.yaml" .env || sed -i \'/^COMPOSE_FILE=/ s/$/:compose.updater.yaml/\' .env;',
		'else',
		`  printf 'COMPOSE_FILE=compose.yaml:compose.updater.yaml\\n' >> .env;`,
		'fi &&',
		'docker compose up -d'
	].join('\n');
}

/** Выключение обновлялки: файл убирается из списка compose, стек пересоздаётся. */
export function disableUpdaterCommand(): string {
	return [
		"sed -i 's/:compose.updater.yaml//' .env",
		"sed -i 's/^COMPOSE_FILE=compose.updater.yaml$/COMPOSE_FILE=compose.yaml/' .env",
		'docker compose up -d --remove-orphans'
	].join('\n');
}

export function readDismissedVersion(storage: DismissStorage): string {
	try {
		return storage.getItem(DISMISSED_KEY) ?? '';
	} catch {
		return '';
	}
}

export function dismissVersion(storage: DismissStorage, version: string): void {
	try {
		storage.setItem(DISMISSED_KEY, version);
	} catch {
		// Недоступное хранилище не ломает экран: отметка просто не переживёт перезагрузку.
	}
}

/** Отметка закрытия относится только к своей версии: следующий выпуск снова виден. */
export function isDismissed(storage: DismissStorage, version: string): boolean {
	return version.length > 0 && readDismissedVersion(storage) === version;
}

/** Запись хода из ответа хаба; отсутствие записи — это не ход. */
export function runOf(view: UpdatesView | null): RunView | null {
	const updater = view?.updater;
	return updater?.current ?? updater?.run ?? updater?.last ?? null;
}

export function runActive(run: RunView | null): boolean {
	return !!run && run.state !== 'idle' && !runSettled(run);
}

export function runSettled(run: RunView | null): boolean {
	return !!run && ['done', 'restored', 'failed'].includes(run.state) && run.outcome === run.state;
}

const STATE_TEXT: Record<string, string> = {
	idle: 'Обновление ещё не начиналось',
	downloading: 'Скачиваю файлы выпуска',
	verifying: 'Проверяю контрольные суммы',
	applying: 'Меняю файлы установки',
	waiting_init: 'Запускаю новую версию',
	restoring: 'Возвращаю прежнюю версию',
	done: 'Обновление завершено',
	restored: 'Прежняя версия возвращена',
	failed: 'Обновление остановлено'
};

export function runStateText(run: RunView | null): string {
	if (!run?.state) return '';
	if (['done', 'restored', 'failed'].includes(run.state) && !runSettled(run)) return 'Итог обновления неизвестен';
	return Object.hasOwn(STATE_TEXT, run.state) ? STATE_TEXT[run.state]! : `Состояние обновления: ${run.state}`;
}

const ERROR_TEXT: Record<string, string> = {
	not_latest: 'Выпуск уже не последний. Проверьте новую версию',
	not_enabled: 'Обновление кнопкой не включено',
	prepare_timeout: 'Подготовка обновления не уложилась в срок',
	init_unknown: 'Результат подготовки неизвестен',
	restore_conflict: 'Файлы установки изменились. Возврат остановлен',
	running: 'Обновление уже идёт',
	half_updated: 'Файлы установки не совпадают с версией хаба',
	downgrade_refused: 'Обновление только вперёд',
	unknown_release: 'Выпуск не найден среди файлов релиза',
	no_restore: 'Этот выпуск уже пробовали: автоматического отката не будет',
	environment_mismatch: 'Окружение установки не совпадает с запущенными контейнерами',
	low_disk: 'Не хватает места для обновления',
	verify_failed: 'Файлы выпуска не прошли проверку',
	file_dropped: 'В новом выпуске нет файла, который использует установка',
	updater_rejected: 'Обновлялка не приняла заявку: версии протокола не совпадают',
	pull_failed: 'Не удалось скачать новые образы',
	timeout: 'Обновление не уложилось в 30 минут и остановлено',
	helper_lost: 'Связь с помощником потеряна. Итог неизвестен',
	restore_failed: 'Не удалось вернуть прежнюю версию: посмотрите журнал на хосте',
	file_missing: 'В выпуске не нашёлся файл, нужный установке',
	hub_unhealthy: 'Новый хаб не запустился или не отвечает',
	service_failed: 'Одна из служб установки не запустилась',
	init_not_started: 'Подготовка новой версии так и не началась',
	init_exit_3: 'Подготовка новой версии не удалась до миграций',
	init_failed: 'Подготовка новой версии завершилась с ошибкой'
};

export function causeText(code: string): string {
	return Object.hasOwn(ERROR_TEXT, code) ? ERROR_TEXT[code]! : `Неизвестная причина «${code}»`;
}

/** Итог словами: без машинных кодов, с версией, если она известна. */
export function runOutcomeText(run: RunView | null): string {
	if (!run) return '';
	if (run.outcome === 'done') {
		return run.target ? `Установлена версия ${run.target}` : 'Обновление завершено';
	}
	if (run.outcome === 'restored' && run.error_code === 'pull_failed') return 'Не удалось скачать новые образы: прежняя версия осталась';
	if (run.error_code) {
		return (
			ERROR_TEXT[run.error_code] ??
			`Обновление остановлено: неизвестная причина «${run.error_code}»`
		);
	}
	if (run.outcome === 'restored') return 'Прежняя версия возвращена';
	if (run.outcome === 'failed') return 'Обновление не удалось. Подробности в журнале обновлялки';
	return runStateText(run);
}
