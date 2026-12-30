import test from "node:test";
import assert from "node:assert/strict";
import {
  aggregateHealth,
  browseDefault,
  RequestSequence,
  cloudPrefetchDelay,
  choiceDelivered,
  classifyCloudErrorText,
  CLOUD_PROBE_COOLDOWN_MS,
  CLOUD_RETRY_BACKOFF_MS,
  cloudAttentionTone,
  hasRetryablePending,
  isCloudReportConfirmed,
  nextRetryBackoffMs,
  shouldProbeCloud,
  type PendingCloudEntry,
} from "./save-sync-health.ts";

test("cloud probes respect enabled flag, cooldown window, clock rollback, and force override", () => {
  const t0 = 1_700_000_000_000;
  assert.equal(shouldProbeCloud(false, null, t0, false), false);
  assert.equal(shouldProbeCloud(false, null, t0, true), false);
  assert.equal(shouldProbeCloud(true, null, t0, false), true);
  assert.equal(shouldProbeCloud(true, t0, t0 + CLOUD_PROBE_COOLDOWN_MS - 1, false), false);
  assert.equal(shouldProbeCloud(true, t0, t0 + CLOUD_PROBE_COOLDOWN_MS, false), true);
  assert.equal(shouldProbeCloud(true, t0, t0 + 1000, true), true);
  // Wall-clock rollback does not stall cooldown indefinitely.
  assert.equal(shouldProbeCloud(true, t0, t0 - 60_000, false), true);
});

test("home screen attention dot stays quiet unless auth/conflict fails or uploads are pending", () => {
  const offlinePending: PendingCloudEntry = {
    gameId: "g1",
    updatedAt: 1,
    reason: "offline",
    lastError: "timed out",
  };
  const authPending: PendingCloudEntry = {
    gameId: "g2",
    updatedAt: 2,
    reason: "auth",
    lastError: "HTTP 401 Unauthorized",
  };
  const conflictPending: PendingCloudEntry = {
    gameId: "g3",
    updatedAt: 3,
    reason: "conflict",
    lastError: null,
  };

  assert.equal(cloudAttentionTone(false, "auth_error", [authPending]), "none");
  assert.equal(cloudAttentionTone(true, "connected", []), "none");
  // Plain offline with nothing unsynced stays quiet on the home screen.
  assert.equal(cloudAttentionTone(true, "offline", []), "none");
  assert.equal(cloudAttentionTone(true, "offline", [offlinePending]), "warn");
  assert.equal(cloudAttentionTone(true, "connected", [offlinePending]), "warn");
  assert.equal(cloudAttentionTone(true, "connected", [conflictPending]), "danger");
  assert.equal(cloudAttentionTone(true, "auth_error", []), "danger");
  assert.equal(cloudAttentionTone(true, "offline", [offlinePending, authPending]), "danger");
});

test("cloud error text classification distinguishes auth, offline, and generic errors", () => {
  assert.equal(classifyCloudErrorText("HTTP 401 Unauthorized"), "auth");
  assert.equal(classifyCloudErrorText("HTTP 403 Forbidden"), "auth");
  assert.equal(classifyCloudErrorText("InvalidAccessKeyId"), "auth");
  assert.equal(classifyCloudErrorText("wrong passphrase for repo"), "auth");
  assert.equal(classifyCloudErrorText("decrypt object failed"), "auth");
  assert.equal(classifyCloudErrorText("dns lookup failed"), "offline");
  assert.equal(classifyCloudErrorText("operation timed out"), "offline");
  assert.equal(classifyCloudErrorText("HTTP 503 Service Unavailable"), "offline");
  assert.equal(classifyCloudErrorText("HTTP 500 Internal Server Error"), "error");
});

test("retryable outbox detection skips conflicts and gates auth errors", () => {
  const conflict: PendingCloudEntry = {
    gameId: "g1",
    updatedAt: 1,
    reason: "conflict",
    lastError: null,
  };
  const auth: PendingCloudEntry = {
    gameId: "g2",
    updatedAt: 2,
    reason: "auth",
    lastError: "401",
  };
  const offline: PendingCloudEntry = {
    gameId: "g3",
    updatedAt: 3,
    reason: "offline",
    lastError: "timeout",
  };

  assert.equal(hasRetryablePending([], false), false);
  assert.equal(hasRetryablePending([conflict], true), false);
  assert.equal(hasRetryablePending([auth], false), false);
  assert.equal(hasRetryablePending([auth], true), true);
  assert.equal(hasRetryablePending([conflict, offline], false), true);
});

test("cloud report confirmation rejects retryable skipped uploads and null workKey", () => {
  assert.equal(isCloudReportConfirmed({ workKey: null, outcomes: [] }), false);
  assert.equal(
    isCloudReportConfirmed({
      workKey: "vndb:v17",
      outcomes: [{ action: "pushed" }],
    }),
    true,
  );
  assert.equal(
    isCloudReportConfirmed({
      workKey: "vndb:v17",
      outcomes: [{ action: "skipped", reason: "temporary session progress; skipped from auto-push" }],
    }),
    true,
  );
  assert.equal(
    isCloudReportConfirmed({
      workKey: "vndb:v17",
      outcomes: [{ action: "skipped", reason: "upload blob failed: timeout" }],
    }),
    false,
  );
  assert.equal(
    isCloudReportConfirmed({
      workKey: "vndb:v17",
      outcomes: [{ action: "conflict" }],
    }),
    false,
  );
});

test("retry backoff stays bounded and applies jitter cleanly", () => {
  assert.equal(nextRetryBackoffMs(0, 0.5), CLOUD_RETRY_BACKOFF_MS[0]);
  assert.equal(nextRetryBackoffMs(99, 0.5), CLOUD_RETRY_BACKOFF_MS[CLOUD_RETRY_BACKOFF_MS.length - 1]);
  assert.ok(nextRetryBackoffMs(1, 0) < CLOUD_RETRY_BACKOFF_MS[1]!);
  assert.ok(nextRetryBackoffMs(1, 1) > CLOUD_RETRY_BACKOFF_MS[1]!);
});

// spec: HOST-SAVE-22
test("a local choice cannot acknowledge a later edit, partial publication or new conflict", () => {
  const done = { workKey: "custom:work", outcomes: [{ action: "upToDate" }] };
  assert.equal(choiceDelivered("one", undefined, []), false);
  assert.equal(choiceDelivered("one", done, [{ gameId: "two" }]), true);
  assert.equal(choiceDelivered("one", done, [{ gameId: "one" }]), false);
  for (const action of ["conflict", "skipped", "compatForkRequired"]) {
    assert.equal(choiceDelivered("one", { ...done, outcomes: [{ action }] }, []), false);
  }
});

// spec: HOST-SAVE-22
test("a row test cannot hide untested, offline or rejected destinations", () => {
  const primary = { id: null, checkedAt: 1, status: "connected" as const, error: null };
  const offline = { ...primary, id: "slot_a", status: "offline" as const, error: "timeout" };
  const rejected = { ...offline, id: "slot_b", status: "auth_error" as const };
  const paused = { ...primary, status: "paused" as const };
  assert.equal(aggregateHealth([paused], 1), "paused");
  assert.equal(aggregateHealth([paused, offline], 2), "offline");
  assert.equal(aggregateHealth([paused, { ...primary, id: "slot_a" }], 2), "connected");
  assert.equal(aggregateHealth([paused, rejected], 2), "auth_error");
  assert.equal(aggregateHealth([paused, { ...paused, id: "slot_a" }], 2), "paused");
  assert.equal(cloudAttentionTone(true, "paused", [
    { gameId: "g1", updatedAt: 1, reason: "auth", lastError: "credentials" },
  ]), "none");
  assert.equal(aggregateHealth([primary], 2), "unknown");
  assert.equal(aggregateHealth([primary, offline], 2), "degraded");
  assert.equal(aggregateHealth([primary, offline, rejected], 3), "auth_error");
  assert.equal(aggregateHealth([offline], 1), "offline");
  assert.equal(aggregateHealth([primary], 1), "connected");
  assert.equal(cloudAttentionTone(true, "degraded", []), "warn");
});

// spec: HOST-SAVE-22
test("foreground prefetch waits for idle and preserves the cooldown across resumes", () => {
  const idle = { supported: true, enabled: true, health: "connected" as const, visible: true, playing: false };
  assert.equal(cloudPrefetchDelay(idle, Infinity), 15_000);
  assert.equal(cloudPrefetchDelay(idle, 0), 300_000);
  assert.equal(cloudPrefetchDelay(idle, 120_000), 180_000);
  assert.equal(cloudPrefetchDelay(idle, 299_000), 15_000);
  assert.equal(cloudPrefetchDelay({ ...idle, health: "degraded" }, Infinity), 15_000);
  for (const blocked of [
    { supported: false }, { enabled: false }, { health: "paused" as const }, { visible: false }, { playing: true },
  ]) {
    assert.equal(cloudPrefetchDelay({ ...idle, ...blocked }, Infinity), null);
  }
});

// spec: HOST-SAVE-22
test("a broken primary does not hide healthy recovery destinations", () => {
  const status = { enabled: true, paused: false };
  const primary = { id: null, status, error: "credentials" };
  const other = { id: "extra", status, error: null };
  const paused = { id: "paused", status: { ...status, paused: true }, error: null };
  const probes = [{ id: "extra", status: "connected" as const, checkedAt: 1, error: null }];
  assert.equal(browseDefault([primary, paused, other], []), other);
  assert.equal(browseDefault([{ ...primary, error: null }, other], probes), other);
  assert.equal(browseDefault([paused], probes), undefined);
});

// spec: HOST-SAVE-9 HOST-SAVE-22
test("late polling and browse responses cannot overwrite a newer read or a stop action", async () => {
  const requests = new RequestSequence();
  let status = "idle";
  async function refresh(reply: Promise<string>) {
    const current = requests.begin();
    const result = await reply;
    if (current()) status = result;
  }
  const first = Promise.withResolvers<string>();
  const pending = refresh(first.promise);
  await refresh(Promise.resolve("paired"));
  first.resolve("pairing");
  await pending;
  assert.equal(status, "paired");
  const stale = refresh(Promise.resolve("pairing"));
  requests.invalidate();
  await stale;
  assert.equal(status, "paired");
});
