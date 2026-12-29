import { SvelteMap, SvelteSet } from "svelte/reactivity";
import { call, commandQueue, subscribeHost } from "./bridge";
import { loadGameSetup, saveGameSetup } from "./fake-settings";
import { t } from "./i18n.svelte";
import { SourceConfidence, advanceLine, compose, menuRedraw, replacesHook, restoreSources, sourceKind, type Change, type Cleanup, type Line, type SubtitleOptions } from "./subtitles";

let nextSubscription = 0;

export class SubtitleReader {
  readonly lines = new SvelteMap<string, Line>();
  options = $state.raw<SubtitleOptions>({});
  readonly filters = $derived<Cleanup[]>(this.options.clean ?? ["repeats", "ruby", "controls"]);
  private manual = $state("");
  private hook = $state("");
  private gdi = $state("");
  // An explicit choice can distinguish live instances with identical hints.
  private explicit = false;
  private codeRequest = 0;
  private readonly sendReaderCommand = commandQueue();
  selected = $state.raw<string[]>([]);
  readonly candidates = new SvelteSet<string>();
  private confidence = new SourceConfidence();
  private stable = $state("");
  private competing = $state(false);
  preferred = $state("");
  hasAlternatives = $derived(!this.selected.length && !!this.stable && this.competing);
  needsConfirmation = $derived(this.selected.length
    ? this.selected.includes("") && this.candidates.size > 0
    : !this.stable && this.competing);
  reading = $derived(this.read(this.selected.length ? this.selected : [this.preferred]));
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

  read(sources: string[]) {
    return compose(this.lines, sources, this.filters);
  }

  save(patch: SubtitleOptions) {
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

  setDelay(delayMs: number) {
    this.save({ delayMs });
    void this.sendReaderCommand(() => call("game_set_subtitle_delay", { delayMs }, null))
      .catch(reason => { this.error = String(reason); });
  }

  toggle(filter: Cleanup) {
    const clean = this.filters;
    this.save({ clean: clean.includes(filter) ? clean.filter(f => f !== filter) : [...clean, filter] });
  }

  private reset() {
    this.lines.clear();
    this.candidates.clear();
    this.confidence = new SourceConfidence();
    this.stable = "";
    this.competing = false;
    this.codeRequest++;
    this.explicit = false;
    this.restoreSelection();
    this.manual = this.hook = this.gdi = this.preferred = this.activeCode = "";
  }

  private observe(change: Change, now: number, menu: boolean) {
    const { source, text, hook, manual } = change;
    const previous = this.lines.get(source);
    if (text) {
      this.lines.set(source, advanceLine(change, previous, now));
    } else {
      this.lines.delete(source);
      if (this.selected.includes(source)) this.explicit = false;
    }
    const kind = sourceKind(change, menu, this.candidates.has(source));
    if (kind === "candidate") this.candidates.add(source);
    else {
      this.candidates.delete(source);
      if (this.stable === source) this.stable = "";
    }
    if (kind === "ignore") {
      if (this.manual === source) this.manual = "";
      if (this.hook === source) this.hook = "";
      if (this.gdi === source) this.gdi = "";
    } else if (manual) this.manual = source;
    else if (!hook) this.gdi = source;
    else if (source !== this.hook && replacesHook(this.lines.get(this.hook), text, now)) this.hook = source;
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
      if (request !== this.codeRequest) return;
      switch (reason) {
        case "hookFormat": this.error = t("H-Code 格式应为 /H…@地址[:模块[:函数]]。"); break;
        case "hookOffset": this.error = t("请用十六进制填写 H-Code 地址和偏移量。"); break;
        case "hookRegister": this.error = t("H-Code 指定的 x86 寄存器无效。"); break;
        case "hookCodepage": this.error = t("请检查 H-Code 的代码页。"); break;
        case "hookType": this.error = t("暂不支持这种 H-Code 类型。"); break;
        case "hookSite": this.error = t("找不到对应指令，请检查模块是否已加载以及地址是否正确。"); break;
        case "hookBinding": this.error = t("无法启用 H-Code，请检查地址是否与已有探针冲突。"); break;
        default: this.error = String(reason);
      }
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
      const menu = menuRedraw(readings);
      let changed = false;
      for (const change of readings) {
        if (!change.source) {
          this.reset();
          restore();
        } else if (this.observe(change, now, menu)) changed = true;
      }
      if (readings.length) {
        const primary = this.manual || this.stable || this.hook || this.gdi || this.candidates.values().next().value || "";
        const result = this.confidence.evaluate(this.lines, this.candidates, primary, now);
        this.preferred = this.manual || result.preferred;
        this.stable = result.stable;
        this.competing = result.competing;
      }
      if (changed && !this.explicit && this.options.sources?.length) this.restoreSelection();
    });
    // WebKit can deliver concurrent commands out of order. Finish the old
    // subscription and install the listener before asking for fresh readings.
    void listener.ready.then(() => this.sendReaderCommand(async () => {
      if (!connected) return;
      started = true;
      if (this.options.delayMs !== undefined) {
        await call("game_set_subtitle_delay", { delayMs: this.options.delayMs }, null);
      }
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
