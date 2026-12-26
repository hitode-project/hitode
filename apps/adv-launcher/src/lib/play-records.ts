import type { Source } from "./metadata";
import type { Game } from "./types";

export const statuses = { wish: "想玩", doing: "在玩", done: "玩过", on_hold: "搁置", dropped: "抛弃" };
export const recommendations = { strong_no: "很不推荐", no: "不推荐", neutral: "一般", yes: "推荐", strong_yes: "强烈推荐" };
export const spoilers = { none: "无剧透", portion: "部分剧透", serious: "严重剧透" };
export type Status = keyof typeof statuses;
export type Recommend = keyof typeof recommendations;
export type Spoiler = keyof typeof spoilers;
export type Account = { name: string; id: string; revision: string; persistent: boolean };
export type Target = { source: Source; work: string; gameId: string; revision: string };
export type Remote = {
  status: Status | null;
  score: number | null;
  comment: string | null;
  private: boolean | null;
  minutes: number | null;
  notes: string | null;
  started: string | null;
  finished: string | null;
  recommend: Recommend | null;
  spoiler: Spoiler | null;
  completion: string | null;
  aspects: Record<string, number> | null;
  labels: number[];
};
export type Change =
  | { kind: "status"; status: Status; private: boolean }
  | { kind: "minutes" }
  | { kind: "dates"; started: string | null; finished: string | null }
  | { kind: "notes"; notes: string }
  | { kind: "rating"; score: number; recommend?: Recommend; spoiler?: Spoiler; comment?: string };

export interface Draft {
  status: Status | "";
  score: number | undefined;
  comment: string;
  recommend: Recommend | "";
  spoiler: Spoiler;
  notes: string;
  started: string;
  finished: string;
}

export function workId(game: Pick<Game, "works" | "vndb">, source: Source): string | undefined {
  return source === "vndb" ? game.vndb?.id : game.works?.find((w) => w.source === source)?.id;
}

export function blankDraft(history: Game["history"]): Draft {
  return { status: "", score: undefined, comment: "", recommend: "", spoiler: "none", notes: "",
    started: Object.keys(history).filter((d) => (history[d] ?? 0) > 0).sort()[0] ?? "", finished: "" };
}

// Import only fields the provider returned. Never synthesize local sessions.
export function imported(draft: Draft, remote: Remote): Draft {
  return {
    status: remote.status ?? draft.status,
    score: remote.score === null ? draft.score : remote.score / 10,
    comment: remote.comment?.trim() ? remote.comment : draft.comment,
    recommend: remote.recommend ?? draft.recommend,
    spoiler: remote.comment?.trim() ? remote.spoiler ?? "none" : draft.spoiler,
    notes: remote.notes?.trim() ? remote.notes : draft.notes,
    started: remote.started ?? draft.started,
    finished: remote.finished ?? draft.finished,
  };
}

export function rating(source: Source, draft: Draft, includeText: boolean, prior: Remote): Change | null {
  const { score, comment, recommend, spoiler } = draft;
  if (score === undefined || !Number.isFinite(score) || score < 1 || score > 10) return null;
  const tenths = Math.round(score * 10);
  if (source === "vndb") return { kind: "rating", score: tenths };
  if (source === "bangumi" && !prior.status) return null;
  if (source === "nextmoe" && !(recommend || prior.recommend)) return null;
  if (includeText && source === "nextmoe" && [...comment].length > 2000) return null;
  return {
    kind: "rating", score: Math.round(tenths / 10) * 10,
    ...(source === "nextmoe" && recommend ? { recommend } : {}),
    ...(includeText ? { comment, ...(source === "nextmoe" ? { spoiler } : {}) } : {}),
  };
}

export function matchesTarget(a: Target | null, b: Target): boolean {
  return !!a && a.source === b.source && a.gameId === b.gameId && a.work === b.work && a.revision === b.revision;
}

export const errors: Record<string, string> = {
  changed: "账号或作品已变更，请刷新。",
  expired: "令牌失效，请重新绑定账号。",
  denied: "授权失败，请检查令牌权限。",
  network: "网络异常，请刷新后核对记录。",
  conflict: "远端记录已改变，请刷新后再提交。",
  invalid: "平台未接受请求，请检查输入和权限。",
  storage: "无法读取凭据，请解锁设备或解除绑定。",
  cancelled: "已取消登录",
  timeout: "登录已超时，请重试。",
  browser: "无法打开浏览器或接收授权回调。",
  limited: "已达到请求上限，请稍后再试。",
  tracking: "请先在设置中开启记录游玩时间。",
  duration: "累计时长超过 NextMoe 的 60000 分钟上限。",
  unconfirmed: "已提交但未能读取结果，请刷新核对。",
  local: "无法保存到本机。",
};
export function errorText(error: unknown): string {
  const key = String(error);
  return Object.hasOwn(errors, key) ? errors[key]! : "平台暂时不可用，请稍后刷新。";
}
