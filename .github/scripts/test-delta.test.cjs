const test = require("node:test");
const assert = require("node:assert/strict");
const { analyzeUnifiedDiff, isIgnoredLockfile, isTestFilePath, sizeLabelFor } = require("./test-delta.cjs");

test("isTestFilePath and isIgnoredLockfile classify Rust and JS paths", () => {
  assert.equal(isTestFilePath("crates/replay-app/tests/vst3_sandbox_e2e.rs"), true);
  assert.equal(isTestFilePath(".github/scripts/pr-limits.test.cjs"), true);
  assert.equal(isTestFilePath("crates/replay-app/src/updater.rs"), false);
  assert.equal(isIgnoredLockfile("Cargo.lock"), true);
  assert.equal(isIgnoredLockfile("Cargo.toml"), false);
});

test("analyzeUnifiedDiff excludes inline Rust #[cfg(test)] and dedicated test files from size label", () => {
  const sampleDiff = [
    "diff --git a/Cargo.lock b/Cargo.lock",
    "@@ -1,0 +1,200 @@",
    "+name = \"huge-lockfile-noise\"",
    "diff --git a/crates/replay-app/src/updater.rs b/crates/replay-app/src/updater.rs",
    "@@ -10,1 +10,3 @@",
    "-let old = 1;",
    "+let next = 2;",
    "+let extra = 3;",
    "@@ -900,0 +902,8 @@",
    "+#[cfg(test)]",
    "+mod tests {",
    "+    #[test]",
    "+    fn handles_nightly_semver() {",
    "+        assert!(true);",
    "+    }",
    "+}",
    "diff --git a/.github/scripts/vouch.test.cjs b/.github/scripts/vouch.test.cjs",
    "@@ -0,0 +1,3 @@",
    "+test(\"parses entries\", () => {",
    "+  assert.ok(true);",
    "+});",
  ].join("\n");

  const stats = analyzeUnifiedDiff(sampleDiff);
  assert.equal(stats.prodAdded, 2);
  assert.equal(stats.prodRemoved, 1);
  assert.equal(stats.prodTotal, 3);
  assert.equal(stats.sizeLabel, "size:XS");
  assert.equal(stats.addedTests, 2);
  assert.equal(stats.removedTests, 0);
  assert.equal(stats.netTests, 2);
  assert.ok(stats.testAdded >= 10);
});

test("sizeLabelFor maps production line buckets", () => {
  assert.equal(sizeLabelFor(25), "size:XS");
  assert.equal(sizeLabelFor(26), "size:S");
  assert.equal(sizeLabelFor(300), "size:M");
  assert.equal(sizeLabelFor(700), "size:L");
  assert.equal(sizeLabelFor(1500), "size:XL");
  assert.equal(sizeLabelFor(1501), "size:XXL");
});
