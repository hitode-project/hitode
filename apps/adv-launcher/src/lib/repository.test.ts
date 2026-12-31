import assert from "node:assert/strict";
import { test } from "node:test";
import {
  newRepository,
  repositoryBackend,
  repositoryDraft,
  repositorySecrets,
  sameCloudBackendIdentity as same,
} from "./repository.ts";

// spec: HOST-SAVE-10
test("R2 uses a standard S3 configuration without losing custom S3 options", () => {
  const r2 = {
    kind: "r2" as const, account: "abc123", bucket: "hitode", prefix: "saves", accessKeyId: "id",
  };
  const s3 = {
    kind: "s3" as const, endpoint: "https://abc123.r2.cloudflarestorage.com",
    region: "auto", bucket: "hitode", prefix: "saves", accessKeyId: "id",
    forcePathStyle: true, allowInsecureHttp: false,
  };
  assert.deepEqual(repositoryBackend(r2), s3);
  assert.deepEqual(repositoryDraft(s3), r2);
  for (const custom of [
    { ...s3, region: "region" }, { ...s3, forcePathStyle: false },
    { ...s3, endpoint: "https://s3.example.org" }, { ...s3, allowInsecureHttp: true },
  ]) {
    assert.deepEqual(repositoryDraft(custom), custom);
    assert.deepEqual(repositoryBackend(repositoryDraft(custom)), custom);
  }
  for (const account of ["", "id@host", "id.example/", "id:443", "id?"]) {
    assert.deepEqual(repositoryBackend({ ...r2, account }), { ...s3, endpoint: "" });
  }
  assert.equal(same(s3, { ...s3, prefix: "/saves/" }), true);
  assert.equal(same(s3, { ...s3, accessKeyId: "other" }), false);
  assert.equal(same(s3, { ...s3, bucket: "other" }), false);
});

// spec: HOST-SAVE-10, HOST-SAVE-20, HOST-SAVE-21
test("A host grant, directory or SMB account is scoped to one repository", () => {
  const local = newRepository("hub");
  const remote = newRepository("hub", "peer");
  assert.equal(same(local, remote), false);
  assert.equal(same(remote, newRepository("hub", "peer")), true);
  assert.equal(same(remote, newRepository("hub", "other")), false);
  assert.equal(same({ kind: "directory", path: "/a" }, { kind: "directory", path: "/b" }), false);
  const smb = {
    kind: "smb" as const, server: "nas", username: "player", share: "share", folder: "saves",
  };
  assert.deepEqual(repositoryBackend({ ...smb, server: " NAS ", folder: "/saves/" }), smb);
  assert.equal(same(smb, { ...smb, folder: "archive" }), false);
  assert.equal(same(smb, { ...smb, username: "other" }), false);
  assert.equal(same(smb, { ...smb, share: "public" }), false);
  const web = { kind: "webDav" as const, url: "https://dav.example.org", username: "player" };
  assert.equal(same(web, { ...web, url: web.url + "/" }), true);
  assert.equal(same(web, { ...web, username: "other" }), false);
  assert.equal(same(web, { ...web, url: web.url + "/another" }), false);
});

// spec: HOST-SAVE-10, HOST-SAVE-21
test("Only the active provider receives its credentials, Windows SMB uses the OS session", () => {
  const blank = { webdavPassword: null, s3SecretAccessKey: null };
  const password = { ...blank, webdavPassword: " password " };
  const secret = { ...blank, s3SecretAccessKey: "secret" };
  for (const windows of [true, false]) {
    for (const [kind, expected] of [
      ["webDav", password], ["smb", windows ? blank : password], ["hub", blank],
      ["directory", blank], ["none", blank], ["s3", secret], ["r2", secret],
    ] as const) {
      const backend = repositoryBackend(newRepository(kind));
      assert.deepEqual(repositorySecrets(backend, windows, " password ", "secret"), expected);
      assert.deepEqual(repositorySecrets(backend, windows, "", ""), blank);
    }
  }
});
