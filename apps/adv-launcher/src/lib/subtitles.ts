/** Only preferences belong on disk. Source names, readings and dialogue
 * history are local to one subscription or game. */
export interface SubtitleOptions {
  enabled?: boolean;
  autoService?: string | undefined;
  position?: { x: number; y: number } | undefined;
  sync?: boolean;
  code?: string;
  sources?: string[];
  clean?: Cleanup[];
  delayMs?: number;
}
export type Cleanup = "controls" | "ruby" | "repeats";
export interface Reading {
  source: string;
  text: string;
  at: number;
  readyAt: number;
}
interface DrawCounts {
  previousCopies?: number;
  glyphCopies?: number;
  phraseCopies?: number;
}
export interface Line extends Reading, DrawCounts {
  signature: string;
  repeatsNames?: boolean;
  previousGlyphCopies?: number;
  previousPhraseCopies?: number;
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
  const extendsBurst = previous && now <= previous.readyAt && text.startsWith(previous.text);
  const at = extendsBurst ? previous.at : now;
  const repeatsNames = previous?.repeatsNames || (change.hook && (doubledName.exec(text)?.[1]?.length ?? 0) > 1);
  // Only a distinct reading can corroborate a redraw. Never learn from a
  // typewriter prefix or from the result of a cleanup filter.
  let previousCopies = previous?.previousCopies ?? 0;
  let previousGlyphCopies = previous?.previousGlyphCopies ?? 0;
  let glyphCopies = previous?.glyphCopies ?? 0;
  let previousPhraseCopies = previous?.previousPhraseCopies ?? 0;
  let phraseCopies = previous?.phraseCopies ?? 0;
  if (previous && !extendsBurst && previous.text !== text) {
    const row = previous.text.trimEnd().split(/\r\n?|\n/).at(-1)!;
    const draw = glyphRuns(row, previous);
    if (change.hook) {
      // Single-glyph reactions and ambiguous doubles neither teach nor
      // invalidate the multiplier from the last informative readings.
      if (draw.evidence && !draw.ambiguous) {
        glyphCopies = previousGlyphCopies === draw.evidence ? draw.evidence : 0;
        previousGlyphCopies = draw.evidence;
      }
      const { copies, short } = phrasePattern(draw.text);
      // A short repeated word cannot tell us how often the hook fires.
      if (copies && !short) {
        // One line with extra whole copies can itself contain a repeated phrase.
        if (previousPhraseCopies === copies) phraseCopies = copies;
        else if (phraseCopies <= 1 || copies % phraseCopies !== 0) phraseCopies = 0;
        previousPhraseCopies = copies;
      }
    }
    previousCopies = draw.evidence;
  }
  return {
    source, signature, text, at, repeatsNames, readyAt: now + settleMs,
    previousCopies, previousGlyphCopies, glyphCopies, previousPhraseCopies, phraseCopies,
  };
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
        original ??= glyphRuns(key, undefined, true).text;
        if (otherKey === original || glyphRuns(otherKey, undefined, true).text === original) {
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

// The common divisor keeps deliberate doubles within a repeated draw.
function glyphRuns(row: string, { previousCopies = 0, glyphCopies = 0 }: DrawCounts = {}, automatic = false) {
  const runs = row.match(/(.)\1*/gu) ?? [];
  let tail = "";
  let copies = 0;
  let uniform = true;
  for (let i = 0; i < runs.length; ++i) {
    const run = runs[i]!;
    const width = run.codePointAt(0)! > 0xffff ? 2 : 1;
    let n = run.length / width;
    // A lone final glyph can be identical to the last repeated glyph.
    if (i === runs.length - 1 && copies > 1 && n % copies === 1) {
      tail = run.slice(-width);
      if (--n === 0) {
        runs.pop();
        break;
      }
      runs[i] = run.slice(0, -width);
    }
    if (i && n !== copies) uniform = false;
    while (n) [copies, n] = [n, copies % n];
    if (copies === 1) break;
  }
  // A few distinct glyphs can all be intentional doubles, even if the
  // entire phrase repeats. Use the hook's count only if every run fits.
  const ambiguous = copies > 1 && uniform && new Set(runs.map(run => run.codePointAt(0))).size <= 3;
  const learned = ambiguous && glyphCopies > 0 && copies % glyphCopies === 0;
  if (learned) copies = glyphCopies;
  // With no history, accept an unpaired punctuation mark after a long draw,
  // unequal multiples, or two copies of the same drawn phrase.
  const standalone = !automatic && tail && /\p{P}/u.test(tail) &&
    (!uniform || runs.length >= 5 || phrasePattern(row.slice(0, -tail.length)).copies > 1);
  const matching = copies === glyphCopies || (runs.length >= 3 && copies === previousCopies);
  const exact = runs.length >= (automatic ? 4 : 2) && (!tail || matching || standalone);
  if (copies > 1 && (learned || exact)) {
    row = runs.map(run => run.slice(0, run.length / copies)).join("") + tail;
  }
  return { text: row, evidence: runs.length >= 3 ? copies : 0, ambiguous };
}

function phrasePattern(row: string) {
  const period = (row + row).indexOf(row, 1);
  const first = row.codePointAt(0)! > 0xffff ? 2 : 1;
  if (period <= first) return { copies: 0, short: false };
  const short = period < row.length && Array.from(row.slice(0, period)).length <= 3;
  return { copies: row.length / period, short };
}

function deduplicate(row: string, counts: DrawCounts) {
  const { glyphCopies = 0, phraseCopies = 0 } = counts;
  // For a single repeated glyph the two redraw stages are indistinguishable.
  // Only divide by their product when it fits the original code point count.
  if (glyphCopies && /^(.)\1+$/u.test(row)) {
    const factor = glyphCopies * (phraseCopies || 1);
    const width = row.codePointAt(0)! > 0xffff ? 2 : 1;
    return row.length / width % factor === 0 ? row.slice(0, row.length / factor) : row;
  }
  const { text } = glyphRuns(row, counts);
  const { copies, short } = phrasePattern(text);
  if (copies <= 1) return text;
  // Divide by the observed draw count only when it exactly tiles this row.
  // A long repeated phrase contradicts a previously single-draw source.
  if (phraseCopies && (short || phraseCopies > 1) && copies % phraseCopies === 0) {
    return text.slice(0, text.length / phraseCopies);
  }
  // On the first reading a short word may itself be repeated. Remove the
  // fewest complete copies consistent with the observed period.
  if (!phraseCopies && short) {
    for (let factor = 2; factor * factor <= copies; factor++) {
      if (copies % factor === 0) return text.slice(0, text.length / factor);
    }
  }
  return text.slice(0, text.length / copies);
}

export function cleanText(text: string, filters: Cleanup[], history: DrawCounts = {}): string {
  if (filters.includes("repeats")) {
    // Compare raw rows before any filter can make two different rows equal.
    const rows = text.split(/(\r\n?|\n)/);
    const counts = {
      previousCopies: history.previousCopies ?? 0,
      glyphCopies: history.glyphCopies ?? 0,
      phraseCopies: history.phraseCopies ?? 0,
    };
    let result = "";
    for (let i = 0; i < rows.length; i += 2) {
      const row = rows[i]!;
      if (row && row === rows[i - 2]) continue;
      if (i) result += rows[i - 1];
      result += row.replace(/[^\p{Cc}]+/gu, part => deduplicate(part, counts));
      if (row && i + 2 < rows.length) counts.previousCopies = glyphRuns(row, counts).evidence;
    }
    text = result;
  }
  if (filters.includes("controls")) {
    text = text.replace(/\r\n?/g, "\n").replace(/[\p{Cc}]/gu, c => c === "\n" || c === "\t" ? c : "");
  }
  if (filters.includes("ruby")) {
    text = text.replace(/<rt\b[^>]*>[^<]*<\/rt>|<\/?(?:ruby|rb)\b[^>]*>/gi, "")
      .replace(/\{([^{}\n/:]+)[/:][^{}\n]+\}/g, "$1")
      .replace(/｜?(\p{Script=Han}+)《[^《》\n]+》/gu, "$1");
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
  const burst = picked.filter(line => newest - line.at <= burstMs);
  if (!burst.length) return;
  const cleanNames = filters.includes("repeats");
  const text = burst.map(line => {
    const raw = cleanNames && line.repeatsNames ? line.text.replace(doubledName, "$1") : line.text;
    return filters.length ? cleanText(raw, filters, line) : raw;
  }).filter(Boolean).join("\n");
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
