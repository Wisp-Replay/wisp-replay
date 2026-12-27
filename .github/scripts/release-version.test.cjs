const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const {
  baseCoreFromTag,
  compareVersions,
  hasStableRelease,
  latestReleaseInSeries,
  prereleaseVersion,
  readWorkspaceVersion,
  stableVersion,
} = require("./release-version.cjs");

test("readWorkspaceVersion reads [workspace.package].version from Cargo.toml", () => {
  const version = readWorkspaceVersion(path.join(__dirname, "..", "..", "Cargo.toml"));
  assert.match(version, /^\d+\.\d+\.\d+$/);
});

test("compareVersions enforces SemVer 2.0.0 numeric prerelease ordering", () => {
  assert.ok(compareVersions("0.1.0-nightly.20261227.2", "0.1.0-nightly.20261227.10") < 0);
  assert.ok(compareVersions("0.1.0-beta.2", "0.1.0-nightly.20261227.1") < 0);
  assert.ok(compareVersions("0.1.0-nightly.20261227.10", "0.1.0") < 0);
  assert.equal(compareVersions("0.1.0", "v0.1.0"), 0);
  assert.ok(compareVersions("0.2.0", "0.1.9") > 0);
});

test("prereleaseVersion generates nightly and preview tags with optional patch bump", () => {
  const nightly = prereleaseVersion({
    channel: "nightly",
    baseVersion: "0.1.0",
    date: "2026-12-27T11:00:00Z",
    runNumber: 42,
    sha: "abcdef1234567890",
    bumpPatch: false,
  });
  assert.equal(nightly.tag, "v0.1.0-nightly.20261227.42");
  assert.equal(nightly.release_channel, "nightly");
  assert.equal(nightly.is_prerelease, true);
  assert.equal(nightly.make_latest, false);
  assert.match(nightly.name, /Nightly 0\.1\.0-nightly\.20261227\.42 \(abcdef123456\)/);

  const postStable = prereleaseVersion({
    channel: "preview",
    baseVersion: "0.1.0",
    date: "2026-12-28T00:00:00Z",
    runNumber: 7,
    sha: "1234567890abcdef",
    bumpPatch: true,
  });
  assert.equal(postStable.tag, "v0.1.1-preview.20261228.7");
  assert.match(postStable.name, /Preview/);
});

test("stableVersion distinguishes clean stable from explicit prerelease tags", () => {
  const s = stableVersion("v0.1.0");
  assert.equal(s.release_channel, "stable");
  assert.equal(s.is_prerelease, false);
  assert.equal(s.make_latest, true);

  const b = stableVersion("v0.1.0-beta.2");
  assert.equal(b.release_channel, "preview");
  assert.equal(b.is_prerelease, true);
  assert.equal(b.make_latest, false);
});

test("latestReleaseInSeries and hasStableRelease pick highest SemVer and ignore drafts", () => {
  const releases = [
    { tag_name: "v0.1.0-nightly.20261227.2", draft: false, prerelease: true },
    { tag_name: "v0.1.0-nightly.20261227.10", draft: false, prerelease: true },
    { tag_name: "v0.1.0-nightly.20261228.1", draft: true, prerelease: true },
    { tag_name: "v0.1.0-preview.20261227.99", draft: false, prerelease: true },
  ];
  const latestNightly = latestReleaseInSeries(releases, "nightly");
  assert.equal(latestNightly.version, "0.1.0-nightly.20261227.10");
  assert.equal(baseCoreFromTag(latestNightly.release.tag_name), "0.1.0");
  assert.equal(hasStableRelease(releases, "0.1.0"), false);
  assert.equal(
    hasStableRelease([...releases, { tag_name: "v0.1.0", draft: false, prerelease: false }], "0.1.0"),
    true,
  );
});
