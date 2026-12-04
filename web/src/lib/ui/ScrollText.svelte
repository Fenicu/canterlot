<script lang="ts">
  // Длинный чужой текст в своей прокрутке: фокус нужен, чтобы листать его с клавиатуры.
  let { label, text }: { label: string; text: string } = $props();
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div class="scroll-text" role="region" aria-label={label} tabindex="0">{text}</div>

<style>
  .scroll-text { max-height: calc(var(--s15) * 6); overflow: auto; overscroll-behavior: contain; white-space: pre-wrap; overflow-wrap: anywhere; color: var(--secondary); font-size: var(--fs-sm); }
</style>
