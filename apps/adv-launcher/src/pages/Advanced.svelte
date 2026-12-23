<script lang="ts">
  import { untrack } from "svelte";
  import Icon from "../components/Icon.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import {
    MAX_DATE_OFFSET, REGIONS, SYSTEM_DEFAULTS, TIME_ZONES, TUNING_DEFAULTS, WINDOWS, choose, dateOffset, offsetDate,
  } from "../lib/advanced";
  import { call } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { loadGameSetup, saveGameSetup } from "../lib/fake-settings";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import type { GuestSystem, Region, Tuning, WindowsVersion } from "../lib/report";
  import { setPref } from "../lib/settings-form.svelte";

  /** One game's choices over the global ones, or the global ones without a game. */
  let { gameId }: { gameId?: string } = $props();
  type Flag = Exclude<keyof Tuning, "codec" | "row_workers">;
  type Row = { layer: "tuning"; key: keyof Tuning } | { layer: "system"; key: keyof GuestSystem };

  const setup = $state(untrack(() => gameId ? loadGameSetup(gameId, library.get(gameId)?.codepage ?? 932) : null));
  const game = $derived(gameId ? library.get(gameId) : undefined);
  const touch = $derived(device.phone || device.touch);
  const variant = $derived(touch ? "phone" : "page");
  // What the shown choices are laid over.
  const below = $derived({
    tuning: setup ? { ...TUNING_DEFAULTS, ...prefs.tuning } : TUNING_DEFAULTS,
    system: setup ? { ...SYSTEM_DEFAULTS, ...prefs.system, variables: [] } : SYSTEM_DEFAULTS,
  });
  const layer = $derived({
    tuning: (setup ? setup.tuning : prefs.tuning) ?? {},
    system: (setup ? setup.system : prefs.system) ?? {},
  });
  const tuning = $derived<Required<Tuning>>({ ...below.tuning, ...layer.tuning });
  const system = $derived<Required<GuestSystem>>({ ...below.system, ...layer.system });
  const untouched = $derived(Object.keys(layer.tuning).length + Object.keys(layer.system).length === 0);
  let error = $state("");

  function save(next: { tuning?: Tuning; system?: GuestSystem }) {
    if (!setup || !gameId) {
      if (next.tuning) setPref("tuning", next.tuning);
      if (next.system) setPref("system", next.system);
      return;
    }
    Object.assign(setup, next);
    saveGameSetup(gameId, $state.snapshot(setup) as typeof setup);
  }
  const tune = <K extends keyof Tuning>(key: K, value: Required<Tuning>[K]) =>
    save({ tuning: choose(layer.tuning, below.tuning, key, value) as Tuning });
  const shape = <K extends keyof GuestSystem>(key: K, value: Required<GuestSystem>[K]) =>
    save({ system: choose(layer.system, below.system, key, value) as GuestSystem });

  function reset(row: Row) {
    if (row.layer === "tuning") tune(row.key, below.tuning[row.key]);
    else shape(row.key, below.system[row.key]);
  }

  async function pickBank() {
    error = "";
    try {
      const path = await call<string | null>("pick_game_file", { kind: "sound_bank" }, null);
      if (path) shape("soundBank", path);
    } catch (e) { error = t("无法使用这个音色库：{0}", String(e)); }
  }

  // Rows stay while their name is still empty; a game is given only named ones.
  const setVariable = (index: number, part: 0 | 1, text: string) =>
    shape("variables", system.variables.map((pair, i): [string, string] =>
      i !== index ? pair : part === 0 ? [text, pair[1]] : [pair[0], text]));

  const fileName = (path: string) => path.split(/[\\/]/).pop() ?? path;
  const zoneLabel = (zone: (typeof TIME_ZONES)[number]) => `${t(zone.label)} (UTC${zone.offset})`;
</script>

{#snippet back(row: Row, label: string)}
  {#if setup && row.key in layer[row.layer]}
    <span class="mark">{t("（已单独设置）")}</span>
    <button class="quiet" aria-label={t("{0} 恢复为全局设置", label)} onclick={() => reset(row)}>{t("恢复")}</button>
  {/if}
{/snippet}

{#snippet toggle(key: Flag, label: string, enabled = true)}
  <div class="row">
    <span class="t">{label}</span>
    {@render back({ layer: "tuning", key }, label)}
    <SettingsSwitch {label} {touch} checked={enabled !== tuning[key]} onchange={(v) => tune(key, v !== enabled)} />
  </div>
{/snippet}

<Subpage title={t("高级设置")} grouped {...(game ? { summary: game.title } : {})}>
  <div class="row toolbar">
    <div class="notice">
      <Icon name="warning" size={20} />
      <div>
        <strong>{t("除非你知道自己在做什么，否则不建议调整这些设置。")}</strong>
        {setup ? t("只对这个游戏生效，未改动的项目跟随全局设置，下次启动时应用。") : t("对所有游戏生效，下次启动时应用。")}
      </div>
    </div>
    <button class="secondary" disabled={untouched} onclick={() => save({ tuning: {}, system: {} })}>
      {setup ? t("恢复跟随全局") : t("恢复默认")}
    </button>
  </div>
  <section class="sec">
    <h2>{t("系统环境")}</h2>
    <div class="row">
      <span class="t">{t("区域与语言")}</span>
      {@render back({ layer: "system", key: "region" }, t("区域与语言"))}
      <select aria-label={t("区域与语言")} value={system.region ?? ""}
        onchange={(e) => shape("region", (e.currentTarget.value || null) as Region | null)}>
        <option value="">{t("跟随编码")}</option>
        {#each REGIONS as region (region.value)}<option value={region.value}>{t(region.label)}</option>{/each}
      </select>
    </div>
    <div class="row">
      <span class="t">{t("时区")}</span>
      {@render back({ layer: "system", key: "timeZone" }, t("时区"))}
      <select aria-label={t("时区")} value={system.timeZone ?? ""} onchange={(e) => shape("timeZone", e.currentTarget.value || null)}>
        <option value="">{t("跟随区域")}</option>
        <option value="host">{t("跟随本机")}</option>
        {#each TIME_ZONES as zone (zone.value)}<option value={zone.value}>{zoneLabel(zone)}</option>{/each}
      </select>
    </div>
    <div class="row">
      <span class="t">{t("Windows 版本")}</span>
      {@render back({ layer: "system", key: "windows" }, t("Windows 版本"))}
      <select aria-label={t("Windows 版本")} value={system.windows} onchange={(e) => shape("windows", e.currentTarget.value as WindowsVersion)}>
        {#each WINDOWS as version (version.value)}<option value={version.value}>{version.label}</option>{/each}
      </select>
    </div>
    <div class="row">
      <span class="t two">
        <span>{t("游戏中的今天")}</span>
        <span class="meta">
          {system.dateOffsetDays === 0 ? t("与本机相同")
            : system.dateOffsetDays > 0 ? t("比本机晚 {0} 天，之后照常推进", system.dateOffsetDays)
            : t("比本机早 {0} 天，之后照常推进", -system.dateOffsetDays)}
        </span>
      </span>
      {#if setup}{@render back({ layer: "system", key: "dateOffsetDays" }, t("游戏中的今天"))}
      {:else if system.dateOffsetDays !== 0}
        <button class="quiet" onclick={() => shape("dateOffsetDays", 0)}>{t("恢复")}</button>
      {/if}
      <input type="date" aria-label={t("游戏中的今天")} value={offsetDate(system.dateOffsetDays)}
        min={offsetDate(-MAX_DATE_OFFSET)} max={offsetDate(MAX_DATE_OFFSET)}
        onchange={(e) => shape("dateOffsetDays", dateOffset(e.currentTarget.value))} />
    </div>
    <div class="row">
      <span class="t two">
        <span>{t("环境变量")}</span>
        <span class="meta">{setup ? t("与全局变量合并，同名时以这里为准") : t("值里可以用 %NAME% 引用其他变量")}</span>
      </span>
      <button class="quiet" onclick={() => shape("variables", [...system.variables, ["", ""]])}>{t("添加…")}</button>
    </div>
    {#each system.variables as [name, value], i (i)}
      <div class="variable">
        <input type="text" dir="ltr" placeholder={t("名称")} aria-label={t("变量名称")} value={name}
          autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
          oninput={(e) => setVariable(i, 0, e.currentTarget.value)} />
        <input type="text" dir="ltr" placeholder={t("值")} aria-label={t("变量的值")} {value}
          autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
          oninput={(e) => setVariable(i, 1, e.currentTarget.value)} />
        <button class="quiet" aria-label={t("移除 {0}", name)}
          onclick={() => shape("variables", system.variables.filter((_, j) => j !== i))}>{t("移除")}</button>
      </div>
    {/each}
  </section>
  <div class="section-stack">
    <section class="sec">
      <h2>{t("图形")}</h2>
      {@render toggle("d3d9_sm3", "Direct3D 9 · Shader Model 3", false)}
      {@render toggle("no_row_batching", t("批量处理图像行"))}
      {#if !tuning.no_row_batching}
        <div class="row">
          <span class="t">{t("辅助线程数")}</span>
          {@render back({ layer: "tuning", key: "row_workers" }, t("辅助线程数"))}
          <select aria-label={t("辅助线程数")} value={tuning.row_workers ?? ""}
            onchange={(e) => tune("row_workers", e.currentTarget.value === "" ? null : Number(e.currentTarget.value))}>
            <option value="">{t("自动")}</option>
            {#each Array(65) as _, n}<option value={n}>{n}</option>{/each}
          </select>
        </div>
      {/if}
    </section>
    <section class="sec">
      <h2>{t("声音与视频")}</h2>
      {@render toggle("no_audio", t("音频输出"))}
      <div class="row">
        <span class="t two">
          <span>{t("MIDI 音色库")}</span>
          <span class="meta bank">{system.soundBank ? fileName(system.soundBank) : t("内置")}</span>
        </span>
        {@render back({ layer: "system", key: "soundBank" }, t("MIDI 音色库"))}
        {#if system.soundBank}<button class="quiet" onclick={() => shape("soundBank", null)}>{t("使用内置")}</button>{/if}
        <button class="quiet" onclick={pickBank}>{t("选择…")}</button>
      </div>
      {#if error}<p class="err" role="alert">{error}</p>{/if}
      <div class="row">
        <span class="t">{t("编解码")}</span>
        {@render back({ layer: "tuning", key: "codec" }, t("编解码"))}
        <SettingsSeg label={t("编解码")} {variant}
          options={[{ value: "native", label: t("原生") }, { value: "guest", label: t("游戏") }, { value: "verify", label: t("校验") }]}
          value={tuning.codec} onpick={(v) => tune("codec", v)} />
      </div>
    </section>
    <section class="sec">
      <h2>{t("执行引擎")}</h2>
      {@render toggle("no_time_skip", t("启动与快进时跳过等待"))}
      {@render toggle("interpreter", t("使用解释器（较慢）"), false)}
      {#if !tuning.interpreter}
        {@render toggle("speed", t("优先优化运行速度"), false)}
        {@render toggle("no_code_cache", t("JIT 代码缓存"))}
        {@render toggle("no_tiering", t("分层编译"))}
        {@render toggle("no_region_linking", t("代码区域链接"))}
        {@render toggle("sync_compilation", t("异步编译"))}
      {/if}
    </section>
  </div>
</Subpage>

<style>
  h2 { margin: 0 0 8px; font-size: 16px; }
  .row { display: flex; align-items: center; gap: 8px; min-height: 48px; font-size: 15px; flex-wrap: wrap; }
  .t { flex: 1 1 auto; min-width: 0; }
  .two { display: flex; flex: 1 1 120px; flex-direction: column; gap: 2px; }
  .meta { font-size: 12px; color: var(--fg3); }
  .bank { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .mark { font-size: 12px; color: var(--accent); }
  /* Reset alone marks a changed row where both would push its control down. */
  @media (max-width: 599px) { .mark { display: none; } }
  .toolbar { justify-content: space-between; color: var(--fg2); font-size: 14px; }
  .notice { display: flex; gap: 10px; line-height: 1.6; }
  .notice :global(svg) { flex: none; color: #d58610; margin-top: 2px; }
  strong { display: block; color: var(--fg); font-size: 15px; font-weight: 600; }
  .toolbar button { margin-left: auto; }
  select, input { font: inherit; color: var(--fg); background: var(--field); border: 1px solid var(--line); padding: 6px 12px; border-radius: 10px; max-width: 100%; box-sizing: border-box; }
  .variable { display: flex; align-items: center; gap: 8px; padding-bottom: 8px; }
  .variable input { flex: 1 1 0; min-width: 0; font-family: var(--font-mono); font-size: 13px; }
  .variable input:first-child { flex-grow: .7; }
  .err { margin: 0 0 8px; color: var(--danger); font-size: 13px; line-height: 1.5; }
</style>
