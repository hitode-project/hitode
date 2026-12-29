<script lang="ts">
  import { card } from "../lib/anki";
  import { addCard, lookUp } from "../lib/dictionaries.svelte";
  import { wordStart, type Lookup, type Word } from "../lib/dictionary";
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import WordLookup from "./WordLookup.svelte";

  let field: HTMLInputElement;
  let text = $state("");
  let translation = $state("");
  let lookup = $state.raw<{ offset: number; result?: Lookup }>();
  let request = 0;

  let pasteError = $state("");
  async function paste() {
    close();
    const current = request;
    try {
      const value = (await navigator.clipboard.readText()).trim();
      if (current !== request) return;
      if (wordStart(value, 0) === undefined) throw new Error();
      text = value;
      await search(0);
    } catch {
      if (current !== request) return;
      pasteError = t("无法读取有效文本，请手动粘贴。");
      field.focus();
    }
  }

  function close() {
    pasteError = "";
    request++;
    lookup = undefined;
  }

  async function search(from: number) {
    close();
    const offset = wordStart(text, from);
    if (offset === undefined) return;
    const current = request;
    try {
      const result = await lookUp(text.slice(offset));
      if (request === current) lookup = { offset, result };
    } catch {
      if (request === current) lookup = { offset };
    }
  }

  function add(word: Word) {
    return addCard(card(word, text, lookup!.offset, { translation, source: "", current: false }), prefs.ankiDeck);
  }
</script>

<form onsubmit={event => {
  event.preventDefault();
  const start = field.selectionStart ?? 0;
  void search(start === text.length ? 0 : start);
}}>
  <label class="field input-wrap">
    <input bind:this={field} bind:value={text} oninput={close} aria-label={t("原文")}
      placeholder={t("粘贴原文，将光标放在要查的词前")} spellcheck="false" />
  </label>
  {#if prefs.ankiCards}
    <label class="field input-wrap">
      <input bind:value={translation} aria-label={t("译文")} placeholder={t("译文")} spellcheck="false" />
    </label>
  {/if}
  <button class="secondary" disabled={wordStart(text, 0) === undefined}>{t("查词")}</button>
  <button type="button" class="quiet" onclick={paste}>{t("粘贴并查词")}</button>
</form>
{#if pasteError}<p role="alert">{pasteError}</p>{/if}
{#if lookup}
  {@const next = wordStart(text, lookup.offset + (lookup.result?.words[0]?.length || 1))}
  {#key lookup}
    <WordLookup result={lookup.result} onclose={close} onadd={prefs.ankiCards ? add : undefined}
      onnext={next === undefined ? undefined : () => search(next)} />
  {/key}
{/if}

<style>
  form { display: flex; gap: var(--inline-gap); align-items: center; flex-wrap: wrap; margin-top: var(--form-gap); }
  .input-wrap { min-width: 0; flex: 1 1 160px; }
  .input-wrap:first-child { flex-grow: 2; flex-basis: 260px; }
</style>
