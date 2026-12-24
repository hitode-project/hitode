import assert from "node:assert/strict";
import test from "node:test";
import {
  effectiveCoverFilter,
  isLocalCoverUrl,
  MANUAL_FALLBACK_FILTER,
  needsCoverUpscale,
  resolveCoverUpscale,
} from "./cover-upscale-policy.ts";

test("cover filter inherits global upscaling by default and allows independent overrides", () => {
  assert.equal(effectiveCoverFilter("inherit", "off"), "off");
  assert.equal(effectiveCoverFilter("inherit", "k7"), "k7");
  assert.equal(effectiveCoverFilter("artcnn", "off"), "artcnn");
  assert.equal(effectiveCoverFilter("off", "anime4k"), "off");
});

test("per-cover manual override forces upscaling or opts out independently of auto policy", () => {
  assert.equal(resolveCoverUpscale("auto", "inherit", "off", "1080p"), null);
  assert.deepEqual(resolveCoverUpscale("auto", "inherit", "anime4k", "1080p"), {
    filter: "anime4k",
    threshold: "1080p",
  });
  assert.deepEqual(resolveCoverUpscale("auto", "k7", "off", "720p"), {
    filter: "k7",
    threshold: "720p",
  });
  assert.equal(resolveCoverUpscale("off", "artcnn", "artcnn", "all"), null);
  assert.deepEqual(resolveCoverUpscale("on", "inherit", "off", "720p"), {
    filter: MANUAL_FALLBACK_FILTER,
    threshold: "all",
  });
  assert.deepEqual(resolveCoverUpscale("on", "cunny", "off", "720p"), {
    filter: "cunny",
    threshold: "all",
  });
});

test("cover resolution thresholds check both short and long edges symmetrically", () => {
  assert.equal(needsCoverUpscale(12, 20, "all"), false);
  assert.equal(needsCoverUpscale(3000, 1200, "all"), false);

  assert.equal(needsCoverUpscale(800, 600, "720p"), true);
  assert.equal(needsCoverUpscale(1280, 720, "720p"), false);

  assert.equal(needsCoverUpscale(600, 850, "1080p"), true);
  assert.equal(needsCoverUpscale(1280, 720, "1080p"), true);
  assert.equal(needsCoverUpscale(1600, 900, "1080p"), true);
  assert.equal(needsCoverUpscale(1000, 1440, "1080p"), true);
  assert.equal(needsCoverUpscale(1920, 1080, "1080p"), false);
  assert.equal(needsCoverUpscale(1080, 1500, "1080p"), false);
  assert.equal(needsCoverUpscale(1920, 900, "1080p"), false);

  assert.equal(needsCoverUpscale(1920, 1080, "1440p"), true);
  assert.equal(needsCoverUpscale(2560, 1440, "1440p"), false);

  assert.equal(needsCoverUpscale(2560, 1440, "all"), true);
});

test("only bare local cover protocol URLs qualify for upscaling", () => {
  assert.equal(isLocalCoverUrl("cover://localhost/v17-0123456789abcdef.jpg"), true);
  assert.equal(isLocalCoverUrl("http://cover.localhost/v17-0123456789abcdef.png"), true);
  assert.equal(isLocalCoverUrl("cover://localhost/upscaled/artcnn/v17-0123456789abcdef.jpg"), false);
  assert.equal(isLocalCoverUrl("https://t.vndb.org/cv/12/34.jpg"), false);
  assert.equal(isLocalCoverUrl(undefined), false);
});
