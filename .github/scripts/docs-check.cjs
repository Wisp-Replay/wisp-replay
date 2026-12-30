#!/usr/bin/env node
// Keeps the public docs in step with code changes.
//
// - Blocking: `feat` / `fix` / `perf` PRs (and non-conventional PRs that touch shipped code)
//   must add an entry under `## [Unreleased]` in CHANGELOG.md, unless labeled `skip-changelog`.
// - Advisory: maps changed paths to the README / PRIVACY / architecture / wisp-ipc docs and
//   `.github/repo-about.json` sections they usually affect, and warns when those docs were not touched.

const SKIP_LABEL = "skip-changelog";
const CHANGELOG_TYPES = new Set(["feat", "fix", "perf"]);
const NO_CHANGELOG_TYPES = new Set(["ci", "chore", "docs", "test", "refactor", "build", "style", "revert"]);

const norm = (p) => String(p || "").replace(/\\/g, "/");

function parseTitle(title) {
  const match = /^(\w+)(?:\([^)]*\))?(!)?:\s/.exec(String(title || "").trim());
  if (!match) return { type: null, breaking: false };
  return { type: match[1].toLowerCase(), breaking: Boolean(match[2]) };
}

function isTestPath(p) {
  return /(?:^|\/)tests?\//.test(p) || /_test\.rs$/.test(p) || /(?:^|\/)benches\//.test(p);
}

/** Shipped code or assets that end up in `wisp.exe`, `wisp-setup.exe`, or `wisp-maintenance.exe`. */
function isShippedPath(p) {
  return /^crates\/[^/]+\/(?:src|assets)\//.test(p) && !isTestPath(p);
}

// Each rule: which changed paths trigger it, which docs satisfy it, and what to check.
const DOC_RULES = [
  {
    id: "cli",
    when: (p) => p === "crates/replay-app/src/main.rs",
    docs: ["README.md"],
    message: "CLI definitions changed: check the README *Command-Line Tools* section.",
  },
  {
    id: "privacy",
    when: (p) =>
      /^crates\/replay-(?:app|core)\/src\/.*(?:telemetry|feedback|account|addon|updater|update_|winhttp|http|network|scrub)/i.test(
        p,
      ),
    docs: ["PRIVACY.md"],
    message: "Network, telemetry, account, update, or scrubbing code changed: check PRIVACY.md.",
  },
  {
    id: "crates",
    when: (p) => p === "Cargo.toml" || /^crates\/[^/]+\/Cargo\.toml$/.test(p),
    docs: ["README.md", "docs/architecture.md"],
    message: "Workspace or crate manifests changed: check the README crate table and docs/architecture.md.",
  },
  {
    id: "ipc",
    when: (p) => /^crates\/wisp-ipc\/src\//.test(p),
    docs: ["crates/wisp-ipc/README.md", "docs/architecture.md"],
    message: "wisp-ipc changed: check crates/wisp-ipc/README.md and docs/architecture.md section 3.",
  },
  {
    id: "storage",
    when: (p) => /^crates\/[^/]+\/src\/.*(?:library|sidecar|organize|paths?\.rs|config\.rs)/i.test(p),
    docs: ["docs/architecture.md", "PRIVACY.md"],
    message: "Clip storage, sidecar, or config paths may have changed: check docs/architecture.md and PRIVACY.md *Local Data*.",
  },
  {
    id: "toolchain",
    when: (p) => p === "rust-toolchain.toml",
    docs: ["README.md", "CONTRIBUTING.md"],
    message: "Toolchain changed: check build requirements in README.md and CONTRIBUTING.md.",
  },
];

/**
 * @param {{ title: string, labels?: string[], files: string[] }} input
 * @returns {{ requiresChangelog: boolean, changelogOk: boolean, skipped: boolean, warnings: string[], reason: string }}
 */
function evaluateDocs({ title, labels = [], files }) {
  const paths = files.map(norm);
  const changed = new Set(paths);
  const { type } = parseTitle(title);
  const shipped = paths.some(isShippedPath);
  const skipped = labels.includes(SKIP_LABEL);

  let requiresChangelog = false;
  let reason = "";
  if (type && CHANGELOG_TYPES.has(type)) {
    requiresChangelog = true;
    reason = `\`${type}\` PRs are user-visible`;
  } else if (!type || !NO_CHANGELOG_TYPES.has(type)) {
    if (shipped) {
      requiresChangelog = true;
      reason = "this PR changes shipped code and its title has no conventional type";
    }
  }

  const changelogTouched = changed.has("CHANGELOG.md");
  const changelogOk = !requiresChangelog || skipped || changelogTouched;

  const warnings = [];
  for (const rule of DOC_RULES) {
    if (!paths.some(rule.when)) continue;
    if (rule.docs.some((doc) => changed.has(doc))) continue;
    warnings.push(rule.message);
  }
  if (type === "feat" && !changed.has("README.md")) {
    warnings.push("New feature: check the README *Highlights* list and the description in .github/repo-about.json.");
  }

  return { requiresChangelog, changelogOk, skipped, warnings, reason };
}

/** Markdown job summary shared by the workflow and local runs. */
function renderSummary(result) {
  const lines = ["## Docs check", ""];
  if (!result.requiresChangelog) {
    lines.push("CHANGELOG entry: not required for this PR.");
  } else if (result.skipped) {
    lines.push(`CHANGELOG entry: skipped with the \`${SKIP_LABEL}\` label.`);
  } else if (result.changelogOk) {
    lines.push("CHANGELOG entry: found.");
  } else {
    lines.push(
      `CHANGELOG entry: missing. Add a line under \`## [Unreleased]\` in CHANGELOG.md (${result.reason}), or add the \`${SKIP_LABEL}\` label if nothing user-visible changed.`,
    );
  }
  lines.push("");
  if (result.warnings.length) {
    lines.push("Docs that may need an update:", "");
    for (const w of result.warnings) lines.push(`- ${w}`);
  } else {
    lines.push("No other docs flagged.");
  }
  return lines.join("\n");
}

module.exports = { evaluateDocs, renderSummary, parseTitle, isShippedPath, SKIP_LABEL };
