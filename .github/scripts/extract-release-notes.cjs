#!/usr/bin/env node
// Extracts structured Keep-a-Changelog release notes for `<version>` (falling back to `[Unreleased]`
// or, for `nightly` builds, commits since the previous nightly/stable tag) and strips URLs/HTML so
// the notes satisfy `wisp-web`'s strict `ReleaseManifestV1Schema` AND populate
// `wispreplay.com/changelog` + Discord release announcements (`release-highlights.json`).

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");

const FORBIDDEN_PATTERN =
  /(?:https?:|www\.|r2\.cloudflarestorage\.com|X-Amz-|FJabilee\/wispclip|Wisp-Replay\/wisp-clip|<[^>]+>)/i;

const DEFAULT_REPO = "Wisp-Replay/wisp-replay";
const DEFAULT_SITE_URL = "https://wispreplay.com";

function escapeRegExp(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function extractSection(content, headingName) {
  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const headerRe = new RegExp(`^##\\s+\\[?v?${escapeRegExp(headingName)}\\]?(?:\\s|$|\\s*-)`, "i");
  let start = -1;
  for (let i = 0; i < lines.length; i++) {
    if (headerRe.test(lines[i].trim())) {
      start = i + 1;
      break;
    }
  }
  if (start === -1) return "";
  const collected = [];
  for (let i = start; i < lines.length; i++) {
    if (/^##\s+/.test(lines[i])) break;
    collected.push(lines[i]);
  }
  return collected.join("\n").trim();
}

function sanitizeLine(rawLine) {
  return rawLine
    // Replace markdown links `[label](url)` with plain `label`
    .replace(/\[([^\]]+)\]\((?:https?:\/\/|mailto:|www\.)[^)]+\)/gi, "$1")
    // Strip single-asterisk italics (`*Settings -> App*`) cleanly
    .replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, "$1$2")
    // Replace bare URLs or www domains
    .replace(/(?:https?:\/\/|www\.)\S+/gi, "")
    // Strip HTML/angle-bracket placeholders like `<version>` or `<clip>.wisp.json`
    .replace(/<[^>]+>/g, (match) => match.slice(1, -1))
    // Remove forbidden internal legacy references if any ever crept in
    .replace(/\b(?:FJabilee\/wispclip|Wisp-Replay\/wisp-clip)\b/gi, "Wisp Replay")
    .replace(/[ \t]{2,}/g, " ")
    .trimEnd();
}

function sanitizeForManifest(raw) {
  const cleanedLines = [];
  for (const rawLine of raw.replace(/\r\n/g, "\n").split("\n")) {
    const line = sanitizeLine(rawLine);
    if (line.trim() === "" && (cleanedLines.length === 0 || cleanedLines[cleanedLines.length - 1] === "")) {
      continue;
    }
    cleanedLines.push(line);
  }
  return cleanedLines.join("\n").trim();
}

function capitalize(str) {
  const s = str.trim();
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : "";
}

function ensurePeriod(str) {
  const s = str.trim();
  if (!s) return "";
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

const SCOPE_LABELS = {
  ui: "Desktop UI",
  app: "Desktop app",
  updater: "In-app updater",
  release: "Release pipeline",
  ci: "CI & checks",
  capture: "Screen capture",
  audio: "Audio mixer",
  clips: "Clips library",
  companion: "Companion add-ons",
  extensions: "Companion extensions",
  ipc: "Companion IPC",
  setup: "Windows installer",
  hotkeys: "Hotkeys",
  overlay: "HUD overlay",
  autoclip: "Auto-clipping",
  valorant: "Valorant",
  cs2: "Counter-Strike 2",
  docs: "Documentation",
};

function commitSubjectToHighlight(subject) {
  const cleaned = sanitizeLine(String(subject || ""))
    .replace(/\s*\(#\d+\)\s*$/, "")
    .trim();
  if (!cleaned) return null;

  const conv = cleaned.match(/^([a-z]+)(?:\(([^)]+)\))?(!)?:\s*(.+)$/i);
  if (conv) {
    const type = conv[1].toLowerCase();
    const rawScope = (conv[2] || "").trim().toLowerCase();
    const body = conv[4].trim();
    const category =
      type === "fix"
        ? "Fixed"
        : type === "feat"
          ? "Added"
          : "Changed";
    const scopeLabel =
      SCOPE_LABELS[rawScope] ||
      (rawScope
        ? capitalize(rawScope.replace(/[-_]+/g, " "))
        : type === "fix"
          ? "Bug fix"
          : type === "perf"
            ? "Performance"
            : "Update");
    return {
      category,
      title: scopeLabel,
      detail: ensurePeriod(capitalize(body)),
      rawBullet: `${scopeLabel}: ${ensurePeriod(capitalize(body))}`,
    };
  }

  // Fallback for non-conventional commit messages or changelog bullets (`**Title:** detail` or `Title: detail`)
  const boldColon = cleaned.match(/^\*\*([^*]+?)\*\*:?\s*(.+)$/);
  if (boldColon) {
    return {
      category: "Changed",
      title: boldColon[1].replace(/[:.]+$/, "").trim(),
      detail: ensurePeriod(capitalize(boldColon[2])),
      rawBullet: `${boldColon[1].replace(/[:.]+$/, "").trim()}: ${ensurePeriod(capitalize(boldColon[2]))}`,
    };
  }

  const plainColon = cleaned.match(/^([^:]{3,36}):\s*(.+)$/);
  if (plainColon) {
    return {
      category: "Changed",
      title: capitalize(plainColon[1]),
      detail: ensurePeriod(capitalize(plainColon[2])),
      rawBullet: `${capitalize(plainColon[1])}: ${ensurePeriod(capitalize(plainColon[2]))}`,
    };
  }

  return {
    category: "Changed",
    title: "Update",
    detail: ensurePeriod(capitalize(cleaned)),
    rawBullet: ensurePeriod(capitalize(cleaned)),
  };
}

function parseChangelogHighlights(sanitizedMarkdown) {
  const highlights = [];
  for (const rawLine of sanitizedMarkdown.split("\n")) {
    const m = rawLine.trim().match(/^[-*]\s+(.+)$/);
    if (!m) continue;
    const item = commitSubjectToHighlight(m[1]);
    if (item) highlights.push(item);
  }
  return highlights;
}

function collectGitCommitsSinceTag(sinceTag) {
  try {
    const range = sinceTag ? `${sinceTag}..HEAD` : "HEAD~25..HEAD";
    const out = execFileSync(
      "git",
      ["log", range, "--no-merges", "--format=%H%x1f%an%x1f%s"],
      { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] },
    );
    const commits = [];
    for (const line of out.split(/\r?\n/)) {
      if (!line.trim()) continue;
      const [sha, author, subject] = line.split("\x1f");
      if (!subject) continue;
      commits.push({
        sha: (sha || "").trim(),
        author: (author || "Wisp").trim(),
        subject: subject.trim(),
      });
    }
    return commits;
  } catch {
    return [];
  }
}

function findPreviousTag(currentTag) {
  try {
    const out = execFileSync("git", ["tag", "--sort=-creatordate"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    });
    const tags = out
      .split(/\r?\n/)
      .map((t) => t.trim())
      .filter((t) => t && t !== currentTag && !t.includes("-preview."));
    return tags[0] || null;
  } catch {
    return null;
  }
}

function buildNightlyMarkdownFromCommits(commits, version) {
  const grouped = { Added: [], Changed: [], Fixed: [] };
  for (const c of commits) {
    const h = commitSubjectToHighlight(c.subject);
    if (!h) continue;
    grouped[h.category].push(h.rawBullet);
  }
  const sections = [];
  for (const key of ["Added", "Changed", "Fixed"]) {
    if (grouped[key].length === 0) continue;
    sections.push(`### ${key}\n\n${grouped[key].map((b) => `- ${b}`).join("\n")}`);
  }
  if (sections.length === 0) return "";
  return `Wisp Replay v${version} Nightly Windows release.\n\n${sections.join("\n\n")}`;
}

function buildReleaseBundle({
  changelogText,
  version,
  channel = "stable",
  isPrerelease = false,
  commits = [],
  shortSha = "",
  repo = DEFAULT_REPO,
  siteUrl = DEFAULT_SITE_URL,
  publishedAt = new Date().toISOString(),
}) {
  const rawSection =
    extractSection(changelogText || "", version) || extractSection(changelogText || "", "Unreleased");
  const sanitizedChangelog = sanitizeForManifest(rawSection);
  const label =
    channel === "nightly"
      ? "Nightly"
      : channel === "preview"
        ? "Preview"
        : isPrerelease
          ? "pre-release"
          : "open-source";
  const summary = `Wisp Replay v${version} ${label} Windows release.`;

  let finalNotes = "";
  let allHighlights = [];
  let commitCount = commits.length;
  let contributorCount = new Set(commits.map((c) => c.author.toLowerCase()).filter(Boolean)).size;

  if (channel === "nightly" && commits.length > 0) {
    finalNotes = buildNightlyMarkdownFromCommits(commits, version);
    allHighlights = commits
      .map((c) => commitSubjectToHighlight(c.subject))
      .filter(Boolean);
  }

  if (!finalNotes) {
    finalNotes = sanitizedChangelog
      ? `${summary}\n\n${sanitizedChangelog}`
      : `${summary}\n\n### Windows\n\n- Native Windows 10/11 Instant Replay recorder, 7-track per-app audio mixer, and lossless MP4 trimmer.`;
  }

  if (allHighlights.length === 0) {
    allHighlights = parseChangelogHighlights(sanitizedChangelog);
  }
  if (commitCount === 0) {
    commitCount = Math.max(1, allHighlights.length);
  }
  if (contributorCount === 0) {
    contributorCount = 1;
  }

  if (finalNotes.length > 15500) {
    finalNotes = `${finalNotes.slice(0, 15500).trimEnd()}\n`;
  }
  if (FORBIDDEN_PATTERN.test(finalNotes)) {
    throw new Error("Sanitized release notes still contain forbidden URL/HTML patterns.");
  }

  const MAX_HIGHLIGHTS = 6;
  const topHighlights = allHighlights.slice(0, MAX_HIGHLIGHTS).map((h) => ({
    title: h.title,
    detail: h.detail,
  }));
  const remainingCount = Math.max(0, commitCount - topHighlights.length);
  const tag = `v${version}`;
  const cleanSite = siteUrl.replace(/\/+$/, "");

  const highlightsData = {
    version,
    tag,
    channel,
    short_sha: shortSha ? shortSha.slice(0, 12).toLowerCase() : "",
    commit_count: commitCount,
    contributor_count: contributorCount,
    highlights: topHighlights,
    remaining_count: remainingCount,
    changelog_url: `${cleanSite}/changelog#${tag}`,
    github_release_url: `https://github.com/${repo}/releases/tag/${tag}`,
    published_at: publishedAt,
  };

  return { notes: finalNotes, highlights: highlightsData };
}

function buildReleaseNotes(opts) {
  return buildReleaseBundle(opts).notes;
}

if (require.main === module) {
  const version = (process.argv[2] || "").trim().replace(/^v/i, "");
  const outPath = process.argv[3];
  const isPrerelease = process.argv.includes("--prerelease");
  const getArg = (flag) => {
    const idx = process.argv.indexOf(flag);
    return idx !== -1 && process.argv[idx + 1] ? process.argv[idx + 1] : "";
  };
  const channel = getArg("--channel") || (isPrerelease ? "nightly" : "stable");
  const highlightsOut = getArg("--highlights-out");
  const shaArg = getArg("--sha");
  const sinceTagArg = getArg("--since-tag");
  const changelogPath = "CHANGELOG.md";

  if (!version || !outPath) {
    console.error(
      "Usage: node .github/scripts/extract-release-notes.cjs <version> <outPath> [--prerelease] [--channel <stable|nightly|preview>] [--highlights-out <jsonPath>] [--sha <sha>]",
    );
    process.exit(1);
  }
  const md = fs.existsSync(changelogPath) ? fs.readFileSync(changelogPath, "utf8") : "";
  const prevTag = sinceTagArg || (channel === "nightly" ? findPreviousTag(`v${version}`) : null);
  const commits = channel === "nightly" && prevTag ? collectGitCommitsSinceTag(prevTag) : [];
  const { notes, highlights } = buildReleaseBundle({
    changelogText: md,
    version,
    channel,
    isPrerelease,
    commits,
    shortSha: shaArg,
    repo: process.env.GITHUB_REPOSITORY || DEFAULT_REPO,
  });
  fs.writeFileSync(outPath, `${notes}\n`, "utf8");
  if (highlightsOut) {
    fs.writeFileSync(highlightsOut, `${JSON.stringify(highlights, null, 2)}\n`, "utf8");
  }
  console.log(
    `Extracted ${notes.length} chars of release notes (${highlights.highlights.length} highlights, ${highlights.commit_count} changes) to ${outPath}`,
  );
}

module.exports = {
  buildReleaseBundle,
  buildReleaseNotes,
  commitSubjectToHighlight,
  extractSection,
  sanitizeForManifest,
};
