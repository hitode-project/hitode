<script lang="ts">
  import { expand } from "../lib/transitions";
  import { onMount } from "svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import { invokeHost } from "../lib/bridge";
  import { accessTranslationCredentials, defaultContextTurns, emptyTranslationConfig, protocols, switchTranslationProfile, translationConfig,
    translationError, translationTarget, type TranslationConfig } from "../lib/translation";
  import Icon from "./Icon.svelte";
  import TranslationTransfer from "./TranslationTransfer.svelte";
  import TranslationProfileSelect from "./TranslationProfileSelect.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";

  // In a game the form can also start automatic translation, or resume it
  // after an account error (`blocked`) or a new connection paused it.
  let { saved = $bindable(), language = $bindable(""), onconfigured, blocked = false, resuming = false }: {
    saved?: TranslationConfig | undefined;
    language?: string;
    onconfigured?: (config: TranslationConfig, start: boolean) => void;
    blocked?: boolean;
    resuming?: boolean;
  } = $props();
  let profileId = $state("");
  let profileName = $state("");
  let editing = $state(false);
  let deleting = $state(false);
  const creating = $derived(!!saved?.profileId && !profileId);
  let protocol = $state<TranslationConfig["protocol"]>("openai");
  const format = $derived(protocols.find((p) => p.value === protocol)!);
  let baseUrl = $state("");
  let allowLanHttp = $state(false);
  let adapted = $state(false);
  let model = $state("");
  let models = $state.raw<string[]>([]);
  let effort = $state<TranslationConfig["effort"]>("low");
  let maxTokens = $state<number>();
  const target = $derived(language.trim() ? translationTarget(language.trim()).id : "auto");
  let advanced = $state(false);
  let contextTurns = $state(defaultContextTurns);
  let systemPrompt = $state("");
  const turnsLabel = $derived(contextTurns === 0 ? t("不发送前文") : contextTurns === 1 ? t("1 轮") : t("{0} 轮", contextTurns));
  let apiKey = $state("");
  let clearKey = $state(false);
  let transferring = $state(false);
  let imported = $state(false);
  let revealed = $state("");
  let copied = $state(false);
  type Action = "models" | "save" | "test" | "delete" | "switch";
  let busy = $state<Action | "reveal" | "copy">();
  let error = $state("");
  let tested = $state(false);
  const endpoint = $derived(baseUrl.trim().replace(/\/+$/, ""));
  const invalidLimit = $derived(maxTokens != null &&
    (!Number.isInteger(maxTokens) || maxTokens < 1 || maxTokens > 2147483647));
  const ready = $derived(!invalidLimit && !!saved && !busy && !deleting && !!endpoint && !!model.trim());
  const sameEndpoint = $derived(saved?.profileId === profileId && saved.protocol === protocol && saved.baseUrl === endpoint);
  const hasKey = $derived(sameEndpoint && saved?.hasKey);
  const dirty = $derived(!sameEndpoint || profileName.trim() !== saved?.profileName || model.trim() !== saved?.model || target !== saved?.target
    || allowLanHttp !== saved?.allowLanHttp || effort !== saved?.effort || (maxTokens ?? null) !== saved?.maxTokens
    || contextTurns !== saved?.contextTurns || systemPrompt.trim() !== saved?.systemPrompt || !!apiKey || clearKey);

  const reconnects = $derived(!sameEndpoint || model.trim() !== saved?.model || !!apiKey.trim() || clearKey);
  const starts = $derived(!!onconfigured && (!saved?.profileId || (resuming && (blocked || reconnects))));

  function hideKey() {
    revealed = "";
    copied = false;
  }

  $effect(() => {
    if (!revealed && !copied) return;
    const timeout = setTimeout(hideKey, revealed ? 15000 : 2500);
    return () => clearTimeout(timeout);
  });

  async function accessKey(kind: "reveal" | "copy") {
    if (!saved || busy) return;
    if (kind === "reveal" && revealed) return hideKey();
    busy = kind;
    resetNotice();
    try {
      const value = await accessTranslationCredentials(saved, { kind });
      if (kind === "copy") copied = true;
      else if (value && !document.hidden) revealed = value;
    } catch (reason) {
      error = translationError(reason);
    } finally {
      busy = undefined;
    }
  }

  function resetNotice() {
    hideKey();
    imported = false;
    deleting = false;
    error = "";
    tested = adapted = false;
  }

  function edit(config: TranslationConfig, open = false) {
    editing = open;
    advanced = false;
    resetNotice();
    ({ profileId, profileName, protocol, model, contextTurns, effort, systemPrompt } = config);
    allowLanHttp = config.allowLanHttp;
    baseUrl = profileId ? config.baseUrl : "";
    maxTokens = config.maxTokens ?? undefined;
    models = [];
    language = config.target === "auto" ? "" : translationTarget(config.target).label;
    apiKey = "";
    clearKey = false;
  }
  function chooseProtocol(next: TranslationConfig["protocol"]) {
    if (protocol === next) return;
    models = [];
    protocol = next;
    allowLanHttp = false;
    baseUrl = profileId && saved?.protocol === next ? saved.baseUrl : "";
    model = profileId && saved?.protocol === next ? saved.model : "";
    apiKey = "";
    clearKey = false;
    resetNotice();
  }
  onMount(() => {
    void translationConfig().then((config) => {
      saved = config;
      edit(config, !!onconfigured && !!config.profileId);
    }, (reason) => error = translationError(reason));
  });

  async function run(action: Action, id = profileId, start = false) {
    busy = action;
    resetNotice();
    try {
      const config = {
        profileId, profileName: profileName.trim(),
        protocol, allowLanHttp, baseUrl: endpoint, model: model.trim(), target,
        contextTurns, effort, maxTokens: invalidLimit ? null : maxTokens ?? null, systemPrompt: systemPrompt.trim(),
        apiKey: apiKey.trim() || (clearKey ? "" : null),
      };
      if (action === "models") {
        models = await invokeHost<string[]>("list_translation_models", { config });
        return;
      }
      if (action === "test") {
        adapted = await invokeHost<boolean>("test_translation_config", { config });
        if (adapted) effort = null;
        tested = true;
        return;
      }
      if (action === "switch") saved = await switchTranslationProfile(id);
      else if (action === "delete") saved = await invokeHost<TranslationConfig>("delete_translation_profile", { id });
      else saved = await invokeHost<TranslationConfig>("save_translation_config", { config });
      edit(saved);
      if (action === "save") onconfigured?.(saved, start);
    } catch (reason) {
      error = translationError(reason);
    } finally {
      busy = undefined;
    }
  }
</script>

<svelte:window onblur={hideKey} onpagehide={hideKey} />
<svelte:document onvisibilitychange={() => { if (document.hidden) hideKey(); }} />

<section class="sec" aria-labelledby="subtitle-service">
  {#if transferring && saved}
    <TranslationTransfer config={saved} onclose={() => transferring = false} onimport={(config) => {
      saved = config;
      edit(config);
      imported = true;
      transferring = false;
    }} />
  {:else}
    <div class="provider-heading">
      <h2 id="subtitle-service">
        {t("翻译提供方")}
        {#if !saved?.profileId || editing}<span>{format.api}</span>{/if}
      </h2>
      {#if saved && !editing && !dirty}
        <button class="icon-btn" aria-label={t("迁移提供方")} title={t("迁移提供方")}
          disabled={!!busy} onclick={() => transferring = true}>
          <Icon name="more" size={18} />
        </button>
      {/if}
    </div>
    {#if imported}<p role="status">{t("已导入")}</p>{/if}
    {#if saved?.plaintextCredentials}
      <p class="error">{t("本机凭据当前以明文保存在应用私有目录中。")}</p>
    {/if}
    {#if saved?.profileId && !editing}
      <div class="profiles">
        <TranslationProfileSelect config={saved} disabled={!!busy} onpick={(id) => run("switch", id)} />
        <button class="quiet" disabled={!!busy} aria-label={t("新建提供方")} onclick={() => edit(emptyTranslationConfig(), true)}>
          <Icon name="plus" />{t("新建")}
        </button>
      </div>
      <div class="profiles">
        <span>{saved.model} · {translationTarget(saved.target).label}</span>
        <button class="quiet" disabled={!!busy} onclick={() => saved && edit(saved, true)}>{t("管理")}</button>
      </div>
      <small>{t("在游戏暂停菜单中开启字幕和自动翻译。")}</small>
      {#if error}<p class="error" role="alert">{error}</p>{/if}
    {:else}
      {@render editor()}
    {/if}
  {/if}
</section>

{#snippet editor()}
  {#if !saved?.profileId}
    <p>{t("可保存多个提供方，在这里或游戏中切换。")}</p>
  {/if}
  <fieldset class="service" disabled={!saved || !!busy} oninput={resetNotice}>
    {#if saved?.profileId}
      <div class="profiles">
        {#if deleting}
          <span>{t("删除「{0}」及其密钥？", saved.profileName || saved.model)}</span>
          <button class="quiet" onclick={resetNotice}>{t("取消")}</button>
          <button class="quiet delete" onclick={() => run("delete")}>{t("删除")}</button>
        {:else}
          <span>{creating ? t("新建提供方") : saved.profileName || saved.model}</span>
          {#if !creating}
            <button class="quiet delete" onclick={() => deleting = true}>{t("删除")}</button>
          {/if}
          <button class="quiet" onclick={() => saved && edit(saved)}>{t("取消")}</button>
        {/if}
      </div>
    {/if}
    <label class="profile-name">
      {t("提供方名称（可选）")}
      <span class="field input-wrap">
        <input bind:value={profileName} autocomplete="off" spellcheck="false" />
      </span>
    </label>
    <div class="protocol">
      {t("接口格式")}
      <SettingsSeg label={t("接口格式")} value={protocol} onpick={chooseProtocol}
        variant={device.touch ? "phone" : "page"} options={protocols} />
    </div>
    <label>
      {t("服务地址")}
      <span class="field input-wrap">
        <input type="url" bind:value={baseUrl} placeholder={format.baseUrl} oninput={() => { models = []; allowLanHttp = false; }}
          autocapitalize="none" autocomplete="off" spellcheck="false" />
      </span>
    </label>
    {#if /^http:\/\//i.test(endpoint) && !/^http:\/\/(?:localhost|127\.0\.0\.1|\[::1\])(?:[:/]|$)/i.test(endpoint)}
      <label class="lan">
        <input type="checkbox" bind:checked={allowLanHttp} />
        <span>{t("允许局域网 HTTP")}<small>{t("仅限可信网络的私有 IP。密钥和翻译内容将以明文传输。")}</small></span>
      </label>
    {/if}
    <div>
      <label for="translation-model">{t("模型名称")}</label>
      <div class="field input-wrap">
        <input id="translation-model" bind:value={model} placeholder={format.model} autocapitalize="none" autocomplete="off" spellcheck="false" />
        <button class="quiet" disabled={!endpoint} onclick={() => run("models")}>
          {busy === "models" ? t("获取中…") : t("获取模型")}
        </button>
      </div>
      {#if models.length}
        <select aria-label={t("可用模型")} value={models.includes(model) ? model : ""}
          onchange={event => { model = event.currentTarget.value; resetNotice(); }}>
          <option value="" disabled>{t("选择模型（{0}）", models.length)}</option>
          {#each models as id}<option value={id}>{id}</option>{/each}
        </select>
      {/if}
    </div>
    <div>
      <label for="translation-key">{t("API 密钥（可选）")}</label>
      <div class="field input-wrap key">
        {#if revealed}
          <input id="translation-key" readonly value={revealed} autocomplete="off" spellcheck="false" />
        {:else}
          <input id="translation-key" type="password" bind:value={apiKey} oninput={() => models = []} autocomplete="off" spellcheck="false"
            placeholder={hasKey ? clearKey ? t("保存后清除") : t("已保存（留空保持不变）") : ""} />
        {/if}
        {#if hasKey && !apiKey}
          {#if !clearKey}
            {@const toggleKey = revealed ? t("隐藏密钥") : t("查看密钥")}
            <button class="quiet" aria-label={toggleKey} title={toggleKey} onclick={() => accessKey("reveal")}>
              <Icon name={revealed ? "eye-off" : "eye"} size={17} />
            </button>
            <button class="quiet" aria-label={t("复制密钥")} title={t("复制密钥")} onclick={() => accessKey("copy")}>
              <Icon name={copied ? "check" : "copy"} size={17} />
            </button>
          {/if}
          <button class="quiet" onclick={() => { resetNotice(); models = []; clearKey = !clearKey; }}>{clearKey ? t("撤销") : t("清除")}</button>
        {/if}
      </div>
      {#if revealed || copied}<small role="status">{revealed ? t("15 秒后自动隐藏") : t("已复制")}</small>{/if}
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
        <div class="options" transition:expand>
          <div class="limits">
            <label>
              {t("思考强度")}
              <select bind:value={effort}>
                <option value="low">{t("低")}</option>
                <option value="medium">{t("中")}</option>
                <option value="high">{t("高")}</option>
                <option value={null}>{t("跟随服务")}</option>
              </select>
            </label>
            <label>
              {t("最大输出 Token 数")}
              <span class="field input-wrap">
                <input type="number" inputmode="numeric" min="1" step="1" bind:value={maxTokens}
                  aria-invalid={invalidLimit} placeholder={protocol === "claude" ? "4096" : t("跟随服务")} />
              </span>
            </label>
          </div>
          {#if invalidLimit}<small class="error">{t("最大输出 Token 数必须为正整数。")}</small>{/if}
          <small>{t("模型不支持思考强度时，请选择「跟随服务」。")}</small>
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
            <small>{t("{target} 代表目标语言，{terms} 代表术语表，{names} 代表人名表。未指定的词表会自动附加。")}</small>
            <button class="quiet" onclick={() => { resetNotice(); effort = "low"; maxTokens = undefined; contextTurns = defaultContextTurns; systemPrompt = ""; }}>
              {t("恢复默认")}
            </button>
          </div>
        </div>
      {/if}
    </div>
  </fieldset>
  <div class="save">
    <div>
      {t("已保存的密钥仅用于原接口格式和地址。")}
      {t("测试时仅翻译一句示例，可能产生费用。")}
      {#if starts}<div>{t("开始后，新对白会自动发送给此提供方，可能产生费用。")}</div>{/if}
      {#if adapted}<div role="status">{t("服务不支持思考强度，已改为跟随服务。")}</div>{/if}
      {#if error}<div class="error" role="alert">{error}</div>{/if}
    </div>
    <div class="actions">
      <button class="secondary" disabled={!ready} onclick={() => run("test")}>
        {busy === "test" ? t("正在测试…") : tested ? t("已连接") : t("测试连接")}
      </button>
      {#if blocked && !dirty}
        <button class="primary" disabled={!ready} onclick={() => saved && onconfigured?.(saved, starts)}>
          {starts ? t("继续自动翻译") : t("继续")}
        </button>
      {:else}
        {#if starts}
          <button class="secondary" disabled={!dirty || !ready} onclick={() => run("save")}>{t("仅保存")}</button>
        {/if}
        <button class="primary" class:wide={starts} disabled={!dirty || !ready} onclick={() => run("save", profileId, starts)}>
          {starts ? t("保存并开始自动翻译") : profileId ? t("保存配置") : t("保存并使用")}
        </button>
      {/if}
    </div>
  </div>
{/snippet}

<style>
  .sec { min-width: 0; container-type: inline-size; }
  p { margin: 6px 0 14px; font-size: 13px; line-height: 1.5; color: var(--fg2); }
  h2 { display: flex; align-items: center; gap: 10px; margin: 0; font-size: 12px; font-weight: 500; color: var(--fg3); }
  h2 span { margin-left: auto; color: var(--fg3); font-size: 12px; font-weight: 400; overflow-wrap: anywhere; }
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
  .profiles > span { flex: 1; overflow-wrap: anywhere; color: var(--fg2); font-size: 13px; }
  .provider-heading { display: flex; align-items: center; }
  .provider-heading h2 { flex: 1; }
  .provider-heading .icon-btn { width: 44px; height: 44px; margin: -13px -12px -13px 0; }
  .provider-heading + .profiles { margin-top: 12px; }
  .profiles .quiet { display: inline-flex; align-items: center; gap: 4px; min-width: 44px; justify-content: center; }
  .profiles .quiet.delete { color: var(--danger); }
  .lan { grid-column: 1 / -1; display: flex; align-items: center; gap: 8px; min-height: 44px; }
  .lan input { width: 18px; height: 18px; flex: none; accent-color: var(--accent); }
  .profile-name { grid-column: 1 / -1; }
  .protocol {
    grid-column: 1 / -1;
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
  }
  .field { margin-top: 6px; }
  .field.key { gap: 0; padding-right: 4px; min-height: 44px; }
  .field.key .quiet { display: grid; place-items: center; min-width: 44px; min-height: 44px; padding: 0 5px; }
  .key + small { margin-top: 4px; }
  input[type="url"]::placeholder { font-size: clamp(11px, 3.8cqi, 14px); }
  .profiles .quiet, .service .quiet { color: var(--accent); flex: none; min-height: 36px; box-sizing: border-box; }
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
  .limits { display: grid; grid-template-columns: 1fr 1fr; gap: 12px; margin: 14px 0 6px; }
  .limits label { min-width: 0; }
  select { width: 100%; min-width: 0; box-sizing: border-box; margin-top: 6px; height: 40px;
    border: 0; border-radius: 8px; background: var(--field); color: var(--fg);
    padding-inline: 8px; font-size: 14px; text-overflow: ellipsis; cursor: pointer; }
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
  }
  .actions { display: flex; flex: none; gap: 8px; }
  :global(:root) .save .actions .secondary:disabled { background: var(--field); color: var(--fg3); cursor: default; }
  @container (max-width: 540px) {
    .save { flex-direction: column; align-items: stretch; gap: 12px; }
    .actions { flex-wrap: wrap; }
    .actions > button { flex: 1; padding-inline: 8px; }
    .actions > .wide { flex-basis: 100%; }
  }
  @container (max-width: 370px) {
    .protocol :global(.seg) { display: flex; width: 100%; box-sizing: border-box; }
    .protocol :global(.seg button) { flex: 1; padding-inline: 4px; }
    .limits { gap: 8px; align-items: end; }
  }
  :global([data-panels="cards"]) :is(select, textarea) { border-radius: 14px; }
  :global([data-device="phone"]) :is(.profiles, .actions) button { min-height: 44px; }
  .error { color: var(--danger); }
</style>
