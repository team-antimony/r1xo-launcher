const assert = require("node:assert/strict");
const fs = require("node:fs");
const { classifyStatusLevel, parseLogLine } = require("../assets/ui/log_format.js");

function checkInternal() {
  assert.equal(classifyStatusLevel("failed to install"), "error");
  assert.equal(classifyStatusLevel("warning: backend offline"), "warn");
  assert.equal(classifyStatusLevel("started dedicated server"), "ok");
  assert.equal(classifyStatusLevel("local backend ready on TCP 8443"), "ok");
  assert.equal(classifyStatusLevel("plain message"), "info");

  const structured = parseLogLine("[12:34:56.789] [WARN ] [backend] auth_rejected reason=\"bad request\"");
  assert.equal(structured.structured, true);
  assert.equal(structured.ts, "[12:34:56.789]");
  assert.equal(structured.level, "[WARN ]");
  assert.equal(structured.levelName, "warn");
  assert.equal(structured.tag, "[backend]");
  assert.equal(structured.body, " auth_rejected reason=\"bad request\"");

  const raw = parseLogLine("[backend] Traceback (most recent call last):");
  assert.equal(raw.structured, false);
  assert.equal(raw.prefix, "[backend]");
  assert.equal(raw.levelName, "error");
  assert.equal(raw.body, "Traceback (most recent call last):");

  const plain = parseLogLine("server exited with Some(1)");
  assert.equal(plain.structured, false);
  assert.equal(plain.prefix, "");
  assert.equal(plain.levelName, "info");

  const rawLevel = parseLogLine("[09:08:07.006] [     ]   indented detail");
  assert.equal(rawLevel.structured, true);
  assert.equal(rawLevel.levelName, "raw");
  assert.equal(rawLevel.tag, "");
}

function checkLinesFromStdin() {
  const lines = fs.readFileSync(0, "utf8").split(/\r?\n/).filter(Boolean);
  assert.ok(lines.length > 0, "no sample lines on stdin");
  const allowed = new Set(["debug", "info", "ok", "warn", "error", "cmd", "raw"]);
  const seen = new Set();
  for (const line of lines) {
    const p = parseLogLine(line);
    assert.equal(p.structured, true, `not structured: ${line}`);
    assert.ok(p.ts.match(/^\[\d{2}:\d{2}:\d{2}\.\d{3}\]$/), `bad timestamp: ${line}`);
    assert.ok(allowed.has(p.levelName), `bad level ${p.levelName}: ${line}`);
    assert.ok(p.body.length > 0, `empty body: ${line}`);
    seen.add(p.levelName);
  }
  for (const need of ["error", "warn", "ok", "info", "cmd", "raw"]) {
    assert.ok(seen.has(need), `rig did not produce a ${need} line`);
  }
  console.log(`js log format: ${lines.length} structured lines parsed across ${seen.size} levels`);
}

if (process.argv.includes("--lines")) {
  checkLinesFromStdin();
} else {
  checkInternal();
  console.log("js log format: internal parser checks passed");
}
