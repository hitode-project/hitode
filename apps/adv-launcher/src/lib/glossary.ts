import type { Vocabulary } from "./translation";

const storageKey = "adv-launcher.glossary";

export function globalTables(): Record<string, Vocabulary> {
  return JSON.parse(localStorage.getItem(storageKey) ?? "{}");
}

export function globalVocabulary(target: string): Vocabulary {
  return globalTables()[targetKey(target)] ?? { terms: "", names: "" };
}
export function saveGlobal(target: string, value: Vocabulary) {
  const tables = globalTables();
  tables[targetKey(target)] = value;
  localStorage.setItem(storageKey, JSON.stringify(tables));
}

// Target names are free-form, including arbitrary object property names.
function targetKey(target: string) {
  return "lang:" + target;
}

export function original(line: string) {
  return line.split(/[=＝]/, 1)[0]!.replace(/\s/g, "");
}

function keys(...tables: string[]) {
  return new Set(tables.flatMap(t => t.split("\n").map(original)));
}

function append(base: string, extra: string, seen: Set<string>) {
  const lines = [base.trim()];
  for (const row of extra.split(/\r?\n/)) {
    const key = original(row);
    if (!key || seen.has(key)) continue;
    seen.add(key);
    lines.push(row.trim());
  }
  return lines.filter(Boolean).join("\n");
}

// A game entry takes precedence even when the same name is classified
// as a general term in the global table. Imports use the same rule.
export function mergeTables(local: Vocabulary, extra: Vocabulary): Vocabulary {
  const seen = keys(local.names, local.terms);
  const names = append(local.names, extra.names, seen);
  return { names, terms: append(local.terms, extra.terms, seen) };
}
