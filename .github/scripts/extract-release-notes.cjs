#!/usr/bin/env node
// Extracts structured Keep-a-Changelog release notes for `<version>` (falling back to `[Unreleased]`)
// from `CHANGELOG.md` and strips URLs/HTML so the notes satisfy `wisp-web`'s strict
// `ReleaseManifestV1Schema` AND automatically populate `wispreplay.com/changelog` tags
// (`New`, `Fix`, `Improved`, `Windows`) and filter categories (`new`, `fixes`, `performance`, `games`).

const fs = require("node:fs");

const FORBIDDEN_PATTERN =
  /(?:https?:|www\.|r2\.cloudflarestorage\.com|X-Amz-|FJabilee\/wispclip|Wisp-Replay\/wisp-clip|<[^>]+>)/i;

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

function sanitizeForManifest(raw) {
  const cleanedLines = [];
  for (const rawLine of raw.replace(/\r\n/g, "\n").split("\n")) {
    let line = rawLine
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
    if (line.trim() === "" && (cleanedLines.length === 0 || cleanedLines[cleanedLines.length - 1] === "")) {
      continue;
    }
    cleanedLines.push(line);
  }
  return cleanedLines.join("\n").trim();
}

function buildReleaseNotes({ changelogText, version, channel = "stable", isPrerelease = false }) {
  const rawSection =
    extractSection(changelogText || "", version) || extractSection(changelogText || "", "Unreleased");
  const sanitized = sanitizeForManifest(rawSection);
  const label =
    channel === "nightly"
      ? "Nightly"
      : channel === "preview"
        ? "Preview"
        : isPrerelease
          ? "pre-release"
          : "open-source";
  const summary = `Wisp Replay v${version} ${label} Windows release.`;

  let finalNotes = sanitized
    ? `${summary}\n\n${sanitized}`
    : `${summary}\n\n### Windows\n\n- Native Windows 10/11 Instant Replay recorder, 7-track per-app audio mixer, and lossless MP4 trimmer.`;

  if (finalNotes.length > 15500) {
    finalNotes = `${finalNotes.slice(0, 15500).trimEnd()}\n`;
  }
  if (FORBIDDEN_PATTERN.test(finalNotes)) {
    throw new Error("Sanitized release notes still contain forbidden URL/HTML patterns.");
  }
  return finalNotes;
}

if (require.main === module) {
  const version = (process.argv[2] || "").trim().replace(/^v/i, "");
  const outPath = process.argv[3];
  const isPrerelease = process.argv.includes("--prerelease");
  const channelArgIdx = process.argv.indexOf("--channel");
  const channel =
    channelArgIdx !== -1 && process.argv[channelArgIdx + 1]
      ? process.argv[channelArgIdx + 1]
      : isPrerelease
        ? "nightly"
        : "stable";
  const changelogPath = "CHANGELOG.md";

  if (!version || !outPath) {
    console.error(
      "Usage: node .github/scripts/extract-release-notes.cjs <version> <outPath> [--prerelease] [--channel <stable|nightly|preview>]",
    );
    process.exit(1);
  }
  const md = fs.existsSync(changelogPath) ? fs.readFileSync(changelogPath, "utf8") : "";
  const finalNotes = buildReleaseNotes({ changelogText: md, version, channel, isPrerelease });
  fs.writeFileSync(outPath, `${finalNotes}\n`, "utf8");
  console.log(`Extracted ${finalNotes.length} chars of structured release notes to ${outPath}`);
}

module.exports = {
  buildReleaseNotes,
  extractSection,
  sanitizeForManifest,
};
