<script lang="ts">
  import Button from '#lib/ui/Button.svelte';
  import { SSO_HINT, bannerTitle } from './login.js';

  let {
    machineName,
    sso = false,
    onclick,
  }: { machineName: string; sso?: boolean; onclick?: () => void } = $props();
</script>

<section class="login-lost" data-login-lost aria-labelledby="login-lost-title">
  <h3 id="login-lost-title">{bannerTitle(machineName)}</h3>
  {#if sso}
    <p class="note" data-login-sso>{SSO_HINT}</p>
  {:else if onclick}
    <Button variant="primary" onclick={onclick}>Войти в OpenCode</Button>
  {/if}
</section>

<style>
  .login-lost { background: var(--danger-soft); border-radius: var(--radius-card); padding: var(--s5) var(--s6); margin-block: var(--s4); display: flex; flex-direction: column; gap: var(--s3); }
  .login-lost h3 { margin: 0; font-size: var(--fs-body); font-weight: var(--weight-semibold); }
  .login-lost .note { margin: 0; color: var(--muted); font-size: var(--fs-meta); }
</style>
