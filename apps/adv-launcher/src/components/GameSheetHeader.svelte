<script lang="ts">
  import type { Game } from "../lib/types";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";

  let { game, title, prefix, onclose }: { game: Game; title: string; prefix: string; onclose?: () => void } = $props();
</script>

<header>
  <div class="thumb"><Cover {game} style="width: 100%; border-radius: inherit" /></div>
  <div class="titles">
    <h1 id="{prefix}-title">{title}</h1>
    <div id="{prefix}-game" class="name" lang="ja">{game.title}</div>
  </div>
  <button class="icon-btn" aria-label={t("关闭")} onclick={onclose ?? (() => nav.back())}><Icon name="close" stroke={1.5} /></button>
</header>

<style>
  header {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 20px 18px 16px 24px;
    border-bottom: 1px solid var(--line);
  }
  .thumb {
    flex: none;
    width: 34px;
    border-radius: 4px;
    overflow: hidden;
    box-shadow: 0 0 0 1px var(--line);
  }
  .titles { flex: 1; min-width: 0; }
  h1 { margin: 0; font-size: 18px; line-height: 26px; font-weight: 600; }
  .name { font-size: 13px; color: var(--fg2); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  :global([data-panels="cards"]) header {
    padding: 0;
    gap: 20px;
    border-bottom: none;
  }
  :global([data-panels="cards"]) h1 { font-size: 24px; line-height: 1.3; }
  :global([data-panels="cards"]) .name { font-size: 15px; margin-top: 6px; }
  :global([data-panels="cards"]) .thumb {
    width: 68px;
    border-radius: 14px;
    box-shadow: 0 0 0 3px var(--panel), var(--shadow);
  }
  :global([data-panels="cards"]) .icon-btn {
    flex: none;
    width: 40px;
    height: 40px;
    border-radius: 50%;
    background: var(--glass-fill);
    box-shadow: var(--glass-shadow);
  }
  :global([data-panels="cards"]) .icon-btn:hover { background: var(--sel); }
</style>
