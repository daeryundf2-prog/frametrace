import {readFileSync} from "node:fs";
import vm from "node:vm";
import assert from "node:assert/strict";
const read = name => readFileSync(new URL("../assets/viewer/"+name+".js",import.meta.url),"utf8");
const rows=read("30-records"),player=read("70-player");
const fn = (s,name) => s.match(new RegExp("function "+name+"\\([^]*?\\n}"))[0];
const bridge=player.slice(player.indexOf("const viewerBridge ="),player.indexOf("  // Ctrl+Z / Ctrl+Y"));
vm.runInNewContext(`
${["pairKeyOf","matesOf","normalizePath","originalNameFor","originalPathFor"].map(k=>fn(rows,k)).join("\n")}
const BS=String.fromCharCode(92),EXT_PREFIX=BS+BS+"?"+BS,mediaSrcFor=r=>r.path;
const state={activeId:"A"},marks=[],refuseLockedEdit=()=>false,markActive=s=>marks.push(s),
playerDescriptor=()=>({id:state.activeId}),bridgeRefused=()=>({refused:true});
${bridge}
};
let recordsByPairKey;
for(let i=0;i<30;i++){
 const make=(dir,code)=>({id:dir+code,name:i+"_"+code+".mp4",channelCode:code,path:dir+"/"+i+"_"+code+".mp4"});
 const a=make("A","F"), b=make("A","R"), c=make("B","R");
 a.pairKey=pairKeyOf(a);
 recordsByPairKey=new Map([[pairKeyOf(b),[b]]]);
 assert.equal(matesOf(a)[0].id,b.id);
 assert.equal(originalNameFor(a),a.name);
 viewerBridge.mark("important");
 assert.equal(marks.length,i+1);
 if(!baseline){
 recordsByPairKey=new Map([[pairKeyOf(c),[c]]]);
 assert.equal(matesOf(a).length,0);
 assert.notEqual(normalizePath("/A"),normalizePath("/a"));
 viewerBridge.mark({id:"B",value:"wrong"});
 assert.equal(marks.length,i+1);
 }
}
`,{assert,baseline:process.argv.includes("--baseline")});
console.log("30 viewer identity controls passed");

// Camera pairing uses the card name, including when two extractions have
// distinct collision suffixes or a previous index has only listing metadata.
const camera = rows.slice(rows.indexOf("const BLACKVUE_SUFFIX"), rows.indexOf("function channelLabel"));
const fields = rows.slice(rows.indexOf("      name: video.listed_source"), rows.indexOf("      path: rawName"));
vm.runInNewContext(`
${camera}
${fn(rows, "ofListedVolume")}
${fn(rows, "originalPathFor")}
${fn(rows, "pairKeyOf")}
const listingOrigin = { image_path: "B.img", image_paths: ["first/B.img", "B.img"], partition_offset: 0 };
const listedNames = new Map([["4", "20260131_235959_NF.MP4"]]);
const make = (image, partition, channel) => {
  const name = "20260131_235959_N" + channel;
  const video = { relative_path: name + "~__src" + channel.repeat(16) + ".MP4",
    listed_source: { card_path: name + ".MP4", image_path: image, partition_offset: partition } };
  return {kind: "video", ${fields} };
};
const front = make("B.img", 0, "F"), rear = make("B.img", 0, "R");
assert.equal(channelCodeOf(front), "F");
assert.equal(channelCodeOf(rear), "R");
assert.equal(pairKeyOf(front), pairKeyOf(rear));
assert.notEqual(pairKeyOf(front), pairKeyOf(make("A.img", 0, "R")));
assert.notEqual(pairKeyOf(front), pairKeyOf(make("B.img", 1, "R")));
const legacy = {...front, originalPath:"", inode:4};
assert.equal(originalPathFor(legacy), front.originalPath);
assert.equal(originalPathFor({...legacy, imagePath:"first/B.img"}), front.originalPath); // before a move
assert.equal(originalPathFor({...legacy, imagePath:"A.img"}), "");
// Two cards saved at one path in turn.
listingOrigin.volume_keys = ["v2:b"];
assert.equal(originalPathFor({...legacy, volumeKey:"v2:b", imagePath:"moved.img"}), front.originalPath);
assert.equal(originalPathFor({...legacy, volumeKey:"v2:a"}), "");
assert.notEqual(pairKeyOf({...front, volumeKey:"v2:a"}), pairKeyOf({...rear, volumeKey:"v2:b"}));
`, {assert});

// A recovered file is played by its path: the separator is the system's.
const absolute = (caseDir, path) => vm.runInNewContext(`
const BS = String.fromCharCode(92), DATA = { caseDir: ${JSON.stringify(caseDir)} };
${rows.slice(rows.indexOf("const caseDirPath ="), rows.indexOf("function fileUrl("))}
absolutizeArtifactPath(${JSON.stringify(path)})`);
assert.equal(absolute("/사건/a", "artifacts/Recovery/x y.mp4"), "/사건/a/artifacts/Recovery/x y.mp4");
assert.equal(absolute("/사건/a", "a/artifacts/x.mp4"), "/사건/a/artifacts/x.mp4");
assert.equal(absolute("/사건/a", "/사건/a/artifacts/x.mp4"), "/사건/a/artifacts/x.mp4");
assert.equal(absolute("C:\\c\\a", "artifacts/Recovery/x.mp4"), "C:\\c\\a\\artifacts\\Recovery\\x.mp4");
assert.equal(absolute("//host/share/a", "artifacts/x.mp4"), "//host/share/a\\artifacts\\x.mp4");
assert.equal(absolute("C:\\c\\a", "/media/x.mp4"), "C:\\c\\a\\\\media\\x.mp4");
