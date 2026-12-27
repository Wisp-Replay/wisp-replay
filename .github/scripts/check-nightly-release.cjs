#!/usr/bin/env node
// Release safety preflight modeled on pingdotgg/t3code's check-nightly-release.cjs:
// - Ensures target commit is on the default branch (`main`).
// - Enforces a minimum 6-hour cooldown between automated Public Preview releases.

const { execFileSync } = require("node:child_process");

const TOKEN = process.env.GITHUB_TOKEN;
const REPO_FULL = process.env.GITHUB_REPOSITORY || "Wisp-Replay/wisp-replay";
const [OWNER, REPO] = REPO_FULL.split("/");
const MIN_PREVIEW_GAP_HOURS = 6;

function assertCommitOnMain(sha) {
  execFileSync("git", ["merge-base", "--is-ancestor", sha, "origin/main"], {
    stdio: "inherit",
  });
}

async function checkPreviewCooldown() {
  if (!TOKEN) return;
  const res = await fetch(
    `https://api.github.com/repos/${OWNER}/${REPO}/releases?per_page=10`,
    {
      headers: {
        Authorization: `Bearer ${TOKEN}`,
        Accept: "application/vnd.github+json",
      },
    }
  );
  if (!res.ok) return;
  const releases = await res.json();
  const latestPreview = releases.find((r) => !r.draft && r.prerelease);
  if (!latestPreview || !latestPreview.published_at) return;
  const elapsedHours = (Date.now() - Date.parse(latestPreview.published_at)) / 3_600_000;
  if (elapsedHours < MIN_PREVIEW_GAP_HOURS) {
    throw new Error(
      `Last Public Preview (${latestPreview.tag_name}) was published ${elapsedHours.toFixed(
        1
      )}h ago (< ${MIN_PREVIEW_GAP_HOURS}h minimum cooldown).`
    );
  }
}

async function main() {
  const mode = process.argv[2] || "stable";
  const sha = process.env.GITHUB_SHA || execFileSync("git", ["rev-parse", "HEAD"], { encoding: "utf8" }).trim();

  assertCommitOnMain(sha);
  if (mode === "preview" && process.env.SKIP_COOLDOWN !== "true") {
    await checkPreviewCooldown();
  }
  console.log(`Release preflight passed (mode=${mode}, sha=${sha.slice(0, 10)})`);
}

main().catch((err) => {
  console.error(err.message || err);
  process.exit(1);
});
