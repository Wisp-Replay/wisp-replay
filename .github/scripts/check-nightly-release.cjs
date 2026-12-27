#!/usr/bin/env node
// 3-channel release preflight & planner modeled on pingdotgg/t3code's check-nightly-release.cjs.
//
// Enforces:
// - `preview` builds may run from any branch with zero cooldown (excluded from in-app updater).
// - `nightly` and `stable` releases must originate from commits on the default branch (`main`).
// - Scheduled automatic `nightly` runs enforce a 6-hour minimum gap, skip cleanly when
//   `PAUSE_NIGHTLY === "true"`, and skip cleanly when `main` has no new commits since the last
//   published nightly.
// - Manual `workflow_dispatch` `nightly` runs bypass the scheduled gap unless desired.
// - Manual `workflow_dispatch` `stable` releases default to promoting the exact commit of the
//   latest published `nightly` (so `stable` ships battle-tested commits) unless `version` is passed
//   with no prior nightly yet.

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const {
  baseCoreFromTag,
  compareVersions,
  hasStableRelease,
  latestReleaseInSeries,
  prereleaseVersion,
  readWorkspaceVersion,
  stableVersion,
} = require("./release-version.cjs");

const MINIMUM_NIGHTLY_GAP_MS = 6 * 60 * 60 * 1000;
const NIGHTLY_TAG_RE = /^v(\d+)\.(\d+)\.(\d+)-nightly\.(\d{8})\.(\d+)$/;

function assertCommitOnDefaultBranch(sha, defaultBranch = "main") {
  execFileSync("git", ["merge-base", "--is-ancestor", sha, `origin/${defaultBranch}`], {
    stdio: "inherit",
  });
}

function assertReleaseSource({
  channel,
  eventName,
  ref,
  sha,
  defaultBranch = "main",
  checkAncestor = assertCommitOnDefaultBranch,
}) {
  if (channel === "preview") return;
  if (channel !== "stable" && channel !== "nightly") {
    throw new Error(`Unsupported release channel: '${channel}'.`);
  }
  if (eventName === "workflow_dispatch" && ref !== `refs/heads/${defaultBranch}`) {
    throw new Error(
      `${channel} releases must be dispatched from ${defaultBranch}; selected ${ref}. Use the preview channel for branch builds.`,
    );
  }
  checkAncestor(sha, defaultBranch);
}

function parseNightlyTag(tag) {
  const m = NIGHTLY_TAG_RE.exec(String(tag || "").trim());
  if (!m) return null;
  return {
    major: Number(m[1]),
    minor: Number(m[2]),
    patch: Number(m[3]),
    day: m[4],
    runNumber: Number(m[5]),
    version: `${m[1]}.${m[2]}.${m[3]}-nightly.${m[4]}.${m[5]}`,
  };
}

function isWithinNightlyCooldown(publishedAtIso, nowMs = Date.now(), minGapMs = MINIMUM_NIGHTLY_GAP_MS) {
  const publishedMs = Date.parse(publishedAtIso);
  if (!Number.isFinite(publishedMs)) return false;
  return nowMs - publishedMs < minGapMs;
}

/**
 * Pure decision function for scheduled `nightly` runs.
 */
function evaluateScheduledNightly({
  pauseNightly,
  latestNightly,
  latestNightlyCommit,
  headSha,
  nowMs = Date.now(),
  minGapMs = MINIMUM_NIGHTLY_GAP_MS,
}) {
  if (pauseNightly) {
    return { shouldRelease: false, reason: "PAUSE_NIGHTLY is enabled." };
  }
  if (latestNightly && latestNightlyCommit && latestNightlyCommit === headSha) {
    return {
      shouldRelease: false,
      reason: `HEAD (${headSha.slice(0, 10)}) already shipped in ${latestNightly.release.tag_name}.`,
    };
  }
  if (
    latestNightly &&
    latestNightly.release.published_at &&
    isWithinNightlyCooldown(latestNightly.release.published_at, nowMs, minGapMs)
  ) {
    const elapsedH = ((nowMs - Date.parse(latestNightly.release.published_at)) / 3_600_000).toFixed(1);
    return {
      shouldRelease: false,
      reason: `Last nightly (${latestNightly.release.tag_name}) was published ${elapsedH}h ago (< ${minGapMs / 3_600_000}h minimum gap).`,
    };
  }
  return { shouldRelease: true, reason: "Scheduled nightly is due." };
}

/**
 * Plan the exact release target commit, version, tag, and channel across all trigger types.
 */
function planRelease({
  eventName,
  ref,
  refName,
  sha,
  channelInput,
  versionInput,
  pauseNightly,
  baseVersion,
  releases,
  latestNightlyCommit,
  now = new Date(),
  runNumber = 1,
  defaultBranch = "main",
  checkAncestor = assertCommitOnDefaultBranch,
}) {
  const latestNightly = latestReleaseInSeries(releases, "nightly");

  // 1. Tag push (`v*.*.*`)
  if (eventName === "push" && String(ref || "").startsWith("refs/tags/")) {
    const meta = stableVersion(refName);
    assertReleaseSource({
      channel: meta.release_channel,
      eventName,
      ref,
      sha,
      defaultBranch,
      checkAncestor,
    });
    return {
      should_release: true,
      skip_reason: "",
      target_sha: sha,
      ...meta,
    };
  }

  // 2. Scheduled automated nightly
  if (eventName === "schedule") {
    assertReleaseSource({
      channel: "nightly",
      eventName,
      ref,
      sha,
      defaultBranch,
      checkAncestor,
    });
    const decision = evaluateScheduledNightly({
      pauseNightly: Boolean(pauseNightly),
      latestNightly,
      latestNightlyCommit,
      headSha: sha,
      nowMs: now.getTime(),
    });
    if (!decision.shouldRelease) {
      return {
        should_release: false,
        skip_reason: decision.reason,
        release_channel: "nightly",
        target_sha: sha,
        version: "",
        tag: "",
        name: "",
        is_prerelease: true,
        make_latest: false,
      };
    }
    const bumpPatch = hasStableRelease(releases, baseVersion);
    const meta = prereleaseVersion({
      channel: "nightly",
      baseVersion,
      date: now,
      runNumber,
      sha,
      bumpPatch,
    });
    if (latestNightly && compareVersions(meta.version, latestNightly.version) <= 0) {
      throw new Error(
        `Candidate nightly ${meta.version} is not strictly newer than ${latestNightly.version}.`,
      );
    }
    return {
      should_release: true,
      skip_reason: "",
      target_sha: sha,
      ...meta,
    };
  }

  // 3. Manual workflow_dispatch (`preview`, `nightly`, `stable`)
  const channel = (channelInput || "preview").trim().toLowerCase();
  assertReleaseSource({
    channel,
    eventName,
    ref,
    sha,
    defaultBranch,
    checkAncestor,
  });

  if (channel === "preview" || channel === "nightly") {
    if (versionInput && versionInput.trim()) {
      const explicit = stableVersion(versionInput.trim());
      return {
        should_release: true,
        skip_reason: "",
        target_sha: sha,
        ...explicit,
        release_channel: channel,
        is_prerelease: true,
        make_latest: false,
      };
    }
    const bumpPatch = hasStableRelease(releases, baseVersion);
    const meta = prereleaseVersion({
      channel,
      baseVersion,
      date: now,
      runNumber,
      sha,
      bumpPatch,
    });
    if (channel === "nightly" && latestNightly && compareVersions(meta.version, latestNightly.version) <= 0) {
      throw new Error(
        `Candidate nightly ${meta.version} is not strictly newer than ${latestNightly.version}.`,
      );
    }
    return {
      should_release: true,
      skip_reason: "",
      target_sha: sha,
      ...meta,
    };
  }

  // `channel === "stable"` manual promotion:
  // Defaults to the exact commit + base version of the latest published nightly when available.
  const promotedSha = latestNightlyCommit || sha;
  const derivedVersion =
    (versionInput && versionInput.trim()) ||
    (latestNightly && baseCoreFromTag(latestNightly.release.tag_name)) ||
    baseVersion;
  const meta = stableVersion(derivedVersion);
  if (meta.is_prerelease) {
    throw new Error(`Stable channel requires a clean X.Y.Z version (got '${derivedVersion}').`);
  }
  checkAncestor(promotedSha, defaultBranch);
  return {
    should_release: true,
    skip_reason: "",
    target_sha: promotedSha,
    ...meta,
  };
}

async function fetchReleases(repoFull, token) {
  if (!token) return [];
  const res = await fetch(`https://api.github.com/repos/${repoFull}/releases?per_page=30`, {
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
    },
  });
  if (!res.ok) {
    throw new Error(`GitHub releases query failed (${res.status}).`);
  }
  return res.json();
}

async function resolveTagCommitSha(repoFull, tagName, token) {
  if (!token || !tagName) return null;
  const res = await fetch(
    `https://api.github.com/repos/${repoFull}/git/ref/tags/${encodeURIComponent(tagName)}`,
    {
      headers: {
        Authorization: `Bearer ${token}`,
        Accept: "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
      },
    },
  );
  if (!res.ok) return null;
  const refData = await res.json();
  if (!refData || !refData.object) return null;
  if (refData.object.type === "commit") return refData.object.sha;
  if (refData.object.type === "tag" && refData.object.url) {
    const tagRes = await fetch(refData.object.url, {
      headers: {
        Authorization: `Bearer ${token}`,
        Accept: "application/vnd.github+json",
      },
    });
    if (!tagRes.ok) return null;
    const tagObj = await tagRes.json();
    return tagObj?.object?.sha || null;
  }
  return null;
}

function writeGithubOutput(plan) {
  const outPath = process.env.GITHUB_OUTPUT;
  const lines = [
    `should_release=${plan.should_release}`,
    `skip_reason=${plan.skip_reason || ""}`,
    `release_channel=${plan.release_channel}`,
    `target_sha=${plan.target_sha}`,
    `tag=${plan.tag}`,
    `version=${plan.version}`,
    `release_name=${plan.name}`,
    `prerelease=${plan.is_prerelease}`,
    `make_latest=${plan.make_latest}`,
  ];
  if (outPath) {
    fs.appendFileSync(outPath, `${lines.join("\n")}\n`, "utf8");
  }
  for (const line of lines) {
    console.log(line);
  }
}

async function main() {
  const repoFull = process.env.GITHUB_REPOSITORY || "Wisp-Replay/wisp-replay";
  const token = process.env.GITHUB_TOKEN || "";
  const eventName = process.env.GITHUB_EVENT_NAME || "workflow_dispatch";
  const ref = process.env.GITHUB_REF || "refs/heads/main";
  const refName = process.env.GITHUB_REF_NAME || "main";
  const sha =
    process.env.GITHUB_SHA ||
    execFileSync("git", ["rev-parse", "HEAD"], { encoding: "utf8" }).trim();
  const runNumber = Number.parseInt(process.env.GITHUB_RUN_NUMBER || "1", 10);
  const channelInput = process.env.RELEASE_CHANNEL_INPUT || "preview";
  const versionInput = process.env.RELEASE_VERSION_INPUT || "";
  const pauseNightly = process.env.PAUSE_NIGHTLY === "true";
  const baseVersion = readWorkspaceVersion();

  const releases = await fetchReleases(repoFull, token);
  const latestNightly = latestReleaseInSeries(releases, "nightly");
  let latestNightlyCommit = null;
  if (latestNightly) {
    latestNightlyCommit =
      (await resolveTagCommitSha(repoFull, latestNightly.release.tag_name, token)) ||
      (/^[a-f0-9]{40}$/i.test(latestNightly.release.target_commitish || "")
        ? latestNightly.release.target_commitish.toLowerCase()
        : null);
  }

  const plan = planRelease({
    eventName,
    ref,
    refName,
    sha,
    channelInput,
    versionInput,
    pauseNightly,
    baseVersion,
    releases,
    latestNightlyCommit,
    now: new Date(),
    runNumber,
  });

  writeGithubOutput(plan);
}

if (require.main === module) {
  main().catch((err) => {
    console.error(err.message || err);
    process.exit(1);
  });
}

module.exports = {
  MINIMUM_NIGHTLY_GAP_MS,
  assertCommitOnDefaultBranch,
  assertReleaseSource,
  evaluateScheduledNightly,
  isWithinNightlyCooldown,
  parseNightlyTag,
  planRelease,
};
