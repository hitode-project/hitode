/** Only preferences belong on disk. Source names, readings and dialogue
 * history are local to one subscription or game. */
export interface SubtitleOptions {
  enabled?: boolean;
  suggestAuto?: boolean;
  autoService?: string | undefined;
  position?: { x: number; y: number } | undefined;
  sync?: boolean;
  code?: string;
  sources?: string[];
  clean?: Cleanup[];
}
export type Cleanup = "controls" | "ruby" | "repeats";
export interface Reading {
  source: string;
  text: string;
  at: number;
  readyAt: number;
}
export interface Line extends Reading {
  signature: string;
  repeatsNames?: boolean;
}
export interface Change {
  source: string;
  signature: string;
  text: string;
  hook: boolean;
  manual: boolean;
  settleMs: number;
}

// A short name can itself contain repeated characters. Require a longer
// doubled name before treating this as a redraw pattern on this source.
const doubledName = /^([\p{Script=Han}]{1,16})\1(?=[「『])/u;

export function advanceLine(change: Change, previous: Line | undefined, now: number): Line {
  const { source, text, signature, settleMs } = change;
  // A typewriter update extends an existing burst, even when its last
  // glyph arrives long after the speaker's name.
  // A wrapped row may arrive after a fast translation has already started.
  const extendsBurst = previous && text.startsWith(previous.text) &&
    (now <= previous.readyAt || text[previous.text.length] === "\n");
  const at = extendsBurst ? previous.at : now;
  const repeatsNames = previous?.repeatsNames || (change.hook && (doubledName.exec(text)?.[1]?.length ?? 0) > 1);
  return { source, signature, text, at, repeatsNames, readyAt: now + settleMs };
}

const burstMs = 150;

// Compare matching draws, not edit distance: a single changed character
// can reverse a short reply. Keep punctuation-only reactions distinct.
function comparable(text: string) {
  const normalized = text.normalize("NFKC").replace(/\s/g, "");
  return normalized.replace(/[「」『』“”"、。,.!?…]/gu, "") || normalized;
}

export class SourceConfidence {
  private last: Line | undefined;
  private settled = 0;
  private mirrors = new Set<string>();

  evaluate(lines: Map<string, Line>, candidates: Set<string>, preferred: string, now: number) {
    const line = lines.get(preferred);
    const last = this.last;
    if (!line || !candidates.has(preferred) || last?.source !== preferred) {
      this.settled = 0;
      this.mirrors.clear();
    } else if (last !== line && now >= last.readyAt && last.text !== line.text) {
      this.settled++;
    }
    this.last = line;
    if (!line || !candidates.has(preferred)) return { preferred, stable: "", competing: !!preferred || candidates.size > 1 };
    let competing = false;
    let key: string | undefined;
    let original: string | undefined;
    let reading = preferred;
    for (const source of this.mirrors) if (!candidates.has(source)) this.mirrors.delete(source);
    for (const source of candidates) {
      if (source === preferred) continue;
      const other = lines.get(source)!;
      if (Math.abs(line.at - other.at) <= burstMs) {
        key ??= comparable(line.text);
        const otherKey = comparable(other.text);
        // A redraw can end with a single punctuation mark. Compare glyphs
        // after punctuation normalization, keeping the original source text.
        original ??= deduplicate(key, true);
        if (otherKey === original || deduplicate(otherKey, true) === original) {
          if (key !== original && otherKey === original) reading = source;
          this.mirrors.add(source);
          continue;
        }
        this.mirrors.delete(source);
      }
      if (other.at > line.at + burstMs) this.mirrors.delete(source);
      if (!this.mirrors.has(source)) competing = true;
    }
    const stable = this.settled >= 3 ? preferred : "";
    if (competing && !stable) this.settled = 0;
    return { preferred: reading, stable, competing };
  }
}
const ending = /[。、！？…」』]$/u;

// Keep the Japanese font for kana. An empty HTML lang marks unknown text.
export function originalLang(text: string) {
  return /[\p{Script=Hiragana}\p{Script=Katakana}]/u.test(text) ? "ja" : "";
}

// A GDI caption can be the only Japanese text during startup. Keep it
// available locally without treating it as a second dialogue hook.
export function sourceKind({ hook, text }: Change, menu: boolean, established = false) {
  if ((!hook && menu) || /\\|[a-z]:\//i.test(text)) return "ignore";
  const japanese = originalLang(text) === "ja" ||
    (/\p{Script=Han}/u.test(text) && !/\p{Script=Latin}/u.test(text));
  if (!japanese) {
    // Keep established dialogue through reactions and mixed-script replies.
    // Resource identifiers must not acquire candidate status.
    if (hook && established && text.length <= 128 && !/\((?:[A-Z]|F\d{1,2})\)/.test(text) &&
      (/^[\p{P}\p{Z}]+$/u.test(text) || /[「『。！？…」』!?\p{Script=Han}]/u.test(text))) return "candidate";
    return "ignore";
  }
  return hook || ending.test(text.trimEnd()) ? "candidate" : "preview";
}

// A font cache can omit previously drawn glyphs. Only compare different
// sources within the same burst, so a later short reply can stand alone.
export function replacesHook(current: Line | undefined, candidate: string, now: number): boolean {
  if (!current) return true;
  const line = current.text.replace(/\s/g, "");
  const next = candidate.replace(/\s/g, "");
  if (line === next) return false;
  if (now - current.at > burstMs) return true;
  // Inline ruby can make an incomplete reading longer than the dialogue.
  if (ending.test(line) !== ending.test(next)) return ending.test(next);
  if (next.length >= line.length) return true;
  let i = 0;
  for (const glyph of line) {
    if (next.startsWith(glyph, i)) i += glyph.length;
  }
  return i !== next.length;
}

// Wine draws the caption and the accelerator-labelled menu together.
// Keep those GDI runs in the source picker without treating them as dialogue.
export function menuRedraw(readings: Change[]): boolean {
  return readings.some(({ hook, text }) =>
    !hook && text.includes("(") && (text.match(/\((?:[A-Z]|F\d{1,2})\)/g)?.length ?? 0) > 1);
}

// Collapse a common drawing multiplicity across the whole row. Keep a
// deliberate doubled kana when the rest of the line was only drawn once.
function deduplicate(row: string, automatic: boolean): string {
  const runs = row.match(/(.)\1*/gu);
  // Short exclamations and repeated phrases can be intentional.
  if (runs && runs.length >= (automatic ? 4 : 2)) {
    let copies = 0;
    for (const run of runs) {
      let n = run.length / (run.codePointAt(0)! > 0xffff ? 2 : 1);
      while (n) [copies, n] = [n, copies % n];
      if (copies === 1) break;
    }
    if (copies > 1) row = runs.map(run => run.slice(0, run.length / copies)).join("");
  }
  if (automatic) return row;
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
    text = text.split("\n").map(row => deduplicate(row, false)).filter((line, i, rows) => !line || line !== rows[i - 1]).join("\n");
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

export function compose(lines: Map<string, Line>, sources: string[], filters: Cleanup[], automaticHook = false): Reading | undefined {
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
  const burst = picked.filter(line => newest - line.at <= burstMs);
  if (!burst.length) return;
  const cleanNames = automaticHook || filters.includes("repeats");
  let text = burst.map(line => cleanNames && line.repeatsNames ? line.text.replace(doubledName, "$1") : line.text).join("\n");
  if (automaticHook && !filters.includes("repeats") && /^(.)\1/mu.test(text)) {
    text = text.split("\n").map(row => deduplicate(row, true)).join("\n");
  }
  if (filters.length) text = cleanText(text, filters);
  if (!text) return;
  return {
    source: burst.map(line => line.source).join(" + "),
    text,
    at: newest,
    readyAt: Math.max(...burst.map(line => line.readyAt), sources.length > 1 ? newest + burstMs : newest),
  };
}

// A short reply can leave the screen before the translation delay expires.
export function endsDialogue(line: Reading, next: Reading | undefined, now: number): boolean {
  if (next?.source === line.source && next.at === line.at && next.text.startsWith(line.text)) return false;
  if (now >= line.readyAt) return true;
  if (next?.text.startsWith(line.text)) return false;
  if (now - line.at > burstMs) return true;
  return !!next && next.source !== line.source && !next.text.endsWith("\n" + line.text);
}

export interface Dialogue {
  text: string;
  source: string;
  translation: string;
  language?: string;
  /** The target the translation was made for. */
  target?: string | undefined;
  /** The line a selection was taken from. */
  within?: Dialogue | undefined;
  /** Its request is still running behind a newer line. */
  finishing?: boolean;
}

// Stable dialogue and the translation cache have different lifetimes.
// Repeated lines occur in the dialogue even if a model call was avoided.
export function remember(history: Dialogue[], item: Dialogue) {
  if (history.length === 64) history.pop();
  history.unshift(item);
}

export interface Surroundings {
  /** Translated lines, oldest first. */
  turns: [string, string][];
  /** The whole line, if the text is only a part of it. */
  line?: string;
}

/** What a history line or a selection needs to be understood. An excerpt gets
 * its own line, a whole line the ones before it. */
export function surroundings(history: Dialogue[], item: Dialogue, target: string, limit: number): Surroundings {
  const line = item.within ?? item;
  const excerpt = item.text !== line.text;
  const turns: [string, string][] = [];
  // The newest line comes first. One that isn't in the history yet follows them all.
  for (const entry of excerpt ? [line] : history.slice(history.indexOf(line) + 1)) {
    if (turns.length === limit) break;
    // A repeated line would only hand its old translation back.
    if (entry.translation && entry.target === target && entry.text !== item.text) turns.unshift([entry.text, entry.translation]);
  }
  return excerpt ? { turns, line: line.text } : { turns };
}
