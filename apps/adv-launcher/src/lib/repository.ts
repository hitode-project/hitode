/** Persist provider-neutral settings. R2 is an S3 form preset, never a wire kind. */
export type CloudBackendConfig =
  | { kind: "none" }
  | { kind: "hub"; peer: string }
  | { kind: "directory"; path: string }
  | { kind: "smb"; server: string; share: string; folder: string; username: string }
  | { kind: "webDav"; url: string; username: string; allowInsecureHttp?: boolean }
  | {
      kind: "s3";
      endpoint: string;
      region: string;
      bucket: string;
      prefix?: string;
      accessKeyId: string;
      forcePathStyle?: boolean;
      allowInsecureHttp?: boolean;
    };

export type RepositoryDraft = CloudBackendConfig
  | { kind: "r2"; account: string; bucket: string; prefix: string; accessKeyId: string };
export type RepositoryKind = RepositoryDraft["kind"];

export function newRepository(kind: RepositoryKind, peer = ""): RepositoryDraft {
  switch (kind) {
    case "none": return { kind };
    case "hub": return { kind, peer };
    case "directory": return { kind, path: "" };
    case "smb": return { kind, server: "", share: "", folder: "", username: "" };
    case "webDav": return { kind, url: "", username: "", allowInsecureHttp: false };
    case "r2": return { kind, account: "", bucket: "", prefix: "", accessKeyId: "" };
    case "s3": return {
      kind, endpoint: "", region: "auto", bucket: "", prefix: "", accessKeyId: "",
      forcePathStyle: true, allowInsecureHttp: false,
    };
  }
}

/** Leave nonstandard endpoints, regions and addressing modes in the full editor. */
export function repositoryDraft(backend: CloudBackendConfig): RepositoryDraft {
  if (backend.kind === "s3" && backend.region === "auto" &&
      backend.forcePathStyle !== false && !backend.allowInsecureHttp) {
    const account = /^https:\/\/([a-z0-9]+)\.r2\.cloudflarestorage\.com\/?$/i.exec(backend.endpoint)?.[1];
    if (account) {
      return {
        kind: "r2", account, bucket: backend.bucket, prefix: backend.prefix ?? "",
        accessKeyId: backend.accessKeyId,
      };
    }
  }
  return { ...backend };
}

const endpoint = (url: string) => url.trim().replace(/\/+$/, "");
const prefix = (path = "") => path.trim().replace(/^\/+|\/+$/g, "");

export function repositoryBackend(draft: RepositoryDraft): CloudBackendConfig {
  switch (draft.kind) {
    case "none":
    case "hub": return { ...draft };
    case "directory": return { kind: "directory", path: draft.path };
    case "smb": return {
      kind: "smb", server: draft.server.trim().toLowerCase(), share: draft.share.trim(),
      folder: prefix(draft.folder), username: draft.username.trim(),
    };
    case "webDav": return {
      kind: "webDav", url: draft.url.trim(), username: draft.username.trim(),
      allowInsecureHttp: !!draft.allowInsecureHttp,
    };
    case "r2":
    case "s3": {
      const r2 = draft.kind === "r2";
      const account = r2 ? draft.account.trim() : "";
      // Never allow a user-entered slash, @ or port to select another host.
      return {
        kind: "s3",
        endpoint: r2
          ? (/^[a-z0-9]+$/i.test(account) ? "https://" + account + ".r2.cloudflarestorage.com" : "")
          : draft.endpoint.trim(),
        region: r2 ? "auto" : draft.region.trim() || "auto",
        bucket: draft.bucket.trim(), prefix: prefix(draft.prefix),
        accessKeyId: draft.accessKeyId.trim(),
        forcePathStyle: r2 || draft.forcePathStyle !== false,
        allowInsecureHttp: !r2 && !!draft.allowInsecureHttp,
      };
    }
  }
}

/** Match the host's credential scope, including identity-bearing usernames. */
export function sameCloudBackendIdentity(
  a: CloudBackendConfig | undefined,
  b: CloudBackendConfig | undefined,
): boolean {
  if (!a || !b || a.kind !== b.kind) return false;
  switch (a.kind) {
    case "none": return true;
    case "hub": return b.kind === "hub" && a.peer === b.peer;
    case "directory": return b.kind === "directory" && a.path === b.path;
    case "smb": return b.kind === "smb" &&
      a.server.trim().toLowerCase() === b.server.trim().toLowerCase() &&
      a.share.trim() === b.share.trim() && prefix(a.folder) === prefix(b.folder) &&
      a.username.trim() === b.username.trim();
    case "webDav": return b.kind === "webDav" &&
      endpoint(a.url) === endpoint(b.url) && a.username.trim() === b.username.trim();
    case "s3": return b.kind === "s3" &&
      endpoint(a.endpoint) === endpoint(b.endpoint) &&
      (a.region.trim() || "auto") === (b.region.trim() || "auto") &&
      a.bucket.trim() === b.bucket.trim() && prefix(a.prefix) === prefix(b.prefix) &&
      a.accessKeyId.trim() === b.accessKeyId.trim();
  }
}

/** Unsaved credentials belong only to the currently visible provider. */
export function repositorySecrets(
  backend: CloudBackendConfig,
  windows: boolean,
  password: string,
  secret: string,
) {
  return {
    webdavPassword:
      (backend.kind === "webDav" || (backend.kind === "smb" && !windows)) && password.trim() ? password : null,
    s3SecretAccessKey: backend.kind === "s3" && secret.trim() ? secret : null,
  };
}
