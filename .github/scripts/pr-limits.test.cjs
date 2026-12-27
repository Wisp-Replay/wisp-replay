const test = require("node:test");
const assert = require("node:assert/strict");
const {
  CLOSING_LABEL,
  CONFLICT_IDLE_MS,
  KEEP_OPEN_LABEL,
  NOTICE_MS,
  REBASE_LABEL,
  evaluatePrSweep,
  parseExemptionsText,
} = require("./pr-limits.cjs");

test("parseExemptionsText parses PR numbers and github logins and fails closed", () => {
  const ex = parseExemptionsText("# comment\n42\ngithub:FJabilee\n");
  assert.equal(ex.prNumbers.has(42), true);
  assert.equal(ex.logins.has("fjabilee"), true);
  assert.throws(() => parseExemptionsText("bad-token"), /malformed entry/);
});

test("evaluatePrSweep handles conflict lifecycle, exemptions, and resolution", () => {
  const nowMs = Date.parse("2026-12-27T12:00:00Z");
  const eightDaysAgo = new Date(nowMs - CONFLICT_IDLE_MS - 3_600_000).toISOString();
  const fourDaysAgo = new Date(nowMs - NOTICE_MS - 3_600_000).toISOString();
  const emptyEx = { prNumbers: new Set(), logins: new Set() };

  // 1. Conflicting >= 7d without label -> label needs-rebase.
  assert.equal(
    evaluatePrSweep(
      { number: 10, mergeable: "CONFLICTING", updatedAt: eightDaysAgo, author: { login: "u" }, labels: { nodes: [] } },
      { exemptions: emptyEx, nowMs },
    ).action,
    "label-rebase",
  );

  // 2. Conflicting with needs-rebase >= 7d -> label triage:closing.
  assert.equal(
    evaluatePrSweep(
      {
        number: 11,
        mergeable: "CONFLICTING",
        updatedAt: eightDaysAgo,
        author: { login: "u" },
        labels: { nodes: [{ name: REBASE_LABEL }] },
        timelineItems: { nodes: [{ createdAt: eightDaysAgo, label: { name: REBASE_LABEL } }] },
      },
      { exemptions: emptyEx, nowMs },
    ).action,
    "label-closing",
  );

  // 3. Conflicting with triage:closing >= 72h -> close.
  assert.equal(
    evaluatePrSweep(
      {
        number: 12,
        mergeable: "CONFLICTING",
        updatedAt: eightDaysAgo,
        author: { login: "u" },
        labels: { nodes: [{ name: REBASE_LABEL }, { name: CLOSING_LABEL }] },
        timelineItems: { nodes: [{ createdAt: fourDaysAgo, label: { name: CLOSING_LABEL } }] },
      },
      { exemptions: emptyEx, nowMs },
    ).action,
    "close",
  );

  // 4. Resolved conflict clears labels.
  assert.equal(
    evaluatePrSweep(
      {
        number: 13,
        mergeable: "MERGEABLE",
        updatedAt: eightDaysAgo,
        author: { login: "u" },
        labels: { nodes: [{ name: REBASE_LABEL }] },
      },
      { exemptions: emptyEx, nowMs },
    ).action,
    "unlabel-rebase",
  );

  // 5. triage:keep-open or exemption file skips all actions.
  assert.equal(
    evaluatePrSweep(
      {
        number: 14,
        mergeable: "CONFLICTING",
        updatedAt: eightDaysAgo,
        author: { login: "u" },
        labels: { nodes: [{ name: KEEP_OPEN_LABEL }] },
      },
      { exemptions: emptyEx, nowMs },
    ).action,
    "none",
  );
  assert.equal(
    evaluatePrSweep(
      { number: 42, mergeable: "CONFLICTING", updatedAt: eightDaysAgo, author: { login: "u" }, labels: { nodes: [] } },
      { exemptions: { prNumbers: new Set([42]), logins: new Set() }, nowMs },
    ).action,
    "none",
  );
});
