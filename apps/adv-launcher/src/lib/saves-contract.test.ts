import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { saveContract } from "./saves-contract.ts";

const backend = JSON.parse(readFileSync(new URL("./saves-contract.json", import.meta.url), "utf8")) as {
  types: Record<string, string[]>;
  enums: Record<string, string[]>;
};

function sorted(record: Record<string, readonly string[]>): Record<string, string[]> {
  return Object.fromEntries(
    Object.keys(record)
      .sort()
      .map((name) => [name, [...(record[name] ?? [])].sort()]),
  );
}

test("save types match the backend serde shapes", () => {
  assert.deepEqual(sorted(saveContract.types), sorted(backend.types));
});

test("save enums match the backend serde values", () => {
  assert.deepEqual(sorted(saveContract.enums), sorted(backend.enums));
});
