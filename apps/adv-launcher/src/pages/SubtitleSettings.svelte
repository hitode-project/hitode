<script lang="ts">
  import { onMount } from "svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import { invokeHost } from "../lib/bridge";
  import { defaultContextTurns, emptyTranslationConfig, protocols, switchTranslationProfile, translationConfig,
    translationError, translationTarget, type TranslationConfig } from "../lib/translation";
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import SubtitleAppearance from "../components/SubtitleAppearance.svelte";
  import SubtitleGlossary from "../components/SubtitleGlossary.svelte";
  import TranslationProfileSelect from "../components/TranslationProfileSelect.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  let saved = $state<TranslationConfig>();
  let profileId = $state("");
  let profileName = $state("");
  let deleting = $state(false);
  const creating = $derived(!!saved?.profileId && !profileId);
  let protocol = $state<TranslationConfig["protocol"]>("openai");
  const format = $derived(protocols.find((p) => p.value === protocol)!);
  let baseUrl = $state("");
  let model = $state("");
  let language = $state("");
  const target = $derived(language.trim() ? translationTarget(language.trim()).id : "auto");
  let advanced = $state(false);
  let showGlossary = $state(false);
  let contextTurns = $state(defaultContextTurns);
  let systemPrompt = $state("");
  const turnsLabel = $derived(contextTurns === 0 ? t("不发送前文") : contextTurns === 1 ? t("1 轮") : t("{0} 轮", contextTurns));
  let apiKey = $state("");
  let clearKey = $state(false);
  type Action = "save" | "test" | "delete" | "switch";
  let busy = $state<Action>();
  let error = $state("");
  let success = $state<"save" | "test">();
  const endpoint = $derived(baseUrl.trim().replace(/\/+$/, ""));
  const ready = $derived(!!saved && !busy && !deleting && !!endpoint && !!model.trim());
  const sameEndpoint = $derived(saved?.profileId === profileId && saved.protocol === protocol && saved.baseUrl === endpoint);
  const hasKey = $derived(sameEndpoint && saved?.hasKey);
  const dirty = $derived(!sameEndpoint || profileName.trim() !== saved?.profileName || model.trim() !== saved?.model || target !== saved?.target
    || contextTurns !== saved?.contextTurns || systemPrompt.trim() !== saved?.systemPrompt || !!apiKey || clearKey);

  function resetNotice() {
    deleting = false;
    error = "";
    success = undefined;
  }

  function edit(config: TranslationConfig) {
    resetNotice();
    ({ profileId, profileName, protocol, baseUrl, model, contextTurns, systemPrompt } = config);
    language = config.target === "auto" ? "" : translationTarget(config.target).label;
    apiKey = "";
    clearKey = false;
  }
  function chooseProtocol(next: TranslationConfig["protocol"]) {
    if (protocol === next) return;
    protocol = next;
    baseUrl = !creating && saved?.protocol === next ? saved.baseUrl : format.base;
    model = !creating && saved?.protocol === next ? saved.model : "";
    apiKey = "";
    clearKey = false;
    resetNotice();
  }
  onMount(() => {
    void translationConfig().then((config) => {
      saved = config;
      edit(config);
    }, (reason) => error = translationError(reason));
  });

  async function run(action: Action, id = profileId) {
    busy = action;
    resetNotice();
    try {
      const config = {
        profileId, profileName: profileName.trim(),
        protocol, baseUrl: endpoint, model: model.trim(), target,
        contextTurns, systemPrompt: systemPrompt.trim(),
        apiKey: apiKey.trim() || (clearKey ? "" : null),
      };
      if (action === "test") {
        await invokeHost("test_translation_config", { config });
        success = action;
        return;
      }
      if (action === "switch") saved = await switchTranslationProfile(id);
      else if (action === "delete") saved = await invokeHost<TranslationConfig>("delete_translation_profile", { id });
      else saved = await invokeHost<TranslationConfig>("save_translation_config", { config });
      edit(saved);
      if (action === "save") success = action;
    } catch (reason) {
      error = translationError(reason);
    } finally {
      busy = undefined;
    }
  }
</script>

{#if device.phone}
  <PhoneSettingsHeader label={t("返回设置")} />
{/if}
<main class="scroll">
  <div class="page" class:phone={device.phone}>
    {#if !device.phone}
      <button class="quiet back" aria-label={t("返回设置")} onclick={() => nav.back()}>
        <Icon name="chevron-left" size={15} />{t("返回")}
      </button>
    {/if}
    <h1>{t("字幕与翻译")}</h1>
    <p>{t("在游戏暂停菜单中开启字幕和自动翻译。")}</p>
    <h2>{t("翻译服务")} · {format.api}</h2>
    <fieldset class="service" disabled={!saved || !!busy} oninput={resetNotice}>
      {#if saved?.profileId}
        <div class="profiles">
          {#if deleting}
            <span>{t("删除「{0}」及其密钥？", saved.profileName || saved.model)}</span>
            <button class="quiet" onclick={resetNotice}>{t("取消")}</button>
            <button class="quiet delete" onclick={() => run("delete")}>{t("删除")}</button>
          {:else}
            {#if creating}
              <span>{t("新建翻译配置")}</span>
            {:else}
              <TranslationProfileSelect config={saved} disabled={dirty || !!busy} onpick={(id) => run("switch", id)} />
            {/if}
            {#if dirty}
              <button class="quiet" onclick={() => saved && edit(saved)}>{t("取消")}</button>
            {:else}
              <button class="quiet" aria-label={t("新建翻译配置")} onclick={() => edit(emptyTranslationConfig())}>
                <Icon name="plus" />{t("新建")}
              </button>
              <button class="icon-btn" aria-label={t("删除翻译配置")} title={t("删除翻译配置")} onclick={() => deleting = true}>
                <Icon name="trash" />
              </button>
            {/if}
          {/if}
        </div>
      {/if}
      <div class="protocol">
        {t("接口格式")}
        <SettingsSeg label={t("接口格式")} value={protocol} onpick={chooseProtocol}
          variant={device.touch ? "phone" : "page"} options={protocols} />
      </div>
      <label>
        {t("服务地址")}
        <span class="field input-wrap">
          <input type="url" bind:value={baseUrl} oninput={() => apiKey = ""}
            placeholder={format.base} autocapitalize="none" autocomplete="off" spellcheck="false" />
        </span>
      </label>
      <label>
        {t("模型名称")}
        <span class="field input-wrap">
          <input bind:value={model} placeholder={format.example} autocapitalize="none" autocomplete="off" spellcheck="false" />
        </span>
      </label>
      <div>
        <label for="translation-key">{t("API 密钥（可选）")}</label>
        <div class="field input-wrap">
          <input id="translation-key" type="password" bind:value={apiKey} autocomplete="off" spellcheck="false"
            placeholder={hasKey ? clearKey ? t("保存后清除") : t("已保存（留空保持不变）") : ""} />
          {#if hasKey && !apiKey}
            <button class="quiet" onclick={() => { resetNotice(); clearKey = !clearKey; }}>{clearKey ? t("撤销") : t("清除")}</button>
          {/if}
        </div>
      </div>
      <div>
        <label for="translation-target">{t("目标语言")}</label>
        <div class="field input-wrap">
          <input id="translation-target" bind:value={language} autocomplete="off" spellcheck="false"
            placeholder={t("跟随应用语言 · {0}", translationTarget("auto").label)} />
          {#if language}
            <button class="quiet" onclick={() => { resetNotice(); language = ""; }}>{t("跟随应用")}</button>
          {/if}
        </div>
      </div>
      <div class="advanced">
        <button class="toggle" aria-expanded={advanced} onclick={() => advanced = !advanced}>
          {t("高级选项")}
          <Icon name={advanced ? "chevron-down" : "chevron-right"} size={16} />
        </button>
        {#if advanced}
          <div class="options">
            <label class="profile-name">
              {t("配置名称（可选）")}
              <span class="field input-wrap">
                <input bind:value={profileName} placeholder={model || format.example} autocomplete="off" spellcheck="false" />
              </span>
            </label>
            <label class="context">
              {t("上下文上限")}
              <input type="range" min="0" max="16" step="1" bind:value={contextTurns}
                aria-label={t("上下文上限")} aria-valuetext={turnsLabel} />
              <span>{turnsLabel}</span>
            </label>
            <small>{t("每轮包含一组原文和译文，前文总计最多 4 KiB。")}</small>
            <label class="prompt" for="translation-prompt">{t("系统提示词")}</label>
            <textarea id="translation-prompt" rows="3" bind:value={systemPrompt} autocapitalize="none" spellcheck="false"
              placeholder={t("留空使用默认提示词")}></textarea>
            <div class="footer">
              <small>{t("{target} 会替换为目标语言。原文和词表会自动附加。")}</small>
              <button class="quiet" onclick={() => { resetNotice(); contextTurns = defaultContextTurns; systemPrompt = ""; }}>
                {t("恢复默认")}
              </button>
            </div>
          </div>
        {/if}
      </div>
    </fieldset>
    <div class="save">
      <div>
        {t("密钥保存在本机，更换接口格式或地址后需重填。")}
        {t("测试时仅翻译一句示例，可能产生费用。")}
        {#if error}<div class="error" role="alert">{error}</div>{/if}
      </div>
      <div class="actions">
        <button class="secondary" disabled={!ready} onclick={() => run("test")}>
          {busy === "test" ? t("正在测试…") : success === "test" ? t("已连接") : t("测试连接")}
        </button>
        <button class="primary" disabled={!dirty || !ready} onclick={() => run("save")}>
          {success === "save" && !dirty ? t("已保存") : t("保存配置")}
        </button>
      </div>
    </div>
    {#if saved}
      {@const lang = translationTarget(saved.target)}
      <div class="glossary">
        <button class="toggle" aria-expanded={showGlossary} onclick={() => showGlossary = !showGlossary}>
          {t("全局词表")} · {lang.label}
          <Icon name={showGlossary ? "chevron-down" : "chevron-right"} size={16} />
        </button>
        <div hidden={!showGlossary}>
          {#key lang.id}<SubtitleGlossary target={lang} />{/key}
        </div>
      </div>
    {/if}
    <h2>{t("字幕外观")}</h2>
    <SubtitleAppearance target={saved && translationTarget(saved.target)} profile={saved} />
  </div>
</main>

<style>
  main { flex: 1; min-height: 0; overflow: auto; }
  .page {
    max-width: 760px;
    box-sizing: border-box;
    margin: 0 auto;
    padding: 36px 32px 56px;
  }
  .glossary { margin-bottom: 20px; border-bottom: 1px solid var(--line); font-size: 13px; }
  .phone {
    padding: 8px calc(var(--safe-right) + 20px) calc(var(--safe-bottom) + 56px) calc(var(--safe-left) + 20px);
  }
  .back { display: inline-flex; align-items: center; gap: 4px; margin: 0 0 10px -8px; }
  h1 { margin: 0; font-size: 26px; line-height: 1.25; font-weight: 600; }
  p { margin: 8px 0 24px; font-size: 14px; line-height: 1.5; color: var(--fg2); }
  h2 { margin: 0 0 4px; font-size: 12px; font-weight: 500; color: var(--fg3); letter-spacing: 0.06em; }
  .service {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(270px, 100%), 1fr));
    gap: 14px 20px;
    min-width: 0;
    margin: 12px 0;
    border: 0;
    padding: 0;
    font-size: 13px;
  }
  .service > * { min-width: 0; }
  .profiles {
    grid-column: 1 / -1;
    display: flex;
    align-items: center;
    gap: 6px;
    min-height: 40px;
  }
  .profiles > span { flex: 1; overflow-wrap: anywhere; }
  .profiles .quiet { display: inline-flex; align-items: center; gap: 4px; }
  .profiles .icon-btn { flex: none; width: 40px; height: 40px; }
  .profiles .quiet.delete { color: var(--danger); }
  .profile-name { display: block; margin: 4px 0 10px; }
  .protocol {
    grid-column: 1 / -1;
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
  }
  .field { margin-top: 6px; }
  .service .quiet { color: var(--accent); flex: none; min-height: 36px; box-sizing: border-box; }
  .advanced { grid-column: 1 / -1; border-top: 1px solid var(--line); }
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
  .options { padding: 0 0 6px; }
  .context, .footer { display: flex; align-items: center; gap: 12px; justify-content: space-between; }
  .context input { flex: 1; min-width: 0; margin: 0; height: 36px; accent-color: var(--accent); cursor: pointer; }
  .context span { min-width: 5em; text-align: right; color: var(--accent); font-variant-numeric: tabular-nums; }
  small { display: block; color: var(--fg3); font-size: 12px; line-height: 1.5; }
  .prompt { display: block; margin: 14px 0 6px; }
  textarea {
    display: block;
    box-sizing: border-box;
    width: 100%;
    resize: vertical;
    padding: 10px 12px;
    margin: 0 0 6px;
    font-size: 14px;
    line-height: 1.5;
    background: var(--field);
    border-radius: 10px;
    border: 0;
  }
  textarea::placeholder { color: var(--fg3); }
  textarea:focus, .toggle:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  .save {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-size: 12px;
    line-height: 1.5;
    color: var(--fg3);
    padding-bottom: 20px;
    border-bottom: 1px solid var(--line);
  }
  .actions { display: flex; flex: none; gap: 8px; }
  .secondary:disabled { color: var(--fg3); cursor: default; }
  @media (max-width: 800px) {
    .save { flex-direction: column; align-items: stretch; gap: 12px; }
    .actions > button { flex: 1; padding-inline: 8px; }
  }
  .error { color: var(--danger); }
</style>
