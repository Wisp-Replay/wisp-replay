const test = require("node:test");
const assert = require("node:assert/strict");
const { evaluateDocs, renderSummary } = require("./docs-check.cjs");
const { loadAbout, validateAbout, diffAbout } = require("./repo-about.cjs");

test("feat/fix/perf PRs need a CHANGELOG entry unless labeled skip-changelog", () => {
  const files = ["crates/replay-ui/src/views/home.rs"];
  assert.equal(evaluateDocs({ title: "feat(ui): new home", files }).changelogOk, false);
  assert.equal(evaluateDocs({ title: "fix!: crash", files: ["README.md"] }).changelogOk, false);
  assert.equal(evaluateDocs({ title: "perf: faster", files: [...files, "CHANGELOG.md"] }).changelogOk, true);
  assert.equal(evaluateDocs({ title: "feat: x", labels: ["skip-changelog"], files }).changelogOk, true);
});

test("ci/docs/refactor PRs never need a CHANGELOG entry; untyped shipped changes do", () => {
  const files = ["crates/replay-core/src/config.rs"];
  assert.equal(evaluateDocs({ title: "refactor(core): split", files }).requiresChangelog, false);
  assert.equal(evaluateDocs({ title: "ci: cache", files: [".github/workflows/ci.yml"] }).requiresChangelog, false);
  assert.equal(evaluateDocs({ title: "Update config", files }).requiresChangelog, true);
  assert.equal(evaluateDocs({ title: "Update tests", files: ["crates/replay-core/tests/a.rs"] }).requiresChangelog, false);
});

test("advisory rules flag untouched docs and clear when the doc is in the PR", () => {
  const cli = evaluateDocs({ title: "fix: cli", files: ["crates/replay-app/src/main.rs", "CHANGELOG.md"] });
  assert.ok(cli.warnings.some((w) => w.includes("Command-Line Tools")));
  const cliDone = evaluateDocs({ title: "fix: cli", files: ["crates/replay-app/src/main.rs", "README.md"] });
  assert.ok(!cliDone.warnings.some((w) => w.includes("Command-Line Tools")));

  const privacy = evaluateDocs({ title: "fix: t", files: ["crates/replay-app/src/telemetry.rs"] });
  assert.ok(privacy.warnings.some((w) => w.includes("PRIVACY.md")));

  const feat = evaluateDocs({ title: "feat: thing", files: ["CHANGELOG.md"] });
  assert.ok(feat.warnings.some((w) => w.includes("repo-about.json")));
  assert.match(renderSummary(feat), /CHANGELOG entry: found/);
});

test("repo-about.json is valid for the GitHub API and diffing ignores topic order", () => {
  const about = loadAbout();
  assert.deepEqual(validateAbout(about), []);
  assert.deepEqual(diffAbout(about, { ...about, topics: [...about.topics].reverse() }), []);
  assert.deepEqual(diffAbout(about, { description: "", homepage: null, topics: [] }), ["description", "homepage", "topics"]);
  assert.ok(validateAbout({ description: "x", homepage: "http://a", topics: ["Bad_Topic"] }).length >= 2);
});
