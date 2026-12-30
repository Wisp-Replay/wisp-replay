#!/usr/bin/env node
// Source of truth for the GitHub "About" box: `.github/repo-about.json`.
// The `Repo About` workflow applies it on every push to main that touches the file.

const fs = require("node:fs");
const path = require("node:path");

const ABOUT_PATH = path.join(__dirname, "..", "repo-about.json");
const TOPIC_RE = /^[a-z0-9][a-z0-9-]{0,49}$/;

function loadAbout(file = ABOUT_PATH) {
  return JSON.parse(fs.readFileSync(file, "utf8"));
}

/** Returns a list of problems; empty means valid. Limits match the GitHub REST API. */
function validateAbout(about) {
  const errors = [];
  if (typeof about.description !== "string" || !about.description.trim()) {
    errors.push("description must be a non-empty string");
  } else if (about.description.length > 350) {
    errors.push(`description is ${about.description.length} characters (max 350)`);
  }
  if (about.homepage !== "" && !/^https:\/\/\S+$/.test(String(about.homepage))) {
    errors.push("homepage must be an https:// URL or an empty string");
  }
  if (!Array.isArray(about.topics)) {
    errors.push("topics must be an array");
  } else {
    if (about.topics.length > 20) errors.push(`${about.topics.length} topics (max 20)`);
    for (const t of about.topics) {
      if (!TOPIC_RE.test(t)) errors.push(`invalid topic '${t}' (lowercase letters, digits, hyphens; max 50)`);
    }
    if (new Set(about.topics).size !== about.topics.length) errors.push("topics contain duplicates");
  }
  return errors;
}

/** Fields where the live repo differs from the desired state. */
function diffAbout(desired, live) {
  const drift = [];
  if ((live.description || "") !== desired.description) drift.push("description");
  if ((live.homepage || "") !== desired.homepage) drift.push("homepage");
  const a = [...(live.topics || [])].sort().join(",");
  const b = [...desired.topics].sort().join(",");
  if (a !== b) drift.push("topics");
  return drift;
}

/**
 * Compare and (when `apply`) update the repo. `github` is an Octokit client.
 * Returns the list of drifted fields before any update.
 */
async function syncAbout({ github, owner, repo, desired, apply, core }) {
  const { data } = await github.rest.repos.get({ owner, repo });
  const live = { description: data.description, homepage: data.homepage, topics: data.topics };
  const drift = diffAbout(desired, live);
  if (!drift.length) {
    core.info("GitHub About section already matches .github/repo-about.json.");
    return drift;
  }
  if (!apply) {
    core.warning(
      `GitHub About section differs from .github/repo-about.json (${drift.join(", ")}). Add a REPO_ABOUT_TOKEN secret so this workflow can update it.`,
    );
    return drift;
  }
  if (drift.includes("description") || drift.includes("homepage")) {
    await github.rest.repos.update({ owner, repo, description: desired.description, homepage: desired.homepage });
  }
  if (drift.includes("topics")) {
    await github.rest.repos.replaceAllTopics({ owner, repo, names: desired.topics });
  }
  core.info(`Updated GitHub About section: ${drift.join(", ")}.`);
  return drift;
}

module.exports = { loadAbout, validateAbout, diffAbout, syncAbout, ABOUT_PATH };
