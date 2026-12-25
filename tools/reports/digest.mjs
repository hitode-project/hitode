// The 01:00 UTC trigger reports the preceding calendar day in UTC+8.
const day = 86_400_000;
const offset = 8 * 3_600_000;
const symptoms = new Map([
  ["no_start", "无法启动"], ["freeze", "卡死"], ["crash", "闪退"],
  ["stutter", "卡顿或掉帧"], ["graphics", "画面异常"], ["sound_video", "声音或视频异常"],
  ["input", "操作异常"], ["save", "存档或读档异常"], ["heat", "发热或耗电"],
  ["other", "其他问题"], ["ok", "正常运行"],
]);
const platforms = new Map([["android", "Android"], ["ios", "iOS / iPadOS"], ["macos", "macOS"], ["other", "其他平台"]]);

// Only fixed categories enter the list metadata and the email. Withdrawing
// a report removes its categories together with the original body.
export function digestFields(report) {
  const os = report.platform.os;
  const issues = report.issues.filter((key) => key !== "ok" && symptoms.has(key));
  return {
    platform: platforms.has(os) ? os : "other",
    symptoms: issues.length ? [...new Set(issues)].join(",") : report.outcome === "ok" ? "ok" : "other",
  };
}

function breakdown(labels, counts) {
  return [...labels].filter(([key]) => counts.has(key))
    .sort(([a], [b]) => counts.get(b) - counts.get(a))
    .map(([key, label]) => `${label}  ${counts.get(key)} 份`).join("\n");
}

export async function sendDigest(env, scheduledTime) {
  const end = Math.floor((scheduledTime + offset) / day) * day - offset;
  const start = end - day;
  const date = new Date(start + offset).toISOString().slice(0, 10);
  let total = 0;
  const issues = new Map();
  const systems = new Map();
  let cursor;
  do {
    const page = await env.REPORTS.list({ prefix: "v3/", include: ["customMetadata"], cursor });
    for (const item of page.objects) {
      if (!item.size || item.uploaded < start || item.uploaded >= end || !item.key.endsWith(".json")) continue;
      let fields = item.customMetadata;
      // Older reports predate the list metadata. Skip withdrawals during the scan.
      if (!fields?.symptoms) {
        const object = await env.REPORTS.get(item.key);
        if (!object?.size) continue;
        fields = digestFields(await object.json());
      }
      total++;
      const os = platforms.has(fields.platform) ? fields.platform : "other";
      systems.set(os, (systems.get(os) ?? 0) + 1);
      for (const key of fields.symptoms.split(",")) {
        if (symptoms.has(key)) issues.set(key, (issues.get(key) ?? 0) + 1);
      }
    }
    cursor = page.truncated ? page.cursor : undefined;
  } while (cursor);
  if (!total) return;

  const message = {
    from: { name: "Hitode", email: "digest@notify.hitode.moe" }, // privacy: allow the project's public sender
    to: env.DIGEST_TO,
    subject: `Hitode 日报 · ${date} 新增 ${total} 份兼容性报告`,
    text: [
      `${date}（UTC+8）共收到 ${total} 份仍有效的匿名报告。`,
      "运行情况", breakdown(symptoms, issues),
      "平台分布", breakdown(platforms, systems),
      "登录 Cloudflare，在 R2 的 hitode-reports 桶中打开 v3/，按上传时间查看报告。",
      "https://dash.cloudflare.com/?to=/:account/r2/default/buckets/hitode-reports",
      "一份报告可包含多个问题。已撤回的报告不计入本次汇总。",
    ].join("\n\n"),
  };
  // Claim this day atomically even if multiple scheduled events overlap.
  const key = `v3/digests/${date}.sent`;
  const claimed = await env.REPORTS.put(key, new Uint8Array(0), {
    onlyIf: new Headers({ "If-None-Match": "*" }),
  });
  if (!claimed) return;
  try {
    await env.DAILY_MAIL.send(message);
  } catch {
    await env.REPORTS.delete(key);
    throw new Error("Daily report delivery failed");
  }
}
