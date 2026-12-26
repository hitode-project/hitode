<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { SOURCES, type Source } from "../lib/metadata";
  import { recommendations, spoilers, statuses, type Remote } from "../lib/play-records";

  let { remote, source, canImport, onimport }: {
    remote: Remote; source: Source; canImport: boolean; onimport: () => void;
  } = $props();
</script>

<div class="remote">
  <div class="row">
    <strong>{t("{0} 上的记录", SOURCES[source].name)}</strong>
    <span>{remote.status ? t(statuses[remote.status]) : t("未设置")} · {remote.score ? remote.score / 10 + "/10" : t("未评分")}</span>
  </div>
  {#if source === "nextmoe"}
    <p>{t("累计 {0} 分钟", remote.minutes ?? 0)} {remote.recommend ? " · " + t(recommendations[remote.recommend]) : ""}
      {remote.spoiler ? " · " + t(spoilers[remote.spoiler]) : ""}</p>
  {:else if source === "vndb"}
    <p>{remote.started || "—"} → {remote.finished || "—"}</p>
  {:else if remote.status}
    <p>{t(remote.private ? "仅自己可见" : "公开收藏")}</p>
  {/if}
  {#if remote.comment || remote.notes}
    <details><summary>{t(source === "vndb" ? "VNDB 列表备注" : "查看短评")}</summary><p class="text">{remote.comment || remote.notes}</p></details>
  {/if}
  {#if canImport && (remote.status || remote.score || remote.notes || remote.started || remote.finished || remote.comment)}
    <button class="link" onclick={onimport}>{t("从平台导入")}</button>
  {/if}
</div>

<style>
  .remote { display: grid; gap: var(--inline-gap); padding: var(--form-gap); background: var(--control-fill); border-radius: var(--radius-inset); }
  .row { display: flex; flex-wrap: wrap; gap: var(--inline-gap); justify-content: space-between; }
  p { margin: 0; }
  p, .link, summary { color: var(--fg2); font-size: var(--text-body); line-height: 1.6; }
  summary { cursor: pointer; }
  .text { white-space: pre-wrap; overflow-wrap: anywhere; max-height: 12em; overflow: auto; user-select: text; }
  .remote .link { justify-self: start; }
</style>
