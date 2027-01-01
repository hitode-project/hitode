<script lang="ts">
  import SelectFace from "../components/SelectFace.svelte";
  import { device } from "../lib/device.svelte";
  import { dictionaries } from "../lib/dictionaries.svelte";
  import WindowsLookup from "../components/WindowsLookup.svelte";
  import { glossaryTargets, translationTarget, type TranslationConfig } from "../lib/translation";
  import { t } from "../lib/i18n.svelte";
  import Dictionaries from "../components/Dictionaries.svelte";
  import Icon from "../components/Icon.svelte";
  import Subpage from "../components/Subpage.svelte";
  import SubtitleSyncSetting from "../components/SubtitleSyncSetting.svelte";
  import SubtitleAppearance from "../components/SubtitleAppearance.svelte";
  import SubtitleGlossary from "../components/SubtitleGlossary.svelte";
  import TranslationService from "../components/TranslationService.svelte";

  let saved = $state<TranslationConfig>();
  let language = $state("");
  const windows = $derived(device.windowsNative);
  let target = $state(translationTarget("auto").id);
  let glossary = $state<SubtitleGlossary>();
  let showGlossary = $state(false);
</script>

<Subpage title={device.windowsNative ? t("词典与词表") : t("字幕与翻译")} backLabel={t("返回设置")} grouped>
  {#if !windows}
    <div class="section-stack">
      <TranslationService bind:saved bind:language />
    </div>
  {/if}
  <div class="section-stack">
    {#if device.saveSync}
      <section class="sec"><SubtitleSyncSetting /></section>
    {/if}
    {#if !windows}
      <section class="sec" aria-labelledby="subtitle-style">
        <h2 id="subtitle-style">{t("字幕外观")}</h2>
        <SubtitleAppearance target={translationTarget(language.trim() || "auto")} profile={saved} />
      </section>
    {/if}
    <section class="sec" aria-labelledby="dictionaries">
      <h2 id="dictionaries">{t("词典")}</h2>
      <Dictionaries />
      {#if windows && dictionaries.items.length}<WindowsLookup />{/if}
    </section>
    {#if windows || saved}
      {@const lang = translationTarget(saved?.target ?? target)}
      <section class="sec">
        <h2>
          <button class="toggle" aria-expanded={showGlossary} onclick={() => showGlossary = !showGlossary}>
            {t("全局词表")}<span>{lang.label}</span>
            <Icon name={showGlossary ? "chevron-down" : "chevron-right"} size={16} />
          </button>
        </h2>
        <div class="glossary" hidden={!showGlossary}>
          {#if windows}
            <label>{t("目标语言")}
              <SelectFace>
                <select value={target} onchange={event => {
                  if (!glossary || glossary.save()) target = event.currentTarget.value;
                  else event.currentTarget.value = target;
                }}>
                  {#each glossaryTargets(target) as id}<option value={id}>{translationTarget(id).label}</option>{/each}
                </select>
              </SelectFace>
            </label>
          {/if}
          {#key lang.id}<SubtitleGlossary bind:this={glossary} target={lang} />{/key}
        </div>
      </section>
    {/if}
  </div>
</Subpage>

<style>
  .sec { min-width: 0; }
  label { display: flex; align-items: center; gap: var(--inline-gap); font-size: var(--text-body); }
  h2 { margin: 0; font-size: 12px; font-weight: 500; color: var(--fg3); }
  #subtitle-style, #dictionaries { margin-bottom: 12px; }
  .toggle {
    all: unset;
    display: flex;
    align-items: center;
    justify-content: space-between;
    width: 100%;
    min-height: 44px;
    cursor: pointer;
    border-radius: 8px;
  }
  .toggle:hover { color: var(--accent); }
  .toggle:focus-visible { outline: 2px solid var(--accent); }
</style>
