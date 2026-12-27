#!/usr/bin/env node
// Pure release-version planner modeled on pingdotgg/t3code's release-version.cjs,
// adapted for Wisp Replay's Rust workspace (`Cargo.toml`).
//
// Channels:
// - `preview`: manual branch test build (`vX.Y.Z-preview.YYYYMMDD.<runNumber>`) — excluded from in-app updater.
// - `nightly`: automated or manual `main` prerelease (`vX.Y.Z-nightly.YYYYMMDD.<runNumber>`).
// - `stable`:  public release (`vX.Y.Z`) promoting the latest verified nightly commit (or explicit tag push).

const fs = require("node:fs");
const path = require("node:path");

const PRERELEASE_LABELS = {
  nightly: "Nightly",
  preview: "Preview (maintainer test build, do not install)",
};

const SERIES = {
  stable:
    /^v(\d+\.\d+\.\d+(?:-(?!(?:nightly|preview)(?:[.+]|$))[0-9A-Za-z.-]+)?)(?:\+[0-9A-Za-z.-]+)?$/,
  nightly: /^v(\d+\.\d+\.\d+-nightly\.\d{8}\.\d+)$/,
  preview: /^v(\d+\.\d+\.\d+-preview\.\d{8}\.\d+)$/,
};

/**
 * Extract `[workspace.package].version` from `Cargo.toml`.
 */
function readWorkspaceVersion(cargoTomlPath = path.join(process.cwd(), "Cargo.toml")) {
  const raw = fs.readFileSync(cargoTomlPath, "utf8");
  const lines = raw.replace(/\r\n/g, "\n").split("\n");
  let inWorkspacePkg = false;
  for (const rawLine of lines) {
    const line = rawLine.replace(/#.*$/, "").trim();
    if (!line) continue;
    if (line.startsWith("[")) {
      inWorkspacePkg = line === "[workspace.package]";
      continue;
    }
    if (inWorkspacePkg) {
      const m = /^version\s*=\s*"([^"]+)"$/.exec(line);
      if (m) return m[1].trim();
    }
  }
  throw new Error(`Could not find [workspace.package].version in ${cargoTomlPath}`);
}

/**
 * SemVer 2.0.0 precedence comparison (<0 if left < right, 0 if equal, >0 if left > right).
 */
function compareVersions(left, right) {
  const parse = (raw) => {
    const clean = String(raw).trim().replace(/^v/i, "");
    const m = /^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?$/.exec(clean);
    if (!m) throw new Error(`Invalid SemVer '${raw}'.`);
    return {
      core: [Number(m[1]), Number(m[2]), Number(m[3])],
      pre: m[4] ? m[4].split(".") : null,
    };
  };
  const a = parse(left);
  const b = parse(right);
  for (let i = 0; i < 3; i++) {
    if (a.core[i] !== b.core[i]) return a.core[i] - b.core[i];
  }
  if (!a.pre && !b.pre) return 0;
  if (!a.pre) return 1;
  if (!b.pre) return -1;
  const len = Math.max(a.pre.length, b.pre.length);
  for (let i = 0; i < len; i++) {
    const ap = a.pre[i];
    const bp = b.pre[i];
    if (ap === undefined) return -1;
    if (bp === undefined) return 1;
    if (ap === bp) continue;
    const aNum = /^\d+$/.test(ap);
    const bNum = /^\d+$/.test(bp);
    if (aNum && bNum) return Number(ap) - Number(bp);
    if (aNum) return -1;
    if (bNum) return 1;
    return ap < bp ? -1 : 1;
  }
  return 0;
}

/**
 * Compute a `nightly` or `preview` version string.
 * When `bumpPatch` is true (default once `baseVersion` has already shipped stable),
 * previews `X.Y.(Z+1)-<channel>.YYYYMMDD.<runNumber>`.
 */
function prereleaseVersion({ channel, baseVersion, date, runNumber, sha, bumpPatch = false }) {
  if (channel !== "nightly" && channel !== "preview") {
    throw new Error(`Unsupported prerelease channel '${channel}'.`);
  }
  const core = /^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$/.exec(String(baseVersion).trim().replace(/^v/i, ""));
  if (!core) throw new Error(`Invalid workspace version '${baseVersion}'.`);
  const patch = Number(core[3]) + (bumpPatch ? 1 : 0);
  const day = new Date(date).toISOString().slice(0, 10).replaceAll("-", "");
  const run = Number.parseInt(String(runNumber), 10);
  if (!Number.isInteger(run) || run < 0) {
    throw new Error(`Invalid runNumber '${runNumber}'.`);
  }
  const version = `${core[1]}.${core[2]}.${patch}-${channel}.${day}.${run}`;
  const shortSha = String(sha || "000000000000").slice(0, 12);
  return {
    release_channel: channel,
    version,
    tag: `v${version}`,
    name: `Wisp Replay ${PRERELEASE_LABELS[channel]} ${version} (${shortSha})`,
    is_prerelease: true,
    make_latest: false,
  };
}

/**
 * Parse a `stable` (or explicit tag-push prerelease like `v0.1.0-beta.2`) version.
 */
function stableVersion(raw) {
  const version = String(raw || "").trim().replace(/^v/i, "");
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error(`Invalid release version: '${raw}'`);
  }
  const isPrerelease = !/^\d+\.\d+\.\d+$/.test(version);
  return {
    release_channel: isPrerelease ? "preview" : "stable",
    version,
    tag: `v${version}`,
    name: `Wisp Replay v${version}`,
    is_prerelease: isPrerelease,
    make_latest: !isPrerelease,
  };
}

/**
 * Find the highest published release matching a series (`stable`, `nightly`, or `preview`).
 */
function latestReleaseInSeries(releases, channel) {
  const re = SERIES[channel];
  if (!re) throw new Error(`Unknown release series '${channel}'.`);
  let best = null;
  for (const rel of releases) {
    if (!rel || rel.draft) continue;
    const match = re.exec(rel.tag_name || "");
    if (!match) continue;
    const ver = match[1];
    if (!best || compareVersions(ver, best.version) > 0) {
      best = { release: rel, version: ver };
    }
  }
  return best;
}

/**
 * Determine whether `baseVersion` already has a published stable release.
 */
function hasStableRelease(releases, baseVersion) {
  const target = String(baseVersion).trim().replace(/^v/i, "");
  return releases.some(
    (rel) =>
      rel &&
      !rel.draft &&
      !rel.prerelease &&
      String(rel.tag_name || "").replace(/^v/i, "") === target,
  );
}

/**
 * Extract the target `X.Y.Z` base version that a nightly tag (`vX.Y.Z-nightly.YYYYMMDD.N`) previewed.
 */
function baseCoreFromTag(tag) {
  const m = /^v?(\d+\.\d+\.\d+)(?:-|$)/.exec(String(tag || "").trim());
  return m ? m[1] : null;
}

module.exports = {
  PRERELEASE_LABELS,
  SERIES,
  baseCoreFromTag,
  compareVersions,
  hasStableRelease,
  latestReleaseInSeries,
  prereleaseVersion,
  readWorkspaceVersion,
  stableVersion,
};
