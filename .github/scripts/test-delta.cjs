#!/usr/bin/env node
// Production-line size calculator and Rust/JS test-delta analyzer modeled on
// pingdotgg/t3code's test-delta.cjs.
//
// Why this exists:
// - Excludes dedicated test files, Cargo.lock, and inline Rust `#[cfg(test)]` modules
//   when computing `size:XS`–`size:XXL` labels so writing thorough tests never penalizes PR size.
// - Counts added/removed Rust `#[test]` / `#[tokio::test]` and Node `test(` cases for quick review triage.

const TEST_FILE_PATTERNS = [
  /(?:^|\/)tests\//,
  /(?:^|\/)__tests__\//,
  /_test\.rs$/,
  /\.test\.[cm]?[jt]sx?$/,
  /\.spec\.[cm]?[jt]sx?$/,
];

const IGNORED_LOCKFILE_PATTERNS = [/(?:^|\/)Cargo\.lock$/];

function isTestFilePath(filePath) {
  const norm = String(filePath || "").replace(/\\/g, "/");
  return TEST_FILE_PATTERNS.some((re) => re.test(norm));
}

function isIgnoredLockfile(filePath) {
  const norm = String(filePath || "").replace(/\\/g, "/");
  return IGNORED_LOCKFILE_PATTERNS.some((re) => re.test(norm));
}

function sizeLabelFor(prodLinesChanged) {
  if (prodLinesChanged <= 25) return "size:XS";
  if (prodLinesChanged <= 100) return "size:S";
  if (prodLinesChanged <= 300) return "size:M";
  if (prodLinesChanged <= 700) return "size:L";
  if (prodLinesChanged <= 1500) return "size:XL";
  return "size:XXL";
}

function isTestCaseLine(filePath, content) {
  const trimmed = content.trim();
  if (filePath.endsWith(".rs")) {
    return /^#\[(?:[\w:]+::)?test(?:\(|\]|$)/.test(trimmed);
  }
  if (/\.[cm]?[jt]s$/.test(filePath)) {
    return /^(?:test|it)\s*\(/.test(trimmed);
  }
  return false;
}

/**
 * Analyze unified `git diff -U0` output across a PR.
 * Returns `{ prodAdded, prodRemoved, prodTotal, testAdded, testRemoved, addedTests, removedTests, sizeLabel }`.
 */
function analyzeUnifiedDiff(diffText) {
  let currentFile = "";
  let inRustCfgTest = false;
  let cfgTestBraceDepth = 0;

  let prodAdded = 0;
  let prodRemoved = 0;
  let testAdded = 0;
  let testRemoved = 0;
  let addedTests = 0;
  let removedTests = 0;

  const lines = String(diffText || "").replace(/\r\n/g, "\n").split("\n");
  for (const line of lines) {
    if (line.startsWith("diff --git ")) {
      const m = /^diff --git a\/(.+?) b\/(.+)$/.exec(line);
      currentFile = m ? m[2] : "";
      inRustCfgTest = false;
      cfgTestBraceDepth = 0;
      continue;
    }
    if (!currentFile || isIgnoredLockfile(currentFile)) continue;
    if (line.startsWith("+++") || line.startsWith("---") || line.startsWith("index ")) continue;
    if (line.startsWith("@@")) {
      // Hunk headers in Rust sometimes carry `mod tests` context; reset brace tracking on new hunk.
      if (currentFile.endsWith(".rs")) {
        inRustCfgTest = /\bmod\s+tests\b/.test(line);
        cfgTestBraceDepth = inRustCfgTest ? 1 : 0;
      }
      continue;
    }

    const prefix = line[0];
    if (prefix !== "+" && prefix !== "-") continue;
    const body = line.slice(1);
    const trimmed = body.trim();

    if (currentFile.endsWith(".rs")) {
      if (/^#\[cfg\(test\)\]/.test(trimmed)) {
        inRustCfgTest = true;
        cfgTestBraceDepth = 0;
      }
      if (inRustCfgTest) {
        for (const ch of body) {
          if (ch === "{") cfgTestBraceDepth++;
          else if (ch === "}" && cfgTestBraceDepth > 0) {
            cfgTestBraceDepth--;
          }
        }
      }
    }

    const countsAsTest = isTestFilePath(currentFile) || inRustCfgTest;
    if (prefix === "+") {
      if (countsAsTest) testAdded++;
      else prodAdded++;
      if (isTestCaseLine(currentFile, body)) addedTests++;
    } else {
      if (countsAsTest) testRemoved++;
      else prodRemoved++;
      if (isTestCaseLine(currentFile, body)) removedTests++;
    }
  }

  const prodTotal = prodAdded + prodRemoved;
  return {
    prodAdded,
    prodRemoved,
    prodTotal,
    testAdded,
    testRemoved,
    testTotal: testAdded + testRemoved,
    addedTests,
    removedTests,
    netTests: addedTests - removedTests,
    sizeLabel: sizeLabelFor(prodTotal),
  };
}

module.exports = {
  analyzeUnifiedDiff,
  isIgnoredLockfile,
  isTestCaseLine,
  isTestFilePath,
  sizeLabelFor,
};
