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
