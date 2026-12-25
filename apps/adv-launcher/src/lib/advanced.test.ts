import assert from "node:assert/strict";
import test from "node:test";
import {
  SYSTEM_DEFAULTS, TIME_ZONES, TUNING_DEFAULTS, changed, choose, dateOffset, gameZone, namedVariable, offsetDate, reportedSystem,
  resolveSystem, resolveTuning, variableProblem,
} from "./advanced.ts";

test("a layer keeps only what differs from the one below", () => {
  const global = choose({}, TUNING_DEFAULTS, "interpreter", true);
  assert.deepEqual(global, { interpreter: true });
  const below = resolveTuning(global);
  const game = choose({}, below, "interpreter", false);
  assert.deepEqual(game, { interpreter: false });
  assert.equal(resolveTuning(global, game).interpreter, false);
  assert.deepEqual(changed(resolveTuning(global, game), TUNING_DEFAULTS), {});
  assert.deepEqual(choose(game, below, "interpreter", true), {});
});

test("a game can return to the encoding's region over a global choice", () => {
  const global = { region: "zh-CN", windows: "winxp" } as const;
  const game = choose({}, resolveSystem(global), "region", null);
  assert.deepEqual(game, { region: null });
  assert.deepEqual(changed(resolveSystem(global, game), SYSTEM_DEFAULTS), { windows: "winxp" });
});

test("a game's variables add to the global ones and win by name", () => {
  const system = resolveSystem(
    { variables: [["Path", "a"], ["KEEP", "1"], ["", "x"]] },
    { variables: [["PATH", "b"], ["A=B", "y"], [" NEW ", ""]] },
  );
  assert.deepEqual(system.variables, [["PATH", "b"], ["KEEP", "1"], ["NEW", ""]]);
});

test("a date becomes whole days from the game's own date", () => {
  // Still December 23 in New York, already the 24th in Tokyo.
  const now = new Date("2026-12-24T01:30:00Z");
  const tokyo = gameZone({}, 932)?.iana;
  assert.equal(offsetDate(0, tokyo, now), "2026-12-24");
  assert.equal(offsetDate(0, "America/New_York", now), "2026-12-23");
  assert.equal(dateOffset("2027-02-14", tokyo, now), 52);
  assert.equal(offsetDate(52, tokyo, now), "2027-02-14");
  assert.equal(dateOffset("2026-12-23", tokyo, now), -1);
});

test("a date being typed is not taken for one", () => {
  for (const partial of ["", "0002-12-24", "0202-12-24", "1601-01-01", "9999-01-01"]) {
    assert.equal(dateOffset(partial, "UTC"), null, partial);
  }
});

test("a game's zone follows its choice, then its region, then its encoding", () => {
  assert.equal(gameZone({}, 936)?.value, "China Standard Time");
  assert.equal(gameZone({ region: "zh-TW" }, 936)?.value, "Taipei Standard Time");
  assert.equal(gameZone({ region: "zh-TW", timeZone: "UTC" }, 936)?.value, "UTC");
  for (const device of [gameZone({ timeZone: "host" }, 932), gameZone({ region: "en-US" }, 932), gameZone({})]) {
    assert.equal(device, undefined);
  }
  for (const zone of TIME_ZONES) assert.doesNotThrow(() => offsetDate(0, zone.iana), zone.iana);
});

test("a pasted assignment fills name and value, and lost variables are flagged", () => {
  assert.deepEqual(namedVariable("FOO=a=b", ""), ["FOO", "a=b"]);
  assert.deepEqual(namedVariable("FOO=", "kept"), ["FOO", "kept"]);
  assert.deepEqual(namedVariable("FOO", "kept"), ["FOO", "kept"]);
  const variables: [string, string][] = [["Path", "1"], ["PATH ", "2"], ["", "3"], ["", ""]];
  assert.deepEqual(variables.map((_, i) => variableProblem(variables, i)), ["repeated", null, "unnamed", null]);
});

// spec: REPORT-PLAT-1
test("a report counts variables and names neither them, the zone nor the file", () => {
  const reported = reportedSystem({
    region: "zh-CN", timeZone: "India Standard Time", windows: "winxp", dateOffsetDays: 3,
    variables: [["SECRET", "value"]], soundBank: "/home/player/bank.sf2", // privacy: allow authored path
  });
  assert.deepEqual(reported, {
    region: "zh-CN", time_zone: "named", windows: "winxp", date_offset_days: 3, variables: 1, sound_bank: true,
  });
});
