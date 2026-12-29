<script lang="ts">
  import {
    blockquoteSources,
    listenForCopy,
    makeCodeFocusable,
    decorateCode,
    decorateQuotes
  } from './copy.js';

  interface Props {
    html: string;
    class?: string;
    /** Агентский текст: блоки кода получают кнопку копирования. */
    copy?: boolean;
    /** Исходник блока; нужен, чтобы скопировать цитату как markdown. */
    source?: string;
    final?: boolean;
  }
  const { html, class: className = '', copy = false, source, final = false }: Props = $props();
  let host: HTMLDivElement;

  // Кнопки ставятся поверх уже очищенного HTML: разметка из ответа их не подделает.
  $effect(() => {
    void html;
    void source;
    void final;
    makeCodeFocusable(host);
    if (!copy) return;
    decorateCode(host);
    decorateQuotes(host, final && source ? blockquoteSources(source) : []);
  });

  $effect(() => listenForCopy(host));
</script>

<div bind:this={host} class={className}>{@html html}</div>
