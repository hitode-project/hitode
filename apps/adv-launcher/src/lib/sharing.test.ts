import assert from "node:assert/strict";
import test from "node:test";
import { assessment, sharedActions, type SharedGame } from "./sharing.ts";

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
    { ...item, readiness: { ...item.readiness, machine: "x64" } },
    { ...item, readiness: { ...item.readiness, machine: "other" } },
    { ...item, readiness: { ...item.readiness, codepage: 1252 } },
  ]) {
    assert.equal(sharedActions(entry).add, false);
    assert.equal(sharedActions(entry).download, false);
    assert.equal(sharedActions(entry, copy).ready, false);
  }
  assert.notEqual(assessment(item.readiness), assessment({ ...item.readiness, opengl: true }));
  assert.equal(sharedActions({ ...item, readiness: { ...item.readiness, opengl: true } }).download, true);
});

test("a program rename leaves old copies intact and cannot trigger a broken update", () => {
  const renamed = { ...item, edition: "b", exe: "replacement.exe" };
  for (const kept of [false, true]) {
    const actions = sharedActions(renamed, { ...copy, kept, offline: kept }, item.exe);
    assert.equal(actions.renamed, true);
    assert.equal(actions.update, false);
    assert.equal(actions.release, false);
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
  assert.equal(pinned.update, false);
  assert.equal(pinned.release, true);
  assert.equal(pinned.confirm, false);
  assert.equal(sharedActions(newer, copy).update, true);
});

test("an interrupted switch cannot enter the launch path", () => {
  const interrupted = sharedActions(item, { ...copy, updating: true });
  assert.equal(interrupted.ready, false);
  assert.equal(interrupted.update, true);
  assert.equal(interrupted.download, false);
});
