#!/usr/bin/env node
// Atomic draft-then-publish GitHub Release uploader modeled on pingdotgg/t3code's publish-release.cjs.
// Uploads all assets to a draft release, verifies every file's count & size, then flips `draft: false`
// in one atomic call so in-app updaters never observe a half-uploaded release.

const fs = require("node:fs");
const path = require("node:path");

const TOKEN = process.env.GITHUB_TOKEN;
const REPO_FULL = process.env.GITHUB_REPOSITORY || "Wisp-Replay/wisp-replay";
const [OWNER, REPO] = REPO_FULL.split("/");

function parseArgs(argv) {
  const args = { assets: [], prerelease: false };
  for (let i = 2; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--tag") args.tag = argv[++i];
    else if (a === "--name") args.name = argv[++i];
    else if (a === "--notes-file") args.notesFile = argv[++i];
    else if (a === "--target") args.target = argv[++i];
    else if (a === "--prerelease") args.prerelease = argv[++i] === "true";
    else if (a === "--asset") args.assets.push(argv[++i]);
    else throw new Error(`Unknown arg: ${a}`);
  }
  if (!args.tag) throw new Error("--tag is required");
  if (args.assets.length === 0) throw new Error("At least one --asset is required");
  return args;
}

async function gh(url, { method = "GET", headers = {}, body } = {}) {
  const full = url.startsWith("http") ? url : `https://api.github.com${url}`;
  const res = await fetch(full, {
    method,
    headers: {
      Authorization: `Bearer ${TOKEN}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      ...headers,
    },
    body,
  });
  if (!res.ok) {
    const txt = await res.text();
    throw new Error(`${method} ${full} -> ${res.status}: ${txt}`);
  }
  return res.status === 204 ? null : res.json();
}

async function uploadWithRetry(uploadBase, filePath, attempts = 3) {
  const fileName = path.basename(filePath);
  const bytes = fs.readFileSync(filePath);
  const contentType = fileName.endsWith(".json")
    ? "application/json"
    : fileName.endsWith(".txt")
      ? "text/plain"
      : "application/octet-stream";

  for (let attempt = 1; attempt <= attempts; attempt++) {
    try {
      const uploaded = await gh(`${uploadBase}?name=${encodeURIComponent(fileName)}`, {
        method: "POST",
        headers: {
          "Content-Type": contentType,
          "Content-Length": String(bytes.length),
        },
        body: bytes,
      });
      if (uploaded.size !== bytes.length) {
        throw new Error(`Uploaded size mismatch for ${fileName}: ${uploaded.size} != ${bytes.length}`);
      }
      console.log(`Uploaded ${fileName} (${bytes.length} bytes)`);
      return uploaded;
    } catch (err) {
      if (attempt === attempts) throw err;
      console.warn(`Retry ${attempt}/${attempts} for ${fileName}: ${err.message}`);
      await new Promise((r) => setTimeout(r, attempt * 2000));
    }
  }
}

async function main() {
  if (!TOKEN) throw new Error("GITHUB_TOKEN is required");
  const args = parseArgs(process.argv);
  const notes = args.notesFile && fs.existsSync(args.notesFile)
    ? fs.readFileSync(args.notesFile, "utf8")
    : `Wisp Replay ${args.tag}`;

  for (const p of args.assets) {
    if (!fs.existsSync(p)) throw new Error(`Missing release asset: ${p}`);
  }

  // Create draft release first so updaters cannot see partial uploads.
  const draft = await gh(`/repos/${OWNER}/${REPO}/releases`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      tag_name: args.tag,
      target_commitish: args.target || undefined,
      name: args.name || `Wisp Replay ${args.tag}`,
      body: notes,
      draft: true,
      prerelease: args.prerelease,
    }),
  });

  const uploadBase = draft.upload_url.replace(/\{[^}]+\}$/, "");
  const expectedNames = new Set(args.assets.map((p) => path.basename(p)));

  for (const filePath of args.assets) {
    await uploadWithRetry(uploadBase, filePath);
  }

  // Verify every expected asset is present on the draft before publishing.
  const verified = await gh(`/repos/${OWNER}/${REPO}/releases/${draft.id}`);
  const actualNames = new Set((verified.assets || []).map((a) => a.name));
  for (const name of expectedNames) {
    if (!actualNames.has(name)) {
      throw new Error(`Verification failed: asset '${name}' missing from draft release ${draft.id}`);
    }
  }

  // Flip draft -> published atomically.
  const published = await gh(`/repos/${OWNER}/${REPO}/releases/${draft.id}`, {
    method: "PATCH",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ draft: false, prerelease: args.prerelease }),
  });

  console.log(`Published release ${published.tag_name}: ${published.html_url}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
