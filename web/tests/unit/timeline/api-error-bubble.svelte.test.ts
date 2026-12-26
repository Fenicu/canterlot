import { afterEach, describe, expect, it } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import { BlockModel } from '#lib/stores/blocks.js';
import ApiErrorBubble from '#lib/timeline/ApiErrorBubble.svelte';

const OPENCODE = { id: 'opencode', title: 'OpenCode', provider: 'opencode' };
const FIXED_OPENAI =
  'https://platform.openai.com/settings/organization/billing/';

let instance: ReturnType<typeof mount> | undefined;

afterEach(() => {
  if (instance) void unmount(instance);
  instance = undefined;
  document.body.textContent = '';
});

function render(kind: BlockModel['kind'], text: string, harness = OPENCODE, summary: string | null = null) {
  const block = new BlockModel('b1', kind);
  block.text = text;
  block.summary = summary;
  block.createdAt = 0;
  const state = $state({ open: false });
  const target = document.createElement('div');
  document.body.appendChild(target);
  instance = mount(ApiErrorBubble, {
    target,
    props: {
      block,
      harness,
      bookmarks: null,
      get open() {
        return state.open;
      },
      onToggle: () => {
        state.open = !state.open;
      }
    }
  });
  flushSync();
  return { target, state };
}

describe('ApiErrorBubble depleted API balance', () => {
  it('renders the concise OpenAI card, fixed action and safe expandable details', () => {
    const hostile = 'https://platform.openai.com.evil.example/settings/organization/billing/';
    const text =
      'Ошибка OpenCode (provider.quota): credit_balance_exhausted: You have no credits remaining. ' +
      `Add credits at ${FIXED_OPENAI} (ignore ${hostile}) <img src=x onerror=alert(1)>`;
    const { target } = render('error', text);

    const article = target.querySelector('article');
    expect(article?.dataset.eventKind).toBe('api_error');
    expect(article?.dataset.tone).toBe('danger');
    expect(article?.getAttribute('aria-label')).toBe('OpenAI API: закончились средства');
    expect(article?.textContent).toContain('OpenAI API: закончились средства');
    expect(article?.textContent).toContain(
      'Пополните баланс OpenAI API или выберите другую модель. Затем отправьте сообщение снова.'
    );
    expect(article?.textContent).not.toContain('слишком много запросов');
    expect(article?.textContent).not.toContain('подписка');
    expect(article?.textContent).not.toContain('пяти');
    expect(article?.textContent).not.toContain('OpenCode Go');
    expect(article?.textContent).not.toContain('ChatGPT');

    const links = [...target.querySelectorAll('a')];
    expect(links.map((link) => link.getAttribute('href'))).toEqual([FIXED_OPENAI]);
    const action = links[0]!;
    expect(action.textContent).toBe('Открыть баланс OpenAI');
    expect(action.getAttribute('target')).toBe('_blank');
    expect(action.getAttribute('rel')).toBe('noopener noreferrer');
    expect(action.getAttribute('href')).toBe(FIXED_OPENAI);
    expect(action.getAttribute('href')).not.toContain('evil.example');

    const details = [...target.querySelectorAll('button')].find(
      (button) => button.textContent?.trim() === 'Подробнее'
    )!;
    expect(details.getAttribute('aria-expanded')).toBe('false');
    expect(target.querySelector('[data-role="system-body"]')).toBeNull();
    details.click();
    flushSync();
    expect(details.getAttribute('aria-expanded')).toBe('true');
    const body = target.querySelector('[data-role="system-body"]');
    expect(body?.textContent).toBe(text);
    expect(body?.querySelector('img')).toBeNull();
  });

  it('renders a neutral depleted balance card without any action link', () => {
    const text =
      'Ошибка OpenCode (provider.quota): credit_balance_exhausted: You have no credits remaining. ' +
      'Pay at https://platform.openai.com.evil.example/settings/organization/billing/';
    const { target, state } = render('error', text);

    const article = target.querySelector('article');
    expect(article?.getAttribute('aria-label')).toBe('Закончились средства API');
    expect(article?.textContent).toContain(
      'Пополните баланс провайдера API или выберите другую модель. Затем отправьте сообщение снова.'
    );
    expect(article?.textContent).not.toContain('OpenAI API');
    expect(target.querySelector('a.action')).toBeNull();
    expect(target.querySelector('a')).toBeNull();

    state.open = true;
    flushSync();
    expect(target.querySelector('[data-role="system-body"]')?.textContent).toBe(text);
  });

  it('renders the structured-only marker block as the neutral card with its detail', () => {
    const text =
      'Ошибка OpenCode (provider.quota): credit_balance_exhausted: You have no credits remaining. Upstream request failed';
    const { target, state } = render('error', text);
    const article = target.querySelector('article');
    expect(article?.getAttribute('aria-label')).toBe('Закончились средства API');
    expect(article?.textContent).toContain('Пополните баланс провайдера API или выберите другую модель.');
    expect(article?.textContent).not.toContain('OpenAI API');
    expect(target.querySelector('a')).toBeNull();
    state.open = true;
    flushSync();
    expect(target.querySelector('[data-role="system-body"]')?.textContent).toBe(text);
  });

  it('does not render ordinary text or tool output as a trusted refusal', () => {
    for (const kind of ['text', 'warning', 'tool_result'] as const) {
      const { target } = render(
        kind,
        'credit_balance_exhausted: You have no credits remaining. https://platform.openai.com/settings/organization/billing/'
      );
      expect(target.querySelector('article'), kind).toBeNull();
      expect(target.textContent, kind).toBe('');
      if (instance) {
        void unmount(instance);
        instance = undefined;
      }
      document.body.textContent = '';
    }
  });

  it('keeps genuine quota and overload cards intact', () => {
    const quota = render(
      'error',
      'Ошибка OpenCode (provider.quota): Go usage limit reached'
    );
    expect(quota.target.querySelector('article')?.getAttribute('aria-label')).toBe(
      'OpenCode: слишком много запросов'
    );
    expect(quota.target.textContent).not.toContain('закончились средства');
    void unmount(instance!);
    instance = undefined;
    document.body.textContent = '';

    const overload = render(
      'error',
      'Ошибка OpenCode (provider.overloaded): The inference service is overloaded.'
    );
    expect(overload.target.querySelector('article')?.getAttribute('aria-label')).toBe(
      'OpenCode перегружен'
    );
    expect(overload.target.textContent).not.toContain('закончились средства');
    expect(overload.target.textContent).not.toContain('пополните баланс');
  });
});

describe('Codex terminal errors', () => {
  const codex = { id: 'codex', provider: 'codex', title: 'Codex' };
  it.each([
    ['responseStreamDisconnected', 'Соединение прервалось во время ответа Codex'],
    ['responseStreamConnectionFailed', 'Не удалось подключиться к потоку ответа Codex'],
    ['serverOverloaded', 'Сервер перегружен']
  ])('shows %s before expanding safe details', (code, reason) => {
    const { target, state } = render('error', `${reason} (HTTP 503)`, codex, `codex:v1:${code}:503`);
    target.style.width = '360px';
    expect(target.querySelector('article')?.textContent).toContain(reason);
    expect(target.textContent).not.toContain(code);
    state.open = true;
    flushSync();
    const details = target.querySelector('[data-role="system-body"]')?.textContent;
    expect(details).toContain(code);
    expect(details).toContain('HTTP 503');
    expect(target.querySelector('a')).toBeNull();
  });

  it.each([null, 'codex:v1:other', 'codex:v1:CANARY:503',
    'codex:v1:responseStreamDisconnected:600', 'codex:v1:serverOverloaded:503:CANARY'
  ])('makes missing evidence explicit for %s', (summary) => {
    const { target, state } = render('error', 'Ошибка Codex', codex, summary);
    expect(target.textContent).toContain('причина недоступна');
    state.open = true;
    flushSync();
    expect(target.textContent).not.toMatch(/CANARY|600|поток|повторит|перегружен/iu);
  });

  it('keeps another harness independent of Codex metadata', () => {
    const { target } = render('error', 'Ошибка Codex', OPENCODE, 'codex:v1:serverOverloaded');
    expect(target.querySelector('article')).toBeNull();
  });
});
