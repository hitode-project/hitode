import { entries } from "./glossary.ts";
import type { Vocabulary } from "./translation";

/** A user-edited glossary entry. Deleted originals only retain their normalized key. */
export interface VocabularyEntry {
  id: string;
  original: string;
  translation: string;
  kind: "name" | "term" | null;
  language: string;
  /** Unix milliseconds, or zero for an undated entry. */
  editedAt: number;
  deleted: boolean;
}

export interface VocabularyExport {
  version: 1;
  entries: VocabularyEntry[];
}

// Only the opaque ID crosses the adapter boundary. Work keys can identify a local library.
async function entryId(workKey: string, language: string, key: string) {
  const bytes = new TextEncoder().encode(JSON.stringify([workKey, language, key]));
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(hash), byte => byte.toString(16).padStart(2, "0")).join("");
}

/** HOST-SAVE-8. Use the same precedence and dated removals as cross-device glossary sync. */
export async function vocabularyExport(workKey: string, language: string, tables: Vocabulary): Promise<VocabularyExport> {
  const rows = entries(tables);
  const edits = new Map(Object.entries(tables.edits ?? {}));
  const keys = new Set([...rows.keys(), ...edits.keys()]);
  const items = await Promise.all([...keys].map(async (key): Promise<VocabularyEntry> => {
    const base = { id: await entryId(workKey, language, key), language, editedAt: edits.get(key) ?? 0 };
    const item = rows.get(key);
    if (!item) return { ...base, original: key, translation: "", kind: null, deleted: true };
    const split = item.row.search(/[=＝]/);
    return {
      ...base,
      original: split < 0 ? item.row : item.row.slice(0, split).trim(),
      translation: split < 0 ? "" : item.row.slice(split + 1).trim(),
      kind: item.kind === "names" ? "name" : "term",
      deleted: false,
    };
  }));
  return { version: 1, entries: items };
}

/** An adapter acknowledges a snapshot after delivery. Only explicit tombstones delete an entry. */
export function vocabularyDelta(current: VocabularyExport, previous?: VocabularyExport): VocabularyExport {
  const dates = new Map<string, number>();
  const changes = new Map<string, VocabularyEntry>();
  for (const entry of previous?.entries ?? []) {
    dates.set(entry.id, Math.max(dates.get(entry.id) ?? -1, entry.editedAt));
  }
  for (const entry of current.entries) {
    if (entry.editedAt <= (dates.get(entry.id) ?? -1)) continue;
    dates.set(entry.id, entry.editedAt);
    changes.set(entry.id, entry);
  }
  return { version: 1, entries: [...changes.values()] };
}

function field(text: string) {
  const value = text.replace(/[\u0000-\u001f\u007f]+/g, " ").trim();
  // Keep expressions inert if a spreadsheet previews the file before import.
  if (/^[=+@-]/.test(value)) return "'" + value;
  return value.includes('"') ? '"' + value.replaceAll('"', '""') + '"' : value;
}

/** Write as UTF-8. Map ID to the first field of a custom Anki note type for updates,
 * then map the remaining fields by their column names. */
export function ankiTsv(snapshot: VocabularyExport): string {
  const rows = vocabularyDelta(snapshot).entries.filter(entry => !entry.deleted);
  if (!rows.length) return "";
  const headers = ["#separator:Tab", "#html:false", "#columns:ID\tOriginal\tTranslation\tKind\tLanguage\tEditedAt"];
  return [...headers, ...rows.map(entry =>
    [entry.id, entry.original, entry.translation, entry.kind ?? "", entry.language, String(entry.editedAt)]
      .map(field).join("\t")
  )].join("\n") + "\n";
}
