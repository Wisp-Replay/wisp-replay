const test = require("node:test");
const assert = require("node:assert/strict");
const {
  MINIMUM_NIGHTLY_GAP_MS,
  assertReleaseSource,
  evaluateScheduledNightly,
  planRelease,
} = require("./check-nightly-release.cjs");

const noopAncestor = () => {};

test("assertReleaseSource allows preview on feature branches and restricts nightly/stable to main", () => {
  assert.doesNotThrow(() =>
    assertReleaseSource({
      channel: "preview",
      eventName: "workflow_dispatch",
      ref: "refs/heads/feat/my-branch",
      sha: "a".repeat(40),
      checkAncestor: () => {
        throw new Error("should not require main for preview");
      },
    }),
  );

  assert.throws(
    () =>
      assertReleaseSource({
        channel: "nightly",
        eventName: "workflow_dispatch",
        ref: "refs/heads/feat/my-branch",
        sha: "a".repeat(40),
        checkAncestor: noopAncestor,
      }),
    /must be dispatched from main/,
  );
});

test("evaluateScheduledNightly enforces PAUSE_NIGHTLY, duplicate-HEAD skip, and 6h cooldown", () => {
  const now = Date.parse("2026-12-27T12:00:00Z");
  const headSha = "a".repeat(40);
  const latestNightly = {
    version: "0.1.0-nightly.20261227.1",
    release: {
      tag_name: "v0.1.0-nightly.20261227.1",
      published_at: "2026-12-27T09:00:00Z",
    },
  };

  assert.equal(
    evaluateScheduledNightly({ pauseNightly: true, latestNightly: null, headSha, nowMs: now })
      .shouldRelease,
    false,
  );
  assert.equal(
    evaluateScheduledNightly({
      pauseNightly: false,
      latestNightly,
      latestNightlyCommit: headSha,
      headSha,
      nowMs: now + MINIMUM_NIGHTLY_GAP_MS + 1000,
    }).shouldRelease,
    false,
  );
  assert.equal(
    evaluateScheduledNightly({
      pauseNightly: false,
      latestNightly,
      latestNightlyCommit: "b".repeat(40),
      headSha,
      nowMs: now,
    }).shouldRelease,
    false,
  );
  assert.equal(
    evaluateScheduledNightly({
      pauseNightly: false,
      latestNightly,
      latestNightlyCommit: "b".repeat(40),
      headSha,
      nowMs: now + MINIMUM_NIGHTLY_GAP_MS,
    }).shouldRelease,
    true,
  );
});

test("planRelease manual stable dispatch promotes exact latest nightly commit", () => {
  const nightlySha = "c".repeat(40);
  const headSha = "d".repeat(40);
  const plan = planRelease({
    eventName: "workflow_dispatch",
    ref: "refs/heads/main",
    refName: "main",
    sha: headSha,
    channelInput: "stable",
    versionInput: "",
    pauseNightly: false,
    baseVersion: "0.1.0",
    releases: [
      {
        tag_name: "v0.1.0-nightly.20261227.5",
        draft: false,
        prerelease: true,
        published_at: "2026-12-27T10:00:00Z",
      },
    ],
    latestNightlyCommit: nightlySha,
    now: new Date("2026-12-27T11:00:00Z"),
    runNumber: 6,
    checkAncestor: noopAncestor,
  });

  assert.equal(plan.should_release, true);
  assert.equal(plan.release_channel, "stable");
  assert.equal(plan.version, "0.1.0");
  assert.equal(plan.tag, "v0.1.0");
  assert.equal(plan.target_sha, nightlySha);
  assert.equal(plan.is_prerelease, false);
});

test("planRelease manual nightly dispatch has no scheduled 6h cooldown block", () => {
  const headSha = "e".repeat(40);
  const plan = planRelease({
    eventName: "workflow_dispatch",
    ref: "refs/heads/main",
    refName: "main",
    sha: headSha,
    channelInput: "nightly",
    versionInput: "",
    pauseNightly: true,
    baseVersion: "0.1.0",
    releases: [
      {
        tag_name: "v0.1.0-nightly.20261227.5",
        draft: false,
        prerelease: true,
        published_at: "2026-12-27T10:55:00Z",
      },
    ],
    latestNightlyCommit: "f".repeat(40),
    now: new Date("2026-12-27T11:00:00Z"),
    runNumber: 6,
    checkAncestor: noopAncestor,
  });

  assert.equal(plan.should_release, true);
  assert.equal(plan.tag, "v0.1.0-nightly.20261227.6");
  assert.equal(plan.is_prerelease, true);
});
