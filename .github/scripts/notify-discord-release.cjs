#!/usr/bin/env node
// Posts formatted Discord release announcements (Nightly summary + Stable release card)
// via a Discord Webhook URL after `publish-release.cjs` publishes a GitHub Release.
// Skips `preview` branch test builds cleanly and never fails a release when unconfigured.

const fs = require("node:fs");

const NIGHTLY_EMBED_COLOR = 0x4f46e5; // Wisp Indigo
const STABLE_EMBED_COLOR = 0x23a55a; // Emerald Green
const DEFAULT_WEBHOOK_USERNAME = "Wisp Releases";
const DEFAULT_WEBHOOK_AVATAR_URL = "https://wispreplay.com/icon-512.png";
const ROLE_ID_RE = /^\d{17,22}$/;

function parseArgs(argv) {
  const args = { dryRun: false };
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--highlights") args.highlights = argv[++i];
    else if (a === "--dry-run") args.dryRun = true;
    else throw new Error(`Unknown arg: ${a}`);
  }
  return args;
}

function buildRoleMention(rawRoleId) {
  const id = String(rawRoleId || "").trim();
  if (!ROLE_ID_RE.test(id)) {
    return { content: undefined, allowed_mentions: { parse: [] } };
  }
  return {
    content: `<@&${id}>`,
    allowed_mentions: { roles: [id] },
  };
}

function buildDiscordReleasePayload(highlights, options = {}) {
  const channel = String(highlights.channel || "").trim().toLowerCase();
  if (channel !== "nightly" && channel !== "stable") {
    return null;
  }

  const version = String(highlights.version || "").trim().replace(/^v/i, "");
  const tag = highlights.tag || `v${version}`;
  const shortSha = String(highlights.short_sha || "").trim().slice(0, 12);
  const changelogUrl =
    highlights.changelog_url || `https://wispreplay.com/changelog#${tag}`;
  const githubReleaseUrl =
    highlights.github_release_url ||
    `https://github.com/Wisp-Replay/wisp-replay/releases/tag/${tag}`;
  const timestamp = highlights.published_at || new Date().toISOString();

  const username = String(options.username || DEFAULT_WEBHOOK_USERNAME).trim() || DEFAULT_WEBHOOK_USERNAME;
  const avatarUrl = String(options.avatarUrl || DEFAULT_WEBHOOK_AVATAR_URL).trim() || DEFAULT_WEBHOOK_AVATAR_URL;

  if (channel === "stable") {
    const mention = buildRoleMention(options.stableRoleId);
    return {
      username,
      avatar_url: avatarUrl,
      ...(mention.content ? { content: mention.content } : {}),
      allowed_mentions: mention.allowed_mentions,
      embeds: [
        {
          title: `Wisp ${tag}`,
          url: githubReleaseUrl,
          description: `[View full release notes on GitHub](${githubReleaseUrl})`,
          color: STABLE_EMBED_COLOR,
          footer: { text: tag },
          timestamp,
        },
      ],
    };
  }

  // Nightly prerelease summary embed
  const mention = buildRoleMention(options.nightlyRoleId);
  const commitCount = Math.max(1, Number(highlights.commit_count) || 0);
  const contributorCount = Math.max(1, Number(highlights.contributor_count) || 0);
  const items = Array.isArray(highlights.highlights) ? highlights.highlights.slice(0, 6) : [];
  const remaining = Math.max(0, Number(highlights.remaining_count) || 0);

  const lines = [
    "A new Wisp prerelease is available for nightly testers.",
    "",
    `**${tag}** · ${commitCount} ${commitCount === 1 ? "change" : "changes"} from ${contributorCount} ${contributorCount === 1 ? "contributor" : "contributors"}`,
  ];

  if (items.length > 0) {
    lines.push("");
    for (const item of items) {
      const title = String(item.title || "Update").replace(/\.+$/, "").trim();
      const detail = String(item.detail || "").trim();
      if (!detail) continue;
      lines.push(`- **${title}.** ${detail}`);
    }
  }

  if (remaining > 0) {
    lines.push("");
    lines.push(
      `**Plus ${remaining} more ${remaining === 1 ? "bug fix and improvement" : "bug fixes and performance improvements"}.**`,
    );
  }

  lines.push("");
  lines.push(`[Full changelog](${changelogUrl})`);

  let description = lines.join("\n");
  if (description.length > 3950) {
    description = `${description.slice(0, 3900).trimEnd()}\n\n[Full changelog](${changelogUrl})`;
  }

  const title = shortSha ? `Wisp Nightly ${version} (${shortSha})` : `Wisp Nightly ${version}`;
  return {
    username,
    avatar_url: avatarUrl,
    ...(mention.content ? { content: mention.content } : {}),
    allowed_mentions: mention.allowed_mentions,
    embeds: [
      {
        title,
        url: changelogUrl,
        description,
        color: NIGHTLY_EMBED_COLOR,
        footer: { text: tag },
        timestamp,
      },
    ],
  };
}

async function main() {
  const args = parseArgs(process.argv);
  if (!args.highlights || !fs.existsSync(args.highlights)) {
    throw new Error("Missing --highlights <jsonPath> file.");
  }
  const highlights = JSON.parse(fs.readFileSync(args.highlights, "utf8"));
  const channel = String(highlights.channel || "").trim().toLowerCase();
  const payload = buildDiscordReleasePayload(highlights, {
    nightlyRoleId: process.env.DISCORD_NIGHTLY_ROLE_ID || "",
    stableRoleId: process.env.DISCORD_STABLE_ROLE_ID || "",
    username: process.env.DISCORD_WEBHOOK_USERNAME || "",
    avatarUrl: process.env.DISCORD_WEBHOOK_AVATAR_URL || "",
  });

  if (!payload) {
    console.log(`Skipping Discord announcement for channel '${channel}'.`);
    return;
  }

  const webhookUrl =
    channel === "nightly"
      ? (process.env.DISCORD_NIGHTLY_WEBHOOK_URL || process.env.DISCORD_RELEASES_WEBHOOK_URL || "").trim()
      : (process.env.DISCORD_STABLE_WEBHOOK_URL || process.env.DISCORD_RELEASES_WEBHOOK_URL || "").trim();

  if (args.dryRun) {
    console.log(JSON.stringify(payload, null, 2));
    return;
  }

  if (!webhookUrl) {
    console.log(
      `::notice::No Discord release webhook configured for '${channel}' (set DISCORD_RELEASES_WEBHOOK_URL or DISCORD_${channel.toUpperCase()}_WEBHOOK_URL to enable).`,
    );
    return;
  }

  const url = webhookUrl.includes("?") ? `${webhookUrl}&wait=true` : `${webhookUrl}?wait=true`;
  const res = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const errText = await res.text().catch(() => "");
    throw new Error(`Discord webhook failed (${res.status}): ${errText.slice(0, 300)}`);
  }
  console.log(`Posted Discord ${channel} release announcement for ${highlights.tag}.`);
}

if (require.main === module) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}

module.exports = {
  buildDiscordReleasePayload,
  buildRoleMention,
};
