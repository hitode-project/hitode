import { untrack } from "svelte";
import { t } from "./i18n.svelte";
import { call, inTauri, invokeHost } from "./bridge";
import { device } from "./device.svelte";
import { playback } from "./playback";
import { reportedSystem } from "./advanced";
import { prefs } from "./prefs.svelte";
import { gameFilter } from "./upscaling.svelte";
import { fakeReportBase, fakeSavedPath, fakeSubmit } from "./fake-report";
import type { LaunchProblem } from "./launch-problem";
import type { CrashEntry } from "./failures.svelte";
import { codepageLabel } from "./format";
import { liveReportSummary, type RunSummary } from "./host";
import { vndbId, workKey } from "./metadata";
import {
  buildReport, crashDraft, issueDraft, manualSituation, reportText, NEW_ISSUE, PERF_ISSUES,
  type PerfIssue, type Report, type ReportApiGaps, type ReportBase, type ReportDiagnostics,
  type ReportFailure, type ReportHang, type ReportMessage, type ReportPerf, type ReportRun,
  type ReportSettings, type ReportTimeline, type ReportTitle, type Situation,
} from "./report";
import type { Game } from "./types";

// The report form shared by the desktop and phone report screens: what the
// user picked, the rows of "将发送的内容", the assembled report and the
// submit / save flow.

export type ReportView = "form" | "sending" | "sent" | "error" | "saved";
/** Rows the user may leave out of the report. */
export type Optional = "title" | "failure" | "perf" | "gaps" | "note";

export const FEEDBACK_HINT = "通过邮件或 GitHub 反馈时，可以附上截图、诊断报告或脱敏日志，帮助我们更快定位问题并回复你。";

export const SITUATIONS: [Situation, string][] = [
  ["no_start", "无法启动"], ["freeze", "卡死"], ["crash", "闪退"],
  ["stutter", "卡顿、掉帧"], ["graphics", "画面异常"], ["sound_video", "声音或视频异常"],
  ["input", "操作异常"], ["save", "存档读档异常"], ["heat", "发热、耗电异常"],
  ["other", "其他"],
];

/** What the report screen shows and sends besides the user's own choices. */
export interface ReportContext {
  gameId: string;
  base: ReportBase;
  hasMetadata: boolean;
  title: Omit<ReportTitle, "edition"> | null;
  run: ReportRun | null;
  timeline: ReportTimeline | null;
  /** Header line under the game title. */
  build: string;
  /** Read-only rows of "将发送的内容". */
  exeLabel: string;
  versionLabel: string;
  platformLabel: string;
  codepageLabel: string;
  failureLabel: string;
  /** From the last run this session; null when it recorded none. */
  failure: ReportFailure | null;
  hang: ReportHang | null;
  diagnostics: ReportDiagnostics | null;
  perfLabel: string;
  perf: ReportPerf | null;
  /** Null when the last run met no unimplemented API. */
  apiGaps: ReportApiGaps | null;
}

const OS_NAMES: Record<string, string> = { windows: "Windows", macos: "macOS", linux: "Linux", android: "Android", ios: "iOS" };
const NOT_RUN = "未运行过";

export function failureLabel(summary: { failure?: ReportFailure | null } | null | undefined): string {
  if (!summary) return t(NOT_RUN);
  const f = summary.failure;
  if (!f) return t("没有记录到失败");
  if (f.kind === "api") return t("未实现 · {0}", f.api ?? t("未知接口"));
  if (f.kind === "nt_unsupported") {
    const detail = [f.op ?? f.source, f.code].filter(Boolean).join(" ");
    return t("未支持 · {0}", detail || t("系统调用"));
  }
  if (f.kind === "missing_dll") return t("缺少组件 · {0}", f.dlls?.join(", ") || f.code || "DLL");
  if (f.kind === "cpu") return t("CPU 异常 · {0}", f.cpu_fault ?? f.code ?? t("未知"));
  if (f.kind === "host_error") {
    const detail = [f.source, f.op, f.code].filter(Boolean).join(" ");
    return t("宿主错误 · {0}", detail || t("未知"));
  }
  if (f.kind === "host_panic") {
    const detail = f.panic?.location ?? f.panic?.thread ?? t("内部异常");
    return t("内部异常 · {0}", detail);
  }
  return t("运行时错误");
}

function perfLabel(summary: RunSummary | null | undefined): string {
  if (!summary) return t(NOT_RUN);
  const p = summary.perf;
  if (!p) return t("没有帧时间记录");
  return t("帧时间 p50 {0} ms · p95 {1} ms", p.frame_ms_p50.toFixed(1), p.frame_ms_p95.toFixed(1));
}

function gapsLabel(gaps: ReportApiGaps): string {
  return t("已调用 {0} · 仅导入 {1}", String(gaps.called.length), String(gaps.imported.length));
}

/**
 * The report context of `game`: the host identifies the build, platform and
 * main program (report_base), and the failure and frame timing come from the
 * game's last run this session (`summary`; missing when it has not run).
 */
export async function loadReportContext(
  game: Game,
  summary: RunSummary | null | undefined,
  phone: boolean,
  mode: "live" | "failed" | "last" = "last",
): Promise<ReportContext> {
  if (mode === "live") {
    // A missing live snapshot says nothing about the previous session.
    summary = await liveReportSummary().catch(() => null);
  }
  const played = playback(game.id);
  const recorded = summary?.settings;
  const settings: ReportSettings = recorded
    ? {
        ...(recorded.tuning ? { tuning: recorded.tuning } : {}),
        ...(recorded.system ? { system: recorded.system } : {}),
        ...(recorded.upscaler === undefined ? {} : { upscaler: recorded.upscaler }),
        ...(recorded.scaling === undefined ? {} : { scaling: recorded.scaling }),
        ...(recorded.fast_forward === undefined ? {} : { fast_forward: recorded.fast_forward }),
        touch_mode: prefs.touchMode, font_files: recorded.font_files, font_overrides: recorded.font_overrides,
        font_smoothing: recorded.font_smoothing, discs: recorded.discs,
      }
    : {
        ...(played.tuning ? { tuning: played.tuning } : {}),
        ...(Object.keys(played.system).length ? { system: reportedSystem(played.system) } : {}),
        upscaler: gameFilter(game.id), scaling: played.scale === "int" ? "integer" : played.scale,
        fast_forward: played.toggle ? "toggle" : "hold", touch_mode: prefs.touchMode,
        font_files: played.fontFiles.length, font_overrides: Object.keys(played.fontFamilies).length,
        font_smoothing: played.smoothing, discs: played.discs.length,
      };
  const base = await call<ReportBase>(
    "report_base",
    { exe: `${game.path}/${game.exe}`, codepage: game.codepage, settings, graphics: summary?.graphics ?? null, failed: mode === "failed" || !!summary?.failure },
    fakeReportBase(game, phone),
  );
  base.platform.settings = settings;
  return describeReport(game.id, game, base, summary);
}

function describeReport(gameId: string, game: Game | undefined, base: ReportBase, summary: RunSummary | null | undefined): ReportContext {
  const { app, platform } = base;
  const sha = base.game.exe_sha256;
  const vndb = vndbId(game);
  const platformName = `${OS_NAMES[platform.os] ?? platform.os} ${platform.os_major} · ${platform.model}`;
  return {
    gameId,
    base,
    hasMetadata: !!game && workKey(game) !== null,
    title: game && vndb ? { vndb, name: game.vndb?.title ?? game.works?.[0]?.title ?? game.title } : null,
    run: summary?.run ?? null,
    timeline: summary?.timeline ?? null,
    build: `hitode ${app.version} · ${platformName}`,
    exeLabel: `sha256 ${sha.slice(0, 4)}…${sha.slice(-4)} · ${(base.game.exe_size / 1048576).toFixed(1)} MB`,
    versionLabel: `${app.version} (${app.build})`,
    platformLabel: platformName,
    codepageLabel: `${base.game.codepage} ${codepageLabel(base.game.codepage)}`,
    failureLabel: failureLabel(summary),
    failure: summary?.failure ?? null,
    hang: summary?.hang ?? null,
    diagnostics: summary?.diagnostics ?? null,
    perfLabel: perfLabel(summary),
    perf: summary?.perf ?? null,
    apiGaps: summary?.api_gaps ?? null,
  };
}

export interface ReportRow {
  id: string;
  label: string;
  value: string;
  /** Use the UI font for player text and titles. */
  txt?: boolean;
  locked: boolean;
  optional?: Optional;
  /** The user left this row out. */
  removed: boolean;
}

export async function copyText(text: string, parent: HTMLElement = document.body): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall back to selection inside the active dialog on older webviews.
  }
  const area = document.createElement("textarea");
  const focus = document.activeElement;
  try {
    area.value = text;
    area.readOnly = true;
    area.style.cssText = "position:fixed;opacity:0";
    parent.appendChild(area);
    area.select();
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    area.remove();
    if (focus instanceof HTMLElement) focus.focus({ preventScroll: true });
  }
}

async function openIssueUrl(url: string) {
  if (!inTauri) window.open(url, "_blank", "noopener");
  else if (device.platform === "android") await invokeHost("open_issue_in_browser", { url });
  else await invokeHost("plugin:opener|open_url", device.platform === "ios" ? { url, with: "inAppBrowser" } : { url });
}

/** A missing executable cannot produce a validated attachment. Open a blank public template. */
export function openIssueTemplate() {
  return openIssueUrl(NEW_ISSUE + "template=game-issue.yml");
}

export abstract class ReportDelivery {
  abstract readonly report: Report | null;
  /** Archived reports use the fields on the saved report itself. */
  get message(): ReportMessage | undefined { return undefined; }
  view = $state<ReportView>("form");
  deliveryError = $state("");
  attachReport = $state(false);
  savedPath = $state("");
  get savedLocation(): string {
    return device.platform === "ios" ? `Hitode/Reports/${this.savedPath.split("/").pop()}` : this.savedPath;
  }
  savedJson = $state("");
  copied = $state(false);
  sharing = $state(false);
  shareError = $state(false);
  readonly sending = $derived(this.view === "sending");
  get raw(): string {
    return this.report ? JSON.stringify(this.report, null, 2) : "";
  }

  async openIssue(): Promise<void> {
    if (!this.report || this.sending) return;
    // The editable form can change while the host validates the attachment.
    const report = $state.snapshot(this.report);
    const message = $state.snapshot(this.message);
    this.deliveryError = "";
    this.attachReport = false;
    this.copied = false;
    try {
      const json = await call<string>("report_json", { report }, JSON.stringify(report, null, 2));
      const { url, attachReport } = issueDraft(report, json, message);
      if (attachReport) {
        if (!(await this.save({ report, json }))) return;
        this.attachReport = true;
        await this.copy();
      }
      await openIssueUrl(url);
    } catch {
      this.view = "form";
      this.deliveryError = t("没能打开问题页，请再试一次");
    }
  }

  async save(validated?: { report: Report; json: string }): Promise<boolean> {
    const report = validated?.report ?? $state.snapshot(this.report);
    if (!report || this.sending) return false;
    try {
      const json = validated?.json ?? (await call<string>("report_json", { report }, JSON.stringify(report, null, 2)));
      this.savedPath = await call<string>("save_report", { report }, fakeSavedPath());
      this.savedJson = json;
      this.copied = false;
      this.shareError = false;
      this.view = "saved";
      return true;
    } catch (error) {
      this.deliveryError = t("未能保存报告");
      console.error("save_report failed", error);
      return false;
    }
  }

  async copy(): Promise<boolean> {
    const json = this.savedJson || this.raw;
    if (!json) return false;
    const block = `\`\`\`json\n${json}\n\`\`\``;
    this.copied = await copyText(block);
    return this.copied;
  }

  async share(): Promise<void> {
    this.sharing = true;
    this.shareError = false;
    try {
      await call("share_report", { path: this.savedPath }, null);
    } catch {
      this.shareError = true;
    } finally {
      this.sharing = false;
    }
  }
}

/** What was written about a game and not sent yet, kept until the launcher closes. */
const drafts = new Map<string, { note: string; off: Record<Optional, boolean> }>();

export class ReportForm extends ReportDelivery {
  crashEnded = $state<number>();
  recovering = $state(false);
  submitError = $state("");
  situation = $state<Situation>("no_start");
  edition = $state("");
  editionUnknown = $state(false);
  issues = $state<Partial<Record<PerfIssue, boolean>>>({});
  note = $state("");
  off = $state<Record<Optional, boolean>>({ title: false, failure: false, perf: false, gaps: false, note: false });
  rawOpen = $state(false);
  /** Null while loading. */
  context = $state<ReportContext | null>(null);
  /** Why the context could not be loaded (e.g. the main program is gone). */
  loadError = $state("");

  #ctx = (): ReportContext | null => this.context;

  /** Create during component initialisation: loads the context of the game `game()` returns. */
  constructor(
    game: () => Game | undefined,
    summary: () => RunSummary | null | undefined,
    phone: boolean,
    isRunning: () => boolean,
    source: () => { crash: CrashEntry | undefined; problem: LaunchProblem | undefined },
  ) {
    super();
    // Automatic reports and history must never pick up a previous session or its notes.
    const { crash, problem } = untrack(source);
    if (crash) {
      this.#useCrash(crash, untrack(game));
      return;
    }
    if (problem) {
      this.situation = problem.situation;
      const current = untrack(game);
      if (current) void this.#openProblem(problem, current, phone);
      return;
    }
    const id = untrack(game)?.id;
    if (id) {
      const draft = drafts.get(id);
      if (draft) {
        this.note = draft.note;
        this.off = { ...draft.off };
      }
      $effect(() => {
        const off = { ...this.off };
        if ((this.trimmed || Object.values(off).some(Boolean)) && this.view !== "sent" && this.view !== "saved") {
          drafts.set(id, { note: this.note, off });
        } else drafts.delete(id);
      });
    }
    $effect(() => {
      const g = game();
      const running = isRunning();
      const s = running ? null : summary();
      this.context = null;
      this.loadError = "";
      if (!g) return;
      let live = true;
      loadReportContext(g, s, phone, running ? "live" : "last").then(
        (ctx) => {
          if (live) {
            this.context = ctx;
            this.situation = manualSituation(ctx, running);
          }
        },
        (error: unknown) => {
          if (live) this.loadError = String(error);
        },
      );
      return () => {
        live = false;
      };
    });
  }

  #useCrash(entry: CrashEntry, game: Game | undefined): void {
    const draft = crashDraft(entry.report);
    this.crashEnded = entry.ended;
    this.context = describeReport(entry.id, game, draft.base, draft.summary);
    this.situation = draft.situation;
  }

  async #openProblem(problem: LaunchProblem, game: Game, phone: boolean): Promise<void> {
    try {
      const entry = await problem.archive;
      if (entry) {
        this.#useCrash(entry, game);
        return;
      }
      this.context = await loadReportContext(game, problem.summary, phone, "failed");
    } catch (error) {
      this.loadError = String(error);
    }
  }

  readonly isPerf = $derived(this.situation === "stutter");
  readonly trimmed = $derived(this.note.trim());
  readonly text = $derived(reportText(
    this.off.title ? null : this.context?.title ?? null,
    this.editionUnknown ? t("不清楚") : this.edition,
    this.off.note ? "" : this.note,
  ));

  override get message() { return this.text.message; }
  readonly canDeliver = $derived(!!this.context && !this.sending && !this.recovering && !this.text.overflow);
  readonly canSubmit = $derived(this.canDeliver && this.text.canSubmit);

  readonly reportHint = $derived.by(() => {
    const ctx = this.#ctx();
    if (!ctx || ctx.title || this.off.note) return "";
    return ctx.hasMetadata
      ? t("请在补充说明里注明游戏全名。")
      : t("报告不会自动带上游戏名。请在补充说明里写明游戏全名。");
  });

  readonly rows = $derived.by((): ReportRow[] => {
    const ctx = this.#ctx();
    if (!ctx) return [];
    const list: Omit<ReportRow, "removed">[] = [
      { id: "exe", label: t("程序指纹"), value: ctx.exeLabel, locked: true },
      { id: "ver", label: t("Hitode 版本"), value: ctx.versionLabel, locked: true },
      { id: "plat", label: t("平台"), value: ctx.platformLabel, locked: true },
      { id: "cp", label: t("编码"), value: ctx.codepageLabel, locked: true },
    ];
    if (ctx.title) {
      const value = [ctx.title.name, ctx.title.vndb].join(" · ");
      list.push({ id: "title", label: t("游戏名称"), value, txt: true, locked: false, optional: "title" });
    }
    if (this.message.edition)
      list.push({ id: "edition", label: t("版本与补丁"), value: this.message.edition, txt: true, locked: true });
    // Keep observed failures and performance regardless of which symptom tile the player picks.
    if (ctx.failure)
      list.push({ id: "fail", label: t("失败信息"), value: ctx.failureLabel, locked: this.situation === "no_start", optional: "failure" });
    if (ctx.perf || this.isPerf) list.push({ id: "perf", label: t("性能"), value: ctx.perfLabel, locked: false, optional: "perf" });
    // Gaps the game survived matter in every situation.
    if (ctx.apiGaps) list.push({ id: "gaps", label: t("未实现接口"), value: gapsLabel(ctx.apiGaps), locked: false, optional: "gaps" });
    if (this.trimmed) list.push({ id: "note", label: t("备注"), value: this.trimmed, txt: true, locked: false, optional: "note" });
    return list.map((r) => ({ ...r, removed: !r.locked && r.optional !== undefined && this.off[r.optional] }));
  });

  readonly report = $derived.by((): Report | null => {
    const ctx = this.#ctx();
    if (!ctx) return null;
    const { situation, text, off } = this;
    const keepFailure = situation === "no_start" || !off.failure;
    return buildReport(ctx.base, {
      situation,
      title: text.title,
      keepTitle: !off.title,
      run: ctx.run,
      timeline: ctx.timeline,
      perfIssues: PERF_ISSUES.filter((k) => this.issues[k]),
      note: text.note,
      failure: keepFailure ? ctx.failure : null,
      hang: ctx.hang,
      diagnostics: ctx.diagnostics,
      perf: !off.perf ? ctx.perf : null,
      apiGaps: off.gaps ? null : ctx.apiGaps,
    });
  });

  toggleIssue(key: PerfIssue): void {
    this.issues[key] = !this.issues[key];
  }

  async submit(): Promise<void> {
    const report = this.report;
    const gameId = this.context?.gameId;
    if (!report || !gameId || !this.canSubmit) return;
    this.deliveryError = "";
    this.submitError = "";
    this.view = "sending";
    try {
      if (inTauri) await invokeHost("submit_report", { gameId, report, crashEnded: this.crashEnded ?? null });
      else fakeSubmit(gameId, report, this.crashEnded);
      this.view = "sent";
    } catch (error) {
      switch (error) {
        case "submitted": this.view = "sent"; return;
        case "pending": this.submitError = t("上次提交尚未确认。如需修改报告，请先在「报告记录」中撤回。"); break;
        case "unavailable": this.submitError = t("报告服务暂不可用，本次未上传。请稍后重试。"); break;
        case "large": this.submitError = t("报告超过 256 KiB，请精简内容或保存为文件。"); break;
        case "invalid": this.submitError = t("报告格式有误，请检查内容或保存为文件。"); break;
        case "limited": this.submitError = t("提交过于频繁，请稍后重试。"); break;
        case "storage": this.submitError = t("无法保存提交记录，请检查设备存储空间。"); break;
        default: this.submitError = t("未能确认提交结果。可重试，或在「报告记录」中撤回。");
      }
      this.view = "error";
    }
  }

}
