import test from "node:test";
import assert from "node:assert/strict";
import { collectSaveSources } from "./save-sync-pass.ts";
import { hasTrackedSaves, pendingLocations } from "./save-review.ts";

const info = { lanEnabled: true, hasPendingInbox: true, cloudEnabled: true, cloudAutoSyncOnLaunch: true };
const clean = { workKey: "work", outcomes: [] };
const conflict = { ...clean, outcomes: [{ action: "conflict", workKey: "work" }] };
const active = () => true;

// spec: HOST-SAVE-22
test("sync gathers LAN before repositories and preserves incomplete conflicts", async () => {
  for (const quick of [true, false]) {
    const calls: string[] = [];
    const lan = async () => { calls.push("lan"); return { report: conflict }; };
    const cloud = async () => { calls.push("repository"); return conflict; };
    const pass = await collectSaveSources(info, quick, active, lan, cloud);
    assert.deepEqual(calls, ["lan", "repository"]);
    assert.equal(pass.choice?.source, "cloud");
    const merged = await collectSaveSources(info, quick, active, lan, async () => clean);
    assert.equal(merged.choice, undefined);
    const partial = await collectSaveSources(info, quick, active,
      async () => ({ report: conflict, incompleteConflict: true }), async () => clean);
    assert.equal(partial.choice?.source, "lan");
    const offline = await collectSaveSources(info, quick, active, lan, async () => { throw Error("offline"); });
    assert.equal(offline.choice?.source, "lan");
  }
});

// spec: HOST-SAVE-13
test("materialized LAN and cloud saves continue launch without setup", async () => {
  const pulled = { ...clean, outcomes: [{ action: "pulled", materialized: true }] };
  const pass = await collectSaveSources(info, true, active, async () => ({ report: pulled }), async () => pulled);
  assert.equal(pass.cloud, pulled);
  assert.equal(pass.setup, undefined);
  assert.equal(pass.choice, undefined);
});

// spec: HOST-SAVE-13, HOST-SAVE-22
test("setup, cancellation and incompatible LAN saves stop the next transfer", async () => {
  let calls = 0;
  const cloud = async () => { calls++; return clean; };
  const reason = "save_variant_mismatch";
  const skipped = { ...clean, outcomes: [{ action: "skipped", reason }] };
  const pass = await collectSaveSources(info, true, active, async () => ({ report: skipped }), cloud);
  assert.equal(pass.setup, reason);
  const mismatch = { ...clean, outcomes: [{ action: "compatForkRequired", workKey: "work" }] };
  const blocked = await collectSaveSources(info, false, active, async () => ({ report: mismatch }), cloud);
  assert.equal(blocked.choice?.compat?.workKey, "work");
  const lan = async () => ({ report: clean });
  await collectSaveSources(info, true, () => false, lan, cloud);
  const manual = { ...info, cloudAutoSyncOnLaunch: false };
  await collectSaveSources(manual, true, active, lan, cloud);
  assert.equal(calls, 0);
  await collectSaveSources(manual, false, active, lan, cloud);
  assert.equal(calls, 1);
  const remote = await collectSaveSources(info, true, active, lan, async () => { throw Error(reason); });
  assert.match(remote.setup, /save_variant_mismatch/);
});

// spec: HOST-SAVE-13
test("unavailable Windows destinations lead to recovery even for skipped remote sets", async () => {
  const reason = "save_location_unavailable: Invalid native save path";
  const cloud = async () => ({ ...clean, outcomes: [{ action: "skipped", reason }] });
  const pass = await collectSaveSources(info, true, active, async () => ({ report: clean }), cloud);
  assert.equal(pass.setup, reason);
});

// spec: HOST-SAVE-13
test("Saves counts local suggestions separately from tracked saves", () => {
  const profile = { locations: [{ enabled: false }], candidates: [{ path: "slots" }],
    registryKeys: [{ enabled: false, path: "pending" }] };
  assert.equal(hasTrackedSaves(profile), false);
  assert.equal(pendingLocations(profile), 2);
  assert.equal(profile.registryKeys[0].enabled, false);
  profile.registryKeys[0].enabled = true;
  assert.equal(hasTrackedSaves(profile), true);
  assert.equal(pendingLocations(profile), 1);
});
