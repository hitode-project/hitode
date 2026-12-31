import { locale } from "./i18n.svelte";
import type { Novel, Work } from "./host";
import type { Game } from "./types";

// Fake library for the browser preview (`pnpm dev`); in the app the library
// comes from the Rust side.

export const PREVIEW_IMPORTS = "~/Hitode/imports";
const DAY = 86_400_000;
const now = Date.now();

interface Seed {
  title?: string;
  path?: string;
  cover: string;
  /** Days since last played; null if never started. */
  last: number | null;
  hours: number;
  sessions?: number;
  favorite?: boolean;
  nsfw?: boolean;
  offline?: Game["offline"];
  external?: boolean;
  root?: string;
}

// Neutral sample entries with plain covers.
const seeds: Seed[] = [
  { cover: "cv1 scene1", last: 1, hours: 12.5, sessions: 9, favorite: true, external: true, path: `${PREVIEW_IMPORTS}/star-island/main` },
  { cover: "cv2 scene4", last: 3, hours: 31, sessions: 22, favorite: true, external: true, path: `${PREVIEW_IMPORTS}/star-island/after-story` },
  { cover: "cv3 scene2", last: 7, hours: 8, sessions: 6, path: `${PREVIEW_IMPORTS}/sample-3` },
  { cover: "cv4 scene6", last: 14, hours: 46, sessions: 31, favorite: true, path: "~/Games/sample-4" },
  { cover: "cv5 scene3", last: 30, hours: 3, sessions: 2 },
  { cover: "cv6 scene5", last: null, hours: 0, nsfw: true },
  { cover: "cv7 scene2", last: null, hours: 0 },
  { cover: "cv8 scene1", last: null, hours: 0, offline: "disk", external: true, root: "/Volumes/外置硬盘/Games" },
  { cover: "cv9 scene6", last: null, hours: 0 },
  { cover: "cv10 scene3", last: null, hours: 0, offline: "missing", root: "~/ADV" },
  { cover: "cv11 scene5", last: null, hours: 0 },
  { cover: "cv12 scene4", last: null, hours: 0 },
];

/** Introductions of the invented works behind the sample entries, by seed. */
const STORIES: Record<number, { en?: string; zh?: string; ja?: string; bangumi?: string }> = {
  1: {
    en: "A ferry leaves [url=/c1]Mio[/url] on an island where every lamp is lit by hand. She came for three days, to sell a house she has never seen.\n\nThe keys do not fit, the neighbors know her name, and someone has kept her room ready since before she was born.\n\n[spoiler]The lamps are counting down.[/spoiler]\n\n[From the sample library]",
    zh: "渡船把澪留在了一座小岛上，这里的每一盏灯都要亲手点亮。她只打算待三天，卖掉一栋从未见过的房子。\n\n可是钥匙对不上锁，邻居们都叫得出她的名字，还有人从她出生之前起，就一直为她留着一间房。\n\n白天，岛上的人教她修灯、晒网、辨认潮水的声音；到了夜里，沿海的灯一盏接一盏亮起来，像是在等什么人回家。澪渐渐发现，每盏灯底下都刻着一个日期，而最靠近码头的那一盏，刻的正是她到来的那一天。\n\n负责点灯的少女说，灯不是为了照路，是为了让海记得。旧书店的老人说，灯灭了也没关系，只要有人还愿意再点一次。\n\n三天过去了，渡船没有来。澪把行李重新放回那间屋子，第一次自己点亮了门前的灯。",
    ja: "渡し船は澪を小さな島に残していった。そこでは、どの灯りも人の手でともされる。",
  },
  2: { en: "One year after the last lamp went out, the island opens a school with four pupils and no teacher.", zh: "最后一盏灯熄灭的一年后，岛上开了一所学校：四个学生，没有老师。" },
  3: { zh: "放学后的天文台只剩一架修不好的望远镜，和一个坚持说自己来自昨天的转学生。" },
  4: { en: "A courier in a city without letters is handed an envelope addressed to herself.\n\nThe sender is her, ten years older.", ja: "手紙のない街で、配達人は自分宛ての封筒を受け取る。差出人は、十年後の自分だった。" },
  5: { en: "Two rival bakeries share one oven." },
  7: { bangumi: "山脚下的旧车站每天只停一班列车。站长请了一位不会说谎的少年来写站内广播，从此乘客们总能听到自己最想听、也最怕听到的那句话。" },
};

/** Ids far above real ones, so a sample never points at someone's work. */
function sampleWork(n: number, title: string): { vndb: Novel | null; works: Work[] } {
  const story = STORIES[n];
  if (!story) return { vndb: null, works: [] };
  const entry = { title, translated: null, aliases: [], released: null, developers: [], image: null };
  if (story.bangumi)
    return { vndb: null, works: [{ ...entry, source: "bangumi", id: `${9900000 + n}`, intros: [{ lang: "zh", text: story.bangumi }] }] };
  const id = `v${9900000 + n}`;
  const intros = (["zh", "ja"] as const).flatMap((lang) => (story[lang] ? [{ lang: lang === "zh" ? "zh-Hans" : lang, text: story[lang] }] : []));
  return {
    vndb: { id, title, alttitle: null, aliases: [], released: null, description: story.en ?? null, developers: [], image: null },
    works: intros.length ? [{ ...entry, source: "nextmoe", id: `${9900000 + n}`, intros, vndb: id }] : [],
  };
}

function sampleTitle(n: number): string {
  const language = locale();
  return language === "zh" ? `示例游戏 ${n}` : language === "ja" ? `サンプルゲーム ${n}` : `Sample Game ${n}`;
}

/** Deterministic pseudo-random daily minutes ending on the last-played day. */
function daily(index: number, last: number | null): number[] {
  let seed = index * 7919 + 17;
  const rnd = () => {
    seed = (seed * 9301 + 49297) % 233280;
    return seed / 233280;
  };
  return Array.from({ length: 30 }, (_, day) => {
    const ago = 29 - day;
    if (last === null || ago < last) return 0;
    if (ago === last) return Math.round(60 + rnd() * 110);
    return rnd() < 0.4 ? Math.round(20 + rnd() * 150) : 0;
  });
}

export function fakeLibrary(): Game[] {
  return seeds.map((s, i) => fakeGame(s, i));
}

export function fakeRecords(): Game[] {
  return [
    {
      ...fakeGame(
        { cover: "cv6 scene5", last: 5, hours: 24.5, sessions: 14, title: sampleTitle(13) },
        101,
      ),
      id: "removed-game-demo",
      path: "",
      offline: null,
      archived: true,
      archivedAt: now - 4 * DAY,
    },
    {
      ...fakeGame(
        { cover: "cv11 scene5", last: 90, hours: 38, sessions: 0, title: sampleTitle(14) },
        102,
      ),
      id: "r2",
      path: "",
      offline: null,
      archived: true,
      archivedAt: now - 60 * DAY,
    },
  ];
}

function fakeGame(s: Seed, i: number): Game {
  const days = daily(i, s.last);
  // The total covers at least the last 30 days.
  const recent = days.reduce((sum, minutes) => sum + minutes, 0);
  const title = s.title ?? sampleTitle(i + 1);
  return {
    id: `g${i + 1}`,
    title,
    brand: "",
    year: 0,
    cover: s.cover,
    ...sampleWork(i + 1, title),
    codepage: 932,
    path: s.path ?? `${s.root ?? "~/Games"}/${title}`,
    exe: "Game.exe",
    lastPlayed: s.last === null ? null : now - s.last * DAY,
    playMinutes: Math.max(Math.round(s.hours * 60), recent),
    favorite: s.favorite ?? false,
    nsfw: s.nsfw ?? false,
    offline: s.offline ?? null,
    external: s.external ?? false,
    daily: days,
    sessions30: s.sessions ?? 0,
    history: {},
    lastSummary: null,
  };
}
