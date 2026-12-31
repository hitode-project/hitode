import { globalTables } from "./glossary";
import { call, commandQueue, invokeHost, subscribeHost } from "./bridge";
import { locale, t } from "./i18n.svelte";
import type { Surroundings } from "./subtitles";

export const defaultContextTurns = 4;

// Reuse existing language keys for glossary entries and subtitle colors.
const languages = [
  { id: "zh-CN", label: "简体中文", aliases: ["zh", "zh-hans", "中文", "简中", "简体", "chinese", "simplified chinese", "簡体字中国語"] },
  { id: "zh-TW", label: "繁體中文", aliases: ["zh-hant", "繁体中文", "繁中", "繁体", "繁體", "traditional chinese", "繁体字中国語"] },
  { id: "en", label: "English", aliases: ["英文", "英语", "英語"] },
  { id: "ja", label: "日本語", aliases: ["日语", "日文", "japanese"] },
];

export function translationTarget(name: string) {
  if (name === "auto") name = locale();
  const key = name.toLowerCase();
  const known = languages.find(({ id, label, aliases }) =>
    key === id.toLowerCase() || key === label.toLowerCase() || aliases.includes(key));
  const id = known?.id ?? name;
  const lang = known?.id ?? (/^en-[a-z]{2}$/.test(key) ? key : "");
  const color = lang.startsWith("zh") ? "zh" : lang.startsWith("en") ? "en" : "target:" + id;
  return { id, label: known?.label ?? name, lang, color };
}
/** Include custom targets received from other devices. */
export function glossaryTargets(selected: string, local?: Record<string, Vocabulary>) {
  const global = Object.keys(globalTables()).filter(key => key.startsWith("lang:")).map(key => key.slice(5));
  return [...new Set([...languages.map(language => language.id), selected, ...global, ...Object.keys(local ?? {})])];
}

export type TranslationTarget = ReturnType<typeof translationTarget>;

export interface TranslationConfig {
  profileId: string;
  profileName: string;
  profiles: { id: string; name: string; model: string; protocol: TranslationConfig["protocol"] }[];
  protocol: "openai" | "gemini" | "claude";
  baseUrl: string;
  allowLanHttp: boolean;
  activationId: string;
  model: string;
  target: string;
  contextTurns: number;
  effort: "low" | "medium" | "high" | null;
  maxTokens: number | null;
  systemPrompt: string;
  hasKey: boolean;
  plaintextCredentials?: boolean;
  revision: number;
}

export const protocols = [
  {
    value: "openai", label: "OpenAI", api: "Chat Completions",
    baseUrl: "https://api.openai.com/v1", model: "gpt-6.3-astra",
  },
  {
    value: "gemini", label: "Gemini", api: "GenerateContent",
    baseUrl: "https://generativelanguage.googleapis.com/v1beta", model: "gemini-4-neon",
  },
  {
    value: "claude", label: "Claude", api: "Messages",
    baseUrl: "https://api.anthropic.com/v1", model: "claude-opus-5-5",
  },
] satisfies { value: TranslationConfig["protocol"]; label: string; api: string; baseUrl: string; model: string }[];

export interface Vocabulary {
  terms: string;
  names: string;
  inherit?: boolean;
  /** When the player last changed or removed each entry, for sync. */
  edits?: Record<string, number>;
}

export function emptyTranslationConfig(): TranslationConfig {
  return {
    profileId: "", profileName: "", profiles: [],
    protocol: "openai", baseUrl: "", allowLanHttp: false, activationId: "", model: "", target: "auto",
    contextTurns: defaultContextTurns, effort: "low", maxTokens: null, systemPrompt: "", hasKey: false, revision: 0,
  };
}

export function translationConfig() {
  return call<TranslationConfig>("translation_config", {}, emptyTranslationConfig());
}

export function switchTranslationProfile(id: string) {
  return invokeHost<TranslationConfig>("switch_translation_profile", { id });
}

export function accessTranslationCredentials(
  config: TranslationConfig,
  action: { kind: "reveal" | "copy" } | { kind: "export"; password: string },
) {
  return invokeHost<string | null>("access_translation_credentials", {
    id: config.profileId, revision: config.revision, language: locale(), action,
  });
}

// Order native command acknowledgements, never the model's response.
const ordered = commandQueue();

export function clearTranslationContext(revision: number) {
  return ordered(() => call("clear_translation_context", { revision }, null));
}

export function translationError(reason: unknown): string {
  switch (reason) {
    case "verification": return t("未通过系统验证，请检查设备解锁设置后重试。");
    case "clipboard": return t("无法写入剪贴板。");
    case "transfer": return t("请检查迁移密码和加密配置。");
    case "transferSize": return t("加密配置超过 1 MiB。");
    case "profile": return t("翻译配置已变更，请重新选择。");
    case "address": return t("请使用 HTTPS 或本机回环地址。局域网 HTTP 需填写私有 IP 并明确允许。");
    case "model": return t("请输入模型名称。");
    case "key": return t("请检查 API 密钥格式。");
    case "storage": return t("无法读写翻译设置。");
    case "auth": return t("请检查 API 密钥和访问权限。");
    case "rateLimit": return t("翻译请求过多，请稍后重试。");
    case "timeout": return t("翻译请求超时。");
    case "network": return t("无法连接翻译服务。");
    case "models": return t("未获取到可用模型，可手动输入模型名称。");
    case "tokens": return t("最大输出 Token 数必须为正整数。");
    case "truncated": return t("译文已截断，请提高输出上限或降低思考强度。");
    case "filtered": return t("模型或服务拒绝翻译这段内容。");
    case "response": return t("翻译服务返回的内容无效或不完整。");
    case "payment": return t("服务要求付款，请检查余额或账单。");
    case "notFound": return t("未找到接口或模型，请检查地址与模型名称。");
    case "invalidRequest": return t("服务不接受请求，请检查模型和高级选项。");
    case "tooLarge": return t("请求过大，请减少上下文或词表。");
    case "server": return t("翻译服务异常，请稍后重试。");
    default: return t("翻译失败。");
  }
}

type Instructions = Vocabulary & { target: string };

export interface Usage {
  requests: number;
  reported: number;
  tokens: number;
}

interface Update {
  usage?: Usage;
  retryAfter?: number;
  omittedEffort?: boolean;
  request: string;
  text: string;
  done: boolean;
  error: string | null;
}

// Keep one listener for the game. Streaming updates replace the full result
// and may arrive after a newer line or cancellation.
export function translationStream(show: (update: Update) => void) {
  let active = "";
  // The last request the launcher received, which can lag behind `active`.
  let latest = "";
  // Each request ends with one final update, from the launcher or from here.
  const finishing = new Map<string, (update: Update) => void>();
  const ended = (request: string, error: string): Update => ({ request, text: "", error, done: true });
  let revision = 0;
  let sent: Instructions | undefined;
  function receive(update: Update) {
    if (update.request !== active) {
      const finish = finishing.get(update.request);
      if (!update.done || !finish) return;
      finishing.delete(update.request);
      finish(update);
      return;
    }
    // A new configuration cancels the current request and submits it again.
    if (update.error === "cancelled") return;
    if (update.done) active = "";
    show(update);
  }
  const listener = subscribeHost<Update>("game-translation", receive);
  const ready = listener.ready.then(() => true, () => false);

  // `finish` receives the end of the request this one replaces, with its
  // result if the service already had it. Without it that request is cancelled.
  function submit(reading?: { text: string; readyAt: number; revision: number; instructions: Instructions },
    mode: "normal" | "retry" | { history: Surroundings } = "normal", finish?: (update: Update) => void) {
    if (finish) {
      if (active) finishing.set(active, finish);
      else finish(ended("", "cancelled"));
    }
    if (!reading && !active) return;
    const request = crypto.getRandomValues(new Uint32Array(4)).join("-");
    active = reading ? request : "";
    void ordered(async () => {
      if (reading && !(await ready)) throw new Error("game-translation");
      if (reading && request !== active) return receive(ended(request, "cancelled"));
      const text = reading?.text ?? "";
      const settleMs = reading ? Math.max(0, Math.ceil(reading.readyAt - performance.now())) : 0;
      const instructions = reading && (reading.revision !== revision || reading.instructions !== sent)
        ? reading.instructions : null;
      const current = reading?.revision ?? revision;
      const keep = finishing.has(latest);
      await call("game_translate", { request, text, settleMs, revision: current, instructions, mode, keep }, null);
      latest = request;
      revision = current;
      sent = reading?.instructions;
    }).catch((reason) => {
      if (request === active) sent = undefined;
      receive(ended(request, String(reason)));
    });
  }
  function close() {
    listener.close();
    submit();
    for (const [request, finish] of finishing) finish(ended(request, "cancelled"));
    finishing.clear();
  }
  return { submit, close };
}
