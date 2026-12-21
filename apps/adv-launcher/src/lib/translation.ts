import { call, commandQueue, invokeHost, subscribeHost } from "./bridge";
import { locale, t } from "./i18n.svelte";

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
export type TranslationTarget = ReturnType<typeof translationTarget>;

export interface TranslationConfig {
  profileId: string;
  profileName: string;
  profiles: { id: string; name: string; model: string; protocol: TranslationConfig["protocol"] }[];
  protocol: "openai" | "gemini" | "claude";
  baseUrl: string;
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
}

export function emptyTranslationConfig(): TranslationConfig {
  return {
    profileId: "", profileName: "", profiles: [],
    protocol: "openai", baseUrl: "", model: "", target: "auto",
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
    case "address": return t("请输入 HTTPS 地址。本机回环地址可使用 HTTP。");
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
    case "server": return t("翻译服务出错，请检查地址和模型。");
    default: return t("翻译失败。");
  }
}

type Instructions = Vocabulary & { target: string };

interface Update {
  request: string;
  text: string;
  done: boolean;
  error: string | null;
}

// Keep one listener for the game. Streaming updates replace the full result
// and may arrive after a newer line or cancellation.
export function translationStream(show: (text: string, error: string, done: boolean) => void) {
  let active = "";
  let revision = 0;
  let sent: Instructions | undefined;
  const listener = subscribeHost<Update>("game-translation", ({ request, text, done, error }) => {
    if (request !== active) return;
    if (done) active = "";
    show(text, error ? translationError(error) : "", done);
  });
  const ready = listener.ready.then(() => true, () => false);

  function submit(reading?: { text: string; readyAt: number; revision: number; instructions: Instructions },
    mode: "normal" | "retry" | "history" = "normal") {
    if (!reading && !active) return;
    const request = crypto.getRandomValues(new Uint32Array(4)).join("-");
    active = reading ? request : "";
    void ordered(async () => {
      if (reading && !(await ready)) throw new Error("game-translation");
      if (reading && request !== active) return;
      const text = reading?.text ?? "";
      const settleMs = reading ? Math.max(0, Math.ceil(reading.readyAt - performance.now())) : 0;
      const instructions = reading && (reading.revision !== revision || reading.instructions !== sent)
        ? reading.instructions : null;
      const current = reading?.revision ?? revision;
      await call("game_translate", { request, text, settleMs, revision: current, instructions, mode }, null);
      revision = current;
      sent = reading?.instructions;
    }).catch((reason) => {
      if (request !== active) return;
      active = "";
      sent = undefined;
      show("", translationError(reason), true);
    });
  }
  return { submit, close() { listener.close(); submit(); } };
}
