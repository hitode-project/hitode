<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  const id = $props.id();
</script>

<details>
  <summary {id}>
    {t("启动参数")}
    <span aria-hidden="true"><Icon name="chevron-down" size={12} stroke={1.6} /></span>
  </summary>
  <div class="arguments">
    <div class="field input-wrap">
      <input type="text" dir="ltr" value={form.launchArguments}
        aria-labelledby={id} aria-describedby={`${id}-hint`}
        placeholder={t("留空使用默认方式")}
        autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
        oninput={(event) => form.setLaunchArguments(event.currentTarget.value)} />
    </div>
    <p id={`${id}-hint`}>{t("下次启动此主程序时生效。")}</p>
  </div>
</details>

<style>
  details {
    border-bottom: 1px solid var(--line);
  }
  summary {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: var(--row-size);
    cursor: pointer;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  summary span {
    display: flex;
    margin-right: 12px;
    color: var(--fg3);
  }
  details[open] summary span {
    transform: rotate(180deg);
  }
  .arguments {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 5px;
    padding: 0 12px 14px;
  }
  p {
    margin: 0;
    color: var(--fg3);
    font-size: 12px;
    line-height: 1.5;
  }
</style>
