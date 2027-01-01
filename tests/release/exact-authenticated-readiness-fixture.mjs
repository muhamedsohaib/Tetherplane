import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import {spawn} from "node:child_process";
import {createRequire} from "node:module";
import {fileURLToPath} from "node:url";
import assert from "node:assert/strict";

const [outArg,exeArg,expectedArg]=process.argv.slice(2);
assert(outArg&&exeArg&&/^[A-Fa-f0-9]{64}$/.test(expectedArg??""));
const root=path.resolve(outArg),exe=path.resolve(exeArg),expected=expectedArg.toUpperCase();
assert(!fs.existsSync(root),"test output must be new");
fs.mkdirSync(root);
const repo=path.resolve(path.dirname(fileURLToPath(import.meta.url)),"../..");
const req=createRequire(path.join(repo,"browser/bridge/package.json"));
const {WebSocketServer}=req("ws");
const sha=f=>crypto.createHash("sha256").update(fs.readFileSync(f)).digest("hex").toUpperCase();
assert.equal(sha(exe),expected);
const state=path.join(root,"state"),allowed=path.join(root,"allowed");
for(const d of [state,allowed,path.join(root,"appdata"),path.join(root,"roaming")])fs.mkdirSync(d);
const ready=path.join(state,"relay-readiness.json"),policyPath=path.join(state,"policy","synchronized-policy.json");
const device="LAB-READINESS-"+crypto.randomBytes(8).toString("hex"),owner="human:fixture-readiness";
const cred=crypto.randomBytes(32).toString("hex"),credFile=path.join(root,"device.cred"),profile=path.join(root,"principal.json");
fs.writeFileSync(credFile,cred,{flag:"wx"});
fs.writeFileSync(profile,JSON.stringify({principal_id:owner,authentication:"local_process_binding",allowed_devices:[device],allowed_capabilities:["device.status","device.capabilities","process.run"],allowed_directories:[allowed]}),{flag:"wx"});
const policy=(revision,denied=[])=>({device_id:device,owner_account_id:"fixture-readiness",owner_principal_id:owner,revision,updated_at_ms:Date.now(),updated_by:owner,reason:"isolated readiness fixture",emergency_lockdown:false,owner_policy:{principal_id:owner,role:"owner",profile_id:"universal",universal_permissions:true,allowed_families:["device","files","process","browser","desktop","batch"],denied_families:[],allowed_capabilities:[],denied_capabilities:denied,allowed_roots:[],allow_destructive:true},operator_policies:{}});
const results=[];let failure=null,server,child,active,childExit=null,autoPong=false,stderr="";
let connections=0;
const pings=[],messages=[];
const report=()=>fs.writeFileSync(path.join(root,"acceptance.json"),JSON.stringify({classification:"EXACT_BINARY_AUTHENTICATED_READINESS_CONTRACT",binarySha256:expected,productionChanged:false,tests:results,failure},null,2));
const pass=(name,detail={})=>{results.push({name,status:"PASS",...detail});report();console.log(JSON.stringify(results.at(-1)))};
const delay=ms=>new Promise(r=>setTimeout(r,ms));
async function until(fn,label,timeout=18000){const end=Date.now()+timeout;while(Date.now()<end){if(childExit!==null)throw Error("fixture exited "+childExit);try{const r=fn();if(r)return r}catch{}await delay(50)}throw Error("timeout: "+label)}
const read=()=>JSON.parse(fs.readFileSync(ready,"utf8"));
async function sync(revision,denied=[]){const n=messages.length;active.send(JSON.stringify({type:"policy_sync",policy:policy(revision,denied)}));const a=await until(()=>messages.slice(n).find(m=>m.type==="policy_ack"&&m.revision===revision),"policy ack");assert.equal(a.applied,true)}
async function nextPing(after){return until(()=>pings[after],"heartbeat challenge",12000)}
function assertBound(r,revision){const m=JSON.parse(fs.readFileSync(path.join(state,"tetherd.instance.json"),"utf8"));assert.equal(r.schema_version,1);assert.equal(r.observation,"authenticated_policy_ack_and_matched_pong");assert.equal(r.pid,child.pid);assert.equal(r.instance_id,m.instance_id);assert.equal(r.instance_started_at_ms,m.started_at_unix_ms);assert.equal(r.device_id,device);assert.equal(r.policy_revision,revision);assert.equal(r.policy_sha256.toUpperCase(),sha(policyPath));assert(r.generation.startsWith("gen-"+device+"-"));assert(r.observed_at_ms>=m.started_at_unix_ms)}
const gateScript=path.join(root,"gate.ps1");
fs.writeFileSync(gateScript,[
"param([string]$Module,[string]$State,[string]$Device,[int]$CandidatePid)",
"$ErrorActionPreference='Stop';Set-StrictMode -Version Latest",
"Import-Module $Module -Force",
"$path=Join-Path $State 'relay-readiness.json'",
"$saved=[IO.File]::ReadAllText($path)",
"$utf8=New-Object Text.UTF8Encoding($false)",
"$results=@()",
"function Check-Negative([string]$Name,[scriptblock]$Change,[string]$Pattern){",
"  $r=$saved|ConvertFrom-Json; & $Change $r",
"  [IO.File]::WriteAllText($path,($r|ConvertTo-Json -Depth 6 -Compress),$utf8)",
"  $reason=$null;try{$null=Test-TetherplanePostUpdateFreshEvidence -StateDir $State -DeviceId $Device -CandidatePid $CandidatePid -FreshWindowSeconds 15}catch{$reason=$_.Exception.Message}",
"  if(-not $reason -or $reason -notmatch $Pattern){throw \"negative $Name not rejected as expected: $reason\"}",
"  $script:results+=@($Name)",
"}",
"try{",
"  $p=Test-TetherplanePostUpdateFreshEvidence -StateDir $State -DeviceId $Device -CandidatePid $CandidatePid -FreshWindowSeconds 15",
"  if($p.policy_revision -ne 1){throw 'wrong revision'}",
"  Check-Negative 'wrong_pid' {param($x) $x.pid=1} 'PID mismatch'",
"  Check-Negative 'wrong_instance' {param($x) $x.instance_id='inst-invalid'} 'instance generation'",
"  Check-Negative 'wrong_device' {param($x) $x.device_id='LAB-WRONG'} 'device_id mismatch'",
"  Check-Negative 'wrong_policy_revision' {param($x) $x.policy_revision=999} 'policy/connection'",
"  Check-Negative 'wrong_policy_hash' {param($x) $x.policy_sha256=('0'*64)} 'policy content mismatch'",
"  Check-Negative 'future_timestamp' {param($x) $x.observed_at_ms=[DateTimeOffset]::UtcNow.AddHours(1).ToUnixTimeMilliseconds()} 'stale or future'",
"  Check-Negative 'stale_timestamp' {param($x) $x.observed_at_ms=[DateTimeOffset]::UtcNow.AddHours(-1).ToUnixTimeMilliseconds()} 'stale or future'",
"  [IO.File]::WriteAllText($path,$saved,$utf8)",
"  $null=Test-TetherplanePostUpdateFreshEvidence -StateDir $State -DeviceId $Device -CandidatePid $CandidatePid -FreshWindowSeconds 15",
"  [pscustomobject]@{positive=$true;negative=$results}|ConvertTo-Json -Compress",
"}finally{[IO.File]::WriteAllText($path,$saved,$utf8)}"
].join("\r\n"));
async function gate(){
 const args=["-NoProfile","-NonInteractive","-File",gateScript,"-Module",path.join(repo,"packaging/windows/Tetherplane.Lifecycle.psm1"),"-State",state,"-Device",device,"-CandidatePid",String(child.pid)];
 return new Promise((resolve,reject)=>{const p=spawn("powershell.exe",args,{windowsHide:true,stdio:["ignore","pipe","pipe"]});let out="",err="";const timer=setTimeout(()=>{p.kill();reject(Error("PowerShell evidence gate timed out"))},18000);p.stdout.on("data",d=>out+=d);p.stderr.on("data",d=>err+=d);p.on("error",e=>{clearTimeout(timer);reject(e)});p.on("close",code=>{clearTimeout(timer);if(code!==0)reject(Error("PowerShell gate failed: "+err.slice(-1000)));else{try{resolve(JSON.parse(out.trim()))}catch(e){reject(e)}}})});
}
try{
 server=new WebSocketServer({host:"127.0.0.1",port:0,autoPong:false,verifyClient:({req})=>req.url==="/device"&&req.headers.authorization==="Device "+cred&&req.headers["x-tetherplane-device-id"]===device});
 server.on("connection",ws=>{active=ws;connections++;ws.on("message",raw=>{try{messages.push(JSON.parse(raw.toString()))}catch{}});ws.on("ping",raw=>{const b=Buffer.from(raw);pings.push(b);if(autoPong)ws.pong(b)});ws.on("error",()=>{});});
 await new Promise((r,j)=>{server.once("listening",r);server.once("error",j)});
 const args=["--relay-url","ws://127.0.0.1:"+server.address().port+"/device","--relay-allow-insecure-localhost","--device-id",device,"--device-credential-file",credFile,"--principal-profile",profile,"--state-dir",state,"--allow",allowed];
 const argsFile=path.join(root,"args.json");fs.writeFileSync(argsFile,JSON.stringify(args),{flag:"wx"});
 child=spawn(exe,["--arguments-file",argsFile],{cwd:root,windowsHide:true,env:{...process.env,LOCALAPPDATA:path.join(root,"appdata"),APPDATA:path.join(root,"roaming")},stdio:["ignore","pipe","pipe"]});
 child.on("exit",code=>childExit=code??-1);child.on("error",()=>childExit=-1);
 child.stdout.resume();child.stderr.on("data",x=>stderr=(stderr+x.toString().replaceAll(cred,"[REDACTED]")).slice(-1200));
 await until(()=>messages.find(m=>m.type==="device_hello"&&m.deviceId===device),"hello");
 assert(!fs.existsSync(ready));pass("handshake_alone_not_ready");
 const first=await nextPing(0);assert.equal(first.length,16);active.pong(first);await delay(250);assert(!fs.existsSync(ready));pass("matched_pong_without_current_policy_ack_not_ready");
 await sync(1);assert(!fs.existsSync(ready));pass("policy_ack_alone_not_ready");
 const second=await nextPing(1);assert(!first.equals(second));
 active.pong(first);await delay(250);assert(!fs.existsSync(ready));pass("stale_pong_not_ready");
 const wrong=Buffer.from(second);wrong[0]^=1;active.pong(wrong);await delay(250);assert(!fs.existsSync(ready));pass("incorrect_pong_not_ready");
 active.pong(second);
 const r=await until(()=>fs.existsSync(ready)&&read(),"bound readiness record",3000);
 assertBound(r,1);pass("actual_matched_pong_emits_bound_observation",{generation:r.generation,policyRevision:r.policy_revision});
 const g=await gate();assert.equal(g.positive,true);assert.equal(g.negative.length,7);pass("powershell_accepts_real_observation_and_rejects_mutated_records",{negative:g.negative});
 autoPong=true;await until(()=>read().observed_at_ms>r.observed_at_ms,"refreshed observation");
 autoPong=false;await sync(2,["process.run"]);assert(!fs.existsSync(ready));pass("new_policy_invalidates_prior_readiness");
 const afterCount=pings.length;const next=await nextPing(afterCount);active.pong(next);
 const updated=await until(()=>fs.existsSync(ready)&&read(),"new policy observation",3000);assertBound(updated,2);assert.notEqual(updated.policy_sha256,r.policy_sha256);pass("new_policy_revision_requires_new_matching_pong");
 active.close(1000,"fixture disconnect");
 await until(()=>!fs.existsSync(ready),"readiness invalidated on disconnect",3000);pass("closed_connection_invalidates_readiness");
 autoPong=true;
 await until(()=>connections>=2&&messages.filter(m=>m.type==="device_hello").length>=2,"reconnected fixture",30000);
 assert(!fs.existsSync(ready));pass("reconnect_does_not_reuse_old_generation");
 await sync(2,["process.run"]);
 const renewed=await until(()=>fs.existsSync(ready)&&read(),"new-generation authenticated proof",12000);
 assertBound(renewed,2);assert.notEqual(renewed.generation,updated.generation);pass("reconnected_generation_qualified");
 assert.equal(sha(exe),expected);pass("exact_input_binary_unchanged");
}catch(e){failure={message:String(e.message).slice(-1600),stderr};console.log(JSON.stringify({failure}));process.exitCode=1}
finally{
 if(child&&childExit===null){child.kill();await Promise.race([new Promise(r=>child.once("exit",r)),delay(1500)])}
 if(server){for(const ws of server.clients)ws.terminate();await new Promise(r=>server.close(r))}
 for(const f of [credFile,profile]){try{fs.unlinkSync(f)}catch{}}
 report();console.log(JSON.stringify({passed:results.length,failure,syntheticCredentialsRemoved:!fs.existsSync(credFile),fixturePid:child?.pid??null}));
}
