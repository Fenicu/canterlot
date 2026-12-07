import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { ApiError } from '#lib/api/http.js';

const ALL = ['opencode-go/pro', 'opencode-go/flash', 'openrouter/a:free', 'openrouter/b', 'openrouter/c'];
type Setting = {
  providers: string[];
  provider_models: Record<string, string[]>;
  only_free: boolean;
  default_model: string | null;
};

const LOCAL: Setting = { providers: ['openrouter'], provider_models: {}, only_free: false, default_model: null };

const view = (setting: Setting | null, extra: Record<string, unknown> = {}) => ({
  setting,
  available: true,
  unavailable_reason: null,
  providers: [
    { id: 'opencode-go', models: 2, free: 0 },
    { id: 'openrouter', models: 3, free: 1 },
  ],
  local: LOCAL,
  models: setting?.only_free ? ['openrouter/a:free'] : ALL,
  ...extra,
});

const get = vi.fn();
const put = vi.fn(async (_id: string, body: Setting) => ({ data: view(body) }));
const reset = vi.fn(async () => ({ data: view(null) }));
const preview = vi.fn(async (_id: string, body: { setting: Setting }) => ({
  data: { models: body.setting.only_free ? ['openrouter/a:free'] : ALL },
}));

vi.mock('#lib/api/client.js', async (original) => ({
  ...(await original<typeof import('#lib/api/client.js')>()),
  getMachineOpenCodeCatalog: get,
  putMachineOpenCodeCatalog: put,
  resetMachineOpenCodeCatalog: reset,
  previewMachineOpenCodeCatalog: preview,
}));

const { default: OpenCodeSection } = await import('#lib/screens/machines/OpenCodeSection.svelte');

const text = () => document.body.textContent ?? '';
const button = (name: string) =>
  [...document.querySelectorAll('button')].find((node) => node.textContent?.trim() === name);
const input = (label: string) => document.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;

function change(node: HTMLInputElement, update: () => void) {
  update();
  node.dispatchEvent(new Event('input', { bubbles: true }));
  node.dispatchEvent(new Event('change', { bubbles: true }));
  flushSync();
}

describe('machines screen: OpenCode models', () => {
  let instance: ReturnType<typeof mount> | undefined;

  async function open(initial: unknown) {
    get.mockResolvedValueOnce({ data: initial });
    instance = mount(OpenCodeSection, { target: document.body, props: { machineId: 'm1' } });
    flushSync();
    await vi.waitFor(() => expect(text()).not.toContain('Читаю'));
  }

  beforeEach(() => {
    for (const mock of [get, put, reset, preview]) mock.mockClear();
  });

  afterEach(async () => {
    if (instance) await unmount(instance);
    instance = undefined;
    document.body.textContent = '';
  });

  it('lists_providers_with_counts_and_the_resulting_number', async () => {
    await open(view(null));
    expect(text()).toContain('Модели OpenCode');
    expect(text()).toContain('opencode-go');
    expect(text()).toContain('всегда включён');
    expect(text()).toContain('openrouter');
    expect(text()).toContain('3 модели, бесплатных 1');
    expect(text()).toContain('будет 5 моделей');
    expect(text()).toContain('worker.toml');
    expect(input('openrouter').checked).toBe(true);
    // Пока ничего не менялось, сохранять и сбрасывать нечего.
    expect(button('Сбросить')).toBeUndefined();
    expect(button('Сохранить')).toBeUndefined();
  });

  it('previews_and_saves_the_chosen_filter', async () => {
    await open(view(null));
    const free = input('Только бесплатные');
    change(free, () => (free.checked = true));
    await vi.waitFor(() => expect(text()).toContain('будет 1 модель'));
    const chosen = { ...LOCAL, only_free: true };
    expect(preview).toHaveBeenLastCalledWith('m1', { setting: chosen });

    const patterns = input('Фильтр openrouter');
    change(patterns, () => (patterns.value = ' *:free, *-mini '));
    await vi.waitFor(() => expect(preview).toHaveBeenCalledTimes(2));
    const filtered = { ...chosen, provider_models: { openrouter: ['*:free', '*-mini'] } };
    expect(preview).toHaveBeenLastCalledWith('m1', { setting: filtered });

    button('Сохранить')!.click();
    await vi.waitFor(() => expect(put).toHaveBeenCalledWith('m1', filtered));
    await vi.waitFor(() => expect(text()).toContain('из приложения'));
  });

  // Касание «Сохранить» из поля фильтра: сначала `change` запускает подсчёт, затем приходит
  // `click` на ту же кнопку, и он не должен пропасть.
  it('a_tap_on_save_right_after_typing_is_not_lost', async () => {
    await open(view(null));
    const patterns = input('Фильтр openrouter');
    patterns.value = '*:free';
    patterns.dispatchEvent(new Event('input', { bubbles: true }));
    flushSync();
    const save = button('Сохранить')!;
    preview.mockImplementationOnce(() => new Promise(() => {}));
    patterns.dispatchEvent(new Event('change', { bubbles: true }));
    flushSync();
    expect(save.isConnected).toBe(true);
    save.click();
    await vi.waitFor(() =>
      expect(put).toHaveBeenCalledWith('m1', { ...LOCAL, provider_models: { openrouter: ['*:free'] } }),
    );
  });

  it('an_unchecked_provider_drops_its_filter_and_default', async () => {
    await open(view({ ...LOCAL, provider_models: { openrouter: ['*:free'] }, default_model: 'openrouter/b' }));
    const box = input('openrouter');
    change(box, () => (box.checked = false));
    await vi.waitFor(() => expect(preview).toHaveBeenCalled());
    expect(preview).toHaveBeenLastCalledWith('m1', {
      setting: { providers: [], provider_models: {}, only_free: false, default_model: null },
    });
  });

  it('reset_returns_to_the_worker_file', async () => {
    await open(view({ ...LOCAL, only_free: true }));
    expect(text()).toContain('из приложения');
    button('Сбросить')!.click();
    await vi.waitFor(() => expect(reset).toHaveBeenCalledWith('m1'));
    await vi.waitFor(() => expect(text()).toContain('worker.toml'));
    expect(text()).toContain('будет 5 моделей');
  });

  it('says_why_the_setting_is_unavailable', async () => {
    await open(view(null, { available: false, unavailable_reason: 'capability_missing', providers: [], local: null, models: [] }));
    expect(text()).toContain('Воркер этой машины старой версии');
    expect(document.querySelectorAll('input')).toHaveLength(0);
  });

  it('names_the_bad_field', async () => {
    await open(view(null));
    preview.mockRejectedValueOnce(
      new ApiError(400, 'invalid_request', 'Некорректный запрос', 'browser', 'never', 'c', { field: 'provider_models' }),
    );
    const patterns = input('Фильтр openrouter');
    change(patterns, () => (patterns.value = 'gpt*mini'));
    await vi.waitFor(() => expect(text()).toContain('только в начале и в конце'));
    expect(button('Сохранить')!.disabled).toBe(true);
  });
});
