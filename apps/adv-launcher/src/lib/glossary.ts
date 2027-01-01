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
  saveGlobalTables(tables);
}

export function saveGlobalTables(tables: Record<string, Vocabulary>) {
  localStorage.setItem(storageKey, JSON.stringify(tables));
}

// Target names are free-form, including arbitrary object property names.
function targetKey(target: string) {
  return "lang:" + target;
}

export function original(line: string) {
  return line.split(/[=＝]/, 1)[0]!.replace(/\s/g, "");
}

export function splitEntry(row: string) {
  const split = row.search(/[=＝]/);
  return {
    original: split < 0 ? row : row.slice(0, split).trim(),
    translation: split < 0 ? "" : row.slice(split + 1).trim(),
  };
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

// The first row of an original is the one a merge keeps.
export function entries(tables: Vocabulary) {
  const found = new Map<string, { kind: "names" | "terms"; row: string }>();
  for (const kind of ["names", "terms"] as const) {
    for (const line of tables[kind].split(/\r?\n/)) {
      const key = original(line);
      if (key && !found.has(key)) found.set(key, { kind, row: line.trim() });
    }
  }
  return found;
}

/** Date the entries a save changes or removes, so that sync can tell which
 * device has the newer one. */
export function dateEdits(previous: Vocabulary, next: Vocabulary, now = Date.now()): Vocabulary {
  const edits = new Map(Object.entries(previous.edits ?? {}));
  const before = entries(previous);
  const after = entries(next);
  for (const key of new Set([...before.keys(), ...after.keys()])) {
    const a = before.get(key);
    const b = after.get(key);
    // Another device's clock can be ahead of this one.
    if (a?.row !== b?.row || a?.kind !== b?.kind) edits.set(key, Math.max(now, (edits.get(key) ?? 0) + 1));
  }
  return edits.size ? { ...next, edits: Object.fromEntries(edits) } : next;
}

/** Take the entries another device changed or removed later. Returns `local`
 * itself if there are none. */
export function syncTables(local: Vocabulary, remote: Vocabulary): Vocabulary {
  const edits = new Map(Object.entries(local.edits ?? {}));
  const dates = new Map(Object.entries(remote.edits ?? {}));
  const mine = entries(local);
  const theirs = entries(remote);
  const newer = new Set<string>();
  for (const key of new Set([...theirs.keys(), ...dates.keys()])) {
    const date = dates.get(key) ?? 0;
    // Without a date an entry only fills a gap.
    if (date <= (edits.get(key) ?? (mine.has(key) ? 0 : -1))) continue;
    newer.add(key);
    if (date) edits.set(key, date);
  }
  if (!newer.size) return local;
  const table = (kind: "names" | "terms") => {
    const placed = new Set<string>();
    const place = (key: string) => {
      const entry = theirs.get(key);
      if (entry?.kind !== kind || placed.has(key)) return [];
      placed.add(key);
      return [entry.row];
    };
    const rows = local[kind].split(/\r?\n/).flatMap(line => newer.has(original(line)) ? place(original(line)) : [line]);
    return [...rows, ...[...newer].flatMap(place)].join("\n").trim();
  };
  const merged = { ...local, names: table("names"), terms: table("terms") };
  return edits.size ? { ...merged, edits: Object.fromEntries(edits) } : merged;
}

// A game entry takes precedence even when the same name is classified
// as a general term in the global table. Imports use the same rule.
export function mergeTables(local: Vocabulary, extra: Vocabulary): Vocabulary {
  const seen = keys(local.names, local.terms);
  const names = append(local.names, extra.names, seen);
  return { names, terms: append(local.terms, extra.terms, seen) };
}
