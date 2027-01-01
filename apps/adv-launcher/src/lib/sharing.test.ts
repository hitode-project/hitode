import assert from "node:assert/strict";
import test from "node:test";
import {
  gameAccess, firstShareReceiver, pairedComputers, VisibleChecks, advisory, assessment,
  readinessIssue, shareErrorKey, sharedActions, type SharedGame,
} from "./sharing.ts";

// spec: HOST-NET-13 HOST-NET-14
test("compatible games inherit download access unless restricted", () => {
  assert.equal(gameAccess(undefined, true, true), "download");
  assert.equal(gameAccess(undefined, true, false), "");
  assert.equal(gameAccess(undefined, false, true), "");
  assert.equal(gameAccess({ gameId: "one", access: "play", offered: false }, true, true), "play");
});

const item: SharedGame = {
  share: "id", title: "Game", exe: "main.exe", edition: "a", available: true, offered: true,
  access: "download",
  readiness: { machine: "x86", codepage: 932, opengl: false, registry: false, disc: false },
};
const copy = { edition: "a", offline: false, kept: false };

test("permission and preflight restrict actions separately", () => {
  assert.equal(sharedActions(item).add, true);
  assert.equal(sharedActions(item).download, true);
  assert.equal(sharedActions({ ...item, access: "play" }).download, false);
  for (const entry of [
    { ...item, access: "browse" } as const,
    { ...item, available: false },
    { ...item, readiness: { ...item.readiness, machine: "other" } },
    { ...item, readiness: { ...item.readiness, codepage: 1252 } },
  ]) {
    assert.equal(sharedActions(entry).add, false);
    assert.equal(sharedActions(entry).download, false);
    assert.equal(sharedActions(entry, copy).ready, false);
  }
  assert.equal(sharedActions({ ...item, readiness: { ...item.readiness, machine: "x64" } }).download, true);
  assert.equal(advisory(item.readiness), "");
  assert.equal(advisory({ ...item.readiness, machine: "x64" }), "64 位程序（实验性）");
  assert.equal(advisory({ ...item.readiness, machine: "other", disc: true }), "");
  assert.notEqual(assessment(item.readiness), assessment({ ...item.readiness, opengl: true }));
  assert.equal(sharedActions({ ...item, readiness: { ...item.readiness, opengl: true } }).download, true);
});

test("a program rename leaves old copies intact and cannot trigger a broken update", () => {
  const renamed = { ...item, edition: "b", exe: "replacement.exe" };
  for (const kept of [false, true]) {
    const actions = sharedActions(renamed, { ...copy, kept, offline: kept }, item.exe);
    assert.equal(actions.renamed, true);
    assert.equal(actions.update, false);
    assert.equal(actions.ready, kept);
    assert.equal(actions.confirm, false);
  }
});

test("only a retained complete matching edition can acknowledge an offer", () => {
  const paused = { ...copy, kept: true };
  assert.equal(sharedActions(item, paused).confirm, false);
  assert.equal(sharedActions(item, paused).download, true);
  const complete = { ...paused, offline: true };
  assert.equal(sharedActions(item, complete).confirm, true);
  assert.equal(sharedActions(item, complete).download, false);
  const newer = { ...item, edition: "b" };
  const pinned = sharedActions(newer, complete);
  assert.equal(pinned.ready, true);
  assert.equal(pinned.update, true);
  assert.equal(sharedActions({ ...newer, access: "play" }, complete).update, false);
  assert.equal(sharedActions(newer, { ...complete, updating: true }).update, true);
  assert.equal(pinned.confirm, false);
  assert.equal(sharedActions(newer, copy).update, true);
});

test("an interrupted switch cannot enter the launch path", () => {
  const interrupted = sharedActions(item, { ...copy, updating: true });
  assert.equal(interrupted.ready, false);
  assert.equal(interrupted.update, true);
  assert.equal(interrupted.download, false);
});

// spec: HOST-NET-13
test("only reachable paired PCs with offers take priority", () => {
  const pc = (deviceId: string) => ({ deviceId, platform: "windows" });
  const peers = [pc("away"), pc("online"), pc("offer"), { deviceId: "phone", platform: "ios" }];
  const ranked = pairedComputers(peers, {
    away: { online: false, offered: true }, online: { online: true },
    offer: { online: true, offered: true }, phone: { online: true, offered: true },
  });
  assert.deepEqual(ranked.map(peer => peer.deviceId), ["offer", "online", "away"]);
  assert.equal(peers[0].deviceId, "away");
});

// spec: HOST-NET-14
test("visible compatibility checks are bounded, cached and skip scrolled-away rows", async () => {
  const calls: string[] = [];
  const queue = new VisibleChecks(async id => { calls.push(id); });
  for (const id of ["a", "a", "b", "c", "d"]) queue.visible(id, true);
  assert.deepEqual(calls, ["a", "b"]);
  queue.visible("c", false);
  await Promise.resolve();
  queue.visible("a", true);
  assert.deepEqual(calls, ["a", "b", "d"]);
});

// spec: HOST-NET-13
test("send to a paired device targets only the first non-Windows peer", () => {
  const pc = { deviceId: "pc", platform: "windows" };
  const phone = { deviceId: "phone", platform: "android" };
  const mac = { deviceId: "mac", platform: "macos" };
  assert.equal(firstShareReceiver([pc, phone, mac]), phone.deviceId);
  assert.equal(firstShareReceiver([mac, pc, phone]), mac.deviceId);
  assert.equal(firstShareReceiver([pc]), undefined);
  assert.equal(firstShareReceiver([]), undefined);
});

// spec: HOST-NET-14 HOST-NET-15
test("readinessIssue and shareErrorKey report concrete local sharing reasons", () => {
  assert.equal(readinessIssue({ machine: "x86", codepage: 932, opengl: false, disc: false, registry: false }), "");
  assert.equal(readinessIssue({ machine: "x64", codepage: 932, opengl: false, disc: false, registry: false }), "");
  assert.equal(readinessIssue({ machine: "other", codepage: 932, opengl: false, disc: false, registry: false }), "主程序无法跨端运行");
  assert.equal(readinessIssue({ machine: "x86", codepage: 1252, opengl: false, disc: false, registry: false }), "暂不支持此文字编码");
  assert.equal(readinessIssue(null, "network_hardlink"), "硬链接文件暂不支持共享");
  assert.equal(readinessIssue(null, "network_missing"), "找不到游戏主程序或文件夹");
  assert.equal(readinessIssue(null, "network_busy"), "文件正被占用，请稍后重试");
  assert.equal(readinessIssue(null, "network_denied"), "无权访问此游戏目录");
  assert.equal(shareErrorKey("network_hardlink"), "硬链接文件暂不支持共享");
  assert.equal(shareErrorKey("unknown_error"), null);
});
