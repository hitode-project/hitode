/** Encode the host's existing pairing URI verbatim. No remote image service,
 * protocol conversion or persistent cache. */
export async function pairingQr(uri: string): Promise<string> {
  if (!scannedPairingLink(uri)) return "";
  return localQr(uri);
}

export async function bundleQr(uri: string): Promise<string> {
  if (uri.length > 2000 || !/^hitode-cloud:\/\/v2e?#[A-Za-z0-9_-]+$/.test(uri)) return "";
  return localQr(uri);
}

async function localQr(uri: string) {
  const { default: qrCode } = await import("qrcode-generator");
  const code = qrCode(0, "M");
  code.addData(uri, "Byte");
  code.make();
  return code.createDataURL(5);
}

/** Only user-pasted text can contain line wrapping. */
export function pairingLink(text: string) {
  return scannedPairingLink(text.replace(/\s/g, ""));
}

export function scannedPairingLink(uri: string) {
  const prefix = "hitode-pair://v2?";
  if (!uri.startsWith(prefix) || uri.length > 512 || /[^\x21-\x7e]|[%+#]/.test(uri)) return null;
  const query = uri.slice(prefix.length);
  if (query.split("&").length !== 4 || query.startsWith("?")) return null;
  const fields = new URLSearchParams(query);
  if (["h", "p", "k", "fp"].some(key => fields.getAll(key).length !== 1)) return null;
  const host = fields.get("h") ?? "";
  const port = fields.get("p") ?? "";
  if (!/^[a-z0-9.:[\]-]+$/i.test(host) || !/^\d+$/.test(port) || +port < 1 || +port > 65535 ||
      !/^[0-9a-tv-z]{4}-?[0-9a-tv-z]{4}$/i.test(fields.get("k") ?? "") ||
      !/^[0-9a-f]{32}$/i.test(fields.get("fp") ?? "")) return null;
  const addressHost = host.includes(":") && !host.startsWith("[") ? "[" + host + "]" : host;
  return { uri, fingerprint: fields.get("fp")!.toLowerCase(), address: addressHost + ":" + port };
}
