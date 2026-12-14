<script lang="ts">
  import Icon from '#lib/ui/Icon.svelte';
  import type { IconName } from '#lib/ui/icons.js';

  let {
    checked = false,
    label,
    icon,
    disabled = false,
    onchange
  }: {
    checked?: boolean;
    label: string;
    icon?: IconName;
    disabled?: boolean;
    onchange?: (next: boolean) => void;
  } = $props();
</script>

<label class="switch-row" class:disabled>
  {#if icon}<span class="row-icon"><Icon name={icon} /></span>{/if}
  <span class="text"><span>{label}</span></span>
  <span class="toggle">
    <input
      type="checkbox"
      role="switch"
      {checked}
      {disabled}
      onchange={(event) => {
        const input = event.currentTarget;
        if (disabled) {
          input.checked = checked;
          return;
        }
        onchange?.(input.checked);
      }}
    />
    <span class="toggle-track"></span>
  </span>
</label>
<style>
  .switch-row {
    display: flex;
    align-items: center;
    gap: var(--s5);
    width: 100%;
    min-width: 0;
    min-height: var(--target);
    padding: var(--s2) var(--s4);
    color: var(--text);
  }
  .switch-row.disabled { cursor: default; }
  .row-icon { flex: none; display: inline-flex; color: var(--secondary); }
  .row-icon :global(svg) { width: var(--icon); height: var(--icon); }
  .text { flex: 1; min-width: 0; font-size: var(--fs-body); overflow-wrap: anywhere; }
  .toggle { position: relative; display: inline-flex; width: var(--toggle-width); height: var(--toggle-height); flex-shrink: 0; }
  input { position: absolute; inset: 0; opacity: 0; width: 100%; height: 100%; margin: 0; cursor: pointer; }
  input:disabled { cursor: default; }
  .toggle-track { width: 100%; height: 100%; border-radius: var(--radius-card); background: var(--control-line); padding: var(--s2); pointer-events: none; }
  .toggle-track::after { content: ''; display: block; width: var(--toggle-knob); height: var(--toggle-knob); border-radius: var(--radius-round); background: var(--surface); }
  input:checked + .toggle-track { background: var(--accent); }
  input:checked + .toggle-track::after { margin-left: auto; background: var(--accent-ink); }
  input:focus-visible + .toggle-track { outline: var(--focus-width) solid var(--accent); outline-offset: var(--s1); }
  input:disabled + .toggle-track { opacity: var(--opacity-dim); }
</style>
