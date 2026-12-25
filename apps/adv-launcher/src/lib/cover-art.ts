import { prefs } from "./prefs.svelte";
import { call, inTauri } from "./bridge";
import type { Game } from "./types";
import type { LibraryGame, Novel, Work } from "./host";
import { library } from "./library.svelte";
import { previewNovels } from "./fake-import";
import { t } from "./i18n.svelte";
import { automaticSources, SOURCES, sourceOrder, workFacts } from "./metadata";
import { coverQuery, cropBox, type Crop } from "./cover-crop";

export type CoverSlot = "cover" | "immersive";

export type Choice = {
  image: NonNullable<Novel["image"]>;
  release?: string;
  /** VNDB screenshot identifier when `kind === "cg"` from VNDB. */
  screenshot?: string;
  /** Local in-game screenshot filename when `kind === "screenshot"`. */
  localShot?: string;
  /** The entry of another source that has this picture; VNDB without one. */
  work?: Pick<Work, "source" | "id">;
  /** Upstream mirror origin reported by a source (e.g. `"vndb"` inside NextMoe). */
  origin?: string;
  /** Content or perceptual hash reported by a source for cross-item deduplication. */
  hash?: string;
  /** Compact base64 ThumbHash for zero-network blurred previews before downloading. */
  thumbhash?: string;
  kind: "main" | "banner" | "cg" | "dig" | "pkgfront" | "screenshot" | "local" | "current";
  title: string;
  dims?: [number, number];
  original?: string;
};
export type GameScreenshot = { name: string; width: number; height: number; modified: number };
type Choices = { results: Choice[]; more: boolean };
export type CoverDraft = { choice: Choice; box: Crop; ratio: number; mode: number; zoom: number };
export type Candidates = { results: Novel[]; more: boolean };

export async function searchNovels(query: string, page = 1): Promise<Candidates> {
  if (!inTauri) return { results: previewNovels(query), more: false };
  return call<Candidates>("vndb_search", { query, page }, { results: [], more: false });
}

export async function decodeImage(src: string) {
  const image = new Image();
  image.src = src;
  await image.decode();
  if (!image.naturalWidth || !image.naturalHeight || image.naturalWidth * image.naturalHeight > 48_000_000)
    throw Error(t("图片过大或无法读取"));
  return image;
}

const limit = 2 * 1024 * 1024;
function render(image: HTMLImageElement, box: Crop, maxEdge: number) {
  const w = box.w * image.naturalWidth,
    h = box.h * image.naturalHeight;
  const scale = Math.min(1, maxEdge / Math.max(w, h));
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(w * scale));
  canvas.height = Math.max(1, Math.round(h * scale));
  const context = canvas.getContext("2d");
  if (!context) throw Error(t("图片过大或无法读取"));
  context.imageSmoothingQuality = "high";
  context.drawImage(
    image,
    box.x * image.naturalWidth,
    box.y * image.naturalHeight,
    w,
    h,
    0,
    0,
    canvas.width,
    canvas.height,
  );
  return canvas;
}

/** The cover and widescreen banner of every linked source beside VNDB, the preferred first. */
export function workCovers(game: Pick<Game, "works">): Choice[] {
  const order = sourceOrder(prefs.sourceOrder, "");
  return [...(game.works ?? [])]
    .sort((a, b) => order.indexOf(a.source) - order.indexOf(b.source))
    .flatMap((w) => {
      const { source, id, image } = w;
      const bannerImg = w.banner_image ?? w.bannerImage;
      const list: Choice[] = [];
      if (bannerImg) {
        list.push({
          kind: "banner",
          title: `${SOURCES[source].name} Banner`,
          image: bannerImg,
          work: { source, id },
        });
      }
      if (image) {
        list.push({ kind: "main", title: SOURCES[source].name, image, work: { source, id } });
      }
      return list;
    });
}

export async function vndbScreenshots(vn: Novel): Promise<Choice[]> {
  if (!inTauri) return [];
  const rows = await call<
    { id: string; title: string; dims: [number, number]; image: NonNullable<Novel["image"]>; original?: string }[]
  >("vndb_screenshots", { vn: vn.id }, []);
  return rows.map((row) => ({
    kind: "cg",
    title: row.title,
    screenshot: row.id,
    dims: row.dims,
    image: row.image,
    ...(row.original ? { original: row.original } : {}),
  }));
}

export async function workArtworks(
  source: Work["source"],
  workId?: string,
  vndbId?: string,
): Promise<Choice[]> {
  if (!inTauri) return [];
  const res = await call<{
    work_id: string;
    items: {
      id: string;
      kind: string;
      title: string;
      origin?: string;
      hash?: string;
      thumbhash?: string;
      dims?: [number, number];
      image: NonNullable<Novel["image"]>;
      original?: string;
    }[];
  }>(
    "metadata_artworks",
    { source, work: workId ?? null, vndb: vndbId ?? null },
    { work_id: "", items: [] },
  );
  if (!res.work_id) return [];
  const work = { source, id: res.work_id };
  return res.items.map((row) => ({
    kind: (row.kind === "banner" || row.kind === "cg" || row.kind === "pkgfront" || row.kind === "dig"
      ? row.kind
      : "main") as Choice["kind"],
    title: row.title,
    ...(row.origin ? { origin: row.origin } : {}),
    ...(row.hash ? { hash: row.hash } : {}),
    ...(row.thumbhash ? { thumbhash: row.thumbhash } : {}),
    ...(row.dims ? { dims: row.dims } : {}),
    ...(row.original ? { original: row.original } : {}),
    image: row.image,
    work,
  }));
}

export async function gameScreenshots(gameId: string): Promise<GameScreenshot[]> {
  if (!inTauri || !gameId) return [];
  return call<GameScreenshot[]>("list_game_screenshots", { gameId }, []);
}

export async function readGameScreenshot(gameId: string, name: string, maxEdge?: number): Promise<string> {
  if (!inTauri) return "";
  return call<string>("read_game_screenshot", { gameId, name, maxEdge: maxEdge ?? null }, "");
}

export async function versions(vn: Novel, page: number): Promise<Choices> {
  if (inTauri) return call<Choices>("vndb_covers", { vn: vn.id, page }, { results: [], more: false });
  // Render alternate layouts from the same local sample without contacting VNDB.
  const src = vn.cover || vn.image?.thumbnail;
  if (!src) return { results: [], more: false };
  const image = await decodeImage(src);
  try {
    const results: Choice[] = [16 / 9, 1, 5 / 7].map((ratio, i) => {
      const crop = cropBox(image.naturalWidth / image.naturalHeight, ratio, 1, 0.5, 0.5);
      const canvas = render(image, crop, 2400);
      const thumb = render(image, crop, 220);
      try {
        return {
          image: { thumbnail: thumb.toDataURL("image/jpeg", 0.7), sexual: vn.image?.sexual ?? 0 },
          original: canvas.toDataURL("image/jpeg", 0.96),
          dims: [canvas.width, canvas.height] as [number, number],
          title: vn.title,
          kind: i === 0 ? "dig" : "pkgfront",
          release: "preview-" + i,
        };
      } finally {
        canvas.width = canvas.height = 0;
        thumb.width = thumb.height = 0;
      }
    });
    return { results, more: false };
  } finally {
    image.src = "";
  }
}

async function source(game: Pick<Game, "id" | "vndb">, choice: Choice, slot: CoverSlot = "cover") {
  if (choice.original) return choice.original;
  if (!inTauri) return choice.kind === "main" && !choice.work ? game.vndb?.cover || choice.image.thumbnail : choice.image.thumbnail;
  if (choice.kind === "current") {
    return call("cover_current", { id: game.id, slot, url: choice.image.thumbnail }, "");
  }
  if (choice.kind === "screenshot" && choice.localShot) {
    return readGameScreenshot(game.id, choice.localShot);
  }
  if (choice.work) {
    const { source, id } = choice.work;
    return call(
      "metadata_cover_source",
      { source, work: id, thumbnail: choice.image.thumbnail, kind: choice.kind, quality: prefs.coverQuality },
      "",
    );
  }
  return call(
    "vndb_cover_source",
    {
      vn: game.vndb?.id,
      release: choice.release ?? null,
      screenshot: choice.screenshot ?? null,
      thumbnail: choice.image.thumbnail,
      quality: prefs.coverQuality,
    },
    "",
  );
}

const previewSourceCache = new WeakMap<Choice, Promise<string>>();

/**
 * Resolves the full-resolution source URL/data-URI for the single currently
 * selected candidate in the crop stage while keeping grid tiles on thumbnails.
 */
export function previewCoverSource(
  game: Pick<Game, "id" | "vndb">,
  choice: Choice,
  slot: CoverSlot = "cover",
): Promise<string> {
  if (choice.original) return Promise.resolve(choice.original);
  if (choice.kind === "current" || choice.kind === "local") {
    return Promise.resolve(choice.image.thumbnail);
  }
  const hit = previewSourceCache.get(choice);
  if (hit) return hit;
  const pending = source(game, choice, slot)
    .then((src) => src || choice.image.thumbnail)
    .catch(() => choice.image.thumbnail);
  previewSourceCache.set(choice, pending);
  return pending;
}

function encodeBlob(canvas: HTMLCanvasElement, type: string) {
  return new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, type, 0.95));
}

function asDataUrl(blob: Blob) {
  return new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(blob);
  });
}

async function encode(game: Pick<Game, "id" | "vndb">, choice: Choice, box: Crop, slot: CoverSlot = "cover") {
  const original = await source(game, choice, slot);
  // The host already validated the remote bytes and their dimensions.
  if (
    inTauri &&
    box.w === 1 &&
    box.h === 1 &&
    choice.kind !== "local" &&
    choice.kind !== "current" &&
    choice.kind !== "screenshot"
  )
    return original;
  const image = await decodeImage(original);
  try {
    if (box.w === 1 && box.h === 1 && choice.kind !== "local" &&
        original.startsWith("data:image/") && original.length < (limit * 4) / 3) return original;

    // Encode asynchronously. Only the winning blob crosses the Base64 bridge.
    // Skip lossless PNG trial on >1.2 MP crops where 24-bit illustration PNGs
    // virtually always exceed the 2 MB cap and stall the main thread.
    const edge = Math.min(3840, Math.max(image.naturalWidth * box.w, image.naturalHeight * box.h));
    for (let size = edge; ; size = Math.floor(size * 0.75)) {
      const canvas = render(image, box, size);
      try {
        const types = canvas.width * canvas.height <= 1_200_000 ? ["image/png", "image/jpeg"] : ["image/jpeg"];
        for (const type of types) {
          const blob = await encodeBlob(canvas, type);
          if (blob && blob.size > 0 && blob.size <= limit) return await asDataUrl(blob);
        }
      } finally {
        canvas.width = canvas.height = 0;
      }
      if (size < 800) throw Error(t("图片过大或无法读取"));
    }
  } finally {
    image.src = "";
  }
}

export async function prepareCover(vndb: Novel, draft: CoverDraft) {
  const data = await encode({ id: "", vndb }, draft.choice, draft.box);
  return { data, adult: draft.choice.image.sexual >= 1 };
}

export async function changeCover(
  game: Game,
  choice: Choice | null,
  box: Crop,
  slot: CoverSlot = "cover",
) {
  if (slot === "cover" && !choice && game.vndb?.image && !game.vndb.cover && inTauri) return refreshCover(game, true);
  const data = choice ? await encode(game, choice, box, slot) : null;
  const adult = (choice?.image.sexual ?? 0) >= 1;
  if (inTauri) {
    const result = await call<LibraryGame | null>("cover_set", { id: game.id, data, adult, slot }, null);
    if (!result) throw Error(t("保存失败"));
    library.put(result);
  } else if (slot === "immersive") {
    game.immersiveCover = data;
    game.immersiveUrl = data ?? workFacts(game, prefs.sourceOrder).banner ?? game.coverUrl;
    game.nsfw ||= adult;
  } else {
    game.customCover = data;
    game.coverUrl = data ?? workFacts(game, prefs.sourceOrder).cover ?? game.vndb?.image?.thumbnail;
    game.immersiveUrl = game.immersiveCover ?? workFacts(game, prefs.sourceOrder).banner ?? game.coverUrl;
    game.nsfw ||= adult;
  }
  delete library.revealed[game.id];
}

export async function refreshCover(game: Game, replace: boolean) {
  if (!game.vndb) return;
  if (inTauri) {
    const entry = await call<LibraryGame | null>(
      "vndb_refresh_cover",
      { id: game.id, vn: coverQuery(game), replace, quality: prefs.coverQuality },
      null,
    );
    if (!entry) throw Error(t("保存失败"));
    library.put(entry);
    const extras = automaticSources(prefs);
    for (const source of extras) {
      const enriched = await call<LibraryGame | null>(
        "metadata_enrich",
        { id: game.id, sources: [source], quality: prefs.coverQuality },
        null,
      ).catch(() => null);
      if (enriched) library.put(enriched);
    }
  } else {
    await new Promise((resolve) => setTimeout(resolve, 180));
    const src = game.vndb.cover || game.vndb.image?.thumbnail;
    if (!src) throw Error(t("没有可用封面"));
    await decodeImage(src);
    game.customCover = null;
    game.coverUrl = src;
    game.immersiveUrl = game.immersiveCover ?? workFacts(game, prefs.sourceOrder).banner ?? src;
  }
  delete library.revealed[game.id];
}
