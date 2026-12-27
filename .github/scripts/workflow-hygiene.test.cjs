const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { classifyChangedFiles } = require("./ci-changes.cjs");
const { buildReleaseNotes } = require("./extract-release-notes.cjs");

test("ci-changes skips Rust jobs for docs-only or workflow/scripts-only changes", () => {
  const graph = {
    revDeps: new Map([
      ["wisp-ipc", new Set(["replay-app"])],
      ["replay-core", new Set(["replay-app"])],
      ["replay-app", new Set()],
    ]),
    dirToName: new Map([
      ["crates/wisp-ipc", "wisp-ipc"],
      ["crates/replay-core", "replay-core"],
      ["crates/replay-app", "replay-app"],
    ]),
    allCrates: ["replay-app", "replay-core", "wisp-ipc"],
  };

  const docs = classifyChangedFiles(["README.md", "PRIVACY.md"], graph);
  assert.equal(docs.docs_only, "true");
  assert.equal(docs.run_rust, "false");
  assert.equal(docs.run_scripts, "false");

  const scriptsOnly = classifyChangedFiles([".github/scripts/vouch.cjs", ".github/workflows/pr-size.yml"], graph);
  assert.equal(scriptsOnly.run_scripts, "true");
  assert.equal(scriptsOnly.run_rust, "false");

  const ipcChange = classifyChangedFiles(["crates/wisp-ipc/src/lib.rs"], graph);
  assert.equal(ipcChange.ipc_changed, "true");
  assert.equal(ipcChange.run_portable, "true");
  assert.equal(ipcChange.run_windows, "true");
});

test("extract-release-notes strips URLs and angle brackets for strict manifest compatibility", () => {
  const notes = buildReleaseNotes({
    changelogText:
      "## [Unreleased]\n\n### Added\n\n- Added [PRIVACY.md](https://github.com/Wisp-Replay/wisp-replay) and `<clip>.wisp.json`.\n",
    version: "0.1.0-nightly.20261227.1",
    channel: "nightly",
    isPrerelease: true,
  });
  assert.match(notes, /Nightly Windows release/);
  assert.doesNotMatch(notes, /https?:/i);
  assert.doesNotMatch(notes, /<[^>]+>/);
});

test("every workflow pins all actions to 40-char commit SHAs and declares explicit permissions", () => {
  const wfDir = path.join(__dirname, "..", "workflows");
  const files = fs.readdirSync(wfDir).filter((f) => f.endsWith(".yml") || f.endsWith(".yaml"));
  assert.ok(files.length >= 6, "expected modular workflows");

  for (const file of files) {
    const raw = fs.readFileSync(path.join(wfDir, file), "utf8");
    assert.match(raw, /^permissions:/m, `${file} must declare top-level permissions`);
    for (const match of raw.matchAll(/uses:\s*([^\s#]+)/g)) {
      const ref = match[1];
      assert.match(
        ref,
        /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+(?:\/[A-Za-z0-9_.-]+)*@[a-f0-9]{40}$/,
        `${file}: action '${ref}' must be pinned to a 40-char commit SHA`,
      );
    }
  }
});
