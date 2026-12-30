import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { EASE, MOTION } from "./motion.ts";

const src = new URL("../", import.meta.url);
const read = (path: string) => readFileSync(new URL(path, src), "utf8");

test("CSS and script motion tokens agree", () => {
  const css = read("themes.css");
  const tokens = (prefix: string) =>
    Object.fromEntries([...css.matchAll(new RegExp(`--${prefix}-(\\w+): ([^;]+);`, "g"))].map((m) => [m[1], m[2]]));
  assert.deepEqual(tokens("motion"), Object.fromEntries(Object.entries(MOTION).map(([k, v]) => [k, `${v}ms`])));
  assert.deepEqual(tokens("ease"), { ...EASE });
});

test("curves come from the motion tokens", () => {
  // Platform page transitions, the in-game radial menu and Immersive's beams
  // follow their own curves.
  const own = new Set(["themes.css", "app.css", "components/QuickRadial.svelte", "components/ImmersiveLibrary.svelte"]);
  const stray = readdirSync(src, { recursive: true })
    .map((path) => String(path).replaceAll("\\", "/"))
    .filter((path) => /\.(svelte|css)$/.test(path) && !own.has(path) && read(path).includes("cubic-bezier("));
  assert.deepEqual(stray, []);
});

// spec: IOS-APP-8
test("empty covers deal once and stay settled during page transitions", () => {
  const stack = read("components/EmptyStack.svelte");
  assert.match(stack, /<script [^>]*module[^>]*>\s*let dealt = false;/);
  assert.match(stack, /const animate = !dealt && document.documentElement.dataset.motion === undefined;/);
  assert.match(stack, /onMount\(\(\) => \{ dealt = true; \}\)/);
  assert.match(stack, /class:animate/);
  assert.match(stack, /\.scenes\.animate \.ghost-card \{ animation: deal /);
});
