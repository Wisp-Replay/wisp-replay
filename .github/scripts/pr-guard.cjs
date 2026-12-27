#!/usr/bin/env node
// Deterministic PR velocity & hygiene guard modeled on pingdotgg/t3code's pr-limits.cjs.
// Supports dry-run mode unless PR_LIMITS_ENFORCE === "true".

const fs = require("node:fs");
const path = require("node:path");

const OWNER = process.env.GITHUB_REPOSITORY_OWNER || "Wisp-Replay";
const REPO = (process.env.GITHUB_REPOSITORY || `${OWNER}/wisp-replay`).split("/")[1];
const TOKEN = process.env.GITHUB_TOKEN;
const ENFORCE = process.env.PR_LIMITS_ENFORCE === "true";
const EVENT_NAME = process.env.GITHUB_EVENT_NAME || "schedule";
const MAX_OPEN_UNVOUCHED_PRS = 3;
const NEEDS_REBASE_DAYS = 7;
const CLOSING_GRACE_HOURS = 72;

if (!TOKEN) {
  console.error("GITHUB_TOKEN is required");
  process.exit(1);
}

function readTdList(relPath) {
  const full = path.join(process.cwd(), relPath);
  if (!fs.existsSync(full)) return [];
  return fs
    .readFileSync(full, "utf8")
    .split(/\r?\n/)
    .map((l) => l.replace(/#.*$/, "").trim())
    .filter(Boolean);
}

function loadVouched() {
  const trusted = new Set();
  const denounced = new Set();
  for (const entry of readTdList(".github/VOUCHED.td")) {
    const lower = entry.toLowerCase();
    if (lower.startsWith("-github:")) denounced.add(lower.slice("-github:".length));
    else if (lower.startsWith("github:")) trusted.add(lower.slice("github:".length));
  }
  return { trusted, denounced };
}

function loadExemptions() {
  const set = new Set();
  for (const entry of readTdList(".github/TRIAGE_EXEMPTIONS.td")) {
    const n = Number.parseInt(entry, 10);
    if (Number.isFinite(n)) set.add(n);
  }
  return set;
}

async function gh(endpoint, { method = "GET", body } = {}) {
  const url = endpoint.startsWith("http")
    ? endpoint
    : `https://api.github.com${endpoint}`;
  const res = await fetch(url, {
    method,
    headers: {
      Authorization: `Bearer ${TOKEN}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      ...(body ? { "Content-Type": "application/json" } : {}),
    },
    body: body ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) {
    const txt = await res.text();
    throw new Error(`${method} ${endpoint} -> ${res.status}: ${txt}`);
  }
  if (res.status === 204) return null;
  return res.json();
}

async function graphql(query, variables = {}) {
  const data = await gh("https://api.github.com/graphql", {
    method: "POST",
    body: { query, variables },
  });
  if (data.errors && data.errors.length > 0) {
    throw new Error(`GraphQL error: ${JSON.stringify(data.errors)}`);
  }
  return data.data;
}

function sizeLabelFor(linesChanged) {
  if (linesChanged <= 25) return "size:XS";
  if (linesChanged <= 100) return "size:S";
  if (linesChanged <= 300) return "size:M";
  if (linesChanged <= 700) return "size:L";
  if (linesChanged <= 1500) return "size:XL";
  return "size:XXL";
}

async function ensureLabels(prNumber, addLabels, removeLabels = []) {
  for (const label of removeLabels) {
    if (!ENFORCE) {
      console.log(`[dry-run] PR #${prNumber}: remove label ${label}`);
      continue;
    }
    try {
      await gh(`/repos/${OWNER}/${REPO}/issues/${prNumber}/labels/${encodeURIComponent(label)}`, {
        method: "DELETE",
      });
    } catch {
      // Ignore missing label
    }
  }
  if (addLabels.length > 0) {
    if (!ENFORCE) {
      console.log(`[dry-run] PR #${prNumber}: add labels ${addLabels.join(", ")}`);
    } else {
      await gh(`/repos/${OWNER}/${REPO}/issues/${prNumber}/labels`, {
        method: "POST",
        body: { labels: addLabels },
      });
    }
  }
}

async function commentAndClose(prNumber, body) {
  if (!ENFORCE) {
    console.log(`[dry-run] PR #${prNumber}: comment & close -> ${body.split("\n")[0]}`);
    return;
  }
  await gh(`/repos/${OWNER}/${REPO}/issues/${prNumber}/comments`, {
    method: "POST",
    body: { body },
  });
  await gh(`/repos/${OWNER}/${REPO}/pulls/${prNumber}`, {
    method: "PATCH",
    body: { state: "closed" },
  });
}

async function fetchOpenPrs() {
  const prs = [];
  let cursor = null;
  const query = `
    query($owner: String!, $repo: String!, $cursor: String) {
      repository(owner: $owner, name: $repo) {
        pullRequests(states: OPEN, first: 50, after: $cursor, orderBy: { field: CREATED_AT, direction: ASC }) {
          pageInfo { hasNextPage endCursor }
          nodes {
            number
            title
            createdAt
            updatedAt
            isDraft
            mergeable
            additions
            deletions
            authorAssociation
            author { login }
            labels(first: 20) { nodes { name } }
          }
        }
      }
    }
  `;
  while (true) {
    const data = await graphql(query, { owner: OWNER, repo: REPO, cursor });
    const conn = data.repository.pullRequests;
    prs.push(...conn.nodes);
    if (!conn.pageInfo.hasNextPage) break;
    cursor = conn.pageInfo.endCursor;
  }
  return prs;
}

async function main() {
  const { trusted, denounced } = loadVouched();
  const exemptions = loadExemptions();
  const openPrs = await fetchOpenPrs();
  const now = Date.now();
  const byAuthor = new Map();

  console.log(
    `pr-guard (${EVENT_NAME}): ${openPrs.length} open PR(s), enforce=${ENFORCE}, trusted=${trusted.size}, denounced=${denounced.size}`
  );

  for (const pr of openPrs) {
    const login = (pr.author?.login || "").toLowerCase();
    const labels = new Set(pr.labels.nodes.map((l) => l.name));
    const isMaintainer =
      trusted.has(login) ||
      ["OWNER", "MEMBER", "COLLABORATOR"].includes(pr.authorAssociation || "");

    // 1. Denounced account -> instant close.
    if (login && denounced.has(login)) {
      await commentAndClose(
        pr.number,
        "This pull request was automatically closed because the account is restricted in `.github/VOUCHED.td`."
      );
      continue;
    }

    // 2. Size label + vouch label maintenance.
    const desiredSize = sizeLabelFor((pr.additions || 0) + (pr.deletions || 0));
    const staleSizeLabels = [...labels].filter((l) => l.startsWith("size:") && l !== desiredSize);
    const toAdd = [];
    if (!labels.has(desiredSize)) toAdd.push(desiredSize);
    const desiredVouch = isMaintainer ? "vouch:trusted" : "vouch:unvouched";
    const wrongVouch = isMaintainer ? "vouch:unvouched" : "vouch:trusted";
    const toRemove = [...staleSizeLabels];
    if (!labels.has(desiredVouch)) toAdd.push(desiredVouch);
    if (labels.has(wrongVouch)) toRemove.push(wrongVouch);
    if (toAdd.length > 0 || toRemove.length > 0) {
      await ensureLabels(pr.number, toAdd, toRemove);
    }

    if (!isMaintainer && !exemptions.has(pr.number)) {
      const list = byAuthor.get(login) || [];
      list.push(pr);
      byAuthor.set(login, list);
    }

    // 3. Conflict / needs-rebase tracking & 7d + 72h grace sweep (scheduled sweeps).
    if (exemptions.has(pr.number)) continue;

    if (pr.mergeable === "CONFLICTING" && !labels.has("needs-rebase")) {
      await ensureLabels(pr.number, ["needs-rebase"]);
    } else if (pr.mergeable === "MERGEABLE" && labels.has("needs-rebase")) {
      await ensureLabels(pr.number, [], ["needs-rebase", "triage:closing"]);
    }

    if (EVENT_NAME === "schedule" || EVENT_NAME === "workflow_dispatch") {
      const ageMs = now - Date.parse(pr.updatedAt);
      const needsRebaseMs = NEEDS_REBASE_DAYS * 86_400_000;
      const closingGraceMs = CLOSING_GRACE_HOURS * 3_600_000;

      if (labels.has("triage:closing") && ageMs >= closingGraceMs) {
        await commentAndClose(
          pr.number,
          "Closing this pull request after the 72-hour grace period with no updates. Feel free to rebase onto `main` and open a fresh PR whenever you are ready."
        );
      } else if (
        labels.has("needs-rebase") &&
        !labels.has("triage:closing") &&
        ageMs >= needsRebaseMs
      ) {
        await ensureLabels(pr.number, ["triage:closing"]);
        if (ENFORCE) {
          await gh(`/repos/${OWNER}/${REPO}/issues/${pr.number}/comments`, {
            method: "POST",
            body: {
              body: `This PR has had merge conflicts (\`needs-rebase\`) for over ${NEEDS_REBASE_DAYS} days. Please rebase onto \`main\` within ${CLOSING_GRACE_HOURS} hours or it will be closed automatically.`,
            },
          });
        } else {
          console.log(`[dry-run] PR #${pr.number}: post 72h triage:closing warning`);
        }
      }
    }
  }

  // 4. Open PR limit per unvouched contributor (keep oldest 3, close excess newest).
  for (const [login, prs] of byAuthor.entries()) {
    if (prs.length <= MAX_OPEN_UNVOUCHED_PRS) continue;
    const excess = prs.slice(MAX_OPEN_UNVOUCHED_PRS);
    for (const pr of excess) {
      await commentAndClose(
        pr.number,
        `Thank you for contributing, @${login}! To keep review turnaround fast, unvouched contributors may have at most **${MAX_OPEN_UNVOUCHED_PRS}** open pull requests at a time. Please wait for an existing PR to be reviewed/merged before opening another.`
      );
    }
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
