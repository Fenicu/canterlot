<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { SvelteMap } from 'svelte/reactivity';
  import { getSuggestionConsent, putSuggestionConsent } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { ApiError, NetworkError } from '#lib/api/http.js';
  import Button from '#lib/ui/Button.svelte';
  import {
    AUTOMATIC_NOTE, ENABLED_NOTE, PAUSE_NOTE, PERMISSION_NOTE, SUGGESTION_HARNESSES,
    SUPPORTED_NOTICE_VERSION, conflictRereadFailedText, conflictShownText, conflictText,
    confirmsWrite, loadFailureText, noticeLines, readConsent, repeatConflictText,
    unconfirmedResponseText, unknownOutcomeText,
    type Consent, type SuggestionHarness
  } from './suggestionConsent.js';

  interface Row {
    id: SuggestionHarness;
    title: string;
    /** `unknown` — нет доказательства ни включения, ни выключения; переключателя нет. */
    status: 'loading' | 'ready' | 'unknown';
    unknown: 'load' | 'save' | null;
    enabled: boolean;
    revision: number;
    noticeVersion: number | null;
    requiredNoticeVersion: number;
    confirm: boolean;
    busy: boolean;
    error: string;
  }

  function blank(entry: (typeof SUGGESTION_HARNESSES)[number]): Row {
    return {
      id: entry.id,
      title: entry.title,
      status: 'loading',
      unknown: null,
      enabled: false,
      revision: 0,
      noticeVersion: null,
      requiredNoticeVersion: 0,
      confirm: false,
      busy: false,
      error: ''
    };
  }

  let rows = $state<Row[]>(SUGGESTION_HARNESSES.map(blank));
  let mounted = true;
  onDestroy(() => { mounted = false; });

  // Номер попытки на харнесс: поздний ответ прежней загрузки или записи не меняет
  // состояние и не открывает согласие сам.
  const attempts = new SvelteMap<SuggestionHarness, number>();
  function start(id: SuggestionHarness): number {
    const next = (attempts.get(id) ?? 0) + 1;
    attempts.set(id, next);
    return next;
  }
  function live(id: SuggestionHarness, attempt: number): boolean {
    return mounted && attempts.get(id) === attempt;
  }

  function patch(id: SuggestionHarness, next: Partial<Row>) {
    rows = rows.map((row) => (row.id === id ? { ...row, ...next } : row));
  }
  function rowOf(id: SuggestionHarness): Row {
    return rows.find((row) => row.id === id)!;
  }

  function accept(id: SuggestionHarness, consent: Consent, error: string) {
    patch(id, {
      status: 'ready',
      unknown: null,
      enabled: consent.enabled,
      revision: consent.revision,
      noticeVersion: consent.noticeVersion,
      requiredNoticeVersion: consent.requiredNoticeVersion,
      confirm: false,
      busy: false,
      error
    });
  }

  /** Нет доказательства состояния: ни включённого, ни выключенного переключателя. */
  function unknownState(id: SuggestionHarness, unknown: 'load' | 'save', error: string) {
    patch(id, {
      status: 'unknown',
      unknown,
      enabled: false,
      revision: 0,
      noticeVersion: null,
      requiredNoticeVersion: 0,
      confirm: false,
      busy: false,
      error
    });
  }

  async function load(id: SuggestionHarness) {
    const attempt = start(id);
    patch(id, { status: 'loading', unknown: null, confirm: false, busy: false, error: '' });
    try {
      const { data } = await getSuggestionConsent(id);
      if (!live(id, attempt)) return;
      const read = readConsent(id, data);
      if (!read.ok) { unknownState(id, 'load', loadFailureText(rowOf(id).title, read.reason)); return; }
      accept(id, read.consent, '');
    } catch (err) {
      if (!live(id, attempt)) return;
      // 404 — хаб старше этого экрана; это не обрыв связи, и повтор его не исправит.
      const reason = err instanceof ApiError && err.status === 404 ? 'missing' : 'network';
      unknownState(id, 'load', loadFailureText(rowOf(id).title, reason));
    }
  }
  onMount(() => { for (const entry of SUGGESTION_HARNESSES) void load(entry.id); });

  /** Устаревшая ревизия: только перечитывание, без повторной записи и без включения. */
  async function rereadAfterConflict(id: SuggestionHarness) {
    const title = rowOf(id).title;
    const attempt = start(id);
    // Пока ответа нет, прежнее значение не выдаётся за текущее.
    patch(id, { status: 'unknown', unknown: 'load', confirm: false, busy: true, error: conflictText(title) });
    try {
      const { data } = await getSuggestionConsent(id);
      if (!live(id, attempt)) return;
      const read = readConsent(id, data);
      if (!read.ok) { unknownState(id, 'load', `${conflictText(title)}. ${loadFailureText(title, read.reason)}`); return; }
      accept(id, read.consent, conflictShownText(title));
    } catch {
      if (!live(id, attempt)) return;
      unknownState(id, 'load', conflictRereadFailedText(title));
    }
  }

  async function save(id: SuggestionHarness, enabled: boolean) {
    const row = rowOf(id);
    if (row.status !== 'ready' || row.busy || enabled === row.enabled) return;
    // Включение возможно только с версией предупреждения, текст которой приложение знает.
    if (enabled && row.requiredNoticeVersion !== SUPPORTED_NOTICE_VERSION) return;
    const title = row.title;
    const write = {
      enabled,
      expectedRevision: row.revision,
      // Выключение не записывает новую версию: хаб сохраняет прежнюю.
      noticeVersion: enabled ? SUPPORTED_NOTICE_VERSION : row.noticeVersion
    };
    const attempt = start(id);
    patch(id, { busy: true, confirm: false, error: '' });
    // Группа подтверждения исчезает вместе с кнопкой, на которой стоял фокус.
    focusSwitch(id);
    try {
      const { data } = await putSuggestionConsent(
        id,
        enabled
          ? { enabled: true, expected_revision: write.expectedRevision, notice_version: write.noticeVersion }
          : { enabled: false, expected_revision: write.expectedRevision },
        crypto.randomUUID()
      );
      if (!live(id, attempt)) return;
      const read = readConsent(id, data);
      // Ответ подтверждает успех только при точном совпадении с отправленным действием.
      if (!read.ok || !confirmsWrite(read.consent, write)) {
        unknownState(id, 'save', unconfirmedResponseText(title));
        return;
      }
      accept(id, read.consent, '');
    } catch (err) {
      if (!live(id, attempt)) return;
      if (err instanceof ApiError && err.code === 'version_conflict') {
        await rereadAfterConflict(id);
        return;
      }
      if (err instanceof ApiError && err.code === 'idempotency_conflict') {
        unknownState(id, 'save', repeatConflictText(title));
        return;
      }
      const detail = err instanceof NetworkError ? '' : errorText(err, '');
      unknownState(
        id,
        'save',
        detail ? `${detail}. Состояние не подтверждено; проверьте его перед повтором` : unknownOutcomeText(title)
      );
    }
  }

  /** Недоступный переключатель остаётся на месте и не притворяется выключенным согласием. */
  function controlState(row: Row) {
    return { 'aria-disabled': row.status !== 'ready' || row.busy, 'aria-busy': row.busy };
  }

  function focusSwitch(id: SuggestionHarness) {
    document.getElementById(`suggestion-switch-${id}`)?.focus();
  }

  function cancelConfirm(id: SuggestionHarness) {
    patch(id, { confirm: false });
    focusSwitch(id);
  }

  function stateText(row: Row): string {
    if (row.status === 'loading') return 'Загружаю…';
    if (row.status === 'unknown') {
      if (row.busy) return 'Проверяю…';
      return row.unknown === 'save' ? 'Не подтверждено' : 'Неизвестно';
    }
    if (row.busy) return 'Сохраняю…';
    return row.enabled ? 'Включено' : 'Выключено';
  }

  function toggle(row: Row) {
    if (row.status !== 'ready' || row.busy) return;
    if (row.enabled) { void save(row.id, false); return; }
    patch(row.id, { confirm: true, error: '' });
  }
</script>

<section data-suggestion-consent>
  <h2>Подсказки для Pi, Codex и OpenCode</h2>
  <p class="note">Отдельное разрешение для каждого CLI. Claude Code остаётся в настройке выше; эти переключатели его не читают и не меняют</p>
  <div class="rows">
    {#each rows as row (row.id)}
      <div class="row" data-harness={row.id}>
        <div class="head">
          <span class="name">{row.title}</span>
          <span class="state" class:unknown={row.status !== 'ready'} role="status">{stateText(row)}</span>
          {#if row.status === 'ready'}
            <button
              type="button"
              role="switch"
              class="switch"
              aria-checked={row.enabled}
              aria-label="Подсказки для {row.title}"
              id="suggestion-switch-{row.id}"
              {...controlState(row)}
              onclick={() => toggle(row)}
            >
              <span class="track" aria-hidden="true"><span class="knob"></span></span>
            </button>
          {/if}
        </div>

        {#if row.confirm}
          <div class="confirm" role="group" aria-label="Включение подсказок для {row.title}">
            <p class="question">Включить подсказки для {row.title}?</p>
            <ul class="terms">
              {#each noticeLines() as line (line)}<li>{line}</li>{/each}
            </ul>
            <p class="note">{AUTOMATIC_NOTE}</p>
            <p class="note">{PERMISSION_NOTE}</p>
            <div class="actions">
              <Button variant="primary" onclick={() => void save(row.id, true)}>Включить подсказки для {row.title}</Button>
              <Button onclick={() => cancelConfirm(row.id)}>Отмена</Button>
            </div>
          </div>
        {:else if row.status === 'unknown'}
          <p class="error" role="alert">{row.error}</p>
          {#if row.busy}
            <p class="note">Перечитываю состояние…</p>
          {:else}
            <div class="actions"><Button onclick={() => void load(row.id)}>Проверить состояние</Button></div>
          {/if}
        {:else if row.status === 'ready'}
          {#if row.error}<p class="note" role="status">{row.error}</p>{/if}
          {#if row.enabled}
            <p class="note">{ENABLED_NOTE}</p>
            <p class="note">{PAUSE_NOTE}</p>
          {/if}
        {:else}
          <p class="note">Загружаю разрешение…</p>
        {/if}
      </div>
    {/each}
  </div>
</section>

<style>
  section { margin-bottom: var(--s10); }
  .rows { display: grid; gap: var(--s6); }
  .row { display: grid; gap: var(--s4); padding: var(--s6); border-radius: var(--radius-card); background: var(--raised); }
  .head { display: flex; align-items: center; gap: var(--s4); min-width: 0; }
  .name { flex: 1; min-width: 0; overflow-wrap: anywhere; font-weight: var(--weight-medium); }
  .state { flex: none; color: var(--secondary); font-size: var(--fs-sm); }
  .state.unknown { color: var(--warning); }
  /* Тот же переключатель, что в общих настройках, но без мгновенной перемены: согласие
     меняется только после ответа хаба, а не по нажатию. */
  .switch { display: flex; flex: none; align-items: center; justify-content: center; width: var(--target); height: var(--target); min-height: var(--target); padding: var(--s0); background: var(--transparent); border-radius: var(--radius-round); }
  .switch[aria-disabled='true'] { cursor: default; opacity: var(--opacity-dim); }
  .track { display: flex; width: var(--toggle-width); height: var(--toggle-height); padding: var(--s2); border-radius: calc(var(--toggle-height) / 2); background: var(--control-line); }
  .switch[aria-checked='true'] .track { background: var(--accent); }
  .knob { width: var(--toggle-knob); height: var(--toggle-knob); border-radius: var(--radius-round); background: var(--surface); transition: margin-inline-start var(--duration-fast) var(--ease); }
  .switch[aria-checked='true'] .knob { margin-inline-start: auto; background: var(--accent-ink); }
  @media (hover: hover) and (pointer: fine) {
    .switch:hover { background: var(--transparent); }
    .switch:hover .track { background: var(--control-line); }
    .switch[aria-checked='true']:hover .track { background: var(--accent); }
  }
  .confirm { display: grid; gap: var(--s4); padding: var(--s6); border-radius: var(--radius-sm); background: var(--surface); }
  .question { font-weight: var(--weight-semibold); }
  .terms { display: grid; gap: var(--s2); margin: var(--s0); padding-inline-start: var(--s8); color: var(--secondary); font-size: var(--fs-sm); }
  .terms li { overflow-wrap: anywhere; }
  .actions { display: flex; flex-wrap: wrap; gap: var(--s4); }
  .error, .note { margin: var(--s0); }
</style>
