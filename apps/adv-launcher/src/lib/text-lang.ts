/** Two-byte characters of a legacy encoding, asked of the platform's own decoder. */
function twoByte(encoding: string, first: readonly [number, number][], from: number): Set<string> {
  const decoder = new TextDecoder(encoding);
  const known = new Set<string>();
  for (const [low, high] of first) for (let a = low; a <= high; a++) {
    const bytes = new Uint8Array((0xfd - from) * 2);
    for (let b = from; b <= 0xfc; b++) bytes.set([a, b], (b - from) * 2);
    for (const char of decoder.decode(bytes)) known.add(char);
  }
  return known;
}

let japanese: Set<string> | undefined, simplified: Set<string> | undefined;
const seen = new Map<string, "ja" | "zh-Hans" | "zh-Hant">();

/**
 * The language whose font can draw all of a title. Titles are Japanese unless
 * they hold characters that Japanese does not have: a Japanese font would
 * leave those to another font, much thinner than the rest of the line.
 */
export function textLang(text: string): "ja" | "zh-Hans" | "zh-Hant" {
  const known = seen.get(text);
  if (known) return known;
  // JIS X 0208 with the additions of Windows, and GB 2312.
  japanese ??= twoByte("shift_jis", [[0x81, 0x9f], [0xe0, 0xfc]], 0x40);
  simplified ??= twoByte("gb2312", [[0xb0, 0xf7]], 0xa1);
  const foreign = (text.match(/\p{Script=Han}/gu) ?? []).filter((char) => !japanese!.has(char));
  const lang = foreign.some((char) => simplified!.has(char)) ? "zh-Hans"
    // A rare character among kana is still Japanese.
    : foreign.length && !/[\u3041-\u30fa]/.test(text) ? "zh-Hant" : "ja";
  if (seen.size >= 1024) seen.delete(seen.keys().next().value!);
  seen.set(text, lang);
  return lang;
}
