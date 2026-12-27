<script lang="ts">
  /** `text` with the looked-up part marked. WebKit draws CSS highlights wrongly on unselectable or shadowed text. */
  let { text, mark }: { text: string; mark: { start: number; length: number } | undefined } = $props();
  const end = $derived(mark && mark.start + mark.length);
</script>

{#if mark}{text.slice(0, mark.start)}<mark>{text.slice(mark.start, end)}</mark>{text.slice(end)}{:else}{text}{/if}

<style>
  mark { color: #102744; background: #c6dcff; text-shadow: none; }
</style>
