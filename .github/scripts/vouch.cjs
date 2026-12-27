#!/usr/bin/env node
// Contributor trust & denouncement parser modeled on pingdotgg/t3code's VOUCHED.td workflow.
// Fails closed on malformed entries so a syntax typo never silently drops denouncements.

const fs = require("node:fs");

const VOUCH_ENTRY_RE = /^(-)?github:([A-Za-z0-9](?:[A-Za-z0-9]|-(?=[A-Za-z0-9])){0,38})$/;
const WRITE_PERMISSIONS = new Set(["admin", "maintain", "write"]);

const MANAGED_VOUCH_LABELS = [
  {
    name: "vouch:trusted",
    color: "1f883d",
    description: "Author is trusted by repository permissions or .github/VOUCHED.td.",
  },
  {
    name: "vouch:unvouched",
    color: "fbca04",
    description: "Author is not yet listed in .github/VOUCHED.td.",
  },
  {
    name: "vouch:denounced",
    color: "d1242f",
    description: "Author is explicitly blocked in .github/VOUCHED.td.",
  },
];

function parseVouchedText(text) {
  const trusted = new Set();
  const denounced = new Set();
  const lines = String(text || "").replace(/\r\n/g, "\n").split("\n");
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/#.*$/, "").trim();
    if (!line) continue;
    const match = VOUCH_ENTRY_RE.exec(line);
    if (!match) {
      throw new Error(`.github/VOUCHED.td:${i + 1}: malformed entry "${line}"`);
    }
    const isDenounced = Boolean(match[1]);
    const login = match[2].toLowerCase();
    if (isDenounced) {
      denounced.add(login);
      trusted.delete(login);
    } else if (!denounced.has(login)) {
      trusted.add(login);
    }
  }
  return { trusted, denounced };
}

function loadVouchedFile(filePath = ".github/VOUCHED.td") {
  if (!fs.existsSync(filePath)) {
    throw new Error(`Missing required vouch list: ${filePath}`);
  }
  return parseVouchedText(fs.readFileSync(filePath, "utf8"));
}

function isBotLogin(login, userType = "") {
  const lower = String(login || "").toLowerCase();
  return userType === "Bot" || lower.endsWith("[bot]");
}

function resolveVouchStatus({ login, userType = "", repoPermission = "none", vouched }) {
  const lower = String(login || "").toLowerCase();
  if (vouched.denounced.has(lower)) return "denounced";
  if (isBotLogin(lower, userType)) return "bot";
  if (WRITE_PERMISSIONS.has(String(repoPermission || "").toLowerCase())) return "collaborator";
  if (vouched.trusted.has(lower)) return "vouched";
  return "unvouched";
}

function labelForVouchStatus(status) {
  if (status === "denounced") return "vouch:denounced";
  if (status === "bot" || status === "collaborator" || status === "vouched") {
    return "vouch:trusted";
  }
  return "vouch:unvouched";
}

/**
 * Parse a maintainer slash command from a PR/issue comment.
 * Returns `{ command: "recheck" }` or `null`.
 */
function parseVouchCommentCommand(body) {
  const text = String(body || "");
  if (/(?:^|\s)\/recheck-vouch(?:\s|$)/m.test(text)) {
    return { command: "recheck" };
  }
  return null;
}

module.exports = {
  MANAGED_VOUCH_LABELS,
  WRITE_PERMISSIONS,
  isBotLogin,
  labelForVouchStatus,
  loadVouchedFile,
  parseVouchCommentCommand,
  parseVouchedText,
  resolveVouchStatus,
};
