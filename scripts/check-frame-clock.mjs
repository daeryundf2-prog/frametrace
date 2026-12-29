// No browser. Exercise the viewer functions with synthetic frame reports.
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import vm from "node:vm";
const source = name => readFileSync(new URL("../assets/viewer/" + name + ".js", import.meta.url), "utf8");
const records = source("30-records"), player = source("70-player");
const part = (s, a, b) => s.slice(s.indexOf(a), s.indexOf(b, s.indexOf(a)));
const ctx = vm.createContext({ assert, clearTimeout, console });
await vm.runInContext(`
${part(records, "const TIME_PATTERNS", "function recordingTimeFor")}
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
function showAt(v,time){v.target=time;return time;}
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
v.readyState=1;
assert.equal(await pictureShown(v),null);
v.seeking=true;
const pending=pictureShown(v);
events.seeking(); v.currentTime=31.5;
v.readyState=4; v.seeking=false; events.seeked();
cb(0,{mediaTime:31});
assert.equal(await pending,31);
// Chromium may report the new picture before delivering either seek event.
v.seeking=true; v.readyState=1; v.currentTime=32.5;
const early=pictureShown(v);
cb(0,{mediaTime:32});
assert.equal(shownFrames.get(v).waiting.length,1);
events.seeking(); v.readyState=4; v.seeking=false; events.seeked();
assert.equal(await early,32);
current.sourceStart=5;
v.currentTime=5; renderPlayheadClock(); assert.equal(el.textContent,"12:00:00");
seekWhenReady(v,10); assert.equal(v.currentTime,15);
current.proxy=true; v.duration=10.04; seekWhenReady(v,10); assert.equal(v.currentTime,10);
assert.equal(parseIncidentInput("2026-02-29 10:00"),null);
assert.equal(wallStart({name:"20260229_100000.mp4"}),null);
assert.ok(parseIncidentInput("2024-02-29 10:00"));
if (clockOnly) return;
events.seeking(); events.seeked(); timer();
assert.equal(shownFrames.get(v).time, null);
current.fps=1000;
let target;

cb(0,{mediaTime:0.010}); timer();
await showNeighbour(v,-1);
assert.equal(Math.floor(v.target*1000),9);
})()
`, Object.assign(ctx, {clockOnly:process.argv.includes("--clock"),baseline:process.argv.includes("--baseline")}));
console.log("30 frame and device clock controls passed");

const range = source("80-review").match(/function setRangePoint\([^]*?\n}/)[0];
await vm.runInNewContext(`
${range}
const currentVideo=()=>panes[0], selectedRecord=()=>primary, matesOf=()=>[mate];
const primary={fps:30},mate={fps:60},shownFrames=new Map(),panes=[{},{}];
const els={mediaStage:{querySelectorAll:()=>panes}}, refuseLockedEdit=()=>false;
const inPlayerOrder=fn=>Promise.resolve().then(fn), pictureShown=async v=>v.picture, t=x=>x;
let result,warning;
function toast(w){warning=w;}
function storeRangePoints(which,values){result=values;}
(async()=>{
for(let i=0;i<30;i++){
 for(const v of panes) Object.assign(v,{currentTime:i,readyState:4,picture:i});
 // Press IN while an earlier step is still waiting for its frame.
 panes[0].readyState=1;
 const queued=setRangePoint("in");
 panes[0].readyState=4;
 await queued;
 assert.equal(result[0].now,i);
 result=null;
 const moved=setRangePoint("in");
 shownFrames.set(panes[0],{moves:i+1});
 await moved;
 assert.equal(result,null);
 await setRangePoint("out");
 assert.equal(result.length,2);
 assert.equal(result[0].now,result[1].now);
 assert.ok(result[1].now>i);
 panes[1].picture=null; result=null;
 await setRangePoint("in");assert.equal(result,null);assert.ok(warning);
}
})()
`,{assert});
console.log("30 dual-pane frame checks passed");
