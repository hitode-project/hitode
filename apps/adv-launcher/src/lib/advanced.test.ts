import assert from "node:assert/strict";
import test from "node:test";
import {
  SYSTEM_DEFAULTS, TUNING_DEFAULTS, changed, choose, dateOffset, offsetDate, reportedSystem, resolveSystem, resolveTuning,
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

test("a date becomes whole days from the local date", () => {
  const evening = new Date(2026, 11, 23, 23, 30);
  assert.equal(offsetDate(0, evening), "2026-12-23");
  assert.equal(dateOffset("2027-02-14", evening), 53);
  assert.equal(offsetDate(53, evening), "2027-02-14");
  assert.equal(dateOffset("2026-12-22", evening), -1);
  assert.equal(dateOffset("", evening), 0);
  assert.equal(dateOffset("1601-01-01", evening), 0);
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
