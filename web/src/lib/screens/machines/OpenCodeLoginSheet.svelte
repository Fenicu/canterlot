<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import type { Runtime } from '#lib/app/runtime.js';
  import { cancelMachineOpenCodeLogin, getMachineOpenCodeLogin, setMachineOpenCodeLoginResume, startMachineOpenCodeLogin } from '#lib/api/client.js';
  import { errorText } from '#lib/api/errors.js';
  import { stepUp, StepUpCancelled } from '#lib/auth/stepup.svelte.js';
  import { clock } from '#lib/clock.js';
  import { ticker } from '#lib/ticker.svelte.js';
  import Button from '#lib/ui/Button.svelte';
  import Sheet from '#lib/ui/Sheet.svelte';
  import type { LoginChange } from '#lib/stores/machines.svelte.js';
  import {
    UNSUPPORTED_COMMAND,
    UNSUPPORTED_HINT,
    accountLine,
    loginCountdown,
    loginReasonText,
    opencodeAuthMark,
    resumeLabel,
    showResumeRow,
    type LoginView,
  } from './login.js';

  let {
    runtime = null,
    open,
    machineId,
    machineName,
    onclose,
  }: {
    runtime?: Runtime | null;
    open: boolean;
    machineId: string;
    machineName: string;
    onclose: (released: Promise<void>) => void;
  } = $props();

  let view = $state<LoginView | null>(null);
  let error = $state('');
  let busy = $state(false);
  let copied = $state('');
  let wasOpen = false;
  let seen: LoginChange | null = null;
  let copyTimer: ReturnType<typeof setTimeout> | null = null;

  const now = $derived.by(() => {
    void ticker.second;
    return Date.now() + clock.offset;
  });
  const change = $derived(runtime?.machines.logins.get(machineId) ?? null);
  // Вход потерян снова: лист предлагает войти заново, а не показывает старую подпись.
  const marked = $derived(
    opencodeAuthMark(runtime?.machines.items.get(machineId) ?? null).required,
  );
  // Пока срока не вышло, ссылка и код рабочие; после — лист не показывает просроченные.
  const live = $derived(
    view?.state === 'pending' &&
      (!view.expires_at || Date.parse(view.expires_at) > now),
  );

  onMount(() => ticker.retain());
  onDestroy(() => {
    if (copyTimer) clearTimeout(copyTimer);
  });

  $effect(() => {
    if (open && !wasOpen) {
      wasOpen = true;
      seen = null;
      void load(true);
    } else if (!open && wasOpen) {
      wasOpen = false;
      view = null;
      error = '';
    }
  });

  // Лист следует за событием хаба: сперва показывает его поля, затем берёт точные счётчики.
  $effect(() => {
    const current = change;
    if (!open || !current || current.machine_id !== machineId || seen === current) return;
    seen = current;
    merge(current);
    void load(false);
  });

  function merge(current: LoginChange): void {
    if (!view) return;
    const live = current.state === 'pending';
    view = {
      ...view,
      state: current.state,
      url: live ? current.url : null,
      user_code: live ? current.user_code : null,
      expires_at: live ? current.expires_at : null,
      account_label: current.account_label,
      reason: current.reason,
    };
  }

  async function load(autostart: boolean): Promise<void> {
    error = '';
    try {
      const { data } = await getMachineOpenCodeLogin(machineId);
      view = data as LoginView;
      if (autostart && view.supported && !view.state) await start();
    } catch (cause) {
      error = errorText(cause, 'Не удалось прочитать состояние входа');
    }
  }

  function fail(cause: unknown, fallback: string): void {
    if (cause instanceof StepUpCancelled) return;
    error = errorText(cause, fallback);
  }

  async function start(): Promise<void> {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const { data } = await stepUp.run(() => startMachineOpenCodeLogin(machineId));
      view = data as LoginView;
    } catch (cause) {
      fail(cause, 'Не удалось начать вход');
    } finally {
      busy = false;
    }
  }

  async function toggle(on: boolean): Promise<void> {
    if (busy || !view) return;
    const previous = view.resume;
    view = { ...view, resume: on };
    busy = true;
    error = '';
    try {
      const { data } = await stepUp.run(() =>
        setMachineOpenCodeLoginResume(machineId, { resume: on }),
      );
      view = data as LoginView;
    } catch (cause) {
      view = { ...view, resume: previous };
      fail(cause, 'Не удалось изменить настройку');
    } finally {
      busy = false;
    }
  }

  async function cancel(): Promise<void> {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const { data } = await cancelMachineOpenCodeLogin(machineId);
      view = data as LoginView;
    } catch (cause) {
      error = errorText(cause, 'Не удалось отменить вход');
    } finally {
      busy = false;
    }
  }

  async function copy(text: string, what: 'code' | 'command'): Promise<void> {
    try {
      if (!navigator.clipboard?.writeText) throw new Error('clipboard_unavailable');
      await navigator.clipboard.writeText(text);
      copied = what;
    } catch {
      copied = '';
      error = 'Не удалось скопировать';
    }
    if (copyTimer) clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      copied = '';
      copyTimer = null;
    }, 2000);
  }
</script>

<Sheet {open} title="Вход в OpenCode" subtitle={machineName} onclose={onclose}>
  <div class="body" data-opencode-login data-state={view?.state ?? 'idle'}>
    {#if error}<p class="error" role="alert">{error}</p>{/if}
    {#if !view}
      <p class="note">Читаю состояние входа</p>
    {:else if !view.supported && view.unavailable_reason === 'capability_missing'}
      <p data-login-unsupported>{UNSUPPORTED_HINT}</p>
      <code class="command" data-login-command>{UNSUPPORTED_COMMAND}</code>
      <Button onclick={() => void copy(UNSUPPORTED_COMMAND, 'command')}>
        {copied === 'command' ? 'Скопировано' : 'Скопировать команду'}
      </Button>
    {:else if !view.supported}
      <p data-login-unavailable>{loginReasonText(null, null, view.unavailable_reason) || 'Вход сейчас недоступен'}</p>
    {:else if view.state === 'pending'}
      <p>Откройте страницу входа в браузере телефона и подтвердите вход.</p>
      {#if live && view.url}
        <!-- eslint-disable-next-line svelte/no-navigation-without-resolve -- внешняя страница OpenCode, не маршрут приложения -->
        <a class="link" href={view.url} target="_blank" rel="noopener noreferrer" data-login-link>Открыть страницу входа</a>
      {/if}
      {#if live && view.user_code}
        <button type="button" class="code" onclick={() => void copy(view?.user_code ?? '', 'code')} aria-label="Скопировать код" data-login-code>
          <strong>{view.user_code}</strong>
          <span>{copied === 'code' ? 'Скопировано' : 'Нажмите, чтобы скопировать'}</span>
        </button>
      {/if}
      <p class="countdown" aria-live="polite" data-login-countdown>{loginCountdown(view.expires_at, now)}</p>
      {#if showResumeRow(view)}
        <label class="resume">
          <span data-login-resume>{resumeLabel(view.resumable_count)}</span>
          <span class="switch" class:disabled={busy}>
            <input type="checkbox" role="switch" checked={view.resume} disabled={busy}
              aria-label={resumeLabel(view.resumable_count)}
              onchange={(event) => void toggle(event.currentTarget.checked)} />
            <span class="track"></span>
          </span>
        </label>
      {/if}
      {#if busy}<Button disabled reason="Отменяю">Отменить</Button>
      {:else}<Button onclick={() => void cancel()}>Отменить</Button>{/if}
    {:else if view.state === 'complete'}
      <p data-login-account>{accountLine(view.account_label)}</p>
      {#if marked}
        {#if busy}<Button variant="primary" disabled reason="Начинаю вход">Войти снова</Button>
        {:else}<Button variant="primary" onclick={() => void start()}>Войти снова</Button>{/if}
      {/if}
      {#if showResumeRow(view)}
        <label class="resume">
          <span data-login-resume>{resumeLabel(view.resumable_count)}</span>
          <span class="switch" class:disabled={busy}>
            <input type="checkbox" role="switch" checked={view.resume} disabled={busy}
              aria-label={resumeLabel(view.resumable_count)}
              onchange={(event) => void toggle(event.currentTarget.checked)} />
            <span class="track"></span>
          </span>
        </label>
      {/if}
    {:else if view.state === 'failed' || view.state === 'expired' || view.state === 'cancelled'}
      <p class="reason" data-login-reason>{loginReasonText(view.state, view.reason, view.unavailable_reason)}</p>
      {#if busy}<Button variant="primary" disabled reason="Начинаю вход">Попробовать ещё раз</Button>
      {:else}<Button variant="primary" onclick={() => void start()}>Попробовать ещё раз</Button>{/if}
    {:else}
      <p class="note">Вход ещё не начат</p>
      {#if busy}<Button variant="primary" disabled reason="Начинаю вход">Войти в OpenCode</Button>
      {:else}<Button variant="primary" onclick={() => void start()}>Войти в OpenCode</Button>{/if}
    {/if}
  </div>
</Sheet>

<style>
  .body { display: flex; flex-direction: column; gap: var(--s5); }
  .body p { margin: 0; }
  .note, .countdown { color: var(--muted); font-size: var(--fs-meta); }
  .reason { color: var(--danger); }
  .error { color: var(--danger); }
  .link { align-self: flex-start; color: var(--accent-link); min-height: var(--target); display: inline-flex; align-items: center; }
  .command { font-family: var(--font-mono); font-size: var(--fs-sm); overflow-wrap: anywhere; white-space: pre-wrap; background: var(--raised); border-radius: var(--radius); padding: var(--s3) var(--s4); }
  .code { display: flex; flex-direction: column; gap: var(--s1); align-items: flex-start; min-height: var(--target); padding: var(--s3) var(--s4); background: var(--raised); border-radius: var(--radius); color: var(--text); text-align: left; }
  .code strong { font-family: var(--font-mono); font-size: var(--fs-title); }
  .code span { color: var(--muted); font-size: var(--fs-meta); }
  .resume { display: flex; align-items: center; justify-content: space-between; gap: var(--s6); min-height: var(--target); cursor: pointer; }
  .switch { position: relative; display: inline-flex; width: var(--toggle-width); height: var(--toggle-height); flex-shrink: 0; }
  .switch input { position: absolute; opacity: 0; width: 100%; height: 100%; margin: 0; cursor: pointer; }
  .track { width: 100%; height: 100%; border-radius: var(--radius-pill); background: var(--control-line); padding: var(--s2); pointer-events: none; white-space: nowrap; }
  .track::after { content: ''; display: block; width: var(--toggle-knob); height: var(--toggle-knob); border-radius: var(--radius-round); background: var(--surface); }
  .switch input:checked + .track { background: var(--accent); }
  .switch input:checked + .track::after { margin-left: auto; background: var(--accent-ink); }
  .switch input:focus-visible + .track { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
  .switch.disabled { opacity: 0.6; }
</style>
