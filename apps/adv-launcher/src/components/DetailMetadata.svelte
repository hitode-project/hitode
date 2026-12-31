<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { loadGameSetup, saveGameSetup } from "../lib/fake-settings";
  import { codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import type { Codepage } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { activeCustomProfile, customLocaleProfiles } from "../lib/locale-profiles";
  import { SOURCES, workKey } from "../lib/metadata";
  import type { Game } from "../lib/types";
  import { bumpNativeLaunch, nativeLaunchVersion, WindowsToolsState } from "../lib/windows-tools.svelte";
  import DetailSaveRow from "./DetailSaveRow.svelte";
  import Icon from "./Icon.svelte";
  import VndbLink from "./VndbLink.svelte";

  let { game, phone = false }: { game: Game; phone?: boolean } = $props();
  const toolState = new WindowsToolsState(() => game.setup ? undefined : game.id);
  const source = $derived(SOURCES[workKey(game)?.source ?? "vndb"].name);
  const customProfiles = $derived(device.windowsNative ? customLocaleProfiles(toolState.profiles) : []);
  const activeCustom = $derived.by(() => {
    if (!device.windowsNative || game.setup) return undefined;
    nativeLaunchVersion();
    const guid = loadGameSetup(game.id, game.codepage).nativeLaunch?.[game.exe]?.localeProfile;
    return activeCustomProfile(toolState.profiles, guid, toolState.settings?.overrides.localeEmulator);
  });
  const displayLabel = $derived(activeCustom ? activeCustom.name : codepageLabel(game.codepage));
  const selectValue = $derived(activeCustom ? `profile:${activeCustom.guid}` : String(game.codepage));

  function saveLocaleGuid(guid: string) {
    const setup = loadGameSetup(game.id, game.codepage);
    if (guid) ((setup.nativeLaunch ??= {})[game.exe] ??= {}).localeProfile = guid;
    else delete setup.nativeLaunch?.[game.exe]?.localeProfile;
    saveGameSetup(game.id, setup);
    bumpNativeLaunch();
  }

  async function onPick(raw: string) {
    if (raw.startsWith("profile:")) {
      const guid = raw.slice("profile:".length);
      const profile = customProfiles.find(p => p.guid === guid);
      saveLocaleGuid(guid);
      await toolState.run({ kind: "setLaunch", tool: "localeEmulator", enabled: true });
      if (profile?.codepage && game.codepage !== profile.codepage) {
        await library.setRun(game.id, { codepage: profile.codepage });
      }
      return;
    }
    const codepage = Number(raw) as Codepage;
    if (device.windowsNative && !game.setup) {
      saveLocaleGuid("");
      if (toolState.settings?.overrides.localeEmulator === true) {
        await toolState.run({ kind: "setLaunch", tool: "localeEmulator", enabled: null });
      }
    }
    await library.setRun(game.id, { codepage });
  }
</script>

<dl class="meta" class:phone>
  <dt>{t("上次游玩")}</dt><dd>{lastPlayedLabel(game.lastPlayed, library.now)}</dd>
  <dt>{t("累计时长")}</dt><dd>{playTimeLabel(game.playMinutes)}</dd>
  {#if device.saveSets}<DetailSaveRow gameId={game.id} />{/if}
  <dt>{source}</dt><dd><VndbLink {game} /></dd>
  <dt>{t("编码")}</dt>
  <dd>
    {#if toolState.canSetEncoding}
      <label class="cp" title={t("游戏文字的编码；乱码时换一种试试")}>
        <span class="cp-label">{displayLabel}</span>
        <Icon name="chevron-down" size={12} stroke={1.6} />
        <select
          aria-label={t("编码")}
          disabled={toolState.busy}
          value={selectValue}
          onchange={(e) => void onPick(e.currentTarget.value)}
        >
          <option value="932">{t("日文")}</option>
          <option value="936">{t("简体中文")}</option>
          <option value="950">{t("繁体中文")}</option>
          {#if customProfiles.length > 0}
            <optgroup label="Locale Emulator">
              {#each customProfiles as profile (profile.guid)}
                <option value={`profile:${profile.guid}`}>{profile.name}</option>
              {/each}
            </optgroup>
          {/if}
        </select>
      </label>
    {:else if toolState.settings}
      <button class="quiet" disabled={toolState.busy} onclick={() => toolState.chooseLocale()}>
        {t("配置 Locale Emulator…")}
      </button>
    {/if}
  </dd>
</dl>

<style>
  .meta {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    column-gap: 12px;
    row-gap: 12px;
    margin: 0;
    font-size: var(--text-body);
  }
  .meta dt {
    color: var(--fg3);
  }
  .meta dd {
    margin: 0;
    color: var(--fg);
    text-align: right;
    font-variant-numeric: tabular-nums;
    min-width: 0;
  }
  .cp {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    max-width: 100%;
    margin: -3px -6px -3px 0;
    padding: 3px 6px 3px 8px;
    border-radius: var(--radius-control);
    color: var(--fg);
    cursor: pointer;
  }
  .cp-label {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .cp :global(svg) {
    flex: none;
    color: var(--fg3);
  }
  .cp:hover {
    background: var(--hover);
  }
  .cp:has(select:focus-visible) {
    outline: 2px solid var(--accent);
  }
  .cp select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  :global([data-layout="floating"]) .meta:not(.phone) { row-gap: 8px; }
  .meta.phone { column-gap: 20px; margin-top: 26px; font-size: var(--text-lead); }
  @media (max-height: 540px) and (min-width: 540px) {
    .meta.phone { margin-top: 16px; row-gap: 9px; font-size: var(--text-body); }
  }
</style>
