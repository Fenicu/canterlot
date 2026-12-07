<script lang="ts">
  import { untrack } from 'svelte';
  import {
    getMachineOpenCodeCatalog,
    previewMachineOpenCodeCatalog,
    putMachineOpenCodeCatalog,
    resetMachineOpenCodeCatalog,
  } from '#lib/api/client.js';
  import { ApiError } from '#lib/api/http.js';
  import { fmt } from '#lib/format/ru.js';
  import Button from '#lib/ui/Button.svelte';

  type Setting = {
    providers: string[];
    provider_models: Record<string, string[]>;
    only_free: boolean;
    default_model: string | null;
  };
  type Provider = { id: string; models: number; free: number };
  type View = {
    setting: Setting | null;
    available: boolean;
    unavailable_reason: string | null;
    providers: Provider[];
    local: Setting | null;
    models: string[];
  };
  /** Форма: шаблоны провайдера хранятся строкой, как их набирают. */
  type Draft = { providers: string[]; patterns: Record<string, string>; onlyFree: boolean; defaultModel: string };

  const GO = 'opencode-go';
  const REASONS: Record<string, string> = {
    capability_missing: 'Воркер этой машины старой версии: обновите его, чтобы настраивать модели из приложения',
    machine_unavailable: 'Машина не на связи: настроить модели можно, когда она подключится',
    not_configured: 'На этой машине нет OpenCode',
    catalog_unavailable: 'Воркер ещё не получил список моделей OpenCode',
  };
  const FIELDS: Record<string, string> = {
    providers: 'Негодный идентификатор провайдера',
    provider_models: 'Негодный фильтр: звёздочка может стоять только в начале и в конце шаблона',
    default_model: 'Модель по умолчанию не из включённых провайдеров',
  };

  let { machineId }: { machineId: string } = $props();
  let view = $state<View | null>(null);
  let draft = $state<Draft>({ providers: [], patterns: {}, onlyFree: false, defaultModel: '' });
  let saved = $state('');
  let models = $state<string[]>([]);
  let counting = $state(false);
  let error = $state('');
  let invalid = $state(false);
  let busy = $state(false);
  let asked = 0;

  const others = $derived(
    // Провайдер из настройки, чьих моделей сейчас нет, остаётся в списке: иначе его не снять.
    [...new Set([...(view?.providers ?? []).map((item) => item.id), ...draft.providers])].filter((name) => name !== GO),
  );
  const dirty = $derived(JSON.stringify(toSetting(draft)) !== saved);
  /**
   * Почему сохранить пока нельзя; пусто — можно. Идущий подсчёт не мешает: касание из поля
   * фильтра запускает его раньше самого нажатия, а значение всё равно проверит хаб.
   */
  const blocked = $derived(busy ? 'Сохраняю' : invalid ? 'Сначала исправьте настройку' : '');

  function toSetting(value: Draft): Setting {
    const listed = (provider: string) => provider === GO || value.providers.includes(provider);
    const provider_models: Record<string, string[]> = {};
    for (const provider of Object.keys(value.patterns).sort()) {
      const patterns = (value.patterns[provider] ?? '').split(',').map((item) => item.trim()).filter(Boolean);
      if (listed(provider) && patterns.length) provider_models[provider] = patterns;
    }
    const model = value.defaultModel;
    return {
      providers: [...value.providers],
      provider_models,
      only_free: value.onlyFree,
      default_model: model && listed(model.split('/')[0] ?? '') ? model : null,
    };
  }

  function apply(next: View) {
    view = next;
    const current = next.setting ?? next.local;
    draft = {
      providers: (current?.providers ?? []).filter((name) => name !== GO),
      patterns: Object.fromEntries(
        Object.entries(current?.provider_models ?? {}).map(([name, patterns]) => [name, patterns.join(', ')]),
      ),
      onlyFree: current?.only_free ?? false,
      defaultModel: current?.default_model ?? '',
    };
    saved = JSON.stringify(toSetting(draft));
    models = next.models;
    asked += 1;
    counting = false;
    invalid = false;
    error = '';
  }

  $effect(() => {
    const id = machineId;
    untrack(() => void load(id));
  });

  async function load(id: string) {
    error = '';
    try {
      const { data } = await getMachineOpenCodeCatalog(id);
      if (machineId === id) apply(data as View);
    } catch {
      if (machineId === id) error = 'Не удалось прочитать настройку моделей OpenCode';
    }
  }

  function failure(cause: unknown, fallback: string): string {
    const field = cause instanceof ApiError ? (cause.details?.field as string | undefined) : undefined;
    return (field && FIELDS[field]) || fallback;
  }

  /** Сколько моделей даст набранное; ответ на устаревший набор отбрасывается. */
  async function recount() {
    const request = ++asked;
    counting = true;
    error = '';
    invalid = false;
    try {
      const { data } = await previewMachineOpenCodeCatalog(machineId, { setting: toSetting(draft) });
      if (request === asked) models = (data as { models: string[] }).models;
    } catch (cause) {
      if (request !== asked) return;
      invalid = cause instanceof ApiError && cause.status === 400;
      error = failure(cause, 'Не удалось посчитать модели. Повторите при восстановлении связи');
    } finally {
      if (request === asked) counting = false;
    }
  }

  function toggleProvider(name: string, on: boolean) {
    draft.providers = on ? [...draft.providers, name] : draft.providers.filter((item) => item !== name);
    if (!on && draft.defaultModel.startsWith(`${name}/`)) draft.defaultModel = '';
    void recount();
  }

  async function write(action: () => Promise<{ data: unknown }>) {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const { data } = await action();
      apply(data as View);
    } catch (cause) {
      error = failure(cause, 'Не удалось сохранить настройку. Повторите при восстановлении связи');
    } finally {
      busy = false;
    }
  }

  function save() {
    const id = machineId;
    const setting = toSetting(draft);
    void write(() => putMachineOpenCodeCatalog(id, setting));
  }

  function reset() {
    const id = machineId;
    void write(() => resetMachineOpenCodeCatalog(id));
  }

  function counts(name: string): string {
    const found = view?.providers.find((item) => item.id === name);
    if (!found) return 'сейчас нет моделей';
    return `${found.models} ${fmt.plural(found.models, ['модель', 'модели', 'моделей'])}, бесплатных ${found.free}`;
  }
</script>

<section class="opencode" aria-labelledby="opencode-models-title" data-opencode-models>
  <h3 id="opencode-models-title">Модели OpenCode</h3>
  {#if view}
    <p class="note" data-source>{view.setting ? 'Действует настройка из приложения' : 'Действуют значения из worker.toml'}</p>
    {#if !view.available}
      <p class="note" data-unavailable={view.unavailable_reason}>{REASONS[view.unavailable_reason ?? ''] ?? 'Настройка сейчас недоступна'}</p>
    {:else}
      <ul>
        <li>
          <div class="check"><span class="name">{GO}</span><span class="meta">всегда включён · {counts(GO)}</span></div>
          <input class="patterns" aria-label={`Фильтр ${GO}`} bind:value={() => draft.patterns[GO] ?? '', (value) => (draft.patterns[GO] = value)}
            onchange={() => void recount()} placeholder="все модели" autocomplete="off" autocapitalize="off" spellcheck="false" />
        </li>
        {#each others as name (name)}
          <li>
            <label class="check">
              <input type="checkbox" aria-label={name} checked={draft.providers.includes(name)} disabled={busy}
                onchange={(event) => toggleProvider(name, event.currentTarget.checked)} />
              <span class="name">{name}</span><span class="meta">{counts(name)}</span>
            </label>
            {#if draft.providers.includes(name)}
              <input class="patterns" aria-label={`Фильтр ${name}`} bind:value={() => draft.patterns[name] ?? '', (value) => (draft.patterns[name] = value)}
                onchange={() => void recount()} placeholder="все модели, например *:free" autocomplete="off" autocapitalize="off" spellcheck="false" />
            {/if}
          </li>
        {/each}
      </ul>
      <label class="check">
        <input type="checkbox" role="switch" aria-label="Только бесплатные" bind:checked={draft.onlyFree} disabled={busy} onchange={() => void recount()} />
        <span>Только бесплатные</span>
      </label>
      <label class="default">Модель по умолчанию
        <select bind:value={draft.defaultModel} disabled={busy} onchange={() => void recount()}>
          <option value="">по выбору OpenCode</option>
          {#if draft.defaultModel && !models.includes(draft.defaultModel)}<option value={draft.defaultModel}>{draft.defaultModel}</option>{/if}
          {#each models as model (model)}<option value={model}>{model}</option>{/each}
        </select>
      </label>
      <p class="count" aria-live="polite">{counting ? 'Считаю модели' : invalid ? '' : `В каталоге будет ${models.length} ${fmt.plural(models.length, ['модель', 'модели', 'моделей'])}`}</p>
    {/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    <div class="actions">
      {#if view.available && dirty}
        {#if blocked}<Button variant="primary" disabled reason={blocked}>Сохранить</Button>
        {:else}<Button variant="primary" onclick={save}>Сохранить</Button>{/if}
      {/if}
      {#if view.setting}
        {#if busy}<Button disabled reason="Сохраняю">Сбросить</Button>
        {:else}<Button onclick={reset}>Сбросить</Button>{/if}
      {/if}
    </div>
  {:else if error}
    <p class="error" role="alert">{error}</p>
  {:else}
    <p class="note">Читаю настройку моделей</p>
  {/if}
</section>

<style>
  .opencode { background: var(--surface); border-radius: var(--radius-card); padding: var(--s5) var(--s6); margin-block: var(--s4); }
  .opencode h3 { margin: 0 0 var(--s3); }
  .opencode ul { list-style: none; margin: var(--s3) 0; padding: 0; display: grid; gap: var(--s3); }
  .opencode li { display: grid; gap: var(--s2); padding-block: var(--s2); border-top: var(--hairline) solid var(--line); }
  .opencode li:first-child { border-top: 0; }
  .opencode .check { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); min-height: var(--target); }
  .opencode .name { font-weight: var(--weight-semibold); overflow-wrap: anywhere; }
  .opencode .meta { color: var(--muted); font-size: var(--fs-meta); }
  .opencode .default { display: grid; gap: var(--s1); margin-top: var(--s3); }
  .opencode .patterns, .opencode select { font: inherit; min-height: var(--target); width: 100%; min-width: 0; }
  .opencode .note { margin: var(--s3) 0 0; color: var(--muted); font-size: var(--fs-meta); }
  .opencode .count { margin: var(--s3) 0 0; }
  .opencode .error { margin: var(--s3) 0 0; color: var(--danger); font-size: var(--fs-meta); }
  .opencode .actions { display: flex; flex-wrap: wrap; align-items: flex-start; gap: var(--s2); margin-top: var(--s3); }
</style>
