import { SvelteMap } from "svelte/reactivity";
import { call, commandQueue, subscribeHost } from "./bridge";
import { loadGameSetup, saveGameSetup } from "./fake-settings";
import { t } from "./i18n.svelte";
import { advanceLine, compose, restoreSources, type Change, type Cleanup, type Line, type SubtitleOptions } from "./subtitles";

let nextSubscription = 0;

export class SubtitleReader {
  readonly lines = new SvelteMap<string, Line>();
  options = $state.raw<SubtitleOptions>({});
  private manual = $state("");
  private hook = $state("");
  private gdi = $state("");
  // An explicit choice can distinguish live instances with identical hints.
  private explicit = false;
  private codeRequest = 0;
  private readonly sendReaderCommand = commandQueue();
  selected = $state.raw<string[]>([]);
  reading = $derived(compose(this.lines, this.selected.length ? this.selected :
    [this.manual || this.hook || this.gdi], this.options.clean ?? []));
  activeCode = $state("");
  skipping = $state(false);
  busy = $state(false);
  error = $state("");

  private gameId: string;
  private codepage: number;
  constructor(gameId: string, codepage: number) {
    this.gameId = gameId;
    this.codepage = codepage;
    this.options = loadGameSetup(gameId, codepage).subtitles ?? {};
    this.restoreSelection();
  }

  private save(patch: SubtitleOptions) {
    const setup = loadGameSetup(this.gameId, this.codepage);
    setup.subtitles = { ...this.options, ...patch };
    this.options = setup.subtitles;
    try {
      saveGameSetup(this.gameId, setup);
      this.error = "";
    } catch {
      this.error = t("字幕设置仅在本局生效，无法保存。");
    }
  }

  select(names: string[]) {
    this.explicit = true;
    this.selected = names.filter(name => this.lines.has(name));
    this.save({ sources: this.selected.map(name => this.lines.get(name)!.signature) });
  }

  private restoreSelection() {
    const keys = this.options.sources;
    this.selected = keys?.length ? restoreSources(this.lines, keys) : [];
  }

  toggle(filter: Cleanup) {
    const clean = this.options.clean ?? [];
    this.save({ clean: clean.includes(filter) ? clean.filter(f => f !== filter) : [...clean, filter] });
  }

  private reset() {
    this.lines.clear();
    this.codeRequest++;
    this.explicit = false;
    this.restoreSelection();
    this.manual = this.hook = this.gdi = this.activeCode = "";
  }

  private observe(change: Change, now: number) {
    const { source, text, hook, manual } = change;
    const previous = this.lines.get(source);
    if (text) {
      this.lines.set(source, advanceLine(change, previous, now));
    } else {
      this.lines.delete(source);
      if (this.selected.includes(source)) this.explicit = false;
    }
    // Recheck each change. A manual selection can still read paths or non-Japanese text.
    const japanese = /[\p{Script=Hiragana}\p{Script=Katakana}]/u.test(text) ||
      (/\p{Script=Han}/u.test(text) && !/\p{Script=Latin}/u.test(text));
    if (!japanese || /[a-z]:[\\/]|\\\\/i.test(text)) {
      if (this.manual === source) this.manual = "";
      if (this.hook === source) this.hook = "";
      if (this.gdi === source) this.gdi = "";
    } else if (manual) this.manual = source;
    else if (!hook) this.gdi = source;
    else if (source !== this.hook) {
      const line = this.lines.get(this.hook)?.text.replace(/\s/g, "");
      if (!line?.includes(text.replace(/\s/g, ""))) this.hook = source;
    }
    return !previous || !text;
  }

  async setCode(code: string) {
    const request = ++this.codeRequest;
    this.error = "";
    this.busy = true;
    try {
      await this.sendReaderCommand(async () => {
        if (request === this.codeRequest) await call("game_set_text_hook", { code }, null);
      });
      if (request !== this.codeRequest) return;
      this.activeCode = code;
      if (code !== (this.options.code ?? "")) {
        this.explicit = false;
        this.save({ code, sources: [] });
        this.restoreSelection();
      }
    } catch (reason) {
      if (request === this.codeRequest) this.error = String(reason);
    } finally {
      if (request === this.codeRequest) this.busy = false;
    }
  }

  connect(failed: (reason: string) => void) {
    let connected = true;
    let started = false;
    this.busy = true;
    this.error = "";
    const restore = () => {
      if (this.options.code) void this.setCode(this.options.code);
      else this.busy = false;
    };
    // Batches from the previous reader can still be in transit after a restart.
    const subscription = ++nextSubscription;
    type Batch = { readings: Change[]; skipping: boolean };
    const listener = subscribeHost<Batch>(`game-subtitle-${subscription}`, ({ readings, skipping }) => {
      this.skipping = skipping;
      const now = performance.now();
      let changed = false;
      for (const change of readings) {
        if (!change.source) {
          this.reset();
          restore();
        } else if (this.observe(change, now)) changed = true;
      }
      if (changed && !this.explicit && this.options.sources?.length) this.restoreSelection();
    });
    // WebKit can deliver concurrent commands out of order. Finish the old
    // subscription and install the listener before asking for fresh readings.
    void listener.ready.then(() => this.sendReaderCommand(async () => {
      if (!connected) return;
      started = true;
      await call("game_set_subtitles", { subscription }, null);
      if (connected) restore();
    })).catch(reason => { if (connected) failed(String(reason)); });
    return () => {
      connected = false;
      listener.close();
      this.reset();
      this.skipping = false;
      this.busy = false;
      if (started) void this.sendReaderCommand(() => call("game_set_subtitles", { subscription: null }, null))
        .catch(reason => { this.error = String(reason); });
    };
  }
}
