/** Обновление compose-установки: команды для каталога с `compose.yaml`. */

export const RELEASES_URL = 'https://github.com/Fenicu/canterlot/releases';

const RELEASE = /^v?(\d+\.\d+\.\d+)$/;

/** Номер выпуска без `v`; всё остальное в команду не попадает. */
export function releaseNumber(value: string): string | null {
	return RELEASE.exec(value.trim())?.[1] ?? null;
}

/**
 * Порядок из документации: сохранить прежние файлы, скачать файлы выпуска в отдельный
 * каталог, проверить суммы и только потом подменить и пересоздать стек. Прежние файлы
 * называются по действующей версии и не перезаписываются: повтор после неудачи не должен
 * заменить то, с чем откатываются. `.env` команды не касаются.
 */
export function composeUpdateCommand(current: string, target: string | null): string {
	const previous = `${releaseNumber(current) ?? 'old'}.prev`;
	return [
		`V=${target ?? 'X.Y.Z'}`,
		`url=${RELEASES_URL}/download/v$V`,
		'test -f compose.yaml &&',
		`for f in compose*.yaml; do [ -f "$f.${previous}" ] || cp "$f" "$f.${previous}"; done &&`,
		'mkdir -p "release-$V" &&',
		'(cd "release-$V" &&',
		'  curl --fail-early -fsSL --remote-name-all "$url/compose.yaml" "$url/compose.grpc.yaml" "$url/compose.sandbox.yaml" "$url/SHA256SUMS" &&',
		'  sha256sum --ignore-missing -c SHA256SUMS) &&',
		'cp "release-$V"/compose*.yaml . &&',
		'docker compose pull &&',
		'docker compose up -d'
	].join('\n');
}
