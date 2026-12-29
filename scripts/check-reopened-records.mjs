// Exercise the record builder and annotation hydration together, without a DOM.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const script = readFileSync(new URL("../assets/viewer/30-records.js", import.meta.url), "utf8");
const ctx = {
  viewerTrustFromBundle: () => false, anomaliesBySelector: new Map(),
  window: {}, opts: {}, storage: {}, t: x => x, tf: x => x,
  BS: "\\", EXT_PREFIX: "\\\\?\\", EXT_UNC: "\\\\?\\unc\\",
  CASE_KEY: "test", PROXIES_KEY: "", EXAMINER_KEY: "", TAG_PRESETS_KEY: "",
  ANNOTATIONS_KEY: "", RANGES_KEY: "", LOCALE_KEY: "", LAYOUT_KEY: "", DEFAULT_TAG_PRESETS: [],
  DATA: {
    annotations: { marks: [], tags: [] },
    flsEntries: [{ kind: "listing-origin", image_path: "image", partition_offset: 0 }]
  },
  scan: { videos: [] }, logChains: {}, filesystemLog: [], carveLog: [], validationLog: []
};
const seconds = i => String(i).padStart(2, "0");
for (let i = 0; i < 30; i++) {
  const path = "/card/video" + i + ".mp4", id = "old" + i;
  ctx.scan.videos.push({
    id: "live" + i, source_path: path, previous_versions: [{ id, source_path: path }]
  });
  ctx.DATA.annotations.marks.push({ record_id: id, status: "important", note: "first" + i });
  ctx.DATA.annotations.tags.push({ id: "missing" + i, tags: ["detached"] });
  ctx.DATA.flsEntries.push({
    inode: String(i), path: "20260701_1300" + seconds(i) + "/clip.mp4", kind: "file"
  });
  ctx.filesystemLog.push({
    event: "recover-inode", image_path: "image", partition_offset: 0,
    inode: String(i), output_path: "/case/recovered/" + i + ".mp4", trust: "sc"
  });
  ctx.validationLog.push({
    target_path: path, target_sha256: "a".repeat(64), trust: "sc", validation_status: "ffprobe-confirmed"
  });
}
vm.runInNewContext(script + "\nthis.result = {recordById, state, inspectionWarnings, originalPathFor, boundValidation};", ctx);
const { recordById, state, inspectionWarnings, originalPathFor, boundValidation } = ctx.result;
for (let i = 0; i < 30; i++) {
  const id = "old" + i;
  assert.equal(recordById.get(id).kind, "history");
  assert.equal(recordById.get(id).path, "");
  assert.equal(state.marks[id].status, "important");
  assert.equal(state.notes[id], "first" + i);
  assert.equal(recordById.get("missing" + i).kind, "history");
  assert.equal(state.tags["missing" + i][0], "detached");
  const active = recordById.get("live" + i);
  assert.equal(active.validation?.target_sha256, "a".repeat(64));
  assert.equal(boundValidation(active.path, "b".repeat(64), true), null);
  assert.equal(state.notes[active.id], undefined);
  const recovered = recordById.get("inode:0:" + i);
  assert.equal(recovered.recWall, "2026-07-01T13:00:" + seconds(i));
  assert.equal(originalPathFor({ ...recovered, originalPath: "", imagePath: "other" }), "");
  assert.equal(originalPathFor({ ...recovered, originalPath: "", offset: 2 }), "");
}
assert.equal(inspectionWarnings.length, 60);
console.log("30 reopened case record checks passed");

const sourceKey = "b".repeat(64);
const scopedId = "fls:" + sourceKey + ":4";
const origin = { image_path: "second.img", partition_offset: 2048 };
const listing = [
  { kind: "listing-origin", source_key: sourceKey, ...origin },
  { inode: "4", record_id: scopedId, path: "clip.mp4", deleted: true, video_candidate: true }
];
const candidate = {
  kind: "recovery-candidate", source: "deleted-entry", id: scopedId, inode: "4",
  ...origin, card_path: "clip.mp4", preview_path: "artifacts/Recovery/Filesystem/4_clip.mp4"
};
for (const flsEntries of [listing, [...listing, candidate]]) {
  const view = { ...ctx, scan: { videos: [] }, filesystemLog: [], validationLog: [],
    DATA: { flsEntries, annotations: { marks: [
      { record_id: "fls:4", status: "reviewed", note: "first" },
      { record_id: scopedId, status: "important", note: "second" }
    ] } }
  };
  vm.runInNewContext(script + "\nthis.result = {records, state};", view);
  const candidates = view.result.records.filter(r => r.kind === "candidate");
  assert.equal(candidates.length, 1);
  assert.equal(candidates[0].id, scopedId);
  assert.equal(view.result.state.notes[candidates[0].id], "second");
  assert.equal(view.result.state.notes["fls:4"], "first");
}

// The file at the path of an image's video states facts only when it is shown
// to be that video.
{
  const sha = "a".repeat(64), path = "/case/artifacts/extracted/clip.mp4";
  const listed = { image_path: "second.img", partition_offset: 2048, inode: "4", card_path: "clip.mp4" };
  const row = { id: "vid_1", source_path: path, hash_status: "skipped", size_bytes: 5, listed_source: listed };
  const show = (read_outs, video = row) => {
    const view = { ...ctx, scan: { videos: [video], read_outs },
      filesystemLog: [{ event: "extract-inode", output_path: path, sha256: sha, trust: "sc" }],
      validationLog: [{ target_path: path, target_sha256: sha, trust: "sc", validation_status: "ffprobe-confirmed", duration_seconds: 4 }],
      DATA: { flsEntries: [], annotations: {}, audioLevels: { vid_1: { r: "sound" } }, deepfake: { vid_1: { frametrace_target_path: path, frametrace_target_sha256: sha } } } };
    vm.runInNewContext(script + "\nthis.result = {recordById};", view);
    return view.result.recordById.get("vid_1");
  };
  const own = show({ vid_1: { sha256: sha } });
  assert.equal(own.sha256, sha);
  assert.equal(own.duration, 4);
  for (const video of [row, { ...row, sha256: sha, duration_seconds: 4, video_codec: "h264", ffprobe_ok: true }]) {
    const other = show({ vid_1: { unconfirmed: "another image", foreign: true } }, video);
    assert.equal(other.sha256, "-");
    assert.equal(other.hashStatus, "unconfirmed");
    assert.equal(other.duration, null);
    assert.equal(other.validation, null);
    assert.equal(other.dfl, null);
    assert.equal(other.status, "candidate-unvalidated");
    assert.match(other.note, /another image/);
  }
  // Read out by an older version: shown as before, without the hash.
  const older = show({ vid_1: { unconfirmed: "older" } });
  assert.equal(older.sha256, "-");
  assert.equal(older.hashStatus, "unconfirmed");
  assert.equal(older.duration, 4);
  assert.equal(older.status, "ffprobe-confirmed");
  assert.match(older.note, /older/);
  assert.equal(older.stale, false);
  assert.equal(show({ vid_1: { unconfirmed: "changed", stale: true } }).stale, true);
  // Deleted finds and recovered inodes follow the same rule.
  const find = { kind: "recovery-candidate", source: "deleted-entry", id: "fls:7", inode: "7", image_path: "second.img", partition_offset: 2048, card_path: "gone.mp4", name: "gone.mp4", preview_path: "artifacts/Recovery/Filesystem/7_gone.mp4" };
  const gone = "/case/artifacts/Recovery/Filesystem/7_gone.mp4", loose = "/case/artifacts/recovered/filesystem/inode_8.bin";
  const finds = read_outs => {
    const view = { ...ctx, scan: { videos: [], read_outs }, validationLog: [],
      filesystemLog: [[gone, "7", "fls:7"], [loose, "8", null]].map(([output_path, inode, candidate_id]) => ({ event: "recover-inode", output_path, inode, candidate_id, image_path: "second.img", partition_offset: 2048, sha256: sha, trust: "sc" })),
      DATA: { caseDir: "/case", flsEntries: [find], annotations: {} } };
    vm.runInNewContext(script + "\nthis.result = {recordById};", view);
    return ["fls:7", "inode:2048:8"].map(id => view.result.recordById.get(id));
  };
  const says = { unconfirmed: "no image" };
  for (const record of finds({ "fls:7": says, ["path:" + loose]: says })) {
    assert.equal(record.sha256, "-");
    assert.match(record.note, /no image/);
  }
  for (const record of finds({ "fls:7": { sha256: sha }, ["path:" + loose]: { sha256: sha } })) assert.equal(record.sha256, sha);
  console.log("image read-out checks passed");
}
