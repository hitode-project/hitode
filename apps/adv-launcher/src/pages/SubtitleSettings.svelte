<script lang="ts">
  import { translationTarget, type TranslationConfig } from "../lib/translation";
  import { t } from "../lib/i18n.svelte";
  import Dictionaries from "../components/Dictionaries.svelte";
  import Icon from "../components/Icon.svelte";
  import Subpage from "../components/Subpage.svelte";
  import SubtitleAppearance from "../components/SubtitleAppearance.svelte";
  import SubtitleGlossary from "../components/SubtitleGlossary.svelte";
  import TranslationService from "../components/TranslationService.svelte";

  let saved = $state<TranslationConfig>();
  let language = $state("");
  let showGlossary = $state(false);
</script>

<Subpage title={t("字幕与翻译")} backLabel={t("返回设置")} grouped>
  <div class="section-stack">
    <TranslationService bind:saved bind:language />
  </div>
  <div class="section-stack">
    <section class="sec" aria-labelledby="subtitle-style">
      <h2 id="subtitle-style">{t("字幕外观")}</h2>
      <SubtitleAppearance target={translationTarget(language.trim() || "auto")} profile={saved} />
    </section>
    <section class="sec" aria-labelledby="dictionaries">
      <h2 id="dictionaries">{t("词典")}</h2>
      <Dictionaries />
    </section>
    {#if saved}
      {@const lang = translationTarget(saved.target)}
      <section class="sec">
        <h2>
          <button class="toggle" aria-expanded={showGlossary} onclick={() => showGlossary = !showGlossary}>
            {t("全局词表")}<span>{lang.label}</span>
            <Icon name={showGlossary ? "chevron-down" : "chevron-right"} size={16} />
          </button>
        </h2>
        <div hidden={!showGlossary}>
          {#key lang.id}<SubtitleGlossary target={lang} />{/key}
        </div>
      </section>
    {/if}
  </div>
</Subpage>

<style>
  .sec { min-width: 0; }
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
