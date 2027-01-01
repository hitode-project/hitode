import { pitchPattern, type Word } from "./dictionary.ts";

/** What the host makes an Anki card from. It turns every text into HTML itself. */
export interface Card {
  word: string;
  reading: string;
  pitches: ReturnType<typeof pitchPattern>[];
  definitions: Word["definitions"];
  sentence: [before: string, word: string, after: string];
  translation: string;
  source: string;
  /** The line is still on screen, so a screenshot shows its scene. */
  current: boolean;
}

/** A card for `word`, looked up at `offset` in `text`. */
export function card(
  word: Word, text: string, offset: number, line: Pick<Card, "translation" | "source" | "current">,
): Card {
  const end = offset + word.length;
  const first = word.definitions[0]?.dictionary;
  return {
    word: word.text,
    reading: word.reading,
    pitches: word.pitches.map(fall => pitchPattern(word.reading || word.text, fall)),
    // The dictionary the player put first is enough for a card.
    definitions: word.definitions.filter(definition => definition.dictionary === first),
    sentence: [text.slice(0, offset), text.slice(offset, end), text.slice(end)],
    ...line,
  };
}

/** A saved glossary entry has a translation but no scene, reading or surrounding line. */
export function glossaryCard(original: string, translation: string, source: string): Card {
  return {
    word: original, reading: "", pitches: [], definitions: [],
    sentence: ["", original, ""], translation, source, current: false,
  };
}
