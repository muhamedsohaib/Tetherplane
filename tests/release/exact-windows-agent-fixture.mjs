import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import {spawn} from "node:child_process";
import {createRequire} from "node:module";
import {fileURLToPath} from "node:url";
import assert from "node:assert/strict";

const [stageArg,originalArg,expectedArg]=process.argv.slice(2);
assert(stageArg&&originalArg&&/^[A-Fa-f0-9]{64}$/.test(expectedArg??""),"usage: node exact-windows-agent-fixture.mjs NEW_OUTPUT_DIR EXE SHA256");
const stage=path.resolve(stageArg),original=path.resolve(originalArg),expected=expectedArg.toUpperCase();
assert(!fs.existsSync(stage),"fixture directory must be new");
fs.mkdirSync(stage);
const require=createRequire(new URL("../../browser/bridge/package.json",import.meta.url));
const {WebSocketServer}=require("ws");
const hash=p=>crypto.createHash("sha256").update(fs.readFileSync(p)).digest("hex").toUpperCase();
const exe=path.join(stage,"tetherd-fixture.exe");
const state=path.join(stage,"state"),allowed=path.join(stage,"allowed"),outside=path.join(stage,"outside");
for(const d of [state,allowed,outside,path.join(stage,"appdata"),path.join(stage,"roaming")])fs.mkdirSync(d);
assert.equal(hash(original),expected);
fs.copyFileSync(original,exe,fs.constants.COPYFILE_EXCL);assert.equal(hash(exe),expected);
const device="TP-QA-"+crypto.randomBytes(5).toString("hex");
const owner="human:fixture-owner",op="operator:fixture-limited",credential=crypto.randomBytes(32).toString("hex");
const credFile=path.join(stage,"synthetic-device.credential"),profileFile=path.join(stage,"principal.json");
fs.writeFileSync(credFile,credential,{flag:"wx"});
fs.writeFileSync(profileFile,JSON.stringify({principal_id:owner,authentication:"local_process_binding",allowed_devices:[device],allowed_capabilities:["device.status","device.capabilities","filesystem.write","filesystem.read","process.run"],allowed_directories:[allowed]}),{flag:"wx"});
const families=["device","files","process","browser","desktop","batch"];
const policy=(revision,denied=[],lockdown=false)=>({
 device_id:device,owner_account_id:"fixture-owner",owner_principal_id:owner,revision,updated_at_ms:Date.now(),updated_by:owner,reason:"isolated qualification",emergency_lockdown:lockdown,
 owner_policy:{principal_id:owner,role:"owner",profile_id:"universal",universal_permissions:true,allowed_families:families,denied_families:[],allowed_capabilities:[],denied_capabilities:denied,allowed_roots:[],allow_destructive:true},
 operator_policies:{[op]:{principal_id:op,role:"operator",profile_id:"fixture-limited",universal_permissions:false,allowed_families:["device"],denied_families:[],allowed_capabilities:[],denied_capabilities:[],allowed_roots:[],allow_destructive:false}}
});
const results=[],connections=[],messages=[];
let server,child,childExit=null,active,port,seq=0,errSummary="",failure=null;
let faultMode=null, faultConnection=null, faultStart=0;const lastGood=new Map(),faultEvents=[];
const start=Date.now();
const reportFile=path.join(stage,"acceptance.json");
const writeReport=()=>fs.writeFileSync(reportFile,JSON.stringify({classification:"SOURCE_BUILT_EXACT_BINARY_SYNTHETIC_RELAY",binarySha256:expected,device,productionChanged:false,tests:results,failure,elapsedMs:Date.now()-start},null,2));
function pass(name,detail={}){results.push({name,status:"PASS",...detail});writeReport();console.log(JSON.stringify({name,status:"PASS",...detail}));}
const delay=ms=>new Promise(r=>setTimeout(r,ms));
async function until(fn,label,timeout=8000){const deadline=Date.now()+timeout;for(;;){const v=fn();if(v)return v;if(childExit!==null)throw Error("fixture agent exited: "+childExit);if(Date.now()>deadline)throw Error("timeout: "+label);await delay(25)}}
async function openServer(requestPort=0){
 const s=new WebSocketServer({host:"127.0.0.1",port:requestPort,autoPong:false,verifyClient:({req})=>req.url==="/device"&&req.headers.authorization==="Device "+credential&&req.headers["x-tetherplane-device-id"]===device});
 s.on("connection",ws=>{
   const index=connections.length+1;connections.push({ws,index,connectedAt:Date.now()});active=connections.at(-1);
   ws.on("message",data=>{try{messages.push({index,time:Date.now(),message:JSON.parse(data.toString())})}catch{}});
   ws.on("ping",payload=>{const input=Buffer.from(payload);if(index===faultConnection&&faultMode){if(faultMode==="missing"){faultEvents.push({elapsedMs:Date.now()-faultStart,expected:input.toString("hex"),sent:null,equal:false});return}let bad;if(faultMode==="stale"){bad=Buffer.from(lastGood.get(index));if(bad.equals(input)){bad[0]^=1}}else{bad=Buffer.from(input);if(!bad.length)bad=Buffer.from([1]);else bad[0]^=1}faultEvents.push({elapsedMs:Date.now()-faultStart,expected:input.toString("hex"),sent:bad.toString("hex"),equal:bad.equals(input)});ws.pong(bad);return}lastGood.set(index,input);ws.pong(input)});
   ws.on("error",()=>{});ws.on("close",()=>{if(active?.ws===ws)active=null});
 });
 await new Promise((r,j)=>{s.once("listening",r);s.once("error",j)});
 return s;
}
async function hello(minIndex=1,timeout=30000){
 return until(()=>messages.find(m=>m.index>=minIndex&&m.message.type==="device_hello"&&m.message.deviceId===device),"device hello",timeout);
}
function transmit(obj){assert(active?.ws.readyState===1,"fixture relay disconnected");active.ws.send(JSON.stringify(obj))}
async function synchronize(p,expect=true){const begin=messages.length;transmit({type:"policy_sync",policy:p});const a=await until(()=>messages.slice(begin).find(m=>m.message.type==="policy_ack"&&m.message.revision===p.revision),"policy ack");assert.equal(a.message.applied,expect,"unexpected policy ACK");return a.message}
async function invoke(cap,args={},principal=owner,options={}){
 const routeId="fixture-"+(++seq),invocation={protocol_version:"1.0",request_id:crypto.randomUUID(),device_id:options.device??device,principal_id:principal,job_id:null,capability:cap,arguments:args,actor:{id:"fixture-test",kind:"ai_client"},session_id:null,response_mode:"compact",idempotency_key:null,preconditions:[],expectations:[]};
 if(options.omitPrincipal)delete invocation.principal_id;
 transmit({type:"invoke",routeId,invocation});
 return (await until(()=>messages.find(m=>m.message.type==="result"&&m.message.routeId===routeId),"result "+routeId,8000)).message.result;
}
async function permitted(name,cap,args={},check){const r=await invoke(cap,args);assert.equal(r.status,"success",JSON.stringify(r.error??{}));if(check)check(r);pass(name,{capability:cap});return r}
async function denied(name,principal,options={},expectedKind){
 const target=path.join(allowed,"must-not-exist-"+(++seq)+".txt");
 const r=await invoke("filesystem.write",{path:target,content:"forbidden fixture marker"},principal,options);
 assert.equal(r.status,"error",name+" unexpectedly succeeded");assert.equal(r.error?.code,"permission_denied",JSON.stringify(r.error??{}));assert.equal(fs.existsSync(target),false,name+" provider side effect");
 const kind=r.error?.details?.denial_kind??null;
 if(expectedKind)assert.equal(kind,expectedKind);
 pass(name,{denialKind:kind,sideEffectAbsent:true});
}
async function recovery(name,minIndex,restoreAt){
 const h=await hello(minIndex);
 const r=await invoke("process.run",{program:"cmd.exe",args:["/d","/c","echo TP_FIXTURE_RECOVERED"],wait_ms:2000,pty:false});
 assert.equal(r.status,"success",JSON.stringify(r.error??{}));assert.equal(r.data?.exit_code,0);assert.match(r.data?.stdout??"",/TP_FIXTURE_RECOVERED/);
 const elapsed=Date.now()-restoreAt;assert(elapsed<=30000,"functional recovery exceeded 30s");
 pass(name,{recoveryMs:elapsed,newConnection:h.index,policyRevision:h.message.appliedPolicyRevision});
}
try{
 server=await openServer();port=server.address().port;
 const argsFile=path.join(stage,"agent-args.json");
 fs.writeFileSync(argsFile,JSON.stringify(["--relay-url","ws://127.0.0.1:"+port+"/device","--relay-allow-insecure-localhost","--device-id",device,"--device-credential-file",credFile,"--principal-profile",profileFile,"--state-dir",state,"--allow",allowed]),{flag:"wx"});
 child=spawn(exe,["--arguments-file",argsFile],{cwd:stage,windowsHide:true,env:{...process.env,LOCALAPPDATA:path.join(stage,"appdata"),APPDATA:path.join(stage,"roaming")},stdio:["ignore","pipe","pipe"]});
 child.on("exit",code=>{childExit=code??-1});child.on("error",()=>{childExit=-1});
 child.stdout.on("data",()=>{});child.stderr.on("data",b=>{const s=b.toString().replaceAll(credential,"[REDACTED]");errSummary=(errSummary+s).slice(-600)});

 await hello();pass("authenticated_fixture_start");
 await synchronize(policy(1));pass("policy_sync");
 await permitted("owner_process_execution","process.run",{program:"cmd.exe",args:["/d","/c","echo TP_FIXTURE_OWNER"],wait_ms:2000,pty:false},r=>{assert.equal(r.data?.exit_code,0);assert.match(r.data?.stdout??"",/TP_FIXTURE_OWNER/)});
 await denied("mismatched_human","human:other",{},"principal_mismatch");
 await denied("missing_remote_principal",null,{},"missing_principal");
 await denied("omitted_remote_principal",null,{omitPrincipal:true},"missing_principal");
 await denied("operator_on_owner_bound_runtime",op,{},"operator_on_legacy_runtime");
 await denied("wrong_target_device",owner,{device:"NOT-FIXTURE"});
 const outsideFile=path.join(outside,"must-not-exist.txt");const escaped=await invoke("filesystem.write",{path:outsideFile,content:"fixture forbidden"});assert.equal(escaped.status,"error");assert.equal(escaped.error?.code,"permission_denied");assert(!fs.existsSync(outsideFile));pass("local_filesystem_boundary",{sideEffectAbsent:true});
 let hbFailures=0;
 function failCase(name,details){results.push({name,status:"FAIL",...details});writeReport();console.log(JSON.stringify(results.at(-1)));hbFailures++}
 for(const mode of ["missing","wrong","stale"]){
   const current=active.index;
   await until(()=>lastGood.has(current),"valid control Pong before fault",16000);
   const good=lastGood.get(current);assert.equal(good.length,16,"agent must issue nonempty 16-byte challenges");
   faultConnection=current;faultMode=mode;faultStart=Date.now();
   const initialEvents=faultEvents.length;
   try{
     const h=await hello(current+1,33000);
     const r=await invoke("process.run",{program:"cmd.exe",args:["/d","/c","echo TP_HEARTBEAT_RECOVERED"],wait_ms:2000,pty:false});
     assert.equal(r.status,"success");assert.equal(r.data?.exit_code,0);assert.match(r.data?.stdout??"",/TP_HEARTBEAT_RECOVERED/);
     const elapsedMs=Date.now()-faultStart,events=faultEvents.slice(initialEvents);
     assert(events.length>0);assert(events.every(x=>x.equal===false&&x.expected.length===32));assert.equal(new Set(events.map(x=>x.expected)).size,events.length,"heartbeat challenges repeated");
     if(elapsedMs>30000)failCase("heartbeat_"+mode+"_pong_recovery",{elapsedMs,injected:events.length,reason:"exceeds 30-second target",payloadsVerified:true});
     else pass("heartbeat_"+mode+"_pong_recovery",{elapsedMs,injected:events.length,newConnection:h.index,payloadsVerified:true});
   }catch(e){
     const events=faultEvents.slice(initialEvents);
     failCase("heartbeat_"+mode+"_pong_recovery",{elapsedMs:Date.now()-faultStart,injected:events.length,payloadsVerified:events.length>0&&events.every(x=>x.equal===false),reason:String(e.message).slice(0,150),events:events.map(x=>({elapsedMs:x.elapsedMs,expected:x.expected,sent:x.sent,equal:x.equal}))});
   }finally{
     faultMode=null;faultConnection=null;
   }
   if(active?.index===current){const restoreAt=Date.now();active.ws.terminate();await recovery("explicit_fixture_transport_restore_after_"+mode,current+1,restoreAt);}
 }
 await synchronize(policy(2,["filesystem.write"]));
 const next=active.index+1,restoreAt=Date.now();active.ws.terminate();
 await recovery("reconnect_preserves_restricted_policy",next,restoreAt);
 await denied("deny_survives_reconnect",owner,{},"explicit_deny");
 await synchronize(policy(3));await permitted("restoration_after_faults","filesystem.write",{path:path.join(allowed,"restoration.txt"),content:"restoration-proof"},()=>assert.equal(fs.readFileSync(path.join(allowed,"restoration.txt"),"utf8"),"restoration-proof"));
 const idem="fixture-idem-"+crypto.randomUUID(),marker=path.join(allowed,"idempotency.txt");
 const makeInvoke=(content)=>({protocol_version:"1.0",request_id:crypto.randomUUID(),device_id:device,principal_id:owner,job_id:null,capability:"filesystem.write",arguments:{path:marker,content},actor:{id:"fixture-test",kind:"ai_client"},session_id:null,response_mode:"compact",idempotency_key:idem,preconditions:[],expectations:[]});
 async function sendInvocation(inv){const routeId="idem-"+(++seq);transmit({type:"invoke",routeId,invocation:inv});return (await until(()=>messages.find(m=>m.message.type==="result"&&m.message.routeId===routeId),"idempotency result")).message.result}
 const first=await sendInvocation(makeInvoke("first"));assert.equal(first.status,"success");assert.equal(fs.readFileSync(marker,"utf8"),"first");
 const statBefore=fs.statSync(marker).mtimeMs;await delay(120);
 const repeated=await sendInvocation(makeInvoke("first"));assert.equal(repeated.status,"success");assert.equal(fs.readFileSync(marker,"utf8"),"first");assert.equal(fs.statSync(marker).mtimeMs,statBefore,"duplicate write was dispatched again");pass("idempotency_same_payload_no_duplicate_write");
 const conflict=await sendInvocation(makeInvoke("different"));assert.equal(conflict.status,"error");assert.equal(fs.readFileSync(marker,"utf8"),"first");pass("idempotency_conflict_no_file_change",{errorCode:conflict.error?.code});
 const next2=active.index+1,restoreAt2=Date.now();active.ws.terminate();await recovery("idempotency_transport_reconnect",next2,restoreAt2);
 const conflictAfter=await sendInvocation(makeInvoke("different-after-reconnect"));assert.equal(conflictAfter.status,"error");assert.equal(fs.readFileSync(marker,"utf8"),"first");pass("idempotency_conflict_preserved_after_reconnect");
 if(hbFailures)process.exitCode=2;
 assert.equal(hash(original),expected);pass("input_binary_unchanged");
}catch(e){failure={name:e.name,message:String(e.message).slice(0,400),agentDiagnostic:errSummary};writeReport();console.log(JSON.stringify({status:"FAIL",failure,passed:results.filter(x=>x.status==='PASS').length,failed:results.filter(x=>x.status==='FAIL').length}));process.exitCode=1}
finally{
 if(child&&child.exitCode===null){child.kill();await Promise.race([new Promise(r=>child.once("exit",r)),delay(1500)])}
 if(server){for(const c of server.clients)c.terminate();await new Promise(r=>server.close(()=>r()))}
 if(fs.existsSync(credFile))fs.unlinkSync(credFile);
 writeReport();
 console.log(JSON.stringify({stage,passed:results.filter(x=>x.status==='PASS').length,failed:results.filter(x=>x.status==='FAIL').length,failure,cleanup:{childExited:child?.exitCode!==null,syntheticCredentialRemoved:!fs.existsSync(credFile)},productionChanged:false}));
}