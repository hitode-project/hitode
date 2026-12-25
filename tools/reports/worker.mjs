import validator from "./target/wasm32-unknown-unknown/release/examples/report_validator.wasm";
import { digestFields, sendDigest } from "./digest.mjs";

const path = "/v1/reports";
const maxBytes = 256 * 1024;

async function digest(bytes) {
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(hash), (n) => n.toString(16).padStart(2, "0")).join("");
}

function reply(status, id) {
  const headers = new Headers({ "Cache-Control": "no-store" });
  if (id) headers.set("X-Report-Id", id);
  return new Response(null, { status, headers });
}

async function deliver(request, env) {
  const { pathname } = new URL(request.url);
  if (request.method === "HEAD" && pathname === path && env.REPORTS && env.LIMIT) {
    return new Response(null, {
      status: 204,
      headers: { "Cache-Control": "no-store", "X-Hitode-Reports": "hitode.report/3" },
    });
  }
  const upload = request.method === "POST" && pathname === path;
  const withdraw = request.method === "DELETE" && /^\/v1\/reports\/[0-9a-f]{64}$/.test(pathname);
  if (!upload && !withdraw) return reply(404);
  const token = request.headers.get("Authorization")?.match(/^Bearer ([0-9a-f]{64})$/)?.[1];
  if (!token) return reply(401);
  const ip = request.headers.get("CF-Connecting-IP") ?? "local";
  if (!(await env.LIMIT.limit({ key: request.method + ":" + ip })).success) return reply(429);

  // Only the holder of this per-report secret can address the object.
  const id = await digest(new TextEncoder().encode(token));
  const key = "v3/" + id + ".json";
  if (withdraw) {
    if (pathname !== path + "/" + id) return reply(403);
    // Replace the entire object, including metadata. The empty marker
    // prevents a late upload from restoring a withdrawn report.
    await env.REPORTS.put(key, new Uint8Array(0));
    return reply(204, id);
  }

  if (request.headers.get("Content-Type")?.split(";")[0].trim().toLowerCase() !== "application/json"
      || request.headers.has("Content-Encoding")) return reply(415);
  const size = Number(request.headers.get("Content-Length"));
  if (!Number.isSafeInteger(size) || size <= 0 || !request.body) return reply(411);
  if (size > maxBytes) return reply(413);
  const { INPUT, memory, validate } = new WebAssembly.Instance(validator).exports;
  const input = new Uint8Array(memory.buffer, INPUT.value, size);
  let offset = 0;
  for await (const chunk of request.body) {
    if (chunk.length > size - offset) return reply(413);
    input.set(chunk, offset);
    offset += chunk.length;
  }
  if (offset !== size || !validate(size)) return reply(422);
  // Validation may grow Wasm memory, invalidating the original view.
  const bytes = new Uint8Array(memory.buffer, INPUT.value, size).slice();
  const hash = await digest(bytes);
  const saved = await env.REPORTS.put(key, bytes, {
    onlyIf: new Headers({ "If-None-Match": "*" }),
    httpMetadata: { contentType: "application/json" },
    customMetadata: { hash, ...digestFields(JSON.parse(new TextDecoder().decode(bytes))) },
  });
  if (!saved) {
    const existing = await env.REPORTS.head(key);
    if (existing?.size === 0) return reply(410);
    if (existing?.customMetadata?.hash !== hash) return reply(409);
  }
  return reply(204, id);
}

export default {
  async scheduled(controller, env) {
    await sendDigest(env, controller.scheduledTime);
  },
  async fetch(request, env) {
    try {
      return await deliver(request, env);
    } catch {
      return reply(503);
    }
  },
};
