<script lang="ts">
  import { pitchPattern, type DefinitionNode, type Lookup } from "../lib/dictionary";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";

  /** `result` is missing if the dictionaries could not be read. */
  let { result, onnext, onclose }: { result: Lookup | undefined; onnext: (() => void) | undefined; onclose: () => void } = $props();
</script>

{#snippet nodes(content: DefinitionNode[])}
  {#each content as node}
    {#if typeof node === "string"}{node}{:else if node.tag === "br"}<br />{:else}
      <svelte:element this={node.tag}>{@render nodes(node.content ?? [])}</svelte:element>
    {/if}
  {/each}
{/snippet}

<div class="bar">
  <span>{t("查词")}</span>
  {#if onnext}<button class="quiet" onclick={onnext}>{t("下一个词")}<Icon name="chevron-right" size={16} /></button>{/if}
  <button class="quiet" aria-label={t("关闭查词")} title={t("关闭查词")} onclick={onclose}><Icon name="close" size={17} /></button>
</div>
<div class="words" role="status">
  {#each result?.words ?? [] as word}
    {@const reading = word.reading || word.text}
    <article>
      <h3 lang="ja">
        {word.text}{#each word.spellings as spelling}<span>{spelling}</span>{/each}
      </h3>
      <p class="reading" lang="ja">
        {#each word.pitches as fall}
          <span class="pitch">{#each pitchPattern(reading, fall) as mora}<span class:high={mora.high} class:falls={mora.falls}>{mora.text}</span>{/each}<small>[{fall}]</small></span>
        {:else}
          {word.reading === word.text ? "" : word.reading}
        {/each}
        {#each word.frequencies as { dictionary, text }}<small title={dictionary}>{dictionary} {text}</small>{/each}
      </p>
      {#each word.definitions as definition, i}
        {#if definition.dictionary !== word.definitions[i - 1]?.dictionary}<p class="source">{definition.dictionary}</p>{/if}
        <div class="definition">
          {#if definition.tags}<small>{definition.tags}</small>{/if}
          {#each definition.content as content}<div>{@render nodes(content)}</div>{/each}
        </div>
      {/each}
    </article>
  {:else}
    <p class="empty">{result ? t("词典里没有这个词。") : t("无法读取词典。")}</p>
  {/each}
</div>

<style>
  .bar { display: flex; align-items: center; flex: none; min-height: 40px; font-weight: 600; font-size: 13px; }
  .bar span { flex: 1; }
  .quiet { display: flex; align-items: center; justify-content: center; gap: 4px; min-width: 40px; min-height: 40px; padding: 0 6px; font-size: 13px; color: var(--accent); }
  .words { min-height: 0; overflow-y: auto; overscroll-behavior: contain; font-size: 14px; line-height: 1.55; user-select: text; -webkit-user-select: text; }
  article + article { margin-top: 12px; padding-top: 12px; border-top: 1px solid var(--line); }
  h3, p { margin: 0; }
  h3 { font-size: 20px; font-weight: 600; line-height: 1.4; }
  h3 span { margin-left: 0.6em; font-size: 14px; font-weight: 400; color: var(--fg2); }
  .reading { display: flex; flex-wrap: wrap; align-items: baseline; gap: 4px 12px; color: var(--fg2); }
  /* The line runs over the high morae and drops where the pitch falls. */
  .pitch > span { border-top: 1px solid transparent; }
  .pitch .high { border-top-color: var(--accent); }
  .pitch .falls { border-right: 1px solid var(--accent); }
  .source { margin-top: 8px; font-size: 12px; color: var(--fg3); }
  .definition { margin-top: 4px; white-space: pre-line; overflow-wrap: anywhere; }
  small { font-size: 12px; color: var(--fg3); }
  .definition :global(small) { margin-right: 6px; font-size: 12px; color: var(--fg3); }
  .definition :global(:is(ul, ol)) { margin: 0; padding-left: 1.4em; white-space: normal; }
  .definition :global(table) { border-collapse: collapse; }
  .definition :global(:is(td, th)) { padding: 2px 6px; border: 1px solid var(--line); }
  .definition :global(rt) { font-size: 0.6em; }
  .empty { padding: 8px 0; color: var(--fg2); }
</style>
