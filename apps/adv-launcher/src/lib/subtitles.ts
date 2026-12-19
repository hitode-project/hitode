/** Only preferences belong on disk. Source names, readings and dialogue
 * history are local to one subscription or game. */
export interface SubtitleOptions {
  code?: string;
  sources?: string[];
  clean?: Cleanup[];
}
export type Cleanup = "controls" | "ruby" | "repeats";
export interface Reading {
  source: string;
  text: string;
  readyAt: number;
}
export interface Line extends Reading {
  signature: string;
  at: number;
}
export interface Change {
  source: string;
  signature: string;
  text: string;
  hook: boolean;
  manual: boolean;
  settleMs: number;
}

export function advanceLine(change: Change, previous: Line | undefined, now: number): Line {
  const { source, text, signature, settleMs } = change;
  // A typewriter update extends an existing burst, even when its last
  // glyph arrives long after the speaker's name.
  const at = previous && now <= previous.readyAt && text.startsWith(previous.text) ? previous.at : now;
  return { source, signature, text, at, readyAt: now + settleMs };
}

// Collapse a common drawing multiplicity across the whole row. Keep a
// deliberate doubled kana when the rest of the line was only drawn once.
function deduplicate(row: string): string {
  const runs = row.match(/(.)\1*/gu);
  if (runs && runs.length > 1) {
    let copies = 0;
    for (const run of runs) {
      let n = run.length / (run.codePointAt(0)! > 0xffff ? 2 : 1);
      while (n) [copies, n] = [n, copies % n];
      if (copies === 1) break;
    }
    if (copies > 1) row = runs.map(run => run.slice(0, run.length / copies)).join("");
  }
  const period = (row + row).indexOf(row, 1);
  return period > 1 && period < row.length ? row.slice(0, period) : row;
}

export function cleanText(text: string, filters: Cleanup[]): string {
  if (filters.includes("controls")) {
    text = text.replace(/\r\n?/g, "\n").replace(/[\p{Cc}]/gu, c => c === "\n" || c === "\t" ? c : "");
  }
  if (filters.includes("ruby")) {
    text = text.replace(/<rt\b[^>]*>[^<]*<\/rt>|<\/?(?:ruby|rb)\b[^>]*>/gi, "")
      .replace(/\{([^{}\n/:]+)[/:][^{}\n]+\}/g, "$1")
      .replace(/｜?(\p{Script=Han}+)《[^《》\n]+》/gu, "$1");
  }
  if (filters.includes("repeats")) {
    text = text.split("\n").map(deduplicate).filter((line, i, rows) => !line || line !== rows[i - 1]).join("\n");
  }
  return text.trim() ? text : "";
}

// Resolve only unique matches. In particular, two threads may draw with
// the same font, and a script may create the threads in a different order.
export function restoreSources(lines: Map<string, Line>, keys: string[]): string[] {
  if (new Set(keys).size !== keys.length) return keys.map(() => "");
  const names = new Map<string, string>();
  for (const { source, signature } of lines.values()) {
    names.set(signature, names.has(signature) ? "" : source);
  }
  return keys.map(key => names.get(key) ?? "");
}

export function compose(lines: Map<string, Line>, sources: string[], filters: Cleanup[]): Reading | undefined {
  const picked: Line[] = [];
  let newest = -Infinity;
  for (const source of sources) {
    const line = lines.get(source);
    if (!line) return;
    newest = Math.max(newest, line.at);
    picked.push(line);
  }
  // Match a burst, never the last known value of every source. A speaker
  // from an earlier line must not be attributed to a later narration.
  const burst = picked.filter(line => newest - line.at <= 150);
  if (!burst.length) return;
  let text = burst.map(line => line.text).join("\n");
  if (filters.length) text = cleanText(text, filters);
  if (!text) return;
  return {
    source: burst.map(line => line.source).join(" + "),
    text,
    readyAt: Math.max(...burst.map(line => line.readyAt), sources.length > 1 ? newest + 150 : newest),
  };
}

export interface Dialogue {
  text: string;
  source: string;
  translation: string;
  language?: string;
}

// Stable dialogue and the translation cache have different lifetimes.
// Repeated lines occur in the dialogue even if a model call was avoided.
export function remember(history: Dialogue[], item: Dialogue) {
  if (history.length === 64) history.pop();
  history.unshift(item);
}
