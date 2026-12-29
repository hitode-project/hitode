<script lang="ts">
  import { untrack } from "svelte";
  import Icon from "../components/Icon.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import Subpage from "../components/Subpage.svelte";
  import {
    DATE_OFFSETS, REGIONS, SYSTEM_DEFAULTS, TIME_ZONES, TUNING_DEFAULTS, WINDOWS, choose, dateOffset,
    encodingRegion, gameZone, namedVariable, offsetDate, variableProblem,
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
    if (gameId && !game) return;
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
      i !== index ? pair : part === 0 ? namedVariable(text, pair[1]) : [pair[0], text]));
  const PROBLEMS = { unnamed: "没有名称，不会生效", repeated: "与下面的变量重名，不会生效" };

  // What the followed choices come to; the global page knows no game's encoding.
  const regionLabel = (value: Region) => t(REGIONS.find((region) => region.value === value)!.label);
  const zone = $derived(gameZone(system, game?.codepage));
  const followedZone = $derived.by(() => {
    if (!game && !system.region) return t("跟随区域");
    const followed = gameZone({ ...system, timeZone: null }, game?.codepage);
    return t("跟随区域（{0}）", followed ? t(followed.label) : t("本机"));
  });

  // Every key typed into a date fires a change, so a date not finished yet
  // leaves the setting alone; leaving the field shows what is set.
  function setDate(text: string) {
    const days = dateOffset(text, zone?.iana);
    if (days !== null) shape("dateOffsetDays", days);
  }

  const fileName = (path: string) => path.split(/[\\/]/).pop() ?? path;
  const zoneLabel = (zone: (typeof TIME_ZONES)[number]) =>
    zone.offset ? `${t(zone.label)} (UTC${zone.offset})` : t(zone.label);
</script>

{#snippet back(row: Row, label: string)}
  {#if setup && row.key in layer[row.layer]}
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
  <div class="section-stack">
    <section class="sec">
      <h2>{t("系统环境")}</h2>
      <div class="row">
        <span class="t two">
          <span>{t("区域与语言")}</span>
          {#if system.region}<span class="meta">{t("不改变文字编码")}</span>{/if}
        </span>
        {@render back({ layer: "system", key: "region" }, t("区域与语言"))}
        <select aria-label={t("区域与语言")} value={system.region ?? ""}
          onchange={(e) => shape("region", (e.currentTarget.value || null) as Region | null)}>
          <option value="">{game ? t("跟随编码（{0}）", regionLabel(encodingRegion(game.codepage))) : t("跟随编码")}</option>
          {#each REGIONS as region (region.value)}<option value={region.value}>{t(region.label)}</option>{/each}
        </select>
      </div>
      <div class="row">
        <span class="t">{t("时区")}</span>
        {@render back({ layer: "system", key: "timeZone" }, t("时区"))}
        <select aria-label={t("时区")} value={system.timeZone ?? ""} onchange={(e) => shape("timeZone", e.currentTarget.value || null)}>
          <option value="">{followedZone}</option>
          <option value="host">{t("跟随本机")}</option>
          {#each TIME_ZONES as zone (zone.value)}<option value={zone.value}>{zoneLabel(zone)}</option>{/each}
        </select>
      </div>
      <div class="row">
        <span class="t two">
          <span>{t("Windows 版本")}</span>
          {#if system.windows !== "win10"}<span class="meta">{t("较新的游戏可能无法启动")}</span>{/if}
        </span>
        {@render back({ layer: "system", key: "windows" }, t("Windows 版本"))}
        <select aria-label={t("Windows 版本")} value={system.windows} onchange={(e) => shape("windows", e.currentTarget.value as WindowsVersion)}>
          {#each WINDOWS as version (version.value)}<option value={version.value}>{version.label}</option>{/each}
        </select>
      </div>
      <div class="row">
        <span class="t two">
          <span>{t("游戏中的今天")}</span>
          {#if system.dateOffsetDays !== 0}
            <span class="meta">
              {system.dateOffsetDays > 0 ? t("比实际晚 {0} 天", system.dateOffsetDays) : t("比实际早 {0} 天", -system.dateOffsetDays)}
            </span>
          {/if}
        </span>
        {#if setup}{@render back({ layer: "system", key: "dateOffsetDays" }, t("游戏中的今天"))}
        {:else if system.dateOffsetDays !== 0}
          <button class="quiet" onclick={() => shape("dateOffsetDays", 0)}>{t("恢复")}</button>
        {/if}
        <input type="date" aria-label={t("游戏中的今天")} value={offsetDate(system.dateOffsetDays, zone?.iana)}
          min={offsetDate(DATE_OFFSETS.min, zone?.iana)} max={offsetDate(DATE_OFFSETS.max, zone?.iana)}
          onchange={(e) => setDate(e.currentTarget.value)}
          onblur={(e) => { e.currentTarget.value = offsetDate(system.dateOffsetDays, zone?.iana); }} />
      </div>
      <div class="row">
        <span class="t two">
          <span>{t("环境变量")}</span>
          <span class="meta">{setup && prefs.system.variables?.length ? t("与全局变量合并，同名时以这里为准") : t("仅游戏可见，可用 %NAME% 引用")}</span>
        </span>
        <button class="quiet" onclick={() => shape("variables", [...system.variables, ["", ""]])}>{t("添加…")}</button>
      </div>
      {#each system.variables as [name, value], i (i)}
        {@const problem = variableProblem(system.variables, i)}
        <div class="variable">
          <input type="text" dir="ltr" placeholder={t("名称")} aria-label={t("变量名称")} aria-invalid={problem !== null} value={name}
            autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
            oninput={(e) => setVariable(i, 0, e.currentTarget.value)} />
          <input type="text" dir="ltr" placeholder={t("值")} aria-label={t("变量的值")} {value}
            autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck={false}
            oninput={(e) => setVariable(i, 1, e.currentTarget.value)} />
          <button class="quiet" aria-label={t("移除 {0}", name)}
            onclick={() => shape("variables", system.variables.filter((_, j) => j !== i))}>{t("移除")}</button>
        </div>
        {#if problem}<p class="err" role="status">{t(PROBLEMS[problem])}</p>{/if}
      {/each}
    </section>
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
  </div>
  <div class="section-stack">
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
  .row { display: flex; align-items: center; gap: 12px; min-height: var(--row-height); padding-block: 10px; box-sizing: border-box; font-size: var(--row-size); flex-wrap: wrap; }
  .t { flex: 1 1 auto; min-width: 0; }
  .two { display: flex; flex: 1 1 120px; flex-direction: column; gap: 4px; }
  .meta { font-size: 12px; line-height: 1.5; color: var(--fg3); }
  .bank { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .toolbar { justify-content: space-between; color: var(--fg2); font-size: 14px; }
  .notice { display: flex; gap: 10px; line-height: 1.6; }
  .notice :global(svg) { flex: none; color: #d58610; margin-top: 2px; }
  strong { display: block; color: var(--fg); font-size: 15px; font-weight: 600; }
  .toolbar button { margin-left: auto; }
  select, input { font: inherit; color: var(--fg); background: var(--field); border: 1px solid var(--line); padding: 6px 12px; border-radius: 10px; max-width: 100%; box-sizing: border-box; }
  select { padding-inline: var(--inline-gap); }
  .variable { display: flex; align-items: center; gap: 10px; padding-bottom: 14px; }
  .variable input { flex: 1 1 0; min-width: 0; font-family: var(--font-mono); font-size: 13px; }
  .variable input:first-child { flex-grow: .7; }
  [aria-invalid="true"] { border-color: var(--danger); }
  .err { margin: -4px 0 14px; color: var(--danger); font-size: 13px; line-height: 1.5; }
</style>
