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

  type CommunityIcon = "github" | "telegram" | "releases" | "discussions";

  const communityLinks: readonly {
    icon: CommunityIcon;
    label: string;
    detail: string;
    url: string;
    featured?: boolean;
  }[] = [
    { icon: "github", label: "GitHub", detail: "hitode-project/hitode", url: REPO_URL, featured: true },
    { icon: "telegram", label: "Telegram 频道", detail: "@hitode_project", url: "https://t.me/hitode_project" },
    { icon: "releases", label: "版本发布", detail: "Releases", url: `${REPO_URL}/releases` },
    { icon: "discussions", label: "反馈与讨论", detail: "Issues & Discussions", url: `${REPO_URL}/issues` },
  ];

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

{#snippet extArrow()}
  <svg class="trail-ic ext-ic" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M6 4h6v6M12 4l-7.5 7.5" />
  </svg>
{/snippet}

{#snippet communityGlyph(kind: CommunityIcon | "qq")}
  {#if kind === "github"}
    <svg width="20" height="20" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M12 2C6.477 2 2 6.484 2 12.017c0 4.425 2.865 8.18 6.839 9.504.5.092.682-.217.682-.483 0-.237-.008-.868-.013-1.703-2.782.605-3.369-1.343-3.369-1.343-.454-1.158-1.11-1.466-1.11-1.466-.908-.62.069-.608.069-.608 1.003.07 1.53 1.032 1.53 1.032.892 1.53 2.341 1.088 2.91.832.092-.647.35-1.088.636-1.338-2.22-.253-4.555-1.113-4.555-4.951 0-1.093.39-1.988 1.029-2.688-.103-.253-.446-1.272.098-2.65 0 0 .84-.27 2.75 1.026A9.564 9.564 0 0 1 12 6.844a9.59 9.59 0 0 1 2.504.337c1.909-1.296 2.747-1.027 2.747-1.027.546 1.379.202 2.398.1 2.651.64.7 1.028 1.595 1.028 2.688 0 3.848-2.339 4.695-4.566 4.943.359.309.678.92.678 1.855 0 1.338-.012 2.419-.012 2.747 0 .268.18.58.688.482A10.02 10.02 0 0 0 22 12.017C22 6.484 17.522 2 12 2Z" />
    </svg>
  {:else if kind === "telegram"}
    <svg width="19" height="19" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M20.665 3.717l-17.73 6.837c-1.21.486-1.203 1.161-.222 1.462l4.552 1.42 10.532-6.645c.498-.303.953-.14.579.192l-8.533 7.701h-.002l.002.001-.314 4.692c.46 0 .663-.211.921-.46l2.211-2.15 4.599 3.397c.848.467 1.457.227 1.668-.785l3.019-14.228c.309-1.239-.473-1.8-1.282-1.434Z" />
    </svg>
  {:else if kind === "qq"}
    <svg width="19" height="19" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M12 2.2c-3.35 0-5.75 2.38-5.75 5.82v1.22c-.36.22-.62.56-.62.98 0 .35.18.66.46.86-1.38 1.24-2.44 3.24-2.32 4.92.09 1.12.88 1.34 1.84.35.34 1.34 1.05 2.45 2.02 3.18-1.15.38-1.78 1.04-1.48 1.8.36.84 2.18.96 4.08.34.62-.2 1.04-.64 1.18-1.12.39.07.79.07 1.18 0 .14.48.56.92 1.18 1.12 1.9.62 3.72.5 4.08-.34.3-.76-.33-1.42-1.48-1.8.97-.73 1.68-1.84 2.02-3.18.96.99 1.75.77 1.84-.35.12-1.68-.94-3.68-2.32-4.92.28-.2.46-.51.46-.86 0-.42-.26-.76-.62-.98V8.02C17.75 4.58 15.35 2.2 12 2.2Z" />
    </svg>
  {:else if kind === "releases"}
    <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M12.586 2.586A2 2 0 0 0 11.172 2H4a2 2 0 0 0-2 2v7.172a2 2 0 0 0 .586 1.414l8.704 8.704a2.426 2.426 0 0 0 3.42 0l6.58-6.58a2.426 2.426 0 0 0 0-3.42l-8.704-8.704Z" />
      <circle cx="7.5" cy="7.5" r="1.35" fill="currentColor" stroke="none" />
    </svg>
  {:else if kind === "discussions"}
    <svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M14 9a2 2 0 0 1-2 2H6l-4 4V4a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v5Z" />
      <path d="M18 9h2a2 2 0 0 1 2 2v11l-4-4h-6a2 2 0 0 1-2-2v-1" />
    </svg>
  {/if}
{/snippet}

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
        <AppMark size={64} />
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
        <p class="byline">
          <span>Made with</span>
          <svg class="heart-ic" width="12" height="12" viewBox="0 0 16 16" fill="currentColor" aria-label="love">
            <path d="M8 13.7s-5.6-3.4-5.6-7.5A3.25 3.25 0 0 1 8 3.9a3.25 3.25 0 0 1 5.6 2.3c0 4.1-5.6 7.5-5.6 7.5Z" />
          </svg>
          <span>by</span>
          <a class="author-link" href="https://github.com/ttyymm233" target="_blank" rel="noreferrer">
            <span>ttyymm233</span>
            {@render extArrow()}
          </a>
        </p>
      </div>
    </div>
    <UpdateSettings embedded />
  </section>

  <section class="sec" aria-labelledby="about-community">
    <h2 id="about-community">{t("项目与社区")}</h2>
    <div class="community-grid">
      {#each communityLinks.slice(0, 2) as item (item.url)}
        <a
          class="community-card"
          class:featured={item.featured}
          href={item.url}
          target="_blank"
          rel="noreferrer"
        >
          <span class="c-icon">{@render communityGlyph(item.icon)}</span>
          <span class="c-text">
            <span class="c-title">{t(item.label)}</span>
            <span class="c-sub">{item.detail}</span>
          </span>
          {@render extArrow()}
        </a>
      {/each}

      <button
        type="button"
        class="community-card"
        class:copied={copied === "qq"}
        onclick={() => void copyText("qq", QQ_GROUP)}
      >
        <span class="c-icon">{@render communityGlyph("qq")}</span>
        <span class="c-text">
          <span class="c-title">{t("QQ 群")}</span>
          <span class="c-sub mono-num">{copied === "qq" ? t("已复制") : QQ_GROUP}</span>
        </span>
        {#if copied === "qq"}
          <svg class="trail-ic ok-ic" width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M3.2 8.5l3 3 6.5-7" />
          </svg>
        {:else}
          <svg class="trail-ic" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <rect x="5.5" y="5.5" width="8" height="8" rx="1.6" />
            <path d="M10.5 5.5V3.8A1.3 1.3 0 0 0 9.2 2.5H3.8A1.3 1.3 0 0 0 2.5 3.8v5.4a1.3 1.3 0 0 0 1.3 1.3h1.7" />
          </svg>
        {/if}
      </button>

      {#each communityLinks.slice(2) as item (item.url)}
        <a
          class="community-card"
          href={item.url}
          target="_blank"
          rel="noreferrer"
        >
          <span class="c-icon">{@render communityGlyph(item.icon)}</span>
          <span class="c-text">
            <span class="c-title">{t(item.label)}</span>
            <span class="c-sub">{item.detail}</span>
          </span>
          {@render extArrow()}
        </a>
      {/each}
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
      <a class="link-row compact" href="{REPO_URL}/blob/master/COPYING" target="_blank" rel="noreferrer">
        <span class="link-label">{t("许可证")}</span>
        <span class="link-detail">GPL-3.0-or-later{@render extArrow()}</span>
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
    margin: 0 0 10px;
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
    border-radius: 16px;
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
  .byline {
    margin: 2px 0 0;
    display: flex;
    align-items: center;
    gap: 4.5px;
    font-size: 12.5px;
    line-height: 1.4;
    color: var(--fg3);
  }
  .heart-ic {
    flex: none;
    color: oklch(0.63 0.19 18);
    transform: translateY(0.5px);
    transition: transform var(--motion-fast) var(--ease-bounce);
  }
  .byline:has(.author-link:hover) .heart-ic {
    transform: translateY(0.5px) scale(1.2);
  }
  .author-link {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    color: var(--fg2);
    font-weight: 500;
    text-decoration: none;
    transition: color var(--motion-fast) ease;
  }
  .author-link .trail-ic {
    width: 12px;
    height: 12px;
  }
  .author-link:hover {
    color: var(--accent);
  }
  .author-link:hover .ext-ic {
    color: var(--accent);
    opacity: 1;
    transform: translate(1px, -1px);
  }
  .author-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 4px;
  }

  .community-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(205px, 1fr));
    gap: 10px;
    padding-top: 2px;
  }
  .community-card {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 12px;
    min-width: 0;
    padding: 12px 14px;
    border-radius: 14px;
    background: var(--field);
    color: var(--fg);
    cursor: pointer;
    text-decoration: none;
    transition:
      background var(--motion-fast) ease,
      transform var(--motion-fast) ease;
  }
  .community-card.featured {
    grid-column: 1 / -1;
    padding: 13px 14px;
  }
  .community-card:hover {
    background: var(--control-fill);
  }
  .community-card:active {
    transform: scale(0.988);
  }
  .community-card:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .c-icon {
    flex: none;
    width: 38px;
    height: 38px;
    border-radius: 11px;
    display: grid;
    place-items: center;
    background: color-mix(in srgb, var(--accent) 12%, var(--panel));
    color: var(--accent);
    box-shadow: 0 1px 2px rgba(15, 23, 42, 0.06);
    transition:
      background var(--motion-fast) ease,
      transform var(--motion-fast) ease;
  }
  .community-card:hover .c-icon {
    background: color-mix(in srgb, var(--accent) 20%, var(--panel));
    transform: translateY(-0.5px);
  }
  .c-text {
    flex: 1 1 auto;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .c-title {
    font-size: 14px;
    font-weight: 600;
    color: var(--fg);
    line-height: 1.25;
  }
  .c-sub {
    font-size: 12px;
    color: var(--fg3);
    line-height: 1.3;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .community-card.copied .c-sub {
    color: var(--accent);
    font-weight: 500;
  }
  .trail-ic {
    flex: none;
    color: var(--fg3);
    opacity: 0.72;
    transition:
      color var(--motion-fast) ease,
      opacity var(--motion-fast) ease,
      transform var(--motion-fast) ease;
  }
  .community-card:hover .trail-ic {
    color: var(--accent);
    opacity: 1;
  }
  .community-card:hover .ext-ic {
    transform: translate(1.5px, -1.5px);
  }
  .trail-ic.ok-ic {
    color: var(--accent);
    opacity: 1;
  }

  .link-row {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    width: 100%;
    min-height: 44px;
    padding: 4px 0;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
    color: var(--fg);
    text-decoration: none;
  }
  .license-bar > .link-row.compact:last-of-type {
    border-bottom: none;
  }
  a.link-row {
    cursor: pointer;
  }
  a.link-row:hover .link-label {
    color: var(--accent);
  }
  a.link-row:hover .ext-ic {
    color: var(--accent);
    opacity: 1;
    transform: translate(1.5px, -1.5px);
  }
  .link-row:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 8px;
  }
  .link-label {
    font-weight: 450;
    transition: color var(--motion-fast) ease;
  }
  .link-detail {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 13px;
    color: var(--fg3);
    text-align: right;
  }
  .mono-num {
    font-variant-numeric: tabular-nums;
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
