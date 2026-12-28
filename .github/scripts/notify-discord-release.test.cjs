const test = require("node:test");
const assert = require("node:assert/strict");
const { buildReleaseBundle } = require("./extract-release-notes.cjs");
const { buildDiscordReleasePayload } = require("./notify-discord-release.cjs");

test("builds Nightly Discord embed with role ping, highlights, overflow line, and changelog link", () => {
  const commits = [
    { sha: "1111", author: "Alice", subject: "feat(extensions): isolate companion add-ons under addons/wisp-analytics" },
    { sha: "2222", author: "Bob", subject: "fix(ui): align Wisp Cloud status and remove misleading coming soon text" },
    { sha: "3333", author: "Alice", subject: "perf(capture): reduce ring buffer lock contention during high FPS" },
    { sha: "4444", author: "Carol", subject: "fix(audio): keep 7-track mic routing active across device switch" },
    { sha: "5555", author: "Alice", subject: "feat(updater): support nightly channel rollbacks cleanly" },
    { sha: "6666", author: "Bob", subject: "fix(clips): preserve trim handles on reload" },
    { sha: "7777", author: "Alice", subject: "fix(hotkeys): avoid double trigger on alt-tab" },
    { sha: "8888", author: "Bob", subject: "chore(ci): tighten clippy check" },
  ];

  const { notes, highlights } = buildReleaseBundle({
    changelogText: "",
    version: "0.1.0-nightly.20261228.1",
    channel: "nightly",
    isPrerelease: true,
    commits,
    shortSha: "a2cf609b8da51111111111111111111111111111",
    publishedAt: "2026-12-28T05:47:00Z",
  });

  assert.match(notes, /### Added/);
  assert.match(notes, /### Fixed/);
  assert.equal(highlights.commit_count, 8);
  assert.equal(highlights.contributor_count, 3);
  assert.equal(highlights.highlights.length, 6);
  assert.equal(highlights.remaining_count, 2);

  const payload = buildDiscordReleasePayload(highlights, {
    nightlyRoleId: "1580896223496511501",
  });
  assert.equal(payload.username, "Wisp Releases");
  assert.equal(payload.avatar_url, "https://wispreplay.com/icon-512.png");
  assert.equal(payload.content, "<@&1580896223496511501>");
  assert.deepEqual(payload.allowed_mentions, { roles: ["1580896223496511501"] });
  assert.equal(payload.embeds.length, 1);
  assert.equal(payload.embeds[0].title, "Wisp Nightly 0.1.0-nightly.20261228.1 (a2cf609b8da5)");
  assert.equal(payload.embeds[0].url, "https://wispreplay.com/changelog#v0.1.0-nightly.20261228.1");
  assert.match(payload.embeds[0].description, /\*\*v0\.1\.0-nightly\.20261228\.1\*\* · 8 changes from 3 contributors/);
  assert.match(payload.embeds[0].description, /- \*\*Companion extensions\.\*\* Isolate companion add-ons/);
  assert.match(payload.embeds[0].description, /\*\*Plus 2 more bug fixes and performance improvements\.\*\*/);
  assert.match(payload.embeds[0].description, /\[Full changelog\]\(https:\/\/wispreplay\.com\/changelog#v0\.1\.0-nightly\.20261228\.1\)/);
  assert.equal(payload.embeds[0].footer.text, "v0.1.0-nightly.20261228.1");
});

test("builds compact Stable Discord embed matching GitHub release card", () => {
  const { highlights } = buildReleaseBundle({
    changelogText: "## [0.1.0]\n### Added\n- Initial stable Windows release.\n",
    version: "0.1.0",
    channel: "stable",
    isPrerelease: false,
    shortSha: "abcdef123456",
    publishedAt: "2026-12-28T08:40:00Z",
  });
  const payload = buildDiscordReleasePayload(highlights, {
    stableRoleId: "1580896223496511501",
  });
  assert.equal(payload.username, "Wisp Releases");
  assert.equal(payload.avatar_url, "https://wispreplay.com/icon-512.png");
  assert.equal(payload.content, "<@&1580896223496511501>");
  assert.equal(payload.embeds[0].title, "Wisp v0.1.0");
  assert.equal(payload.embeds[0].color, 0x23a55a);
  assert.equal(
    payload.embeds[0].description,
    "[View full release notes on GitHub](https://github.com/Wisp-Replay/wisp-replay/releases/tag/v0.1.0)",
  );
  assert.equal(payload.embeds[0].footer.text, "v0.1.0");
});

test("supports custom Discord webhook username and avatar URL overrides", () => {
  const payload = buildDiscordReleasePayload(
    { version: "0.1.0", channel: "stable", published_at: "2026-12-28T08:40:00Z" },
    {
      username: "Wisp Bot",
      avatarUrl: "https://wispreplay.com/custom-icon.png",
    },
  );
  assert.equal(payload.username, "Wisp Bot");
  assert.equal(payload.avatar_url, "https://wispreplay.com/custom-icon.png");
});

test("skips preview builds and ignores invalid role IDs safely", () => {
  const preview = buildDiscordReleasePayload({
    version: "0.1.0-preview.20261228.1",
    channel: "preview",
  });
  assert.equal(preview, null);

  const noRole = buildDiscordReleasePayload(
    { version: "0.1.0", channel: "stable", published_at: "2026-12-28T08:40:00Z" },
    { stableRoleId: "@everyone" },
  );
  assert.equal(noRole.content, undefined);
  assert.deepEqual(noRole.allowed_mentions, { parse: [] });
});
