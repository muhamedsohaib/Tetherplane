// Disposable Windows CI only. Real GUI agent + authenticated loopback
// relay + controlled browser backend. No real device, account, or browser.
import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import net from "node:net";
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
const require = createRequire(new URL("../../browser/bridge/package.json", import.meta.url));
const { WebSocketServer } = require("ws");
assert.equal(process.env.GITHUB_ACTIONS, "true");
assert.equal(process.platform, "win32");
const [rootArg, exeArg, expectedArg] = process.argv.slice(2);
assert(rootArg && exeArg && /^[0-9a-f]{64}$/i.test(expectedArg ?? ""));
const root = path.resolve(rootArg), exe = path.resolve(exeArg);
const sha = p => crypto.createHash("sha256").update(fs.readFileSync(p)).digest("hex");
assert.equal(sha(exe), expectedArg.toLowerCase());
fs.mkdirSync(root);
const state = path.join(root, "state"), allowed = path.join(root, "allowed");
for (const d of [state, allowed, path.join(root,"appdata"), path.join(root,"roaming")]) fs.mkdirSync(d);
const device = "LAB-DEPENDENCY-" + crypto.randomUUID(), owner = "human:fixture-dependency";
const cred = crypto.randomBytes(32).toString("hex"), token = crypto.randomBytes(32).toString("hex");
const credential = path.join(root, "device.cred"), bridgeToken = path.join(root, "bridge.token"), profile = path.join(root, "principal.json");
fs.writeFileSync(credential,cred,{flag:"wx"});fs.writeFileSync(bridgeToken,token,{flag:"wx"});
fs.writeFileSync(profile,JSON.stringify({principal_id:owner,authentication:"local_process_binding",allowed_devices:[device],allowed_capabilities:["device.status","device.capabilities","filesystem.read","filesystem.write","browser.status","browser.pages"],allowed_directories:[allowed]}),{flag:"wx"});
const policy = {device_id:device,owner_account_id:"fixture-dependency",owner_principal_id:owner,revision:1,updated_at_ms:Date.now(),updated_by:owner,reason:"isolated dependency fixture",emergency_lockdown:false,owner_policy:{principal_id:owner,role:"owner",profile_id:"universal",universal_permissions:true,allowed_families:["device","files","process","browser","desktop","batch"],denied_families:[],allowed_capabilities:[],denied_capabilities:[],allowed_roots:[],allow_destructive:true},operator_policies:{}};
const results=[], messages=[], bridgeRequests=[];let failure=null, relay, bridge, child, active, exit=null, connections=0, phase="standby", seq=0;
const delay=ms=>new Promise(r=>setTimeout(r,ms));
const report=()=>fs.writeFileSync(path.join(root,"acceptance.json"),JSON.stringify({scope:"exact GUI binary, synthetic authenticated relay and browser dependency",binary_sha256:expectedArg.toLowerCase(),production_changed:false,tests:results,failure},null,2));
const pass=(name,details={})=>{results.push({name,status:"PASS",...details});report();console.log(JSON.stringify(results.at(-1)))};
async function until(fn,label,ms=20000){const end=Date.now()+ms;while(Date.now()<end){if(exit!==null)throw Error("agent exited "+exit);const v=fn();if(v)return v;await delay(50)}throw Error("deadline: "+label)}
async function listen(server){await new Promise((resolve,reject)=>{server.once("error",reject);server.listen(0,"127.0.0.1",resolve)})}
function reply(socket,request,status,data){socket.end(JSON.stringify({request_id:request.request_id,status,...data})+"\n")}
try {
  bridge=net.createServer(socket=>{
    socket.setTimeout(3000,()=>socket.destroy());socket.on("error",()=>{});
    let pending="";
    socket.on("data",raw=>{
      pending+=raw.toString("utf8");if(pending.length>65536){socket.destroy();return}
      if(!pending.includes("\n"))return;
      let req;try{req=JSON.parse(pending.split("\n")[0])}catch{socket.destroy();return}
      const authenticated=req.token===token;bridgeRequests.push({phase,type:req.type,capability:req.capability??null,authenticated});
      if(!authenticated || phase==="auth_denied"){reply(socket,req,"error",{error:{code:"permission_denied",message:"fixture auth denied"}});return}
      if(phase==="standby"){reply(socket,req,"error",{error:{code:"capability_unavailable",message:"authenticated browser backends unavailable"}});return}
      if(req.type==="handshake"){reply(socket,req,"success",{data:{operations:["status","pages"]}});return}
      if(req.capability==="browser.status"){reply(socket,req,"success",{data:{available:true,mode:"background_only",capabilities:{backend:"fixture",operations:["status","pages"]}}});return}
      if(req.capability==="browser.pages"){reply(socket,req,"success",{data:{pages:[]}});return}
      reply(socket,req,"error",{error:{code:"permission_denied",message:"fixture not authorized"}});
    });
  });
  await listen(bridge);
  relay=new WebSocketServer({host:"127.0.0.1",port:0,verifyClient:({req})=>req.url==="/device"&&req.headers.authorization==="Device "+cred&&req.headers["x-tetherplane-device-id"]===device});
  relay.on("connection",ws=>{active=ws;connections++;const n=connections;ws.on("message",raw=>{try{messages.push({connection:n,message:JSON.parse(raw.toString())})}catch{}});ws.on("error",()=>{})});
  await new Promise((resolve,reject)=>{relay.once("listening",resolve);relay.once("error",reject)});
  const argsFile=path.join(root,"args.json");
  fs.writeFileSync(argsFile,JSON.stringify(["--relay-url","ws://127.0.0.1:"+relay.address().port+"/device","--relay-allow-insecure-localhost","--device-id",device,"--device-credential-file",credential,"--principal-profile",profile,"--state-dir",state,"--allow",allowed,"--browser-bridge","127.0.0.1:"+bridge.address().port,"--browser-bridge-token-file",bridgeToken]),{flag:"wx"});
  const protectedPins=[exe,argsFile,credential,profile,bridgeToken].map(p=>[p,sha(p)]);
  async function start() {
    exit=null;const prior=connections;
    child=spawn(exe,["--arguments-file",argsFile],{cwd:root,windowsHide:true,env:{...process.env,LOCALAPPDATA:path.join(root,"appdata"),APPDATA:path.join(root,"roaming")},stdio:["ignore","pipe","pipe"]});
    child.stdout.resume();child.stderr.resume();child.on("exit",code=>{exit=code??-1});child.on("error",()=>{exit=-1});
    const hello=await until(()=>messages.find(m=>m.connection>prior&&m.message.type==="device_hello"&&m.message.deviceId===device),"authenticated hello");
    const begin=messages.length;active.send(JSON.stringify({type:"policy_sync",policy}));
    await until(()=>messages.slice(begin).find(m=>m.message.type==="policy_ack"&&m.message.revision===1&&m.message.applied===true),"policy ack");
    return hello;
  }
  async function invoke(cap,args={},principal=owner) {
    const routeId="dependency-"+(++seq);active.send(JSON.stringify({type:"invoke",routeId,invocation:{protocol_version:"1.0",request_id:crypto.randomUUID(),device_id:device,principal_id:principal,job_id:null,capability:cap,arguments:args,actor:{id:"fixture",kind:"ai_client"},session_id:null,response_mode:"compact",idempotency_key:null,preconditions:[],expectations:[]}}));
    return (await until(()=>messages.find(m=>m.message.type==="result"&&m.message.routeId===routeId),"invocation "+cap,10000)).message.result;
  }
  async function coreProof() {
    assert.equal((await invoke("device.status")).status,"success");
    const marker=path.join(allowed,"owned.txt");
    fs.writeFileSync(marker,"dependency-proof");
    const read=await invoke("filesystem.read",{path:marker});
    assert.equal(read.status,"success");
    const outside=path.join(root,"outside.txt");
    const denied=await invoke("filesystem.write",{path:outside,content:"must not exist"});
    assert.equal(denied.status,"error");assert.equal(fs.existsSync(outside),false);
    const mismatch=await invoke("filesystem.write",{path:path.join(allowed,"mismatch.txt"),content:"must not exist"},"human:other");
    assert.equal(mismatch.status,"error");assert.equal(mismatch.error.code,"permission_denied");
    assert.equal(fs.existsSync(path.join(allowed,"mismatch.txt")),false);
    return true;
  }
  async function browserAvailable(expected) {
    const deadline=Date.now()+12000;
    while(Date.now()<deadline){
      const r=await invoke("device.capabilities");assert.equal(r.status,"success");
      const b=r.data?.tool_families?.browser;
      if(b?.available===expected){
        if(!expected)assert.deepEqual(b.available_operations,[]);
        else{assert(b.available_operations.includes("browser.pages"));assert(!b.available_operations.includes("browser.navigate"))}
        return;
      }
      await delay(150);
    }
    throw Error("browser availability did not converge to "+expected);
  }
  await start();assert(await coreProof());await browserAvailable(false);pass("cold_start_with_authenticated_backend_unavailable",{relay_connections:connections,agent_pid:child.pid});
  const pid=child.pid;
  phase="ready";await browserAvailable(true);assert.equal((await invoke("browser.pages")).status,"success");assert(await coreProof());assert.equal(child.pid,pid);pass("dependency_restored_without_agent_restart");
  phase="standby";await browserAvailable(false);assert(await coreProof());assert.equal(child.pid,pid);pass("simulated_battery_dependency_loss_core_survives");
  phase="ready";await browserAvailable(true);assert.equal((await invoke("browser.pages")).status,"success");pass("simulated_ac_restoration");
  phase="auth_denied";await browserAvailable(false);const refused=await invoke("browser.pages");assert.equal(refused.status,"error");assert(await coreProof());pass("runtime_browser_auth_denial_remains_fail_closed");
  phase="standby";
  await new Promise(resolve=>{child.once("exit",resolve);child.kill()});
  await start();await browserAvailable(false);assert(await coreProof());pass("real_process_restart_while_bridge_unavailable");
  assert(bridgeRequests.filter(r=>r.type==="handshake").length>=2);assert(bridgeRequests.every(r=>r.authenticated));
  for(const [p,h] of protectedPins)assert.equal(sha(p),h);
  pass("protected_files_and_permission_boundaries_unchanged");
}catch(e){failure={message:String(e.message).slice(0,300)};console.log(JSON.stringify({failure}));process.exitCode=1}
finally {
  if(child&&child.exitCode===null){child.kill();await Promise.race([new Promise(r=>child.once("exit",r)),delay(2000)])}
  if(relay){for(const ws of relay.clients)ws.terminate();await new Promise(r=>relay.close(r))}
  if(bridge)await new Promise(r=>bridge.close(r));
  for(const f of [credential,profile,bridgeToken]){try{fs.unlinkSync(f)}catch{}}
  report();console.log(JSON.stringify({passed:results.length,failure}));
}
