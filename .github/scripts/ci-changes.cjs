#!/usr/bin/env node
// Workspace dependency-graph change filter modeled on pingdotgg/t3code's ci-changes.cjs.
// Uses `cargo metadata --no-deps --format-version 1` to compute affected crates.

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");

const PORTABLE_CRATES = new Set(["wisp-ipc", "replay-core", "replay-mux"]);

const RUNS_EVERYTHING_PATTERNS = [
  /^Cargo\.toml$/,
  /^Cargo\.lock$/,
  /^rust-toolchain\.toml$/,
  /^clippy\.toml$/,
  /^deny\.toml$/,
  /^\.cargo\//,
  /^\.github\/workflows\/ci\.yml$/,
  /^\.github\/scripts\/ci-changes\.cjs$/,
];

const INERT_PATTERNS = [
  /^README\.md$/,
  /^CHANGELOG\.md$/,
  /^CONTRIBUTING\.md$/,
  /^SECURITY\.md$/,
  /^TRADEMARK\.md$/,
  /^LICENSE$/,
  /^docs\//,
  /^\.github\/ISSUE_TEMPLATE\//,
  /^\.github\/PULL_REQUEST_TEMPLATE\.md$/,
  /^\.github\/VOUCHED\.td$/,
  /^\.github\/TRIAGE_EXEMPTIONS\.td$/,
];

function getChangedFiles() {
  const base = process.env.CI_BASE_REF;
  const head = process.env.CI_HEAD_REF || "HEAD";
  if (!base || base === "0000000000000000000000000000000000000000") {
    return null; // Full run
  }
  try {
    const out = execFileSync("git", ["diff", "--name-only", `${base}...${head}`], {
      encoding: "utf8",
    });
    return out
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
  } catch {
    return null;
  }
}

function getReverseCrateGraph() {
  const raw = execFileSync("cargo", ["metadata", "--no-deps", "--format-version", "1"], {
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  });
  const meta = JSON.parse(raw);
  const workspaceIds = new Set(meta.workspace_members);
  const pkgById = new Map();
  const revDeps = new Map();
  const dirToName = new Map();

  for (const pkg of meta.packages) {
    if (!workspaceIds.has(pkg.id)) continue;
    pkgById.set(pkg.id, pkg);
    revDeps.set(pkg.name, new Set());
    const manifestNorm = pkg.manifest_path.replace(/\\/g, "/");
    const m = manifestNorm.match(/\/(crates\/[^/]+)\/Cargo\.toml$/);
    if (m) dirToName.set(m[1], pkg.name);
  }

  const workspaceNames = new Set(revDeps.keys());
  for (const pkg of pkgById.values()) {
    for (const dep of pkg.dependencies) {
      if (workspaceNames.has(dep.name)) {
        revDeps.get(dep.name).add(pkg.name);
      }
    }
  }

  return { revDeps, dirToName, allCrates: [...workspaceNames].sort() };
}

function transitiveClosure(seeds, revDeps) {
  const visited = new Set(seeds);
  const queue = [...seeds];
  while (queue.length > 0) {
    const cur = queue.shift();
    for (const parent of revDeps.get(cur) || []) {
      if (!visited.has(parent)) {
        visited.add(parent);
        queue.push(parent);
      }
    }
  }
  return [...visited].sort();
}

function emitOutput(obj) {
  const outPath = process.env.GITHUB_OUTPUT;
  const lines = Object.entries(obj).map(([k, v]) => `${k}=${v}`);
  if (outPath) {
    fs.appendFileSync(outPath, `${lines.join("\n")}\n`, "utf8");
  }
  console.log(lines.join("\n"));
}

function main() {
  const changed = getChangedFiles();
  const { revDeps, dirToName, allCrates } = getReverseCrateGraph();

  let runEverything = changed === null;
  let ipcChanged = false;
  const touchedCrates = new Set();
  let anyNonInert = false;

  if (changed !== null) {
    for (const file of changed) {
      if (file.startsWith("crates/wisp-ipc/") || file.startsWith("crates/wisp-install-common/")) {
        ipcChanged = true;
      }
      if (RUNS_EVERYTHING_PATTERNS.some((re) => re.test(file))) {
        runEverything = true;
        anyNonInert = true;
        continue;
      }
      if (INERT_PATTERNS.some((re) => re.test(file))) {
        continue;
      }
      anyNonInert = true;
      const m = file.match(/^(crates\/[^/]+)\//);
      if (m && dirToName.has(m[1])) {
        touchedCrates.add(dirToName.get(m[1]));
      } else {
        runEverything = true;
      }
    }
  } else {
    anyNonInert = true;
  }

  const affected = runEverything
    ? allCrates
    : transitiveClosure(touchedCrates, revDeps);

  const runRust = anyNonInert && affected.length > 0;
  const runPortable = runRust && affected.some((c) => PORTABLE_CRATES.has(c));
  const runWindows = runRust && (runEverything || affected.some((c) => !PORTABLE_CRATES.has(c)));

  emitOutput({
    docs_only: (!anyNonInert).toString(),
    run_rust: runRust.toString(),
    run_portable: runPortable.toString(),
    run_windows: runWindows.toString(),
    run_everything: runEverything.toString(),
    ipc_changed: ipcChanged.toString(),
    affected_crates: affected.join(","),
  });
}

main();
