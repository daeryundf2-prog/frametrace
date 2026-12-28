// No browser. Exercise the viewer functions with synthetic frame reports.
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import vm from "node:vm";
const source = name => readFileSync(new URL("../assets/viewer/" + name + ".js", import.meta.url), "utf8");
const records = source("30-records"), player = source("70-player");
const part = (s, a, b) => s.slice(s.indexOf(a), s.indexOf(b, s.indexOf(a)));
const ctx = vm.createContext({ assert, clearTimeout, console });
await vm.runInContext(`
${part(records, "const TIME_PATTERNS", "// Footage found")}
${source("82-incident")}
${part(player,"function frameDuration","// Frame steps, IN")}
${part(player,"function finestFrame","// Null = moved")}
${part(player,"async function showNeighbour","// \`held\`")}
let events, cb, timer, current;
const setTimeout = f => {timer = f};
const selectedRecord = () => current, playsProxy = r => r.proxy;
const el = {}, document = {getElementById:()=>el}, tf = (_, o) => o.time;
let v;
const currentVideo = () => v;
(async () => {
for(let i=0;i<30;i++){
  current = {name:"20260201_120000.mp4",fps:30};
  events={};
  v={ownerDocument:{},paused:true,currentTime:i,duration:60,readyState:4,
    addEventListener:(k,f)=>events[k]=f,requestVideoFrameCallback:f=>cb=f};
  trackShownFrame(v); cb(0,{mediaTime:i});
  assert.equal(await pictureShown(v), i);
  events.seeking(); v.currentTime=i+1; cb(0,{mediaTime:i+1}); events.seeked();
  assert.equal(await pictureShown(v), i+1);
  seekWhenReady(v,i);
  assert.equal(v.currentTime,i);
  renderPlayheadClock();
  assert.equal(el.textContent,"12:00:"+String(i).padStart(2,"0"));
}
if (baseline) return;
current.sourceStart=5;
v.currentTime=5; renderPlayheadClock(); assert.equal(el.textContent,"12:00:00");
seekWhenReady(v,10); assert.equal(v.currentTime,15);
current.proxy=true; v.duration=10.04; seekWhenReady(v,10); assert.equal(v.currentTime,10);
assert.equal(parseIncidentInput("2026-02-29 10:00"),null);
assert.equal(wallStart({name:"20260229_100000.mp4"}),null);
assert.ok(parseIncidentInput("2024-02-29 10:00"));
if (clockOnly) return;
events.seeking(); events.seeked(); timer();
assert.equal(await pictureShown(v), null);
current.fps=1000;
let target;
function showAt(v,time){target=time;return time;}
cb(0,{mediaTime:0.010}); timer();
await showNeighbour(v,-1);
assert.equal(Math.floor(target*1000),9);
})()
`, Object.assign(ctx, {clockOnly:process.argv.includes("--clock"),baseline:process.argv.includes("--baseline")}));
console.log("30 frame and device clock controls passed");
