/** Обновление compose-установки: команды для каталога с `compose.yaml`. */

export const RELEASES_URL = 'https://github.com/Fenicu/canterlot/releases';

const RELEASE = /^v?(\d+\.\d+\.\d+)$/;

/** Номер выпуска без `v`; всё остальное в команду не попадает. */
export function releaseNumber(value: string): string | null {
	return RELEASE.exec(value.trim())?.[1] ?? null;
}

/** Файлы выпуска: скачиваются, сверяются и ставятся только они, поимённо. */
const FILES = ['compose.yaml', 'compose.grpc.yaml', 'compose.sandbox.yaml', 'compose.updater.yaml'];

/**
 * Порядок из документации: сохранить прежние файлы, скачать файлы выпуска в отдельный
 * каталог, проверить суммы и только потом подменить, остановить стек и пересоздать его.
 * Остановка перед `up -d` обязательна: новый `init` снимает дамп и мигрирует базу, и
 * старый хаб не должен писать в неё под ним. Прежние файлы называются по действующей
 * версии и не перезаписываются: повтор после неудачи не должен заменить то, с чем
 * откатываются. `.env` команды не касаются.
 *
 * Циклы идут в подоболочке и выходят из неё на первой неудаче: иначе её скрыл бы успех
 * следующего шага цикла. Копия пишется во временный файл, чтобы обрыв не оставил половину
 * под именем прежнего. Каталог выпуска может остаться от прошлой попытки, поэтому из него
 * берутся только названные файлы, и у каждого должна быть своя строка в `SHA256SUMS`.
 */
export function composeUpdateCommand(current: string, target: string | null): string {
	const version = releaseNumber(current) ?? 'old';
	const previous = `${version}.prev`;
	const partial = `${version}.part`;
	const files = FILES.join(' ');
	return [
		`V=${target ?? 'X.Y.Z'}`,
		`url=${RELEASES_URL}/download/v$V`,
		'test -f compose.yaml &&',
		'(for f in compose*.yaml; do',
		`  [ -f "$f.${previous}" ] || { cp "$f" "$f.${partial}" && mv "$f.${partial}" "$f.${previous}"; } || exit 1`,
		'done) &&',
		'mkdir -p "release-$V" &&',
		'(cd "release-$V" &&',
		`  curl --fail-early -fsSL --remote-name-all ${FILES.map((name) => `"$url/${name}"`).join(' ')} "$url/SHA256SUMS" &&`,
		`  for f in ${files}; do grep " [ *]$f\\$" SHA256SUMS | sha256sum -c - || exit 1; done) &&`,
		`cp ${FILES.map((name) => `"release-$V/${name}"`).join(' ')} . &&`,
		'docker compose pull &&',
		'docker compose stop hub worker &&',
		'docker compose up -d'
	].join('\n');
}
