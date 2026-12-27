#!/usr/bin/env node
// Deterministic PR velocity & hygiene rules from CONTRIBUTING.md, modeled on
// pingdotgg/t3code's pr-limits.cjs:
// - Caps concurrent open PRs from unvouched non-collaborators at 3.
// - Labels conflicted PRs idle >= 7 days with `needs-rebase`.
// - Applies `triage:closing` with a 72-hour grace period before closing stale conflicted PRs,
//   respecting `triage:keep-open` and `.github/TRIAGE_EXEMPTIONS.td`.
// - Runs strictly in dry-run mode unless `PR_LIMITS_ENFORCE === "true"`.

const fs = require("node:fs");
const { WRITE_PERMISSIONS, isBotLogin, loadVouchedFile, resolveVouchStatus } = require("./vouch.cjs");

const HOUR_MS = 60 * 60 * 1000;
const OPEN_LIMIT = 3;
const CONFLICT_IDLE_MS = 7 * 24 * HOUR_MS;
const NOTICE_MS = 72 * HOUR_MS;
const MAX_CLOSES_PER_RUN = 50;
const READ_ATTEMPTS = 4;
const READ_RETRY_MS = 2_000;

const REBASE_LABEL = "needs-rebase";
const CLOSING_LABEL = "triage:closing";
const KEEP_OPEN_LABEL = "triage:keep-open";
const EXEMPTIONS_PATH = ".github/TRIAGE_EXEMPTIONS.td";
const VOUCHED_PATH = ".github/VOUCHED.td";
const LOGIN_ENTRY_RE = /^github:([A-Za-z0-9](?:[A-Za-z0-9]|-(?=[A-Za-z0-9])){0,38})$/;
const PR_NUM_RE = /^[1-9]\d*$/;

const SWEEP_QUERY = `
  query ($owner: String!, $repo: String!, $cursor: String) {
    repository(owner: $owner, name: $repo) {
      pullRequests(states: OPEN, first: 50, after: $cursor, orderBy: { field: CREATED_AT, direction: ASC }) {
        pageInfo { hasNextPage endCursor }
        nodes {
          number
          mergeable
          updatedAt
          author { login }
          labels(first: 100) { nodes { name } }
          timelineItems(itemTypes: [LABELED_EVENT], last: 20) {
            nodes { ... on LabeledEvent { createdAt label { name } } }
          }
        }
      }
    }
  }`;

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function readGraphql(github, query, variables) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      return await github.graphql(query, variables);
    } catch (error) {
      const transient = typeof error.status === "number" && error.status >= 500;
      if (attempt === READ_ATTEMPTS || !transient) throw error;
      await pause(attempt * READ_RETRY_MS);
    }
  }
}

/**
 * Parse `.github/TRIAGE_EXEMPTIONS.td` fail-closed.
 * Accepts either a positive PR number (`42`) or `github:<login>`.
 */
function parseExemptionsText(text) {
  const prNumbers = new Set();
  const logins = new Set();
  const lines = String(text || "").replace(/\r\n/g, "\n").split("\n");
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i].replace(/#.*$/, "").trim();
    if (!line) continue;
    if (PR_NUM_RE.test(line)) {
      prNumbers.add(Number.parseInt(line, 10));
      continue;
    }
    const loginMatch = LOGIN_ENTRY_RE.exec(line);
    if (loginMatch) {
      logins.add(loginMatch[1].toLowerCase());
      continue;
    }
    throw new Error(`${EXEMPTIONS_PATH}:${i + 1}: malformed entry "${line}"`);
  }
  return { prNumbers, logins };
}

function loadExemptionsFile(filePath = EXEMPTIONS_PATH) {
  if (!fs.existsSync(filePath)) {
    throw new Error(`Missing required triage exemptions file: ${filePath}`);
  }
  return parseExemptionsText(fs.readFileSync(filePath, "utf8"));
}

function latestLabelTimestampMs(pr, labelName) {
  const events = (pr.timelineItems && pr.timelineItems.nodes) || [];
  let latest = null;
  for (const ev of events) {
    if (ev && ev.label && ev.label.name === labelName && ev.createdAt) {
      const ms = Date.parse(ev.createdAt);
      if (Number.isFinite(ms) && (latest === null || ms > latest)) {
        latest = ms;
      }
    }
  }
  return latest;
}

/**
 * Pure per-PR sweep evaluator (easy to unit-test without GitHub mocks).
 * Returns `{ action: "none" | "unlabel-rebase" | "label-rebase" | "label-closing" | "close", reason }`.
 */
function evaluatePrSweep(pr, { exemptions, nowMs }) {
  const labels = new Set(((pr.labels && pr.labels.nodes) || []).map((l) => l.name));
  const author = String((pr.author && pr.author.login) || "").toLowerCase();

  if (labels.has(KEEP_OPEN_LABEL) || exemptions.prNumbers.has(pr.number) || exemptions.logins.has(author)) {
    return { action: "none", reason: "exempt" };
  }

  const hasRebase = labels.has(REBASE_LABEL);
  const hasClosing = labels.has(CLOSING_LABEL);

  if (pr.mergeable !== "CONFLICTING") {
    if (hasRebase || hasClosing) {
      return { action: "unlabel-rebase", reason: "conflict resolved" };
    }
    return { action: "none", reason: "mergeable" };
  }

  const updatedMs = Date.parse(pr.updatedAt);
  if (!Number.isFinite(updatedMs)) {
    return { action: "none", reason: "missing updatedAt" };
  }
  const idleMs = nowMs - updatedMs;

  if (hasClosing) {
    const closingSince = latestLabelTimestampMs(pr, CLOSING_LABEL) ?? updatedMs;
    if (nowMs - closingSince >= NOTICE_MS) {
      return { action: "close", reason: "72h closing notice elapsed with unresolved conflicts" };
    }
    return { action: "none", reason: "within 72h closing grace period" };
  }

  if (hasRebase) {
    const rebaseSince = latestLabelTimestampMs(pr, REBASE_LABEL) ?? updatedMs;
    if (nowMs - rebaseSince >= CONFLICT_IDLE_MS && idleMs >= CONFLICT_IDLE_MS) {
      return { action: "label-closing", reason: "7d conflict idle after needs-rebase" };
    }
    return { action: "none", reason: "waiting on rebase window" };
  }

  if (idleMs >= CONFLICT_IDLE_MS) {
    return { action: "label-rebase", reason: "conflicting and idle >= 7 days" };
  }
  return { action: "none", reason: "conflict under 7 days old" };
}

async function getCollaboratorPermission(github, owner, repo, username) {
  try {
    const { data } = await github.rest.repos.getCollaboratorPermissionLevel({
      owner,
      repo,
      username,
    });
    return data.permission || "none";
  } catch {
    return "none";
  }
}

async function enforceOpenLimit({ github, context, core, dryRun }) {
  const pr = context.payload.pull_request;
  if (!pr) return;
  const { owner, repo } = context.repo;
  const author = String((pr.user && pr.user.login) || "");
  const userType = String((pr.user && pr.user.type) || "");
  const vouched = loadVouchedFile(VOUCHED_PATH);
  const exemptions = loadExemptionsFile(EXEMPTIONS_PATH);

  const permission = isBotLogin(author, userType)
    ? "none"
    : await getCollaboratorPermission(github, owner, repo, author);
  const status = resolveVouchStatus({
    login: author,
    userType,
    repoPermission: permission,
    vouched,
  });

  if (status === "denounced") {
    const msg =
      "Closing pull request: this account is listed as denounced in `.github/VOUCHED.td`.";
    if (dryRun) {
      core.info(`[dry-run] PR #${pr.number} (@${author}): would close (denounced).`);
      return;
    }
    await github.rest.issues.createComment({ owner, repo, issue_number: pr.number, body: msg });
    await github.rest.pulls.update({ owner, repo, pull_number: pr.number, state: "closed" });
    return;
  }

  if (
    status !== "unvouched" ||
    exemptions.prNumbers.has(pr.number) ||
    exemptions.logins.has(author.toLowerCase()) ||
    WRITE_PERMISSIONS.has(permission)
  ) {
    core.info(`PR #${pr.number} (@${author}): status=${status}, exempt from open-PR cap.`);
    return;
  }

  const { data: openPrs } = await github.rest.pulls.list({
    owner,
    repo,
    state: "open",
    per_page: 100,
  });
  const authorOpen = openPrs.filter(
    (p) => String((p.user && p.user.login) || "").toLowerCase() === author.toLowerCase(),
  );
  if (authorOpen.length <= OPEN_LIMIT) {
    core.info(
      `PR #${pr.number} (@${author}): ${authorOpen.length}/${OPEN_LIMIT} open PRs (within limit).`,
    );
    return;
  }

  const msg =
    `Closing PR #${pr.number}: unvouched contributors may have at most **${OPEN_LIMIT} open pull requests** at a time (currently ${authorOpen.length} open). Please finish or close an existing PR before opening another. See \`CONTRIBUTING.md\`.`;
  if (dryRun) {
    core.info(`[dry-run] PR #${pr.number} (@${author}): ${msg}`);
    return;
  }
  await github.rest.issues.createComment({ owner, repo, issue_number: pr.number, body: msg });
  await github.rest.pulls.update({ owner, repo, pull_number: pr.number, state: "closed" });
}

async function runSweep({ github, context, core, dryRun, nowMs = Date.now() }) {
  const { owner, repo } = context.repo;
  const exemptions = loadExemptionsFile(EXEMPTIONS_PATH);

  const prs = [];
  let cursor = null;
  for (;;) {
    const data = await readGraphql(github, SWEEP_QUERY, { owner, repo, cursor });
    const conn = data.repository.pullRequests;
    prs.push(...conn.nodes);
    if (!conn.pageInfo.hasNextPage) break;
    cursor = conn.pageInfo.endCursor;
  }

  let closed = 0;
  for (const pr of prs) {
    const decision = evaluatePrSweep(pr, { exemptions, nowMs });
    if (decision.action === "none") continue;

    if (dryRun) {
      core.info(`[dry-run] PR #${pr.number}: ${decision.action} (${decision.reason})`);
      continue;
    }

    if (decision.action === "unlabel-rebase") {
      for (const lbl of [REBASE_LABEL, CLOSING_LABEL]) {
        try {
          await github.rest.issues.removeLabel({ owner, repo, issue_number: pr.number, name: lbl });
        } catch (e) {
          if (e.status !== 404) throw e;
        }
      }
    } else if (decision.action === "label-rebase") {
      await github.rest.issues.addLabels({
        owner,
        repo,
        issue_number: pr.number,
        labels: [REBASE_LABEL],
      });
    } else if (decision.action === "label-closing") {
      await github.rest.issues.addLabels({
        owner,
        repo,
        issue_number: pr.number,
        labels: [CLOSING_LABEL],
      });
      await github.rest.issues.createComment({
        owner,
        repo,
        issue_number: pr.number,
        body:
          "This pull request still has merge conflicts after 7 days of inactivity and will be closed in **72 hours** unless rebased (maintainers can add `triage:keep-open` to exempt it).",
      });
    } else if (decision.action === "close") {
      if (closed >= MAX_CLOSES_PER_RUN) break;
      await github.rest.issues.createComment({
        owner,
        repo,
        issue_number: pr.number,
        body:
          "Closing after the 72-hour grace period with unresolved merge conflicts. Please rebase onto `main` and reopen when ready.",
      });
      await github.rest.pulls.update({ owner, repo, pull_number: pr.number, state: "closed" });
      closed += 1;
    }
  }
  core.info(`PR sweep scanned ${prs.length} open PR(s) (dryRun=${dryRun}, closed=${closed}).`);
}

module.exports = {
  CLOSING_LABEL,
  CONFLICT_IDLE_MS,
  KEEP_OPEN_LABEL,
  NOTICE_MS,
  OPEN_LIMIT,
  REBASE_LABEL,
  enforceOpenLimit,
  evaluatePrSweep,
  loadExemptionsFile,
  parseExemptionsText,
  runSweep,
};
