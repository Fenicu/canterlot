/** Выпуск canterlot и ход обновления установки: ответы хаба, тексты и команды для хоста. */

import { http } from '#lib/api/http.js';
import type { components } from '#lib/api/generated/openapi.js';
import { composeUpdateCommand, RELEASES_URL, releaseNumber } from '#lib/updates/compose.js';
import { compareVersions } from '#lib/version.js';

export type UpdatesView = components['schemas']['UpdatesView'];
export type LatestRelease = components['schemas']['LatestRelease'];
export type ApplyView = components['schemas']['ApplyView'];

export const DISMISSED_KEY = 'canterlot.update-dismissed';

export interface DismissStorage {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

export interface ApplyRun {
	run_id: string;
}

/** Запись хода обновления: поля схемы 1, знакомые PWA. */
export interface UpdateRun {
	schema?: number;
	id?: string;
	from?: string;
	target?: string;
	state?: string;
	helper?: string | null;
	steps?: { at: string; text: string }[];
	outcome?: string | null;
	error_code?: string | null;
	sticky_no_restore?: boolean;
	started_at?: string;
	finished_at?: string | null;
}

export interface HubReleaseApi {
	get(): Promise<UpdatesView>;
	check(): Promise<UpdatesView>;
	apply(version: string, key: string): Promise<ApplyView>;
}

/** Тонкая обёртка над сгенерированным клиентом: экраны не собирают адреса сами. */
export function hubReleaseApi(): HubReleaseApi {
	return {
		async get() {
			return (await http<UpdatesView>('GET', '/api/v1/hub-release')).data;
		},
		async check() {
			// Проверка не меняет данные хаба, но POST по общему правилу несёт ключ повтора.
			return (
				await http<UpdatesView>('POST', '/api/v1/hub-release/check', undefined, {
					idempotencyKey: crypto.randomUUID()
				})
			).data;
		},
		async apply(version, key) {
			return (
				await http<ApplyView>(
					'POST',
					'/api/v1/hub-release/apply',
					{ version },
					{ idempotencyKey: key }
				)
			).data;
		}
	};
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null && !Array.isArray(value);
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
	return `Стек остановится на несколько минут; идущие сессии (${count}) прервутся`;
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

const ACTIVE_STATES = new Set(['downloading', 'verifying', 'applying', 'waiting_init', 'restoring']);

/** Запись хода из ответа хаба; незнакомая форма не должна ломать экран. */
export function runOf(view: UpdatesView | null): UpdateRun | null {
	const run: unknown = view?.updater?.run;
	return isRecord(run) ? (run as UpdateRun) : null;
}

export function runActive(run: UpdateRun | null): boolean {
	return !!run?.state && ACTIVE_STATES.has(run.state);
}

export function runSettled(run: UpdateRun | null): boolean {
	return !!run && !runActive(run);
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

export function runStateText(run: UpdateRun | null): string {
	if (!run?.state) return '';
	return STATE_TEXT[run.state] ?? `Состояние обновления: ${run.state}`;
}

const ERROR_TEXT: Record<string, string> = {
	running: 'Обновление уже идёт',
	half_updated: 'Файлы установки не совпадают с версией хаба',
	downgrade_refused: 'Обновление только вперёд',
	unknown_release: 'Выпуск не найден среди файлов релиза',
	no_restore: 'Этот выпуск уже пробовали: автоматического отката не будет',
	environment_mismatch: 'Окружение установки не совпадает с запущенными контейнерами',
	low_disk: 'Не хватает места для обновления',
	verify_failed: 'Файлы выпуска не прошли проверку',
	file_dropped: 'В новом выпуске нет файла, который использует установка',
	pull_failed: 'Файлы выпуска не скачались, прежняя версия осталась',
	timeout: 'Обновление не уложилось в 30 минут и остановлено',
	helper_lost: 'Помощник обновления пропал: итог неизвестен, повторите обновление',
	restore_failed: 'Не удалось вернуть прежнюю версию: посмотрите журнал на хосте'
};

/** Итог словами: без машинных кодов, с версией, если она известна. */
export function runOutcomeText(run: UpdateRun | null): string {
	if (!run) return '';
	if (run.outcome === 'done') {
		return run.target ? `Установлена версия ${run.target}` : 'Обновление завершено';
	}
	const code = run.error_code ?? run.outcome ?? '';
	if (code && ERROR_TEXT[code]) return ERROR_TEXT[code];
	if (run.outcome === 'restored') return 'Прежняя версия возвращена';
	if (run.outcome === 'failed') return 'Обновление не удалось. Подробности в журнале обновлялки';
	return runStateText(run);
}
