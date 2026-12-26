<script lang="ts">
  import { explainMetadata } from "../lib/metadata-link.svelte";
  import { onMount, untrack } from "svelte";
  import {
    changeCover,
    gameScreenshots,
    previewCoverSource,
    readGameScreenshot,
    versions,
    vndbScreenshots,
    workArtworks,
    workCovers,
    type Choice,
    type CoverDraft,
    type CoverSlot,
  } from "../lib/cover-art";
  import { cropBox, clamp, resizeCrop, type Crop } from "../lib/cover-crop";
  import { idealImmersiveRatio } from "../lib/cover-light";
  import { thumbHashDataUrl } from "../lib/thumbhash";
  import { coverPlan, coverUpscaleMode, setCoverUpscaleMode } from "../lib/cover-upscale.svelte";
  import { isLocalCoverUrl, type CoverUpscaleMode } from "../lib/cover-upscale-policy";
  import { readCovers, redoUpscale, upscaleBytes } from "../lib/cover-storage";
  import { preview } from "../lib/bridge";
  import { storageSize } from "../lib/storage";
  import { sourceOrder, workKey, type Source } from "../lib/metadata";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { returnFocus } from "../lib/dialog-focus";
  import { nav } from "../lib/nav.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { Novel } from "../lib/host";
  import type { Game } from "../lib/types";
  import { pop } from "../lib/transitions";
  import Icon from "./Icon.svelte";

  const upscaleModes: readonly [CoverUpscaleMode, string][] = [
    ["auto", "自动"],
    ["on", "超分"],
    ["off", "不超分"],
  ];
  type ChoiceTab = "all" | "wide" | "cover" | "shots";
  const choiceTabs: readonly [ChoiceTab, string][] = [
    ["all", "全部"],
    ["wide", "横图与截图"],
    ["cover", "封面"],
    ["shots", "本地截图"],
  ];
  const slots: readonly [CoverSlot, string][] = [
    ["cover", "封面"],
    ["immersive", "沉浸主图"],
  ];
  const originNames: Record<string, string> = {
    vndb: "VNDB",
    getchu: "Getchu",
    dlsite: "DLsite",
    fanza: "FANZA",
    dmm: "DMM",
    steam: "Steam",
    bangumi: "Bangumi",
    ymgal: "YMGal",
    nextmoe: "NextMoe",
    ai_redraw: "AI",
  };
  function screenshotLabel(item: Choice): string {
    if (item.origin) {
      const key = item.origin.toLowerCase();
      return `${originNames[key] ?? item.origin} ${t("截图")}`;
    }
    return item.screenshot ? `VNDB ${t("截图")}` : t("截图");
  }

  let {
    game,
    novel,
    draft = null,
    initialSlot,
    onpick,
    oncachechange,
    onclose,
  }: {
    game?: Game;
    novel?: Novel;
    draft?: CoverDraft | null;
    initialSlot?: CoverSlot;
    onpick?: (draft: CoverDraft | null) => void;
    oncachechange?: () => void;
    onclose: () => void;
  } = $props();
  let dialog: HTMLDialogElement;
  let input: HTMLInputElement;
  const vn = untrack(() => game?.vndb ?? novel);
  const key = untrack(() => (game ? workKey(game) : vn));
  const { coverUrl, immersiveUrl, nsfw } = untrack(() => game ?? { coverUrl: null, immersiveUrl: null, nsfw: false });
  const initial = untrack(() => draft);
  let slot = $state<CoverSlot>(
    untrack(() => initialSlot ?? (game && appearance.skin.layout === "immersive" ? "immersive" : "cover")),
  );
  let tab = $state<ChoiceTab>(untrack(() => (slot === "immersive" ? "wide" : "all")));
  function currentChoice(forSlot: CoverSlot): Choice | null {
    const src = forSlot === "immersive" ? (immersiveUrl ?? coverUrl) : coverUrl;
    if (!src) return null;
    return {
      kind: "current",
      title: forSlot === "immersive" ? t("当前沉浸主图") : t("当前封面"),
      image: { thumbnail: src, sexual: nsfw ? 1 : 0 },
    };
  }
  const first: Choice[] = [];
  const startCurrent = currentChoice(untrack(() => slot));
  if (startCurrent) first.push(startCurrent);
  const initialIsCustomMain =
    !!initial && (initial.choice.kind !== "main" || !!initial.choice.work || initial.box.w < 1 || initial.box.h < 1);
  if (initial && initialIsCustomMain) first.push(initial.choice);
  const initialOrder = untrack(() => sourceOrder(prefs.sourceOrder));
  const linkedCovers = untrack(() => (game ? workCovers(game) : []));
  for (const src of initialOrder) {
    if (src === "vndb") {
      if (vn?.image) {
        const dup = first.some((c) => c.kind === "main" && !c.work && c.image.thumbnail === vn.image!.thumbnail);
        if (!dup) first.push({ kind: "main", title: t("默认封面"), image: vn.image });
      }
    } else {
      for (const item of linkedCovers.filter((c) => c.work?.source === src)) {
        if (!first.some((c) => c.image.thumbnail === item.image.thumbnail)) first.push(item);
      }
    }
  }
  let choices = $state.raw<Choice[]>(first);
  let choice = $state.raw<Choice | undefined>(first[0]);
  let viewportW = $state(typeof window !== "undefined" ? (window.innerWidth || window.screen.width || 1920) : 1920);
  let viewportH = $state(typeof window !== "undefined" ? (window.innerHeight || window.screen.height || 1080) : 1080);
  const recommendedRatio = $derived(idealImmersiveRatio(viewportW, viewportH));
  const recommendedLabel = $derived(`${recommendedRatio.toFixed(2)}:1`);
  const defaultMode = $derived(slot === "immersive" ? recommendedRatio : 0);
  let zoom = $state(initial?.zoom ?? 1),
    cx = $state(initial ? initial.box.x + initial.box.w / 2 : 0.5),
    cy = $state(initial ? initial.box.y + initial.box.h / 2 : 0.5),
    source = $state(1),
    mode = $state(
      initial?.mode ?? (untrack(() => slot) === "immersive" ? untrack(() => recommendedRatio) : 0),
    ),
    free = $state(initial?.ratio ?? 1);
  let saving = $state(false),
    loading = $state(false),
    loadingExtras = $state(false),
    more = $state(true),
    ready = $state(false),
    reveal = $state(false);
  let error = $state(""),
    loadError = $state("");
  let page = 0,
    blob = "",
    alive = true;
  let file: File | undefined;
  const ratio = $derived(mode === 0 ? source : mode < 0 ? free : mode);
  const box = $derived(cropBox(source, ratio, zoom, cx, cy));
  const hidden = $derived(!reveal && prefs.blurAdult && (choice?.image.sexual ?? 0) >= 1);
  let stageSrc = $state("");
  let previewSerial = 0;
  $effect(() => {
    const active = choice;
    const isHidden = hidden;
    const currentSlot = slot;
    if (!active || isHidden) {
      stageSrc = active?.image.thumbnail ?? "";
      return;
    }
    const immediate = active.original || active.image.thumbnail;
    stageSrc = immediate;
    if (active.original || active.kind === "current" || active.kind === "local") return;
    const serial = ++previewSerial;
    void previewCoverSource({ id: game?.id ?? "", vndb: vn ?? null }, active, currentSlot).then((full) => {
      if (alive && serial === previewSerial && choice === active && full && full !== stageSrc) {
        stageSrc = full;
      }
    });
  });
  const presets = $derived(slot === "immersive" ? [recommendedRatio, 0, 5 / 7, 1, 16 / 9, -1] : [0, 5 / 7, 1, 16 / 9, -1]);
  const labels = $derived(
    slot === "immersive"
      ? [t("推荐 {0}", recommendedLabel), t("原比例"), t("竖版"), t("方形"), "16:9", t("自由")]
      : [t("原比例"), t("竖版"), t("方形"), t("横版"), t("自由")],
  );
  const batchSize = $derived(prefs.coverQuality === "low" ? 12 : 18);
  let shownCount = $state(untrack(() => (prefs.coverQuality === "low" ? 12 : 18)));
  const visibleChoices = $derived.by(() => {
    const filtered = (() => {
      switch (tab) {
        case "wide":
          return choices.filter(
            (c) =>
              (c.kind === "current" && slot === "immersive") ||
              c.kind === "banner" ||
              c.kind === "cg" ||
              c.kind === "screenshot" ||
              c.kind === "local" ||
              (c.dims ? c.dims[0] / c.dims[1] > 1.2 : false),
          );
        case "cover":
          return choices.filter(
            (c) =>
              c.kind === "current" || c.kind === "main" || c.kind === "pkgfront" || c.kind === "dig" || c.kind === "local",
          );
        case "shots":
          return choices.filter((c) => c.kind === "screenshot");
        default:
          return choices;
      }
    })();
    const order = sourceOrder(prefs.sourceOrder);
    const rankSource = (c: Choice) => {
      if (c.kind === "current") return -3;
      if (c.kind === "local") return -2;
      if (c.kind === "screenshot") return -1;
      const src: Source = c.work?.source ?? "vndb";
      const idx = order.indexOf(src);
      return idx < 0 ? 9 : idx;
    };
    const pixels = (c: Choice) => (c.dims && c.dims[0] > 0 && c.dims[1] > 0 ? c.dims[0] * c.dims[1] : 0);
    return [...filtered].sort((a, b) => {
      const aPin = a.kind === "current" ? 0 : a.kind === "local" ? 1 : 2;
      const bPin = b.kind === "current" ? 0 : b.kind === "local" ? 1 : 2;
      if (aPin !== bPin) return aPin - bPin;
      const aMask = prefs.blurAdult && a.image.sexual >= 1 ? 1 : 0;
      const bMask = prefs.blurAdult && b.image.sexual >= 1 ? 1 : 0;
      if (aMask !== bMask) return aMask - bMask;
      const pa = pixels(a);
      const pb = pixels(b);
      if (pa !== pb) return pb - pa;
      return rankSource(a) - rankSource(b);
    });
  });
  const pagedChoices = $derived(visibleChoices.slice(0, shownCount));
  const hasMoreLocal = $derived(shownCount < visibleChoices.length);
  function showMore() {
    if (hasMoreLocal) {
      shownCount += batchSize;
      return;
    }
    void load();
  }
  function appendUnique(items: Choice[]) {
    if (!items.length) return;
    const seenUrls = new Set(choices.map((c) => c.image.thumbnail));
    const seenHashes = new Set(choices.map((c) => c.hash).filter((h): h is string => !!h));
    const fresh = items.filter((c) => {
      if (seenUrls.has(c.image.thumbnail)) return false;
      seenUrls.add(c.image.thumbnail);
      if (c.hash) {
        if (seenHashes.has(c.hash)) return false;
        seenHashes.add(c.hash);
      }
      return true;
    });
    if (!fresh.length) return;
    choices = [...choices, ...fresh];
    if (!choice && choices[0]) pick(choices[0]);
  }
  let cacheBusy = $state(false);
  let cacheBytes = $state<number>();
  let cacheReadFailed = $state(false);
  let cacheNotice = $state("");
  const savedCover = $derived(slot === "immersive" ? (immersiveUrl ?? coverUrl) : coverUrl);
  const canRebuild = $derived(!!savedCover && (preview || isLocalCoverUrl(savedCover)));
  async function cacheAction(action: "measure" | "clear" | "rebuild") {
    if (!game || cacheBusy || saving || (action === "rebuild" && !canRebuild)) return;
    cacheBusy = true;
    cacheReadFailed = false;
    cacheNotice = "";
    try {
      if (action === "rebuild") {
        const ok = await redoUpscale(game.id, savedCover ?? "").catch(() => false);
        cacheNotice = ok ? t("已重新超分") : t("未能重新超分，请检查图片尺寸和超分设置。");
      }
      const result = await readCovers({ game: { id: game.id, remove: action === "clear" } });
      cacheBytes = upscaleBytes(result);
      if (action === "clear") cacheNotice = t("已完成清理，释放 {0}。", storageSize(result.freed));
    } catch {
      cacheBytes = undefined;
      cacheReadFailed = true;
    } finally {
      cacheBusy = false;
      if (!alive && action !== "measure") oncachechange?.();
    }
  }

  function switchSlot(next: CoverSlot) {
    if (slot === next || saving || cacheBusy) return;
    const wasCurrent = choice?.kind === "current";
    cacheNotice = "";
    slot = next;
    tab = next === "immersive" ? "wide" : "all";
    shownCount = batchSize;
    mode = next === "immersive" ? recommendedRatio : 0;
    zoom = 1;
    cx = cy = 0.5;
    const updated = currentChoice(next);
    const rest = choices.filter((c) => c.kind !== "current");
    choices = updated ? [updated, ...rest] : rest;
    if (wasCurrent) {
      if (updated) pick(updated);
      else if (choices[0]) pick(choices[0]);
      else {
        ++previewSerial;
        choice = undefined;
        stageSrc = "";
        ready = false;
        reveal = false;
        error = "";
      }
    }
  }
  function dismiss() {
    if (!saving) onclose();
  }
  onMount(() => {
    void cacheAction("measure");
    const syncViewport = () => {
      const prev = recommendedRatio;
      viewportW = window.innerWidth || window.screen.width || 1920;
      viewportH = window.innerHeight || window.screen.height || 1080;
      if (slot === "immersive" && mode === prev) mode = idealImmersiveRatio(viewportW, viewportH);
    };
    window.addEventListener("resize", syncViewport);
    const release = returnFocus(dialog);
    dialog.showModal();
    const off = nav.onBack(() => {
      dismiss();
      return true;
    }, () => dialog);
    if (vn) void load();
    void loadExtras();
    return () => {
      alive = false;
      window.removeEventListener("resize", syncViewport);
      off();
      dialog?.close();
      release();
      if (blob) URL.revokeObjectURL(blob);
    };
  });
  async function loadExtras() {
    loadingExtras = true;
    const order = sourceOrder(prefs.sourceOrder);
    const bySource: Partial<Record<Source, Choice[]>> = {};
    const tasks: Promise<void>[] = [];
    if (vn) {
      tasks.push(
        vndbScreenshots(vn)
          .then((items) => {
            bySource.vndb = items;
          })
          .catch(() => {}),
      );
    }
    const nextmoe = game?.works?.find((w) => w.source === "nextmoe");
    if (nextmoe || (vn && prefs.fetchNextmoe)) {
      tasks.push(
        workArtworks("nextmoe", nextmoe?.id, vn?.id)
          .then((items) => {
            bySource.nextmoe = items;
          })
          .catch(() => {}),
      );
    }
    const bangumi = game?.works?.find((w) => w.source === "bangumi");
    if (bangumi && (prefs.fetchBangumi || !!game?.works?.length)) {
      tasks.push(
        workArtworks("bangumi", bangumi.id)
          .then((items) => {
            bySource.bangumi = items;
          })
          .catch(() => {}),
      );
    }
    const localShots: Choice[] = [];
    if (game) {
      const gameId = game.id;
      tasks.push(
        gameScreenshots(gameId)
          .then(async (shots) => {
            for (const shot of shots.slice(0, 24)) {
              if (!alive) return;
              const thumb = await readGameScreenshot(gameId, shot.name, 320).catch(() => "");
              if (!alive || !thumb) continue;
              localShots.push({
                kind: "screenshot",
                title: shot.name.replace(/\.png$/i, ""),
                localShot: shot.name,
                dims: [shot.width, shot.height],
                image: { thumbnail: thumb, sexual: 0 },
              });
            }
          })
          .catch(() => {}),
      );
    }
    await Promise.allSettled(tasks);
    if (alive) {
      const vndbShotCount = bySource.vndb?.length ?? 0;
      const vndbPreferred = order.indexOf("vndb") < order.indexOf("nextmoe");
      const ordered: Choice[] = [];
      for (const src of order) {
        const items = bySource[src];
        if (!items?.length) continue;
        if (src === "nextmoe") {
          // Deduplicate NextMoe mirrors of VNDB covers and screenshots when direct VNDB
          // entries are already loaded; keep them as fallback if VNDB returned none.
          ordered.push(
            ...items.filter((item) => {
              if (item.kind === "banner") return true;
              if (item.origin?.toLowerCase() !== "vndb") return true;
              if (item.kind === "cg") return vndbShotCount === 0;
              return !vn || !vndbPreferred;
            }),
          );
        } else {
          ordered.push(...items);
        }
      }
      ordered.push(...localShots);
      appendUnique(ordered);
      loadingExtras = false;
    }
  }
  function reset() {
    zoom = 1;
    cx = cy = 0.5;
    mode = defaultMode;
    free = clamp(source, 0.3, 3);
  }
  function pick(item: Choice) {
    if (choice === item) return;
    points.clear();
    pinch = undefined;
    drag = undefined;
    choice = item;
    ready = false;
    reveal = false;
    error = "";
    reset();
  }
  async function load() {
    if (!vn || loading) return;
    loading = true;
    loadError = "";
    try {
      const found = await versions(vn, page + 1);
      const seen = new Set(choices.map((c) => c.image.thumbnail));
      choices = [
        ...choices,
        ...found.results.filter((c) => !seen.has(c.image.thumbnail) && seen.add(c.image.thumbnail)),
      ];
      more = found.more;
      page++;
      if (!choice && choices[0]) pick(choices[0]);
    } catch (e) {
      loadError = explainMetadata(e);
    } finally {
      loading = false;
    }
  }
  function local(selected?: File) {
    input.value = "";
    if (!selected) return;
    if (!["image/jpeg", "image/png", "image/webp"].includes(selected.type) || selected.size > 24 * 1024 * 1024) {
      error = t("请选择 24 MB 以内的 JPG、PNG 或 WebP");
      return;
    }
    if (blob) URL.revokeObjectURL(blob);
    file = selected;
    blob = URL.createObjectURL(file);
    const item: Choice = {
      kind: "local",
      title: t("本地图片"),
      image: { thumbnail: blob, sexual: 0 },
      original: blob,
    };
    choices = [item, ...choices.filter((c) => c.kind !== "local")];
    pick(item);
  }
  async function save(item: Choice | null) {
    if (saving || cacheBusy) return;
    if (
      game &&
      item?.kind === "current" &&
      box.w === 1 &&
      box.h === 1 &&
      (slot === "cover" ? !!game.customCover : !!game.immersiveCover)
    ) {
      onclose();
      return;
    }
    saving = true;
    error = "";
    try {
      if (game) await changeCover(game, item, box, slot);
      else if (item && onpick) {
        let selected = item;
        if (item.kind === "local" && file && item.image.thumbnail === blob) {
          const src = await new Promise<string>((resolve, reject) => {
            const reader = new FileReader();
            reader.onload = () => resolve(String(reader.result));
            reader.onerror = () => reject(reader.error);
            reader.readAsDataURL(file!);
          });
          selected = { ...item, image: { ...item.image, thumbnail: src }, original: src };
        }
        onpick(
          !item.work && item.kind === "main" && box.w === 1 && box.h === 1
            ? null
            : { choice: selected, box, ratio, mode, zoom },
        );
      }
      onclose();
    } catch (e) {
      error = explainMetadata(e);
    } finally {
      saving = false;
    }
  }
  function move(x: number, y: number) {
    cx = clamp(x, box.w / 2, 1 - box.w / 2);
    cy = clamp(y, box.h / 2, 1 - box.h / 2);
  }
  const points = new Map<number, { x: number; y: number }>();
  let drag: { x: number; y: number; box: Crop; w: number; h: number; handle: string } | undefined;
  let pinch: { distance: number; zoom: number } | undefined;
  function distance() {
    const [a, b] = Array.from(points.values());
    return a && b ? Math.max(1, Math.hypot(a.x - b.x, a.y - b.y)) : 1;
  }
  function start(e: PointerEvent & { currentTarget: HTMLButtonElement }) {
    if (e.button !== 0 || points.size >= 2) return;
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // Ignore synthetic events without an active pointer.
    }
    points.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (points.size === 2) {
      pinch = { distance: distance(), zoom };
      drag = undefined;
      return;
    }
    const rect = e.currentTarget.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    const handle = e.target instanceof HTMLElement ? (e.target.dataset.handle ?? "") : "";
    drag = { x: e.clientX, y: e.clientY, box, w: rect.width, h: rect.height, handle };
  }
  function end(e: PointerEvent) {
    if (e.type === "lostpointercapture" && e.target !== e.currentTarget) return;
    if (!points.delete(e.pointerId)) return;
    pinch = undefined;
    drag = undefined;
  }
  function wheel(e: WheelEvent) {
    if (!ready || hidden || saving) return;
    e.preventDefault();
    const factor = Math.exp(-Math.max(-60, Math.min(60, e.deltaY)) / 240);
    zoom = clamp(Math.round(zoom * factor * 100) / 100, 1, 5);
  }
  function pan(e: PointerEvent & { currentTarget: HTMLButtonElement }) {
    if (!points.has(e.pointerId)) return;
    points.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (pinch) {
      zoom = clamp((pinch.zoom * distance()) / pinch.distance, 1, 5);
      return;
    }
    if (!drag) return;
    const dx = (e.clientX - drag.x) / drag.w,
      dy = (e.clientY - drag.y) / drag.h;
    const b = drag.box;
    if (!drag.handle) {
      move(b.x + b.w / 2 + dx, b.y + b.h / 2 + dy);
      return;
    }
    const next = resizeCrop(b, source, drag.handle, dx, dy, mode === -1);
    if (mode === -1) free = next.ratio;
    zoom = next.zoom;
    cx = next.cx;
    cy = next.cy;
  }
  function keys(e: KeyboardEvent) {
    if (!e.key.startsWith("Arrow")) return;
    e.preventDefault();
    e.stopPropagation();
    move(
      box.x + box.w / 2 + (e.key === "ArrowRight" ? 0.02 : e.key === "ArrowLeft" ? -0.02 : 0),
      box.y + box.h / 2 + (e.key === "ArrowDown" ? 0.02 : e.key === "ArrowUp" ? -0.02 : 0),
    );
  }
</script>

<dialog
  bind:this={dialog}
  transition:pop
  aria-label={game ? t("更换封面") : t("选择封面")}
  oncancel={(e) => {
    e.preventDefault();
    dismiss();
  }}
>
  <header>
    <div>
      <h2>{game ? t("更换封面") : t("选择封面")}</h2>
      <small>{vn?.title || game?.title}{key ? " · " + key.id : ""}</small>
    </div>
    {#if game}
      <div class="ratios slot-switch" role="group" aria-label={t("封面")}>
        {#each slots as [value, label]}
          <button
            type="button"
            aria-pressed={slot === value}
            disabled={saving || cacheBusy}
            onclick={() => switchSlot(value)}>{t(label)}</button
          >
        {/each}
      </div>
    {/if}
    <button class="icon-btn" aria-label={t("关闭")} onclick={dismiss} disabled={saving}><Icon name="close" /></button>
  </header>
  <div class="body scroll">
    <section class="crop">
      <div class="stage" style:--aspect={source}>
        {#if choice}
          {#key choice}
            <button
              class="picture"
              aria-label={t("拖动调整裁切区域")}
              onpointerdown={start}
              onpointermove={pan}
              onpointerup={end}
              onpointercancel={end}
              onlostpointercapture={end}
              onwheel={wheel}
              onkeydown={keys}
              disabled={!ready || hidden || saving}
            >
              <span class="media">
                {#if hidden}
                  {@const placeholder = thumbHashDataUrl(choice.thumbhash)}
                  {#if placeholder}
                    <img src={placeholder} alt="" draggable="false" class="blur" />
                  {:else}
                    <span class="masked-stage" aria-hidden="true"><Icon name="eye-off" size={28} /></span>
                  {/if}
                {:else}
                  <img
                    src={stageSrc || choice.image.thumbnail}
                    referrerpolicy="no-referrer"
                    alt=""
                    draggable="false"
                    onload={(e) => {
                      const img = e.currentTarget as HTMLImageElement;
                      const natural = img.naturalHeight > 0 ? img.naturalWidth / img.naturalHeight : 1;
                      const wasReady = ready;
                      source = choice?.dims && choice.dims[1] > 0 ? choice.dims[0] / choice.dims[1] : natural;
                      ready = true;
                      error = "";
                      if (!wasReady && mode !== -1) free = clamp(source, 0.3, 3);
                    }}
                    onerror={() => {
                      if (stageSrc && choice && stageSrc !== choice.image.thumbnail) {
                        stageSrc = choice.image.thumbnail;
                        return;
                      }
                      ready = false;
                      error = t("图片过大或无法读取");
                    }}
                  />
                {/if}
                {#if ready && !hidden}
                  <span
                    class="mask"
                    style:left={box.x * 100 + "%"}
                    style:top={box.y * 100 + "%"}
                    style:width={box.w * 100 + "%"}
                    style:height={box.h * 100 + "%"}
                  ></span>
                {/if}
              </span>
              {#if ready && !hidden}<span
                  class="frame"
                  style:left={box.x * 100 + "%"}
                  style:top={box.y * 100 + "%"}
                  style:width={box.w * 100 + "%"}
                  style:height={box.h * 100 + "%"}
                >
                  {#each ["n", "s", "e", "w"] as edge}
                    <span class="edge" data-handle={edge}></span>
                  {/each}
                  {#each ["nw", "ne", "sw", "se"] as corner}
                    <span
                      class="handle"
                      data-handle={corner}
                      class:bottom={corner.startsWith("s")}
                      class:right={corner.endsWith("e")}
                    ></span>
                  {/each}
                </span>{/if}
            </button>
          {/key}
          {#if hidden}<button class="primary reveal" onclick={() => (reveal = true)}>{t("显示封面")}</button>{/if}
        {:else}<small>{loading ? t("正在获取资料…") : key ? t("没有可用封面") : t("选择本地图片或关联作品")}</small>{/if}
      </div>
      <div class="ratios">
        {#each presets as n, i}<button
            disabled={!ready || saving}
            aria-pressed={mode === n}
            onclick={() => {
              mode = n;
              cx = cy = 0.5;
            }}>{labels[i]}</button
          >{/each}
      </div>
      {#if mode < 0}<label
          >{t("比例")}<input
            type="range"
            min=".3"
            max="3"
            step=".01"
            bind:value={free}
            disabled={saving}
          />{free.toFixed(2)}</label
        >{/if}
      <label
        >{t("缩放")}<input
          type="range"
          min="1"
          max="5"
          step=".01"
          bind:value={zoom}
          disabled={!ready || saving}
        />{Math.round(zoom * 100)}%</label
      >
      <div class="hint">
        <small>{t("拖动边角缩放，拖动框内移动")}</small><button class="quiet" disabled={!ready || saving || hidden || (mode === defaultMode && zoom === 1 && cx === 0.5 && cy === 0.5)} onclick={reset}
          >{t("重置")}</button
        >
      </div>
      {#if game}
        {@const upscaleMode = coverUpscaleMode(game.id)}
        <div class="upscale-row">
          <span>{t("封面超分辨率")}</span>
          <div class="ratios" role="group" aria-label={t("封面超分辨率")}>
            {#each upscaleModes as [value, label]}
              <button
                type="button"
                disabled={saving || cacheBusy}
                aria-pressed={upscaleMode === value}
                onclick={() => { cacheNotice = ""; setCoverUpscaleMode(game.id, value); }}>{t(label)}</button
              >
            {/each}
          </div>
        </div>
        <div class="cache-tools">
          {#if cacheReadFailed}
            <button class="quiet" disabled={saving || cacheBusy} onclick={() => cacheAction("measure")}>{t("重新计算大小")}</button>
          {:else}
            <button class="quiet" disabled={saving || cacheBusy || !cacheBytes}
              onclick={() => cacheAction("clear")}>{t("清理超分缓存")} · {cacheBytes === undefined ? "…" : storageSize(cacheBytes)}</button>
          {/if}
          <button class="quiet" disabled={saving || cacheBusy || !coverPlan(upscaleMode) || !canRebuild}
            onclick={() => cacheAction("rebuild")}>{t("重新超分")}</button>
        </div>
        <div class="cache-info" role="status">{cacheBusy ? t("处理中…") : cacheReadFailed ? t("无法管理封面缓存，请重试。") : cacheNotice ||
          (!canRebuild ? t("请先保存图片，再重新超分。") : !coverPlan(upscaleMode) ? t("选择“超分”可重新处理已保存的图片。") :
          (slot === "immersive" ? t("重新处理已保存的沉浸主图，清理时保留共享缓存。") : t("重新处理已保存的封面，清理时保留共享缓存。")))}</div>
      {/if}
    </section>
    <section class="options">
      <input
        hidden
        type="file"
        accept="image/jpeg,image/png,image/webp"
        bind:this={input}
        onchange={() => local(input.files?.[0])}
      />
      <button class="upload" disabled={saving} onclick={() => input.click()}>＋ {t("上传本地封面")}</button>
      <div class="ratios filter-tabs" role="group" aria-label={t("素材来源")}>
        {#each choiceTabs as [value, label]}
          <button
            type="button"
            aria-pressed={tab === value}
            disabled={saving}
            onclick={() => {
              tab = value;
              shownCount = batchSize;
            }}>{t(label)}</button
          >
        {/each}
      </div>
      <div class="choices">
        {#each pagedChoices as c (c.image.thumbnail + c.kind + (c.work?.source ?? "") + (c.localShot ?? ""))}
          {@const masked = prefs.blurAdult && c.image.sexual >= 1}
          {@const thumbPreview = masked ? thumbHashDataUrl(c.thumbhash) : null}
          <button
            class="option"
            aria-pressed={choice === c}
            disabled={saving}
            onclick={() => pick(c)}
            title={c.title}
          >
            <span class="thumb"
              >{#if masked}
                {#if thumbPreview}<img alt="" src={thumbPreview} class="blur" />{:else}<span class="masked-thumb" aria-hidden="true"><Icon name="eye-off" size={16} /></span>{/if}
              {:else}<img
                  loading="lazy"
                  decoding="async"
                  alt=""
                  referrerpolicy="no-referrer"
                  src={c.image.thumbnail}
                />{/if}</span
            >
            <strong
              >{c.kind === "banner"
                ? c.origin === "steam"
                  ? c.title
                  : t("横幅")
                : c.kind === "cg"
                  ? screenshotLabel(c)
                  : c.kind === "screenshot"
                    ? t("本地截图")
                    : c.release
                      ? c.kind === "dig"
                        ? t("数字版")
                        : t("包装正面")
                      : c.title}</strong
            >
            {#if c.dims}<small>{c.dims.join(" × ")}</small>{/if}
            {#if c.release}<small>{c.release.startsWith("preview-") ? t("预览") : c.release}</small>{/if}
          </button>
        {:else}
          <small class="empty-tab">{loading || loadingExtras ? t("正在获取资料…") : t("暂无此类素材")}</small>
        {/each}
      </div>
      {#if loading || loadingExtras}<small role="status">{t("正在获取资料…")}</small>
      {:else if hasMoreLocal || (vn && more && (tab === "all" || tab === "cover" || tab === "wide"))}<button class="quiet" onclick={showMore}>{loadError ? t("重试") : t("加载更多")}</button>{/if}
      {#if loadError}<small role="alert">{loadError}</small>{/if}
    </section>
  </div>
  {#if error}<div class="error" role="alert">{error}</div>{/if}
  <footer>
      {#if slot === "cover" && game?.customCover}<button class="quiet" disabled={saving || cacheBusy} onclick={() => save(null)}
        >{t("恢复默认封面")}</button
      >{:else if slot === "immersive" && game?.immersiveCover}<button class="quiet" disabled={saving || cacheBusy} onclick={() => save(null)}
        >{t("恢复默认沉浸主图")}</button
      >{/if}
    <button
      class="primary"
      onclick={() => choice && save(choice)}
      disabled={!ready || saving || cacheBusy || hidden || !choice}
      >{saving ? t("保存中…") : game ? (slot === "immersive" ? t("保存沉浸主图") : t("保存封面")) : t("使用此封面")}</button
    >
  </footer>
</dialog>

<style>
  dialog {
    width: min(846px, calc(100vw - 28px));
    max-width: none;
    max-height: calc(100dvh - 32px - var(--safe-top) - var(--safe-bottom));
    background: var(--pop);
    color: var(--fg);
    padding: 0;
    border: 0;
    border-radius: min(26px, var(--dialog-radius));
    box-shadow: var(--dialog-shadow);
    overflow: hidden;
    font-size: 14px;
    margin: auto;
  }
  dialog[open] {
    display: flex;
    flex-direction: column;
  }
  dialog::backdrop {
    background: var(--scrim);
  }
  header,
  footer,
  .hint,
  label {
    display: flex;
    align-items: center;
    gap: 12px;
    justify-content: space-between;
  }
  header,
  footer {
    padding: 16px 22px;
    flex: none;
  }
  header > div {
    min-width: 0;
  }
  h2 {
    font-size: 18px;
    margin: 0 0 3px;
  }
  small,
  strong {
    display: block;
    font-size: 12px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  small {
    color: var(--fg2);
  }
  footer {
    border-top: 1px solid var(--line);
  }
  footer .primary {
    margin-left: auto;
  }
  .body {
    padding: 0 22px 18px;
    display: grid;
    grid-template-columns: 1.15fr 1fr;
    gap: 22px;
    overflow: auto;
    min-height: 0;
  }
  section {
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .stage {
    height: clamp(180px, 38dvh, 366px);
    background: var(--field);
    border-radius: 16px;
    padding: 10px;
    box-sizing: border-box;
    overflow: hidden;
    position: relative;
    display: grid;
    place-items: center;
    flex: none;
  }
  .picture {
    padding: 0;
    position: relative;
    overflow: visible;
    touch-action: none;
    cursor: move;
    user-select: none;
    width: min(100%, calc((clamp(180px, 38dvh, 366px) - 20px) * var(--aspect)));
    aspect-ratio: var(--aspect);
    border: none;
    background: none;
  }
  .media {
    position: absolute;
    inset: 0;
    overflow: hidden;
    display: block;
    pointer-events: none;
  }
  .media img {
    width: 100%;
    height: 100%;
    display: block;
    pointer-events: none;
    transition: filter 0.24s ease, transform 0.24s ease;
  }
  .mask {
    position: absolute;
    box-sizing: border-box;
    box-shadow: 0 0 0 700px #040811a6;
    pointer-events: none;
  }
  .blur {
    filter: blur(16px);
    transform: scale(1.15);
  }
  .masked-stage,
  .masked-thumb {
    width: 100%;
    height: 100%;
    display: grid;
    place-items: center;
    background: var(--field);
    color: var(--fg3);
  }
  .reveal {
    position: absolute;
  }
  .frame {
    position: absolute;
    box-sizing: border-box;
    inset: auto;
    border: 2px solid #fffe;
  }
  .edge {
    position: absolute;
    display: flex;
    align-items: center;
    justify-content: center;
  }
  .edge::after {
    content: "";
    background: white;
    border-radius: 3px;
    box-shadow: 0 1px 3px #0007;
  }
  .edge[data-handle="n"],
  .edge[data-handle="s"] {
    left: 0;
    right: 0;
    height: 18px;
    cursor: ns-resize;
  }
  .edge[data-handle="n"] {
    top: -8px;
  }
  .edge[data-handle="s"] {
    bottom: -8px;
  }
  .edge[data-handle="n"]::after,
  .edge[data-handle="s"]::after {
    width: min(24px, 28%);
    height: 5px;
  }
  .edge[data-handle="w"],
  .edge[data-handle="e"] {
    top: 0;
    bottom: 0;
    width: 18px;
    cursor: ew-resize;
  }
  .edge[data-handle="w"] {
    left: -8px;
  }
  .edge[data-handle="e"] {
    right: -8px;
  }
  .edge[data-handle="w"]::after,
  .edge[data-handle="e"]::after {
    width: 5px;
    height: min(24px, 28%);
  }
  .edge:hover::after {
    background: var(--accent);
  }
  .handle {
    position: absolute;
    display: block;
    top: -5px;
    left: -5px;
    width: min(28px, 30%);
    height: min(28px, 30%);
    cursor: nwse-resize;
  }
  .handle.bottom {
    top: auto;
    bottom: -5px;
    transform: scaleY(-1);
    cursor: nesw-resize;
  }
  .handle.right {
    left: auto;
    right: -5px;
    transform: scaleX(-1);
    cursor: nesw-resize;
  }
  .handle.bottom.right {
    transform: scale(-1);
    cursor: nwse-resize;
  }
  .handle::after {
    content: "";
    position: absolute;
    inset: 4px auto auto 4px;
    width: min(12px, 45%);
    height: min(12px, 45%);
    border: solid white;
    border-width: 4px 0 0 4px;
    filter: drop-shadow(0 1px 2px #0009);
  }
  .picture:active .frame,
  .picture:focus-visible .frame {
    background-image:
      linear-gradient(to right, #fff9 1px, transparent 1px), linear-gradient(#fff9 1px, transparent 1px);
    background-size: 33.333% 33.333%;
  }
  .ratios {
    display: flex;
    background: var(--field);
    border-radius: 18px;
    padding: 3px;
  }
  .ratios button,
  .upload {
    border: 0;
    background: none;
    font: inherit;
    font-size: 12.5px;
    color: var(--fg);
    border-radius: 18px;
    padding: 8px 6px;
    flex: 1 0 auto;
    white-space: nowrap;
    cursor: pointer;
  }
  .ratios button[aria-pressed="true"] {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .cache-tools {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 4px;
    flex-wrap: wrap;
  }
  .cache-tools .quiet {
    color: var(--accent);
    font-size: 13px;
    min-height: 38px;
    padding: 4px;
    white-space: normal;
  }
  .cache-tools .quiet:disabled { color: var(--fg3); cursor: default; background: none; }
  .hint .quiet { flex: none; white-space: nowrap; }
  @media (max-width: 680px) {
    .cache-tools .quiet { min-height: 44px; }
    .cache-tools { margin-block: -4px; }
  }
  .cache-info {
    font-size: 12px;
    line-height: 1.5;
    color: var(--fg2);
    margin-top: -6px;
  }
  .upscale-row {
    flex-wrap: wrap;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    font-size: 13px;
  }
  .upscale-row .ratios {
    flex: 0 0 auto;
    min-width: 174px;
  }
  .upscale-row .ratios button {
    padding: 6px 10px;
    white-space: nowrap;
  }
  .slot-switch {
    flex: 0 0 auto;
    min-width: 152px;
    margin-left: auto;
  }
  .slot-switch button {
    padding: 6px 12px;
    white-space: nowrap;
  }
  .filter-tabs {
    flex: none;
    overflow-x: auto;
  }
  .filter-tabs button {
    padding: 6px 4px;
    font-size: 12px;
    white-space: nowrap;
  }
  .empty-tab {
    grid-column: 1 / -1;
    padding: 14px 4px;
    text-align: center;
  }
  label {
    font-size: 13px;
    font-variant-numeric: tabular-nums;
  }
  input[type="range"] {
    flex: 1;
    min-width: 0;
    accent-color: var(--accent);
  }
  .options {
    overflow: auto;
    max-height: calc(clamp(180px, 38dvh, 366px) + 156px);
  }
  .upload {
    color: var(--accent);
    background: var(--sel);
    font-weight: 600;
    flex: none;
    padding: 11px;
  }
  .choices {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(92px, 1fr));
    gap: 8px;
  }
  .option {
    background: none;
    border: 2px solid transparent;
    border-radius: 12px;
    color: var(--fg);
    padding: 5px;
    cursor: pointer;
    min-width: 0;
  }
  .option:hover,
  .upload:hover {
    background: var(--hover);
  }
  .option[aria-pressed="true"] {
    border-color: var(--accent);
    background: var(--sel);
  }
  .thumb {
    display: grid;
    height: 96px;
    border-radius: 7px;
    overflow: hidden;
    background: var(--field);
    margin-bottom: 6px;
  }
  .thumb img {
    width: 100%;
    height: 96px;
    object-fit: contain;
  }
  .error,
  [role="alert"] {
    color: var(--danger);
    padding: 6px 20px;
    font-size: 12px;
    overflow-wrap: anywhere;
    white-space: normal;
  }
  @media (max-width: 680px) {
    .body {
      display: flex;
      flex-direction: column;
      padding: 0 14px 14px;
      gap: 10px;
    }
    .choices {
      display: flex;
      overflow-x: auto;
    }
    .option {
      flex: none;
      width: 102px;
    }
    section {
      flex: none;
      gap: 8px;
    }
    .options {
      order: -1;
      overflow: visible;
      max-height: none;
    }
    .thumb,
    .thumb img {
      height: 58px;
    }
    .stage {
      height: clamp(154px, 24dvh, 250px);
    }
    .picture {
      width: min(100%, calc((clamp(154px, 24dvh, 250px) - 20px) * var(--aspect)));
    }
    header,
    footer {
      padding: 12px 14px;
    }
    .ratios button {
      font-size: 12px;
    }
  }
  @media (max-width: 400px) {
    header { flex-wrap: wrap; gap: 6px; }
    header > div:first-child { flex: 1; }
    .slot-switch { order: 1; flex-basis: 100%; box-sizing: border-box; }
    .filter-tabs { display: grid; grid-template-columns: 1fr 1fr; }
    .filter-tabs button { white-space: normal; overflow-wrap: anywhere; }
  }
</style>
