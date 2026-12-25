<script lang="ts">
  import { slide } from "svelte/transition";
  import AppMark from "../components/AppMark.svelte";
  import Subpage from "../components/Subpage.svelte";
  import UpdateSettings from "../components/UpdateSettings.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { motionMs } from "../lib/reduced-motion";

  const REPO_URL = "https://github.com/hitode-project/hitode";
  const QQ_GROUP = "1131842713";

  const platformNames: Record<string, string> = {
    macos: "macOS",
    ios: "iOS / iPadOS",
    android: "Android",
    windows: "Windows",
    linux: "Linux",
  };
  const platformLabel = $derived(platformNames[device.platform] ?? device.platform);

  let copied = $state<"version" | "qq" | null>(null);
  let copyTimer: ReturnType<typeof setTimeout> | undefined;
  let markBounce = $state(false);
  let licensesOpen = $state(false);

  async function copyText(kind: "version" | "qq", value: string) {
    try {
      await navigator.clipboard.writeText(value);
      clearTimeout(copyTimer);
      copied = kind;
      copyTimer = setTimeout(() => {
        copied = null;
      }, 1600);
    } catch {
      // Clipboard may be unavailable in restricted webviews.
    }
  }

  function nudgeMark() {
    markBounce = false;
    requestAnimationFrame(() => {
      markBounce = true;
    });
  }

  const communityLinks = [
    { label: "GitHub", detail: "hitode-project/hitode", url: REPO_URL },
    { label: "版本发布", detail: "Releases", url: `${REPO_URL}/releases` },
    { label: "反馈与讨论", detail: "Issues & Discussions", url: `${REPO_URL}/issues` },
    { label: "Telegram 频道", detail: "@hitode_project", url: "https://t.me/hitode_project" },
  ] as const;

  const creditGroups: readonly { label: string; items: readonly [string, string][] }[] = [
    {
      label: "运行核心",
      items: [
        ["Wine", "https://www.winehq.org/"],
        ["FreeType", "https://freetype.org/"],
        ["iced-x86", "https://github.com/icedland/iced"],
        ["Berkeley SoftFloat", "http://www.jhauser.us/arithmetic/SoftFloat.html"],
      ],
    },
    {
      label: "音画与超分",
      items: [
        ["FFmpeg", "https://ffmpeg.org/"],
        ["libtheora", "https://www.theora.org/"],
        ["OpenAL Soft", "https://openal-soft.org/"],
        ["OxiSynth", "https://github.com/PolyMeilex/OxiSynth"],
        ["Magpie", "https://github.com/Blinue/Magpie"],
        ["Anime4K", "https://github.com/bloc97/Anime4K"],
        ["CuNNy", "https://github.com/funnyplanter/CuNNy"],
        ["ArtCNN", "https://github.com/Artoriuz/ArtCNN"],
        ["IllustrationJaNai", "https://github.com/the-database/mpv-upscale-2x_animejanai"],
      ],
    },
    {
      label: "平台与资料",
      items: [
        ["StikDebug", "https://github.com/StikDebug/StikDebug"],
        ["idevice", "https://github.com/jkcoxson/idevice"],
        ["Moonlight", "https://moonlight-stream.org/"],
        ["Tauri", "https://tauri.app/"],
        ["Svelte", "https://svelte.dev/"],
        ["VNDB", "https://vndb.org/"],
        ["NextMoe", "https://www.kungal.com/"],
        ["Bangumi", "https://bgm.tv/"],
      ],
    },
  ];

  const thirdPartyLicenses = [
    ["Wine 11.0", "LGPL-2.1-or-later"],
    ["FreeType (ftgrays)", "FTL"],
    ["Berkeley SoftFloat 3e", "BSD-3-Clause"],
    ["Xiph libtheora 1.2.0", "BSD-3-Clause"],
    ["FluidR3 Mono GM", "MIT"],
    ["OpenCC", "Apache-2.0"],
    ["cpal · Naga · Symphonia", "Apache-2.0 / MIT / MPL-2.0"],
    ["Upscaling Shaders", "GPL-3.0 / MIT"],
  ] as const;
</script>

<Subpage title={t("关于")} grouped>
  <section class="sec full-width hero-sec" aria-label="Hitode">
    <div class="hero">
      <button
        type="button"
        class="mark-btn"
        class:bouncing={markBounce}
        tabindex="-1"
        aria-hidden="true"
        onclick={nudgeMark}
        onanimationend={() => (markBounce = false)}
      >
        <AppMark size={58} />
      </button>
      <div class="identity">
        <div class="title-row">
          <span class="name">Hitode</span>
          <button
            type="button"
            class="ver-pill"
            title={t("复制版本信息")}
            aria-label={t("复制版本信息")}
            onclick={() => void copyText("version", `Hitode ${device.version} (${platformLabel})`)}
          >
            {#if copied === "version"}
              {t("已复制")}
            {:else}
              {device.version} · {platformLabel}
            {/if}
          </button>
        </div>
        <p class="tagline">{t("在 Mac、iPhone、iPad 和 Android 上直接运行原版 Windows 视觉小说。")}</p>
      </div>
    </div>
    <UpdateSettings embedded />
  </section>

  <section class="sec" aria-labelledby="about-community">
    <h2 id="about-community">{t("项目与社区")}</h2>
    <div class="links">
      {#each communityLinks as item (item.url)}
        <a class="link-row" href={item.url} target="_blank" rel="noreferrer">
          <span class="link-label">{t(item.label)}</span>
          <span class="link-detail">{item.detail}<span class="ext" aria-hidden="true">↗</span></span>
        </a>
      {/each}
      <button
        type="button"
        class="link-row"
        onclick={() => void copyText("qq", QQ_GROUP)}
      >
        <span class="link-label">{t("QQ 群")}</span>
        <span class="link-detail mono-num">
          {copied === "qq" ? t("已复制") : QQ_GROUP}
        </span>
      </button>
    </div>
  </section>

  <section class="sec" aria-labelledby="about-credits">
    <h2 id="about-credits">{t("开源致谢")}</h2>
    <div class="credits">
      {#each creditGroups as group (group.label)}
        <div class="credit-group">
          <span class="group-name">{t(group.label)}</span>
          <div class="credit-clip">
            <p class="credit-list">
              {#each group.items as [name, url] (name)}
                <span class="credit-item"><a href={url} target="_blank" rel="noreferrer">{name}</a></span>
              {/each}
            </p>
          </div>
        </div>
      {/each}
    </div>
    <div class="license-bar">
      <a class="link-row compact" href="{REPO_URL}/blob/main/COPYING" target="_blank" rel="noreferrer">
        <span class="link-label">{t("许可证")}</span>
        <span class="link-detail">GPL-3.0-or-later<span class="ext" aria-hidden="true">↗</span></span>
      </a>
      <div class="link-row compact">
        <span class="link-label">{t("第三方组件许可证")}</span>
        <button
          type="button"
          class="quiet toggle-btn"
          aria-expanded={licensesOpen}
          aria-controls="about-third-party"
          onclick={() => (licensesOpen = !licensesOpen)}
        >
          {licensesOpen ? t("收起") : t("查看")}
        </button>
      </div>
      {#if licensesOpen}
        <dl id="about-third-party" class="third-party" transition:slide={{ duration: motionMs("base") }}>
          {#each thirdPartyLicenses as [pkg, spdx] (pkg)}
            <dt>{pkg}</dt>
            <dd>{spdx}</dd>
          {/each}
        </dl>
      {/if}
    </div>
  </section>
</Subpage>

<style>
  h2 {
    margin: 0 0 8px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.06em;
  }
  .hero {
    display: flex;
    align-items: center;
    gap: 18px;
  }
  .mark-btn {
    all: unset;
    flex: none;
    cursor: pointer;
    border-radius: 18px;
  }
  .mark-btn.bouncing {
    animation: star-pop 380ms var(--ease-bounce);
  }
  @keyframes star-pop {
    0% { transform: scale(1); }
    42% { transform: scale(0.9) rotate(-6deg); }
    100% { transform: scale(1) rotate(0deg); }
  }
  .identity {
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .title-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 10px;
  }
  .name {
    font-size: 22px;
    font-weight: 700;
    letter-spacing: -0.015em;
    line-height: 1.15;
  }
  .ver-pill {
    all: unset;
    box-sizing: border-box;
    padding: 3px 10px;
    border-radius: var(--radius-pill);
    background: var(--control-fill);
    color: var(--accent);
    font-size: 12px;
    font-weight: 500;
    font-variant-numeric: tabular-nums;
    cursor: pointer;
  }
  .ver-pill:hover {
    background: var(--sel);
  }
  .ver-pill:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .tagline {
    margin: 2px 0 0;
    font-size: 13.5px;
    line-height: 1.5;
    color: var(--fg2);
  }

  .links {
    display: flex;
    flex-direction: column;
  }
  .link-row {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    width: 100%;
    min-height: 48px;
    padding: 4px 0;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
    color: var(--fg);
    cursor: pointer;
    text-decoration: none;
  }
  .links > .link-row:last-child,
  .license-bar > .link-row.compact:last-of-type {
    border-bottom: none;
  }
  a.link-row:hover .link-label,
  button.link-row:hover .link-label {
    color: var(--accent);
  }
  .link-row:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 8px;
  }
  .link-row.compact {
    min-height: 44px;
    cursor: default;
  }
  a.link-row.compact {
    cursor: pointer;
  }
  .link-label {
    font-weight: 450;
    transition: color var(--motion-fast) ease;
  }
  .link-detail {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    font-size: 13px;
    color: var(--fg3);
    text-align: right;
  }
  .mono-num {
    font-variant-numeric: tabular-nums;
  }
  .ext {
    font-size: 11.5px;
    opacity: 0.72;
  }

  .credits {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding-top: 2px;
  }
  .credit-group {
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .group-name {
    font-size: 12px;
    font-weight: 500;
    color: var(--fg2);
  }
  .credit-clip {
    overflow: hidden;
  }
  .credit-list {
    display: flex;
    flex-wrap: wrap;
    row-gap: 2px;
    margin: 0 0 0 -16px;
    font-size: 13px;
    line-height: 1.65;
    color: var(--fg3);
  }
  .credit-item {
    display: inline-flex;
    align-items: center;
    white-space: nowrap;
  }
  .credit-item::before {
    content: "·";
    width: 16px;
    flex: none;
    text-align: center;
    color: var(--fg3);
    opacity: 0.55;
  }
  .credit-list a {
    color: var(--fg2);
    text-decoration: none;
  }
  .credit-list a:hover {
    color: var(--accent);
    text-decoration: underline;
    text-underline-offset: 3px;
  }

  .license-bar {
    margin-top: 14px;
    padding-top: 6px;
    border-top: 1px solid var(--line);
  }
  .toggle-btn {
    height: 30px;
    padding: 0 12px;
    border-radius: var(--radius-pill);
  }
  .third-party {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 7px 16px;
    margin: 6px 0 2px;
    padding: 12px 14px;
    border-radius: 12px;
    background: var(--field);
    font-size: 12.5px;
  }
  .third-party dt {
    color: var(--fg2);
    min-width: 0;
  }
  .third-party dd {
    margin: 0;
    color: var(--fg3);
    font-family: var(--font-mono);
    font-size: 11.5px;
    text-align: right;
  }

  @media (max-width: 480px) {
    .hero {
      align-items: flex-start;
      gap: 14px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .mark-btn.bouncing {
      animation: none;
    }
  }
</style>
