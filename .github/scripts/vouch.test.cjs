const test = require("node:test");
const assert = require("node:assert/strict");
const {
  labelForVouchStatus,
  parseVouchCommentCommand,
  parseVouchedText,
  resolveVouchStatus,
} = require("./vouch.cjs");

test("parseVouchedText parses trusted/denounced lists and fails closed on malformed lines", () => {
  const parsed = parseVouchedText("# comment\ngithub:FJabilee\n-github:Spam-Bot\n");
  assert.equal(parsed.trusted.has("fjabilee"), true);
  assert.equal(parsed.denounced.has("spam-bot"), true);

  // Denouncement overrides prior trust.
  const override = parseVouchedText("github:alice\n-github:alice\n");
  assert.equal(override.denounced.has("alice"), true);
  assert.equal(override.trusted.has("alice"), false);

  assert.throws(() => parseVouchedText("not-a-valid-entry"), /malformed entry/);
});

test("resolveVouchStatus and labelForVouchStatus enforce precedence", () => {
  const vouched = parseVouchedText("github:alice\n-github:mallory\n");
  assert.equal(
    resolveVouchStatus({ login: "mallory", repoPermission: "admin", vouched }),
    "denounced",
  );
  assert.equal(
    labelForVouchStatus(
      resolveVouchStatus({ login: "dependabot[bot]", userType: "Bot", vouched }),
    ),
    "vouch:trusted",
  );
  assert.equal(
    resolveVouchStatus({ login: "bob", repoPermission: "write", vouched }),
    "collaborator",
  );
  assert.equal(resolveVouchStatus({ login: "alice", vouched }), "vouched");
  assert.equal(resolveVouchStatus({ login: "newcomer", vouched }), "unvouched");
  assert.equal(labelForVouchStatus("unvouched"), "vouch:unvouched");
  assert.equal(labelForVouchStatus("denounced"), "vouch:denounced");
});

test("parseVouchCommentCommand detects /recheck-vouch cleanly", () => {
  assert.deepEqual(parseVouchCommentCommand("Please /recheck-vouch now"), { command: "recheck" });
  assert.equal(parseVouchCommentCommand("looks good to me"), null);
});
