import assert from "node:assert/strict";
import test from "node:test";
import type { Novel, Work } from "./host";
import { automaticSources, characterCatalog, fromNovel, gameIntro, introKey, introductions, isTitleQuery, pickIntro, plainText, sourceOrder, vndbId, workFacts, workKey } from "./metadata.ts";

const novel = (id: string, description: string | null): Novel => ({
  id, title: "Hoshi no Minato", alttitle: "星の港", aliases: [], released: "2011-03-25", description, developers: [], image: null,
});
const work = (source: Work["source"], id: string, intros: Work["intros"], more: Partial<Work> = {}): Work => ({
  source, id, title: "星の港", translated: null, aliases: [], released: null, developers: [], image: null, intros, ...more,
});

// spec: HOST-VNDB-1
test("the introduction follows the launcher's language, then people before machines", () => {
  const vndb = novel("v1", "A harbor.");
  const nextmoe = work("nextmoe", "7", [{ lang: "ja", text: "港。" }, { lang: "zh-Hans", text: "机翻。", machine: true }, { lang: "en", text: "Harbor." }]);
  const bangumi = work("bangumi", "41", [{ lang: "zh", text: "港口。" }]);
  const pick = (locale: string, works: Work[]) => {
    const intro = gameIntro({ vndb, works }, locale);
    return intro && [intro.source, intro.text];
  };
  assert.deepEqual(pick("zh", [nextmoe, bangumi]), ["bangumi", "港口。"]);
  assert.deepEqual(pick("zh", [nextmoe]), ["nextmoe", "机翻。"]);
  assert.deepEqual(pick("en", [nextmoe, bangumi]), ["vndb", "A harbor."]);
  assert.deepEqual(pick("ja", [nextmoe, bangumi]), ["nextmoe", "港。"]);
  assert.deepEqual(pick("zh", []), ["vndb", "A harbor."]);
  assert.equal(gameIntro({ vndb: novel("v1", null), works: [] }, "zh"), null);
  assert.equal(gameIntro({}, "zh"), null);
  assert.equal(introductions({ vndb, works: [nextmoe, bangumi] }, "zh").length, 5);
  assert.equal(gameIntro({ works: [bangumi] }, "zh")!.url, "https://bgm.tv/subject/41");
  const all = introductions({ vndb, works: [nextmoe, bangumi] }, "zh");
  assert.equal(pickIntro(all, introKey(all[2]!))?.text, all[2]!.text);
  assert.equal(pickIntro(all, "vndb")?.source, "vndb");
  assert.equal(pickIntro(all, "missing:xx")?.source, all[0]!.source);
});

test("the player's order decides between sources in the same language", () => {
  const nextmoe = work("nextmoe", "7", [{ lang: "zh-Hans", text: "海港。" }]);
  const bangumi = work("bangumi", "41", [{ lang: "zh", text: "港口。" }]);
  const game = { vndb: novel("v1", "A harbor."), works: [nextmoe, bangumi] };
  assert.equal(gameIntro(game, "zh")!.source, "nextmoe");
  assert.equal(gameIntro(game, "zh", ["bangumi", "nextmoe", "vndb"])!.source, "bangumi");
  // An English text does not come before one the player reads.
  assert.equal(gameIntro(game, "zh", ["vndb", "bangumi", "nextmoe"])!.source, "bangumi");
  assert.deepEqual(automaticSources({ fetchNextmoe: true, fetchBangumi: true, sourceOrder: ["bangumi", "vndb", "nextmoe"] }), ["bangumi", "nextmoe"]);
  assert.deepEqual(sourceOrder(["bangumi", "bangumi", "gone" as "vndb"], "en"), ["bangumi", "vndb", "nextmoe"]);
  assert.deepEqual(sourceOrder("x" as unknown as null, "zh"), ["vndb", "nextmoe", "bangumi"]);
  const multi = {
    vndb: { ...novel("v1", null), cover: "vndb.jpg" },
    works: [
      work("nextmoe", "7", [], { cover: "nm.jpg", banner: "nm-b.jpg" }),
      work("bangumi", "41", [], { cover: "bgm.jpg" }),
    ],
  };
  assert.equal(workFacts(multi).cover, "vndb.jpg");
  assert.equal(workFacts(multi, ["bangumi", "nextmoe", "vndb"]).cover, "bgm.jpg");
  assert.equal(workFacts(multi, ["nextmoe", "vndb", "bangumi"]).cover, "nm.jpg");
});

// spec: HOST-VNDB-3
test("VNDB is the key of a work and another source stands in", () => {
  const alone = work("bangumi", "41", []);
  assert.equal(workKey({}), null);
  assert.deepEqual(workKey({ works: [alone] }), { source: "bangumi", id: "41" });
  assert.deepEqual(workKey({ works: [alone, work("nextmoe", "7", [], { vndb: "v1", bangumi: "41" })] }), { source: "vndb", id: "v1" });
  assert.deepEqual(workKey({ works: [alone, work("nextmoe", "7", [], { vndb: "v1" })] }), { source: "bangumi", id: "41" });
  assert.deepEqual(workKey({ works: [{ ...alone, vndb: "v2" }, work("nextmoe", "7", [], { vndb: "v1", bangumi: "41" })] }), { source: "bangumi", id: "41" });
  assert.deepEqual(workKey({ vndb: novel("v2", null), works: [alone] }), { source: "vndb", id: "v2" });
  const facts = workFacts({ works: [work("bangumi", "41", [], { released: "2011-03", developers: [{ name: "Soft" }], cover: "c" })] });
  assert.deepEqual(facts, { brand: "Soft", year: 2011, cover: "c" });
  assert.deepEqual([fromNovel(novel("v1", null)).title, fromNovel(novel("v1", null)).translated], ["星の港", "Hoshi no Minato"]);
});

// spec: HOST-VNDB-5
test("allowing VNDB allows no other source", () => {
  const earlier = { fetchVndb: true, vndbAsked: true };
  assert.deepEqual(automaticSources(earlier), []);
  assert.deepEqual(automaticSources({ ...earlier, fetchBangumi: true }), ["bangumi"]);
  assert.deepEqual(automaticSources({ fetchNextmoe: true, fetchBangumi: true }), ["nextmoe", "bangumi"]);
});

test("introductions lose their markup and spoilers but keep their paragraphs", () => {
  assert.deepEqual(plainText("[url=/c1]Mio[/url] [b]waits[/b].\r\n\r\n\r\n[spoiler]She leaves.[/spoiler]\r\nEnd.\n\n[From [url=https://example.org]A Store[/url]]"), {
    text: "Mio waits.\n\nEnd.", credit: "From A Store",
  });
  assert.equal(plainText("Open [spoiler]never closed").text, "Open");
  assert.equal(plainText("一行\\\n二行 [澪](/c72) ||秘密||**重点**").text, "一行\n二行 澪 重点");
  assert.equal(plainText("　段落一\n\n　段落二[mask]剧透[/mask]\nhttps://example.org/a").text, "段落一\n\n段落二");
  assert.equal(plainText("He wrote [to nobody]").text, "He wrote [to nobody]");
  assert.equal(plainText("5 \\* 3 <b>x</b><br>y").text, "5 * 3 x\ny");
});

// spec: HOST-VNDB-1
test("vndbId and characterCatalog unify catalog selection across languages and priority order", () => {
  const vn = novel("v17", null);
  const nextmoe = work("nextmoe", "77", [], { vndb: "v17" });
  const bangumi = work("bangumi", "42", []);
  assert.equal(vndbId(null), null);
  assert.equal(vndbId({ works: [bangumi] }), null);
  assert.equal(vndbId({ works: [nextmoe] }), "v17");
  assert.equal(vndbId({ vndb: vn }), "v17");

  // English imports character romanizations from VNDB whenever a verified VNDB ID is known.
  assert.deepEqual(characterCatalog({ works: [nextmoe] }, "en"), { source: "vndb", work: "v17" });
  assert.equal(characterCatalog({ works: [bangumi] }, "en"), undefined);

  // Chinese respects sourceOrder across linked NextMoe / Bangumi works and falls back to NextMoe by VNDB ref.
  assert.deepEqual(characterCatalog({ vndb: vn }, "zh-CN"), { source: "nextmoe", work: "v17" });
  assert.deepEqual(characterCatalog({ vndb: vn, works: [nextmoe, bangumi] }, "zh-Hans"), { source: "nextmoe", work: "77" });
  assert.deepEqual(
    characterCatalog({ vndb: vn, works: [nextmoe, bangumi] }, "zh-Hans", ["bangumi", "nextmoe", "vndb"]),
    { source: "bangumi", work: "42" },
  );
  assert.deepEqual(characterCatalog({ works: [bangumi] }, "zh-TW"), { source: "bangumi", work: "42" });
  assert.equal(characterCatalog({ vndb: vn }, "ja"), undefined);

  assert.equal(isTitleQuery("bangumi", "星の港"), true);
  assert.equal(isTitleQuery("bangumi", "42"), false);
  assert.equal(isTitleQuery("bangumi", "https://bgm.tv/subject/42"), false);
  assert.equal(isTitleQuery("vndb", "v17"), false);
  assert.equal(isTitleQuery("vndb", "Ever17"), true);
});
