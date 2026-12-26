<script lang="ts">
  import { onMount } from "svelte";
  import ReviewEditor from "../components/ReviewEditor.svelte";
  import OnlineRecord from "../components/OnlineRecord.svelte";
  import ReviewConfirmation from "../components/ReviewConfirmation.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import Icon from "../components/Icon.svelte";
  import Subpage from "../components/Subpage.svelte";
  import Vndb from "../components/Vndb.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { invokeHost, libraryOnly, preview } from "../lib/bridge";
  import { SOURCES, sourceOrder, type Source } from "../lib/metadata";
  import { errorText, imported, matchesTarget, rating, workId,
    type Change, type Draft, type Remote, type Target } from "../lib/play-records";
  import { autoMinutes, binding, bindings, exchange, getDraft, minutesState, saveDraft } from "../lib/play-sync.svelte";

  let { gameId }: { gameId: string } = $props();
  const services = $derived(sourceOrder(prefs.sourceOrder));
  const game = $derived(library.get(gameId));
  let draft = $state<Draft>();
  const visit = nav.visit;
  let source = $state<Source>(visit.reviewSource ?? "nextmoe");
  let linking = $state(false);
  let includeText = $state(false);
  let hidden = $state(true);
  let loaded = $state<{target: Target; row: Remote} | null>(null);
  let pending = $state<Change | "import" | null>(null);
  let busy = $state(false);
  let message = $state("");
  let failure = $state("");
  let saved = $state(true);
  let sharing = $state(false);
  let historyBusy = $state(false);
  let historyError = $state("");
  let ownMinutes = $state<number>();
  const minutes = $derived(ownMinutes ?? game?.playMinutes ?? 0);

  async function history(enabled?: boolean) {
    if (libraryOnly || preview) return;
    historyBusy = true;
    historyError = "";
    try {
      const result = await invokeHost<{ enabled: boolean; minutes: number }>("play_history", { gameId, enabled });
      sharing = result.enabled;
      ownMinutes = result.minutes;
      if (enabled !== undefined) await library.refresh();
    } catch (e) {
      historyError = e === "unlinked" ? "请先关联作品或配置存档同步标识。" : e === "tracking" ? errorText(e) : "无法更新时长同步设置。";
    } finally {
      historyBusy = false;
    }
  }
  let auto = $state(false);
  let retry = $state(false);
  const work = $derived(game && workId(game, source));
  const slot = $derived(bindings[source]);
  const target = $derived<Target | null>(work && slot.account ? { source, work, gameId, revision: slot.account.revision } : null);
  const remote = $derived(loaded && matchesTarget(target, loaded.target) ? loaded.row : null);
  const vote = $derived(draft && remote && rating(source, draft, includeText, remote));
  const label = $derived(SOURCES[source].name);

  onMount(() => { void history(); for (const s of services) void binding(s, "account"); });
  $effect(() => {
    if (game && !draft) {
      draft = getDraft(game);
      source = visit.reviewSource ?? services.find((s) => workId(game!, s)) ?? "nextmoe";
    }
  });
  $effect(() => { if (draft) saved = saveDraft(gameId, draft); });

  $effect(() => {
    const opt = target?.source === "nextmoe" ? minutesState(target) : null;
    auto = !!opt;
    retry = !!opt?.pending;
  });

  function select(s: Source) {
    if (s === source) return;
    reset(s);
  }

  function reset(s: Source) {
    source = visit.reviewSource = s;
    pending = null;
    loaded = null;
    includeText = false;
    hidden = true;
    failure = message = "";
  }

  async function submit(change?: Change) {
    if (!target || !game || busy) return;
    const dest = target;
    busy = true;
    message = failure = "";
    pending = null;
    try {
      const row = await exchange(dest, minutes, remote ?? undefined, change);
      loaded = { target: dest, row };
      if (change) message = "已更新";
      includeText = false;
      const opt = minutesState(dest);
      auto = !!opt;
      retry = !!opt?.pending;
      if (change?.kind === "minutes" && auto) retry = !autoMinutes(dest, true);
    } catch (error) {
      failure = errorText(error);
      loaded = null;
    } finally {
      busy = false;
    }
  }

  function confirm() {
    if (pending === "import" && draft && remote) {
      draft = imported(draft, remote);
      pending = null;
      message = "已导入本机";
    } else if (pending && pending !== "import") void submit(pending);
  }

  function toggleAuto(next: boolean) {
    if (!target) return;
    if (!autoMinutes(target, next)) { failure = errorText("local"); return; }
    auto = next;
    retry = false;
  }
</script>

{#snippet toggle(label: string, checked: boolean, onchange: (next: boolean) => void, disabled = false)}
  <fieldset class="toggle" {disabled}>
    <span>{label}</span>
    <SettingsSwitch {label} {checked} {onchange} touch={device.touch} />
  </fieldset>
{/snippet}

<Subpage title={t("游玩记录与评价")} grouped>
  {#if game && draft}
    <section class="sec" aria-labelledby="review-work">
      <div class="row">
        <h2 id="review-work">{game.title}</h2><span class="badge">{t("本机 {0} 分钟", minutes)}</span>
      </div>
      <ReviewEditor bind:draft {source} {remote} disabled={busy || !!pending} />
      <p class:danger={!saved}>{t(saved ? "草稿已保存在本机" : "无法保存到本机。")}</p>
      {#if !libraryOnly && !preview}
        {@render toggle(t("随存档同步游玩时长"), sharing, history, historyBusy || (!sharing && !prefs.trackPlayTime))}
        <p>{t("在各台设备上为本游戏开启后，累计时长和每日统计会随存档同步。仅支持已配对的局域网设备和端到端加密的云存档。")}</p>
        {#if sharing}<p>{t("所有设备共 {0} 分钟", game.playMinutes)}</p>{/if}
        {#if historyError}<p class="danger" role="alert">{t(historyError)}</p>{/if}
      {/if}
    </section>
    <section class="sec" aria-labelledby="review-sync">
      <div class="row">
        <h2 id="review-sync">{t("平台记录")}</h2>
        <button class="link" disabled={busy} onclick={() => nav.go({ name: "play-accounts" })}>{t("资料源与账号")}</button>
      </div>
      {#if preview}<p>{t("预览模式使用模拟账号，不会连接真实平台。")}</p>{/if}
      <fieldset class="tabs" disabled={busy}>
        <SettingsSeg label={t("平台记录")} variant={device.touch ? "phone" : "page"}
          options={services.map((value) => ({ value, label: SOURCES[value].name }))}
          value={source} onpick={select} />
      </fieldset>
      {#if !work}
        <p>{t("此游戏还未关联 {0} 的作品。", label)}</p>
        <button class="secondary" onclick={() => linking = true}>{t("搜索／关联资料…")}</button>
      {:else if !slot.account}
        <p>{t(slot.error || (slot.busy ? "处理中…" : "请先绑定 {0} 账号。"), label)}</p>
      {:else}
        <div class="row">
          <span>{slot.account.name} · {label} #{work}</span>
          <button class="secondary" disabled={busy || !!pending} onclick={() => void submit()}>
            <Icon name="refresh" size={14} />{t(busy ? "处理中…" : remote ? "刷新" : "查看记录")}
          </button>
        </div>
        {#if source === "nextmoe"}
          {@render toggle(t("退出游戏时自动上传本机时长"), auto, toggleAuto, busy || !!pending || (!prefs.trackPlayTime && !auto))}
          {#if retry}<p>{t("时长待同步，联网后重试。")}</p>{/if}
          {#if !prefs.trackPlayTime}<p>{t("请先在设置中开启记录游玩时间。")}</p>{/if}
        {/if}
        {#if remote}
          <OnlineRecord {source} {remote} canImport={!busy && !pending} onimport={() => pending = "import"} />
          {#if pending}
            <ReviewConfirmation {pending} {source} {remote} {minutes} {confirm} cancel={() => pending = null} />
          {:else}
            <fieldset disabled={busy}>
              {#if source === "bangumi" && !remote.status}
                <p>{t("选择游玩状态并加入 Bangumi 收藏后，就能评分和写吐槽。")}</p>
                {@render toggle(t("仅自己可见"), hidden, (next) => hidden = next)}
              {:else if source === "vndb"}
                <p>{t("VNDB 投票只提交分数。列表备注可能公开，需单独提交。")}</p>
              {/if}
              <div class="actions">
                <button class="secondary" disabled={!draft.status || draft.status === remote.status}
                  onclick={() => { if (draft?.status) pending = { kind: "status", status: draft.status, private: hidden }; }}>{t(source === "bangumi" && !remote.status ? "加入 Bangumi 收藏" : "更新状态")}</button>
                {#if source === "nextmoe"}
                  <button class="secondary" disabled={!prefs.trackPlayTime || minutes <= (remote.minutes ?? 0)}
                    onclick={() => pending = { kind: "minutes" }}>{t("上传时长")}</button>
                {:else if source === "vndb"}
                  <button class="secondary" disabled={!draft.started && !draft.finished}
                    onclick={() => { if (draft) pending = { kind: "dates", started: draft.started || null, finished: draft.finished || null }; }}>{t("更新日期")}</button>
                  <button class="secondary" disabled={draft.notes === (remote.notes ?? "")}
                    onclick={() => { if (draft) pending = { kind: "notes", notes: draft.notes }; }}>{t("更新备注")}</button>
                {/if}
              </div>
              {#if source !== "vndb"}
                {@render toggle(t("同时更新短评"), includeText, (next) => includeText = next)}
                {#if source === "nextmoe" && !draft.recommend && !remote.recommend}<p>{t("首次评分时，请选择推荐度。")}</p>{/if}
                {#if source === "nextmoe" && includeText && [...draft.comment].length > 2000}<p class="danger">{t("短评最多 2000 字。")}</p>{/if}
              {/if}
              <button class="primary" disabled={!vote} onclick={() => { if (vote) pending = vote; }}>
                {t(source === "vndb" ? "提交投票" : includeText ? "提交评分与短评" : "提交评分")}
                {#if vote?.kind === "rating"} · {vote.score / 10}/10{/if}
              </button>
            </fieldset>
          {/if}
        {/if}
        <div aria-live="polite">
          {#if failure}<p class="danger">{t(failure)}</p>{:else if message && !pending}<p>{t(message)}</p>{/if}
        </div>
      {/if}
    </section>
    {#if linking}<Vndb {game} initialSource={source} onclose={() => { linking = false; reset(source); }} />{/if}
  {:else}
    <p>{t("找不到游戏")}</p>
  {/if}
</Subpage>

<style>
  .sec, fieldset { display: grid; gap: var(--form-gap); min-width: 0; font-size: var(--text-lead); }
  .row, .actions, .toggle { display: flex; align-items: center; flex-wrap: wrap; gap: var(--inline-gap); }
  .row, .toggle { justify-content: space-between; overflow-wrap: anywhere; }
  h2, p { margin: 0; }
  h2 { font-size: var(--text-heading); }
  .badge { color: var(--accent); font-size: var(--text-body); font-variant-numeric: tabular-nums; }
  p, .link { color: var(--fg2); font-size: var(--text-body); line-height: 1.6; }
  fieldset { border: 0; padding: 0; margin: 0; }
  .toggle { flex-wrap: nowrap; line-height: 1.5; min-height: var(--control-height); }
  .tabs :global(button) { flex: 1; padding-inline: var(--nav-inset); }
  .danger { color: var(--danger); }
  button:disabled, fieldset:disabled { color: var(--fg3); cursor: default; }
  fieldset > .primary {
    display: block;
    height: auto;
    min-height: max(38px, var(--control-height));
    padding-block: var(--label-gap);
    text-align: center;
    text-wrap: balance;
  }
  .actions button { flex: 1 0 auto; }
  .actions .secondary { font-size: var(--text-body); padding-inline: var(--form-gap); }
</style>
