/** A plain element of a definition. The host drops every other element and all attributes. */
export interface DefinitionElement {
  tag: "br" | "div" | "li" | "ol" | "rt" | "ruby" | "small" | "table" | "td" | "th" | "tr" | "ul";
  content?: DefinitionNode[];
}
export type DefinitionNode = string | DefinitionElement;

export interface Word {
  text: string;
  reading: string;
  spellings: string[];
  surface: string;
  pitches: number[];
  frequencies: { dictionary: string; text: string }[];
  definitions: { dictionary: string; tags: string; content: DefinitionNode[][] }[];
}

export interface Lookup {
  /** How much of the text the longest match covers. */
  length: number;
  words: Word[];
}

export interface Dictionary {
  id: string;
  title: string;
  revision: string;
  attribution: string;
  terms: number;
  details: number;
  bytes: number;
}

/** The morae of a reading, each with whether it is high when the pitch falls after mora `fall`. */
export function pitchPattern(reading: string, fall: number) {
  const morae = reading.match(/.[ぁぃぅぇぉゃゅょゎァィゥェォャュョヮ]*/gu) ?? [];
  return morae.map((text, i) => ({
    text,
    high: fall === 1 ? i === 0 : i > 0 && (fall === 0 || i < fall),
    falls: i + 1 === fall,
  }));
}

/** Where the next word can begin at or after `from`, or undefined at the end of the text. */
export function wordStart(text: string, from: number): number | undefined {
  const next = text.slice(from).search(/[\p{L}\p{N}]/u);
  return next < 0 ? undefined : from + next;
}

/** The offset of the character of `element`'s text drawn at a point. */
export function characterAt(element: Element, x: number, y: number): number | undefined {
  const caret = document.caretRangeFromPoint(x, y);
  const node = caret?.startContainer;
  if (!caret || !(node instanceof Text) || !element.contains(node)) return;
  // The caret goes to the nearer side of the character.
  const range = document.createRange();
  for (const offset of [caret.startOffset, caret.startOffset - 1]) {
    if (offset < 0 || offset >= node.length) continue;
    range.setStart(node, offset);
    range.setEnd(node, offset + 1);
    for (const box of range.getClientRects()) {
      const slack = box.height / 4;
      if (x >= box.left && x <= box.right && y >= box.top - slack && y <= box.bottom + slack) return offset;
    }
  }
}

/** Mark the looked-up part of `element`'s text until the returned function runs. */
export function highlight(element: Element, offset: number, length: number): () => void {
  const node = element.firstChild;
  // Before Safari 17.2 the popup alone names the word.
  if (!("highlights" in CSS) || !(node instanceof Text)) return () => {};
  const range = new StaticRange({
    startContainer: node, startOffset: offset, endContainer: node, endOffset: Math.min(node.length, offset + length),
  });
  CSS.highlights.set("lookup", new Highlight(range));
  return () => CSS.highlights.delete("lookup");
}
