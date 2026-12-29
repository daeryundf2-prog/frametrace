// Exercise the two handoff downloads without opening a viewer window.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const asset = name => readFileSync(new URL("../assets/viewer/" + name + ".js", import.meta.url), "utf8");
const sync = asset("90-sync");
const actions = asset("65-actions");
const handlers = {}, files = {};
const digest = "ab".repeat(32);
const records = ["error", "skipped", "changed-during-hash", "complete"].map((hashStatus, i) => ({
  id: "v" + i, name: "clip" + i, kind: "video", hashStatus,
  sha256: hashStatus === "complete" ? digest : "-", warnings: ["prior warning"]
}));
const begin = sync.indexOf('document.getElementById("btnDownloadCsv")');
const end = sync.indexOf('document.getElementById("btnExportSelected")', begin);
const csv = actions.slice(actions.indexOf("function csvCell"), actions.indexOf("function isoTime"));
vm.runInNewContext(csv + sync.slice(begin, end), {
  document: { getElementById: id => ({ addEventListener: (_, fn) => { handlers[id] = fn; } }) },
  manifest: {}, state: { marks: {}, notes: {}, tags: {} }, KIND_LABELS: {},
  selectedRecords: () => records, downloadText: (name, text) => { files[name.split(".").pop()] = text; },
  recTimeText: () => "", recTimeParts: () => ({}), t: String, tf: String, escapeHtml: String,
  audioExportFields: () => ["", "", "", ""], safeFileName: String
});
handlers.btnDownloadCsv();
handlers.btnSummary();
const [header, ...lines] = files.csv.trim().split("\n").map(line => line.split(","));
const rows = files.html.split("<tbody>")[1].split("</tbody>")[0].trim().split("\n");
for (const [i, record] of records.entries()) {
  assert.equal(lines[i][header.indexOf("hash_status")], record.hashStatus);
  assert.equal(lines[i][header.indexOf("sha256")], record.sha256);
  assert.ok(rows[i].includes("prior warning"));
  if (record.hashStatus !== "complete") {
    assert.ok(rows[i].includes("(" + record.hashStatus + ")"));
    assert.ok(rows[i].includes('<td class="mono"></td>'));
  } else {
    assert.ok(rows[i].includes(digest));
    assert.ok(!rows[i].includes("(complete)"));
  }
}
console.log("Selection CSV and print hash checks passed");
