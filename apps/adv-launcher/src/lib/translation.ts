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
  systemPrompt: string;
  hasKey: boolean;
  revision: number;
}

export const protocols = [
  { value: "openai", label: "OpenAI", api: "Chat Completions", base: "https://api.openai.com/v1", example: "gpt-4o-mini" },
  { value: "gemini", label: "Gemini", api: "GenerateContent", base: "https://generativelanguage.googleapis.com/v1beta", example: "gemini-2.5-flash" },
  { value: "claude", label: "Claude", api: "Messages", base: "https://api.anthropic.com/v1", example: "claude-haiku-4-5" },
] satisfies { value: TranslationConfig["protocol"]; label: string; api: string; base: string; example: string }[];

export interface Vocabulary {
  terms: string;
  names: string;
  inherit?: boolean;
}

export function emptyTranslationConfig(): TranslationConfig {
  return {
    profileId: "", profileName: "", profiles: [],
    protocol: "openai", baseUrl: protocols[0]!.base, model: "", target: "auto",
    contextTurns: defaultContextTurns, systemPrompt: "", hasKey: false, revision: 0,
  };
}

export function translationConfig() {
  return call<TranslationConfig>("translation_config", {}, emptyTranslationConfig());
}

export function switchTranslationProfile(id: string) {
  return invokeHost<TranslationConfig>("switch_translation_profile", { id });
}

// Order native command acknowledgements, never the model's response.
const ordered = commandQueue();

export function clearTranslationContext(revision: number) {
  return ordered(() => call("clear_translation_context", { revision }, null));
}

export function translationError(reason: unknown): string {
  switch (reason) {
    case "profile": return t("翻译配置已变更，请重新选择。");
    case "address": return t("请输入 HTTPS 地址。本机回环地址可使用 HTTP。");
    case "model": return t("请输入模型名称。");
    case "key": return t("请检查 API 密钥格式。");
    case "storage": return t("无法读写翻译设置。");
    case "auth": return t("请检查 API 密钥和访问权限。");
    case "rateLimit": return t("翻译请求过多，请稍后重试。");
    case "timeout": return t("翻译请求超时。");
    case "network": return t("无法连接翻译服务。");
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
