/* Launcher activity-log line parser shared by the drawer and Node tests.
 *
 * Structured contract (client, server, backend):
 *   [HH:MM:SS.mmm] [LEVEL] [tag] body
 * Raw launcher / traceback lines are classified by keyword and may carry a
 * leading [backend] / [server] / [r1xo] tag. */
(function (root) {
  function classifyStatusLevel(text) {
    const lower = String(text || "").toLowerCase();
    if (/\b(failed|error|cannot|refusing|fatal|traceback|access is denied|mismatch|invalid)\b/.test(lower)) {
      return "error";
    }
    if (/\b(warn|warning|not found|timed out|skipped|unavailable|offline)\b/.test(lower) || /\bno\b.+\bavailable\b/.test(lower)) {
      return "warn";
    }
    if (/\b(verified|exported|started|switched|found|installed|ready|stopped)\b/.test(lower)) {
      return "ok";
    }
    return "info";
  }

  const STRUCTURED_RE = /^(\[\d{2}:\d{2}:\d{2}\.\d{3}\])\s+(\[[A-Z ]{5}\])(?:\s+(\[[^\]]{1,20}\]))?(.*)$/;
  const PREFIX_RE = /^(\[(?:backend|server|r1xo)\])\s*(.*)$/i;

  function parseLogLine(line) {
    const s = String(line ?? "");
    const m = STRUCTURED_RE.exec(s);
    if (m) {
      const levelName = m[2].slice(1, 6).trim().toLowerCase() || "raw";
      return {
        structured: true,
        ts: m[1],
        level: m[2],
        levelName,
        tag: m[3] || "",
        body: m[4] || "",
        prefix: "",
      };
    }
    const pm = PREFIX_RE.exec(s);
    const body = pm ? pm[2] : s;
    return {
      structured: false,
      ts: "",
      level: "",
      levelName: classifyStatusLevel(body),
      tag: "",
      body,
      prefix: pm ? pm[1] : "",
    };
  }

  const api = { classifyStatusLevel, parseLogLine };
  root.R1LogFormat = api;
  if (typeof module !== "undefined" && module.exports) {
    module.exports = api;
  }
})(typeof globalThis !== "undefined" ? globalThis : this);
