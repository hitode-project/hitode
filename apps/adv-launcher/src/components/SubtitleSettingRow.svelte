<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import Icon from "./Icon.svelte";
</script>

<button onclick={() => nav.go({ name: "subtitles" })}>
  {t("字幕与翻译")}
  <Icon name="chevron-right" />
</button>

<style>
  button {
    all: unset;
    display: flex;
    align-items: center;
    justify-content: space-between;
    width: 100%;
    min-height: 56px;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
    cursor: pointer;
  }
  button :global(svg) { color: var(--fg3); }
  button:hover :global(svg) { color: var(--accent); }
  button:focus-visible { outline: 2px solid var(--accent); }
  :global(:root[data-device="phone"]) button { font-size: 15px; }
</style>
