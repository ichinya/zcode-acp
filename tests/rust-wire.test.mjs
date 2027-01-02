import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import test from "node:test";
import { randomUUID } from "node:crypto";
import { prepareSessionState } from "../lib/native-state.mjs";
import { fileURLToPath, pathToFileURL } from "node:url";
const binary = process.env.ZCODE_ACP_BIN || fileURLToPath(new URL(`../target/release/zcode-acp${process.platform === "win32" ? ".exe" : ""}`, import.meta.url));
const fixture = fileURLToPath(new URL("./support/fake-native-server.mjs", import.meta.url));
const expectedVersion = fs.readFileSync(new URL("../Cargo.toml", import.meta.url), "utf8").match(/^version\s*=\s*"([^"]+)"/m)?.[1];
assert.ok(expectedVersion, "Cargo package version is required");
function start(t, mode = "normal", extra = {}, permission = "accept-edits", args = []) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "zcode-rust-wire-"));
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^ZCODE_|TOKEN|SECRET|API_KEY|CREDENTIAL/.test(k)));
  Object.assign(env, { ZCODE_NODE: process.execPath, ZCODE_NATIVE_ENTRY: fixture, ZCODE_DATA_BASE_DIR: root, ZCODE_ACP_STATE_DIR: path.join(root,"state"), FAKE_NATIVE_MODE: mode, ...extra });
  const child = spawn(binary, [`--bb-permission=${permission}`, ...args], { env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
  const exit = once(child,"close"); const pending = new Map(), updates = [], permissions = []; let counter = 0, stderr = "";
  child.stdin.on("error",()=>{}); child.stderr.on("data",c=>{stderr+=c;});
  readline.createInterface({input:child.stdout}).on("line",line=>{
    const m=JSON.parse(line); assert.equal(m.jsonrpc,"2.0");
    api.order.push(m.params?.update?.sessionUpdate ?? m.method ?? "reply");
    if(m.method==="session/update") {updates.push(m.params.update);return;}
    if(m.method==="elicitation/create") {
      api.forms.push(m.params);
      api.onForm?.(m.params, result => child.stdin.write(JSON.stringify({jsonrpc:"2.0",id:m.id,result})+"\n"));
      return;
    }
    if(m.method==="session/request_permission") {permissions.push(m.params);child.stdin.write(JSON.stringify({jsonrpc:"2.0",id:m.id,result:{outcome:{outcome:"selected",optionId:extra.CHOICE||"once"}}})+"\n");return;}
    const p=pending.get(m.id);if(p){clearTimeout(p.timer);pending.delete(m.id);m.error?p.reject(Object.assign(new Error(m.error.message),{code:m.error.code})):p.resolve(m.result);}
  });
  child.once("close",()=>{for(const p of pending.values()){clearTimeout(p.timer);p.reject(new Error("ACP exited: "+stderr));}pending.clear();});
  const api={root,env,updates,permissions,order:[],forms:[], disconnect:()=>child.kill(),
    request(method,params={}) { const id=++counter; return new Promise((resolve,reject)=>{const timer=setTimeout(()=>{pending.delete(id);reject(new Error("ACP timeout: "+method));},15_000);pending.set(id,{resolve,reject,timer});child.stdin.write(JSON.stringify({jsonrpc:"2.0",id,method,params})+"\n");}); },
    notify(method,params={}){child.stdin.write(JSON.stringify({jsonrpc:"2.0",method,params})+"\n");},
    async close(){child.stdin.end();const timer=setTimeout(()=>child.kill(),5000);await exit;clearTimeout(timer);},
  };
  t.after(async()=>{await api.close();assert.equal(stderr,"");assert.equal(path.dirname(root),path.resolve(os.tmpdir()));fs.rmSync(root,{recursive:true,force:true});});return api;
}
const open=a=>a.request("session/new",{cwd:process.cwd(),mcpServers:[]});
const prompt=(a,id)=>a.request("session/prompt",{sessionId:id,prompt:[{type:"text",text:"offline fixture"}]});

async function waitForLate(check) {
  for (let i=0; i<500; i++) {
    if (check()) return;
    await new Promise(resolve=>setTimeout(resolve,10));
  }
  assert.fail("Timed out waiting for background turn fixture");
}
const messages = a => a.updates.map(u=>[u.sessionUpdate,u.content?.text]);
const replies = (...texts) => texts.map(text=>["agent_message_chunk",text]);

test("Background turn arrives while idle, once per turn, with completion fallback",async t=>{
  const a=start(t,"late-fallback");
  const {sessionId}=await open(a);
  assert.equal((await prompt(a,sessionId)).stopReason,"end_turn");
  fs.writeFileSync(path.join(a.root,"release-late"),"");
  await waitForLate(()=>a.updates.length>=3);
  assert.deepEqual(messages(a),replies("FIRST","LATE","FALLBACK"));
  await prompt(a,sessionId);
  assert.deepEqual(messages(a),replies("FIRST","LATE","FALLBACK","NEXT"));
});

test("Background turn cannot complete a new prompt or inherit its permissions",async t=>{
  const a=start(t,"late-race");
  await a.request("initialize",forms);
  const {sessionId}=await open(a);
  await prompt(a,sessionId);
  assert.equal((await prompt(a,sessionId)).stopReason,"end_turn");
  await waitForLate(()=>["perm","ask"].every(id=>fs.existsSync(path.join(a.root,id))) && a.updates.length>=3);
  assert.deepEqual(messages(a),replies("FIRST","NEXT","LATE"));
  assert.equal(fs.readFileSync(path.join(a.root,"perm"),"utf8"),"deny");
  assert.equal(fs.readFileSync(path.join(a.root,"ask"),"utf8"),"cancel");
  assert.deepEqual(a.permissions,[]);
  assert.deepEqual(a.forms,[]);
});

test("Immediate background completion follows the prompt response on the wire",async t=>{
  const a=start(t,"late-immediate");
  const {sessionId}=await open(a);
  await prompt(a,sessionId);
  await waitForLate(()=>a.updates.length>=2);
  assert.deepEqual(messages(a),replies("FIRST","LATE"));
  assert.deepEqual(a.order.slice(-3),["agent_message_chunk","reply","agent_message_chunk"]);
});

for (const action of ["cancel","close"]) test("Background turn stops on session/"+action, async t=>{
  const a=start(t,"late-cancel");
  const {sessionId}=await open(a);
  await prompt(a,sessionId);
  fs.writeFileSync(path.join(a.root,"release-late"),"");
  await waitForLate(()=>fs.existsSync(path.join(a.root,"cancel-barrier")));
  await a.request("session/"+action,{sessionId});
  assert.ok(fs.existsSync(path.join(a.root,"stopped")));
  assert.deepEqual(messages(a),replies("FIRST"));
});

test("Background history reload hides internal input and replays each saved message once",async t=>{
  const a=start(t,"late-idle");
  const {sessionId}=await open(a);
  await prompt(a,sessionId);
  fs.writeFileSync(path.join(a.root,"release-late"),"");
  await waitForLate(()=>a.updates.length===2);
  await a.request("session/close",{sessionId});
  a.updates.length=0;
  await a.request("session/load",{sessionId,cwd:process.cwd(),mcpServers:[]});
  assert.deepEqual(messages(a),replies("FIRST","LATE"));
});

const forms = {clientCapabilities:{elicitation:{form:{}}}};
async function askFixture(a, reply, capabilities = forms) {
  await a.request("initialize",capabilities);
  const {sessionId} = await open(a);
  a.onForm = (_, send) => setTimeout(()=>send(reply),30);
  await prompt(a,sessionId);
  assert.deepEqual(a.permissions,[]);
  for (const form of a.forms) {
    assert.equal(form.sessionId,sessionId);
    assert.equal(form.mode,"form");
    assert.ok(!JSON.stringify(form).includes("fixture-only"));
  }
  return JSON.parse(a.updates.at(-1).content.text);
}

for (const [name,reply,expected] of [
  ["approved",{action:"accept",content:{answer:"approve"}},{action:"accept",content:{answer:"approve"}}],
  ["empty feedback",{action:"accept",content:{answer:"approve",answer_other:""}},{action:"accept",content:{answer:"approve"}}],
  ["whitespace feedback",{action:"accept",content:{answer:"approve",answer_other:" \t\n "}},{action:"accept",content:{answer:"approve"}}],
  ["conflicting feedback",{action:"accept",content:{answer:"approve",answer_other:"Add tests"}},{action:"cancel"}],
  ["invalid feedback type",{action:"accept",content:{answer:"approve",answer_other:false}},{action:"cancel"}],
  ["declined",{action:"accept",content:{answer:"decline"}},{action:"decline"}],
  ["declined by client",{action:"decline"},{action:"decline"}],
  ["revision",{action:"accept",content:{answer:"other",answer_other:"Add tests"}},{action:"accept",content:{answer:"Add tests"}}],
  ["ambiguous feedback",{action:"accept",content:{answer:"other",answer_other:" approve "}},{action:"cancel"}],
  ["cancelled",{action:"cancel"},{action:"cancel"}],
  ["unrecognised",{action:"accept",content:{}},{action:"cancel"}],
]) test("Plan approval in full access: "+name,async t=>{
  const a=start(t,"input-plan",{},"full");
  assert.deepEqual(await askFixture(a,reply),expected);
  assert.equal(a.forms.length,1);
  assert.match(a.forms[0].message,/1\. Review\n2\. Implement/);
  assert.deepEqual(a.forms[0].requestedSchema.required,["answer"]);
});

test("Remote user input returns choices, multiple selections and free text once",async t=>{
  const {client}=await remoteServer(t,"input-questions");
  const a=client();
  const content={answer_0:"other",answer_0_other:"Office",answer_1:["Unit","Wire","other"],answer_1_other:"UI",answer_2:"Ship it"};
  assert.deepEqual(await askFixture(a,{action:"accept",content}),{
    action:"accept",content:{answers:{"Which target?":"Office","Which tests?":"Unit, Wire, UI","Notes?":"Ship it"}}
  });
  assert.equal(a.forms.length,1);
  const {properties,required}=a.forms[0].requestedSchema;
  assert.deepEqual(required,["answer_0","answer_1","answer_2"]);
  assert.equal(properties.answer_0.oneOf[0].description,"This computer\n\npreview");
  assert.equal(properties.answer_1.items.anyOf[1].const,"Wire");
  assert.equal(properties.answer_2.type,"string");
  await a.close();
});

test("User input rejects a fabricated choice",async t=>{
  const a=start(t,"input-questions");
  const content={answer_0:"missing",answer_1:["Unit"],answer_2:"ok"};
  assert.deepEqual(await askFixture(a,{action:"accept",content}),{action:"cancel"});
});

for (const mode of ["input-plan","input-stale","input-unknown"]) test("User input fails closed without a supported form: "+mode,async t=>{
  const a=start(t,mode);
  const response=await askFixture(a,{action:"accept",content:{answer:"approve"}},mode==="input-plan"?{}:forms);
  assert.equal(response.action,"cancel");
  assert.equal(a.forms.length,0);
});

test("Cancelling user input leaves the next turn interactive",async t=>{
  const a=start(t,"input-plan");
  await a.request("initialize",forms);
  const {sessionId}=await open(a);
  const shown=new Promise(resolve=>{a.onForm=(_,send)=>resolve(send);});
  const pending=prompt(a,sessionId);
  const late=await shown;
  await a.request("session/cancel",{sessionId});
  assert.equal((await pending).stopReason,"cancelled");
  late({action:"accept",content:{answer:"approve"}});
  a.onForm=(_,send)=>send({action:"decline"});
  await prompt(a,sessionId);
  assert.equal(a.forms.length,2);
  assert.deepEqual(JSON.parse(a.updates.at(-1).content.text),{action:"decline"});
});

async function remoteServer(t, mode, permissions = []) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "zcode-remote-"));
  const token = randomUUID() + randomUUID();
  const file = path.join(root, "client token");
  fs.writeFileSync(file, token + "\n", {mode:0o600});
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^ZCODE_|TOKEN|SECRET|API_KEY|CREDENTIAL/.test(k)));
  Object.assign(env, {ZCODE_NODE:process.execPath, ZCODE_NATIVE_ENTRY:fixture, ZCODE_ACP_TOKEN:token,
    ZCODE_DATA_BASE_DIR:root, ZCODE_ACP_STATE_DIR:path.join(root, "state"), FAKE_NATIVE_MODE:mode});
  const projects = typeof permissions === "function" ? permissions(root) : ["--workspace",root,...permissions];
  const child = spawn(binary, ["serve","--listen","127.0.0.1:0",...projects],
    {env, stdio:["ignore","ignore","pipe"],windowsHide:true});
  const exit = once(child, "close");
  t.after(async () => {
    child.kill();
    await exit;
    fs.rmSync(root,{recursive:true,force:true,maxRetries:10});
  });
  const lines = readline.createInterface({input:child.stderr});
  const [line] = await Promise.race([once(lines,"line"), exit.then(()=>{throw Error("Server failed to start")})]);
  assert.match(line,/^Remote ACP listening on ws:\/\/127\.0\.0\.1:\d+$/);
  const url=line.split(" ").at(-1);
  const client = (permission="accept-edits",project) => start(t,"exit",{},permission,["connect","--url",url,"--token-file",file,...(project?["--project",project]:[])]);
  return {client,root,url,token};
}

test("Remote discovery reads only configured projects, active models and their saved sessions", {timeout:45000}, async t=>{
  const {client,root,url,token}=await remoteServer(t,"normal",dir=>{
    const args=[];
    for (const id of ["web","api"]) {
      const cwd=path.join(dir, id+" folder");
      fs.mkdirSync(cwd);
      args.push("--project",id+"="+cwd);
    }
    return args;
  });
  const a=client();
  const init=await a.request("initialize");
  assert.deepEqual(init.agentCapabilities.sessionCapabilities.list,{});
  assert.equal(init.agentCapabilities._meta.zcode.projectSelection,true);
  const projects=await a.request("project/list");
  assert.equal(projects.defaultProjectId,"web");
  assert.deepEqual(projects.projects.map(p=>p.projectId),["web","api"]);
  assert.deepEqual((await a.request("session/list")).sessions,[]);
  const dir=path.join(root,".zcode","v2");
  fs.mkdirSync(dir,{recursive:true});
  fs.writeFileSync(path.join(dir,"provider_config.json"),JSON.stringify({config:{
    providerConfigRules:{providerRules:[
      {providerId:"fake",providerName:"Fixture",config:{personalModelIds:["offline","hidden","offline"],access:{type:"api-key",apiKey:"private-fixture"}}},
      {providerId:"account:zai-start-plan",config:{personalModelIds:["expired"]}}
    ]},
    modelConfigRules:{providerModelRules:[{providerId:"fake",modelId:"hidden",config:{enabled:false}}]}
  }}));
  const discover=(kind,...extra)=>JSON.parse(execFileSync(binary,["connect","--url",url,"--list",kind,"--json",...extra],{
    stdio:"pipe",timeout:5000,env:{...process.env,ZCODE_ACP_TOKEN:token}
  }));
  assert.deepEqual(discover("projects"),projects);
  const result=await a.request("model/list");
  assert.deepEqual(discover("models"),result);
  assert.deepEqual(result.models.map(m=>m.name),["Fixture / offline"]);
  assert.doesNotMatch(JSON.stringify(result),/private-fixture/);
  assert.equal(fs.existsSync(path.join(root,"state")),false);
  await assert.rejects(a.request("session/new",{projectId:"../outside"}),/Unknown project/);
  assert.throws(()=>execFileSync(binary,["connect","--url",url,"--project","missing"],{
    stdio:"pipe",timeout:5000,env:{...process.env,ZCODE_ACP_TOKEN:token}
  }),/Remote project not found/);
  const s=await a.request("session/new",{projectId:"api",cwd:"/untrusted",mcpServers:[]});
  assert.equal(s.models.availableModels[0].modelId,result.models[0].modelId);
  await a.request("session/close",{sessionId:s.sessionId});
  const [row]=(await a.request("session/list",{projectId:"api"})).sessions;
  assert.equal(row.sessionId,s.sessionId);
  assert.deepEqual(discover("sessions","--project","api").sessions,[row]);
  assert.equal(row.cwd,projects.projects[1].cwd);
  assert.equal(row._meta.zcode.projectId,"api");
  assert.ok(Number.isFinite(Date.parse(row.updatedAt)));
  assert.deepEqual((await a.request("session/list",{cwd:projects.projects[0].cwd})).sessions,[]);
  await assert.rejects(a.request("session/load",{sessionId:s.sessionId,projectId:"web"}),/unavailable/);
  await a.request("session/load",{sessionId:s.sessionId});
  await a.request("session/close",{sessionId:s.sessionId});
  const b=client("accept-edits","web");
  assert.deepEqual((await b.request("project/list")).projects,[projects.projects[0]]);
  assert.deepEqual((await b.request("session/list")).sessions,[]);
  await assert.rejects(b.request("session/load",{sessionId:s.sessionId}),/unavailable/);
  await assert.rejects(b.request("session/new",{projectId:"api"}),/Unknown project/);
  const w=await open(b);
  assert.equal((await b.request("session/list")).sessions[0].cwd,projects.projects[0].cwd);
  await b.request("session/close",{sessionId:w.sessionId});
  await b.close(); await a.close();
});

test("Desktop projects are opt-in, live, read-only and scoped to the pinned workspace", {timeout:45000}, async t=>{
  const {DatabaseSync}=await import("node:sqlite");
  let db, file;
  const {client,root,url,token}=await remoteServer(t,"normal",dir=>{
    const v2=path.join(dir,".zcode","v2");
    fs.mkdirSync(v2,{recursive:true});
    file=path.join(v2,"tasks-index.sqlite");
    db=new DatabaseSync(file);
    t.after(()=>db.close());
    db.exec(`
      PRAGMA journal_mode=WAL;
      CREATE TABLE projects(project_id TEXT PRIMARY KEY,host_id TEXT,name TEXT,deleted INTEGER,position INTEGER,pinned INTEGER);
      CREATE TABLE project_roots(project_id TEXT,root_path TEXT,is_primary INTEGER);
      CREATE TABLE tasks(task_id TEXT,project_id TEXT,host_id TEXT,workspace_path TEXT,title TEXT,model TEXT,task_status TEXT,
        created_at INTEGER,updated_at INTEGER,archived INTEGER,deleted INTEGER,cli_deleted INTEGER,
        cli_title TEXT,cli_last_outcome TEXT,cli_updated_at INTEGER,meta_json TEXT,workspace_key TEXT GENERATED ALWAYS AS (workspace_path));
    `);
    for(const [i,id] of ["alpha","beta","deleted","ssh","missing"].entries()){
      const cwd=path.join(dir,id);
      if(id!=="missing")fs.mkdirSync(cwd);
      db.prepare("INSERT INTO projects VALUES(?,?,?,?,?,0)").run(id,id==="ssh"?"other":"local",id+" name",Number(id==="deleted"),i);
      db.prepare("INSERT INTO project_roots VALUES(?,?,1)").run(id,cwd);
      db.prepare("INSERT INTO tasks VALUES(?,?,'local',?,?,'glm','completed',1,?,0,0,NULL,NULL,NULL,NULL,'private-field')").run("task-"+id,id,cwd,"Title "+id,100+i);
    }
    db.prepare("INSERT INTO project_roots VALUES('alpha',?,0)").run(dir);
    db.prepare("INSERT INTO tasks VALUES('alone',NULL,'local',?,'Standalone',NULL,NULL,1,55,0,0,0,NULL,NULL,NULL,'private-field')").run(dir);
    for(const flag of ["deleted","archived","cli_deleted"]){
      db.exec(`INSERT INTO tasks (task_id,project_id,host_id,title,updated_at,created_at,deleted,archived) VALUES ('${flag}','alpha','local','not-listed',1,1,0,0);
        UPDATE tasks SET ${flag}=1 WHERE task_id='${flag}';`);
    }
    db.exec("INSERT INTO tasks (task_id,project_id,host_id,title,updated_at,created_at,deleted,archived) VALUES ('placeholder','alpha','local','',0,0,0,0)");
    return ["--desktop-projects"];
  });
  const a=client(), b=client("accept-edits","alpha");
  const stamp=()=>["","-wal"].map(s=>fs.readFileSync(file+s));
  const before=stamp();
  assert.equal((await a.request("initialize")).agentCapabilities._meta.zcode.desktopProjects,true);
  const projects=await a.request("project/list");
  assert.deepEqual(projects.projects.map(p=>p.projectId),["alpha","beta","missing"]);
  assert.equal(projects.projects[0].name,"alpha name");
  assert.equal(projects.projects[2].available,false);
  assert.deepEqual((await b.request("project/list")).projects,[projects.projects[0]]);
  const rows=(await a.request("session/list")).sessions;
  assert.deepEqual(rows.map(s=>s.title),["Title missing","Title beta","Title alpha","Standalone"]);
  assert.doesNotMatch(JSON.stringify(rows),/private-field/);
  const task=rows[2];
  assert.equal(task._meta.zcode.resumable,false);
  assert.equal(task._meta.zcode.model,"glm");
  assert.equal(task._meta.zcode.status,"completed");
  assert.deepEqual((await b.request("session/list")).sessions,[task]);
  assert.deepEqual((await a.request("session/list",{projectId:"beta"})).sessions,[rows[1]]);
  assert.deepEqual((await a.request("session/list",{cwd:task.cwd})).sessions,[task]);
  assert.deepEqual(JSON.parse(execFileSync(binary,["connect","--url",url,"--list","tasks","--project","alpha"],{env:{...process.env,ZCODE_ACP_TOKEN:token},stdio:"pipe",timeout:10000})).sessions,[task]);
  await assert.rejects(a.request("session/load",{sessionId:task.sessionId}),/read-only/);
  await assert.rejects(a.request("session/new",{projectId:"missing"}),/unavailable/);
  await assert.rejects(b.request("session/new",{projectId:"beta"}),/Unknown project/);
  assert.equal(fs.existsSync(path.join(root,"state")),false);
  const created=await a.request("session/new",{_meta:{zcode:{projectId:"alpha",title:"New project task"}},cwd:"/ignored",mcpServers:[]});
  await a.request("session/close",{sessionId:created.sessionId});
  const combined=(await b.request("session/list")).sessions;
  assert.equal(combined[0].sessionId,created.sessionId);
  assert.equal(combined[0].cwd,task.cwd);
  assert.equal(combined[0].title,"New project task");
  assert.deepEqual(combined[1],task);
  assert.deepEqual((await b.request("session/list",{_meta:{zcode:{source:"desktop"}}})).sessions,[task]);
  assert.deepEqual(stamp(),before);
  db.exec("UPDATE projects SET name='Renamed' WHERE project_id='beta'; UPDATE projects SET deleted=1 WHERE project_id='alpha'");
  assert.equal((await a.request("project/list")).projects[0].name,"Renamed");
  await assert.rejects(b.request("session/list"),/no longer available/);
  await assert.rejects(b.request("session/new",{}),/no longer available/);
  await b.close();await a.close();
});

test("Remote ACP enforces auth, TLS policy and server permissions", {timeout:30000}, async t=>{
  const {client,url,token}=await remoteServer(t,"permission");
  function denied(args, expected, key=token) {
    assert.throws(()=>execFileSync(binary,args,{stdio:"pipe",timeout:5000,env:{...process.env,ZCODE_ACP_TOKEN:key}}),e=>{
      assert.equal(e.status,1);
      assert.equal(e.stdout.length,0);
      assert.match(String(e.stderr),expected);
      assert.ok(!String(e.stderr).includes(key));
      return true;
    });
  }
  denied(["serve","--url",url],/requires --url/);
  denied(["connect","--listen","127.0.0.1:8080","--url",url],/Only serve/);
  denied(["connect","--url",url],/authentication failed/,randomUUID());
  denied(["connect","--url",url],/32 to 512/,"bad-key");
  denied(["connect","--url",url+"?token="+token],/without credentials/);
  denied(["connect","--url","ws://192.0.2.1:8080"],/wss/);
  denied(["serve","--listen","0.0.0.0:0"],/require.*tls-cert/);
  const a=client("full");
  assert.equal((await a.request("initialize")).protocolVersion,1);
  const s=await open(a);
  assert.equal(s.modes.currentModeId,"edit");
  await assert.rejects(a.request("session/set_mode",{sessionId:s.sessionId,modeId:"yolo"}),e=>e.code===-32602);
  await assert.rejects(a.request("session/prompt",{sessionId:s.sessionId,prompt:[{type:"resource_link",uri:"file:///local"}]}),/Local file/);
  await prompt(a,s.sessionId);
  assert.equal(a.permissions.length,1);
  assert.equal(a.updates.at(-1).content.text,"allow");
  await a.request("session/close",{sessionId:s.sessionId});
  await a.close();
});

test("Remote ACP isolates parallel peers, pins cwd and resumes after dropped transport", {timeout:45000}, async t=>{
  const {root,client}=await remoteServer(t,"mcp",["--permission=full"]);
  const a=client(), b=client("full");
  const params={cwd:"invalid-client-cwd",mcpServers:[{name:"local",command:"do-not-forward",args:[],env:[]}]};
  const [first,second]=await Promise.all([a.request("session/new",params),b.request("session/new",params)]);
  assert.notEqual(first.sessionId,second.sessionId);
  assert.equal(first.modes.currentModeId,"edit");
  assert.equal(second.modes.currentModeId,"yolo");
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(root,"received.json"))),[]);
  const id={sessionId:first.sessionId};
  await assert.rejects(b.request("session/load",id),/already in use/);
  await assert.rejects(prompt(b,id.sessionId),/Unknown native session/);
  a.disconnect();
  await a.close();
  const c=client();
  for(let n=0;;n++) {
    try { await c.request("session/load",id); break; }
    catch(e){ if(n>=20 || !e.message.includes("already in use")) throw e; await new Promise(resolve=>setTimeout(resolve,100)); }
  }
  assert.equal((await prompt(c,id.sessionId)).stopReason,"end_turn");
  await c.request("session/close",id);
  await b.request("session/close",{sessionId:second.sessionId});
  await Promise.all([b.close(),c.close()]);
});

test("ACP merges user MCP from the profile only when enabled and keeps secrets on the host", async t => {
  const agent = start(t, "mcp", { ZCODE_NATIVE_USER_MCP: "1" });
  const dir = path.join(agent.root, ".zcode", "cli");
  fs.mkdirSync(dir, { recursive: true });
  const config = path.join(dir, "config.json");
  const local = { command: "fixture", isolation: "workspace", env: { EXAMPLE: "private-fixture" } };
  const remote = { type: "http", url: "https://example.org", headers: { H: "private-header" } };
  fs.writeFileSync(config, JSON.stringify({ mcp: { servers: { local, remote } } }));
  const args = { cwd: process.cwd(), mcpServers: [{ name: "bridge", command: "bb", args: [], env: [] }] };
  const received = () => JSON.parse(fs.readFileSync(path.join(agent.root, "received.json"), "utf8"));
  const session = await agent.request("session/new", args);
  assert.deepEqual(received().map(s => s.name), ["bridge", "local", "remote"]);
  assert.deepEqual(received().map(s => s.isolation), ["session", "workspace", "session"]);
  assert.deepEqual(received()[1].env, [{ name: "EXAMPLE", value: "private-fixture" }]);
  assert.deepEqual(received()[2].headers, [{ name: "H", value: "private-header" }]);
  assert.doesNotMatch(JSON.stringify([session, agent.updates]), /private-fixture|private-header/);
  await agent.request("session/close", { sessionId: session.sessionId });
  fs.writeFileSync(config, "{");
  await agent.request("session/load", { ...args, sessionId: session.sessionId });
  assert.deepEqual(received().map(s => s.name), ["bridge"]);
});

test("tool cards preserve streamed commands, read paths, native output and confirmed diffs", async t => {
  const agent = start(t, "tool-cards");
  const { sessionId } = await open(agent);
  assert.equal((await prompt(agent, sessionId)).stopReason, "end_turn");
  const starts = agent.updates.filter(u => u.sessionUpdate === "tool_call");
  assert.deepEqual(starts.map(u => u.kind), ["execute", "read", "edit", "execute"]);
  assert.equal(starts[0].rawInput.command, "echo first && echo second");
  assert.deepEqual(starts[1].locations, [{path: "report.txt"}]);
  const terminal = agent.updates.filter(u => ["completed", "failed"].includes(u.status));
  assert.equal(terminal[0].content[0].content.text, "first\nsecond\n");
  assert.equal(terminal[1].content[0].content.text, "1\tbefore\n2\tafter");
  assert.deepEqual(terminal[2].content[0], {type:"diff",path:"report.txt",oldText:"same\nold",newText:"same\nnew"});
  assert.equal(terminal[3].status, "failed");
  for (const update of agent.updates.filter(u => u.sessionUpdate === "tool_call_update" && u.status === "pending")) {
    assert.equal(update.rawInput, undefined);
  }
});

test("BB localFile attachments reach native session/send alongside the user's question", async t => {
  const agent = start(t, "echo-input");
  const { sessionId } = await open(agent);
  const file = path.join(agent.root, "отчёт #1.eml");
  fs.writeFileSync(file, "Subject: synthetic attachment\r\n\r\nTest body");
  const blocks = [
    { type: "text", text: "Read this attachment" },
    { type: "resource_link", uri: `file://${file}`, name: path.basename(file), mimeType: "message/rfc822" },
    { type: "resource", resource: { uri: "memory:test", text: "Extra context" } },
    { type: "resource_link", uri: "docs://report/123", name: "Report" },
  ];
  assert.equal((await agent.request("session/prompt", { sessionId, prompt: blocks })).stopReason, "end_turn");
  const reply = agent.updates.filter(update => update.sessionUpdate === "agent_message_chunk").map(update => update.content.text).join("");
  assert.equal(reply, `Read this attachment\n[Attached file: ${file}]\nExtra context\n[Attached resource: docs://report/123]`);
  await assert.rejects(agent.request("session/prompt", { sessionId, prompt: [{ type: "resource_link", uri: "" }] }), /URI/);
});

function embeddedBundle(t) {
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"zcode embedded bundle-"));
  const fixtureBundle={root,agent:null};
  t.after(async()=>{
    if(fixtureBundle.agent) await fixtureBundle.agent.close();
    assert.equal(path.dirname(root),path.resolve(os.tmpdir()));
    fs.rmSync(root,{recursive:true,force:true});
  });
  const contents=process.platform==="darwin"?path.join(root,"Z Code.app","Contents"):path.join(root,"Z Code");
  const resources=path.join(contents,process.platform==="darwin"?"Resources":"resources");
  const glm=path.join(resources,"glm");fs.mkdirSync(glm,{recursive:true});
  const executable=process.platform==="darwin"?path.join(contents,"MacOS","ZCode Test"):path.join(contents,"ZCode.exe");
  fs.mkdirSync(path.dirname(executable),{recursive:true});
  // A mock bundle uses a copied test Node binary. Real Electron is checked by
  // the separate installed-ZCode smoke; CI checks discovery and child flags.
  fs.copyFileSync(process.execPath,executable);fs.chmodSync(executable,0o755);
  if(process.platform==="darwin") fs.writeFileSync(path.join(contents,"Info.plist"),"<plist><dict><key>CFBundleExecutable</key><string>ZCode Test</string></dict></plist>");
  const entry=path.join(glm,"zcode.cjs");
  fs.writeFileSync(path.join(glm,".node-bundle-meta.json"),JSON.stringify({runtime:"electron-node",entry:"zcode.cjs",platform:`${process.platform}-${process.arch}`}));
  fs.writeFileSync(entry,`if ((process.env.ELECTRON_RUN_AS_NODE || '') !== process.env.EXPECT_RUN_AS_NODE) throw new Error('Unexpected child Electron flag');\nif (process.env.EXPECT_SYSTEM_CA === '1' && !process.execArgv.includes('--use-system-ca')) throw new Error('Missing --use-system-ca: ' + JSON.stringify(process.execArgv));\nimport(${JSON.stringify(pathToFileURL(fixture).href)});\n`);
  const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>!/^ZCODE_|TOKEN|SECRET|API_KEY|CREDENTIAL/.test(k)));
  Object.assign(env,{ZCODE_NODE:"",ZCODE_NATIVE_ENTRY:entry,ZCODE_DATA_BASE_DIR:root,ZCODE_ACP_STATE_DIR:path.join(root,"state"),EXPECT_RUN_AS_NODE:"1",ELECTRON_RUN_AS_NODE:"inherited-value"});
  env.PATH=process.platform==="win32"?[path.join(process.env.SystemRoot||"C:\\Windows","System32"),path.join(process.env.SystemRoot||"C:\\Windows","System32","WindowsPowerShell","v1.0")].join(path.delimiter):"/usr/bin:/bin";
  return Object.assign(fixtureBundle,{entry,executable,env});
}
const embeddedSupported=["win32","darwin"].includes(process.platform);
test("bundled runtime creates a session and completes an offline turn with no external Node on PATH",{skip:!embeddedSupported},async t=>{
  const f=embeddedBundle(t);
  const [major,minor]=process.versions.node.split(".").map(Number);
  if (major > 23 || (major === 23 && minor >= 8) || (major === 22 && minor >= 15)) f.env.EXPECT_SYSTEM_CA="1";
  const a=start(t,"normal",f.env);f.agent=a;
  const s=await open(a);assert.equal((await prompt(a,s.sessionId)).stopReason,"end_turn");
  assert.equal(a.updates.filter(u=>u.sessionUpdate==="agent_message_chunk").map(u=>u.content.text).join(""),"Привет 🌍");
});
test("runtime without --use-system-ca falls back cleanly without breaking session startup", async t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "zcode-legacy-node-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const wrapper = path.join(root, process.platform === "win32" ? "legacy-node.cmd" : "legacy-node.sh");
  const body = process.platform === "win32"
    ? `@echo off\r\nif "%1"=="--use-system-ca" exit /b 9\r\n"${process.execPath}" %*\r\n`
    : `#!/bin/sh\nif [ "$1" = "--use-system-ca" ]; then exit 9; fi\nexec "${process.execPath}" "$@"\n`;
  fs.writeFileSync(wrapper, body);
  if (process.platform !== "win32") fs.chmodSync(wrapper, 0o755);
  const a = start(t, "normal", { ZCODE_NODE: wrapper });
  const s = await open(a);
  assert.equal((await prompt(a, s.sessionId)).stopReason, "end_turn");
});
test("doctor reports the automatically selected bundled runtime",{skip:!embeddedSupported},t=>{
  const parentFlag=process.env.ELECTRON_RUN_AS_NODE;
  const f=embeddedBundle(t);
  const r=JSON.parse(execFileSync(binary,["--doctor"],{env:f.env,windowsHide:true,encoding:"utf8",timeout:15_000}));
  assert.equal(r.ok,true);assert.deepEqual(r.nativeRuntime,{kind:"zcode-electron",executable:f.executable,source:"bundle"});
  assert.equal(r.modelRequestsSent,0);assert.equal(process.env.ELECTRON_RUN_AS_NODE,parentFlag);
});
test("explicit Node overrides the bundle and strips inherited Electron mode",{skip:!embeddedSupported},t=>{
  const f=embeddedBundle(t);const env={...f.env,ZCODE_NODE:process.execPath,EXPECT_RUN_AS_NODE:""};
  const r=JSON.parse(execFileSync(binary,["--doctor"],{env,windowsHide:true,encoding:"utf8",timeout:15_000}));
  assert.equal(r.ok,true);assert.equal(r.nativeRuntime.kind,"node");assert.equal(r.nativeRuntime.source,"override");
  assert.throws(()=>execFileSync(binary,["--doctor","--node",path.join(f.root,"missing-node")],{env,windowsHide:true,stdio:"pipe",timeout:15_000}),e=>JSON.parse(e.stdout).error.includes("override"));
});
test("an explicit path to the selected ZCode executable enables its Electron runtime",{skip:!embeddedSupported},t=>{
  const f=embeddedBundle(t);
  const r=JSON.parse(execFileSync(binary,["--doctor","--node",f.executable],{env:f.env,windowsHide:true,encoding:"utf8",timeout:15_000}));
  assert.equal(r.ok,true);assert.equal(r.nativeRuntime.kind,"zcode-electron");assert.equal(r.nativeRuntime.source,"override");
});
test("a loose CLI falls back to Node from PATH even when an unrelated executable is nearby",{skip:!embeddedSupported},t=>{
  const f=embeddedBundle(t);
  fs.unlinkSync(path.join(path.dirname(f.entry),".node-bundle-meta.json"));
  const env={...f.env,EXPECT_RUN_AS_NODE:"",PATH:path.dirname(process.execPath)+path.delimiter+f.env.PATH};
  const r=JSON.parse(execFileSync(binary,["--doctor"],{env,windowsHide:true,encoding:"utf8",timeout:15_000}));
  assert.equal(r.ok,true);assert.deepEqual(r.nativeRuntime,{kind:"node",executable:"node",source:"path"});
});
test("Rust CLI has a versioned JSON contract and authoritative native entry flag",()=>{
  const run=(args,env={})=>JSON.parse(execFileSync(binary,args,{env:{...process.env,...env},encoding:"utf8",windowsHide:true}));
  assert.equal(run(["--version"]).runtime,"rust");assert.equal(run(["--version"]).version,expectedVersion);assert.equal(run(["runtime-info","--json"]).schemaVersion,1);
  assert.equal(run(["inventory","--native-entry",fixture],{ZCODE_NATIVE_ENTRY:path.join(os.tmpdir(),"missing")}).installed,true);
  assert.equal(run(["inventory","--native-entry",path.join(os.tmpdir(),"missing")]).installed,false);
  assert.throws(()=>execFileSync(binary,["--native-entry"],{stdio:"pipe",windowsHide:true}));
});
for(const permission of ["accept-edits","full"]) test(`Rust ACP streams text, reasoning and tools with ${permission}`,async t=>{
  const a=start(t,"normal",{},permission);assert.equal((await a.request("initialize")).agentInfo.version,expectedVersion);const s=await open(a);
  assert.equal(s.modes.currentModeId,permission==="full"?"yolo":"edit");assert.equal(s.modes.availableModes.some(m=>m.id==="yolo"),permission==="full");
  assert.deepEqual(await prompt(a,s.sessionId),{stopReason:"end_turn"});assert.equal(a.updates.filter(u=>u.sessionUpdate==="agent_message_chunk").map(u=>u.content.text).join(""),"Привет 🌍");assert.ok(a.updates.some(u=>u.sessionUpdate==="agent_thought_chunk"));assert.equal(a.updates.filter(u=>u.sessionUpdate.startsWith("tool_call")).length,2);
  await a.request("session/close",{sessionId:s.sessionId});
});
for(const choice of ["once","always","deny"])test(`Permission ${choice} cannot become a permanent grant`,async t=>{const a=start(t,"permission",{CHOICE:choice});const s=await open(a);await prompt(a,s.sessionId);assert.deepEqual(a.permissions[0].options.map(o=>o.kind),["allow_once","reject_once"]);assert.equal(a.updates.at(-1).content.text,choice==="once"?"allow":"deny");});
test("Configuration keeps model identity and forbids permission escalation",async t=>{const a=start(t);const s=await open(a);const id=s.models.currentModelId;let r=await a.request("session/set_config_option",{sessionId:s.sessionId,configId:"effort",value:"max"});assert.equal(r.configOptions.find(o=>o.id==="effort").currentValue,"max");assert.equal(r.configOptions.find(o=>o.id==="model").currentValue,id);await assert.rejects(a.request("session/set_mode",{sessionId:s.sessionId,modeId:"yolo"}),e=>e.code===-32602);await assert.rejects(a.request("session/set_model",{sessionId:s.sessionId,modelId:"other"}),e=>e.code===-32602);});
test("Cancellation finishes an active prompt and notification cancellation works",async t=>{const a=start(t,"wait");const s=await open(a);const p=prompt(a,s.sessionId);await new Promise(r=>setTimeout(r,100));await assert.rejects(prompt(a,s.sessionId),/progress/);await a.request("session/cancel",{sessionId:s.sessionId});assert.equal((await p).stopReason,"cancelled");const next=prompt(a,s.sessionId);await new Promise(r=>setTimeout(r,100));a.notify("session/cancel",{sessionId:s.sessionId});assert.equal((await next).stopReason,"cancelled");});
test("Cold restore only recreates a known-empty session",async t=>{const a=start(t);const s=await open(a);await a.request("session/close",{sessionId:s.sessionId});const r=await a.request("session/load",{sessionId:s.sessionId,cwd:process.cwd(),mcpServers:[]});assert.equal(r.models.currentModelId,s.models.currentModelId);await prompt(a,s.sessionId);await a.request("session/close",{sessionId:s.sessionId});await assert.rejects(a.request("session/load",{sessionId:s.sessionId,cwd:process.cwd(),mcpServers:[]}),/nothing was resent/);});
test("Desktop sessions and another workspace cannot be resumed",async t=>{const a=start(t);await assert.rejects(a.request("session/load",{sessionId:"desktop-task",cwd:process.cwd()}),e=>e.code===-32602);const s=await open(a);await a.request("session/close",{sessionId:s.sessionId});await assert.rejects(a.request("session/load",{sessionId:s.sessionId,cwd:os.tmpdir()}),/workspace/);});
test("Rust resumes a known-empty binding written by the previous JS adapter", async t => {
  const a = start(t);
  const id = `bb-native-${randomUUID()}`;
  const state = prepareSessionState(id, process.cwd(), false, a.env);
  state.markReady();
  const result = await a.request("session/load", {sessionId:id,cwd:process.cwd(),mcpServers:[]});
  assert.ok(result.models.availableModels.length);
});
test("A resumed unfunded Start model reports its name and lets the user switch providers", async t => {
  const agent = start(t);
  const sessionId = `bb-native-${randomUUID()}`;
  const state = prepareSessionState(sessionId, process.cwd(), false, agent.env);
  const stale = {providerId: "account:zai-start-plan", modelId: "GLM-5.3-Flash"};
  state.savePreferences({settings: {mode: {current: "build"}, model: {current: stale}}});
  state.markReady();
  const session = await agent.request("session/load", {sessionId, cwd: process.cwd(), mcpServers: []});
  const staleId = session.models.currentModelId;
  assert.ok(session.models.availableModels.every(m => m.modelId !== staleId));
  const balanceError = /GLM-5\.3-Flash.*Start Plan/;
  await assert.rejects(agent.request("session/set_model", {sessionId, modelId: staleId}), balanceError);
  await assert.rejects(prompt(agent, sessionId), balanceError);
  assert.equal(prepareSessionState(sessionId, process.cwd(), true, agent.env).inputSubmitted, false);
  await agent.request("session/set_model", {sessionId, modelId: session.models.availableModels[0].modelId});
  assert.equal((await prompt(agent, sessionId)).stopReason, "end_turn");
});
test("Concurrent cancellation requests are idempotent", async t => {
  const a = start(t,"wait"); const s = await open(a); const p = prompt(a,s.sessionId);
  await new Promise(r=>setTimeout(r,100));
  assert.deepEqual(await Promise.all([a.request("session/cancel",{sessionId:s.sessionId}),a.request("session/cancel",{sessionId:s.sessionId})]),[{},{}]);
  assert.equal((await p).stopReason,"cancelled");
});
test("Native error contents are redacted",async t=>{const a=start(t,"error");const s=await open(a);await assert.rejects(prompt(a,s.sessionId),e=>e.code===-32000&&!e.message.includes("do-not-leak-fixture-secret"));});
for (const mode of ["quota-event", "quota-rpc"]) {
  test(`Five-hour quota reaches the ACP client via ${mode}`, async t => {
    const agent = start(t, mode);
    const session = await open(agent);
    await assert.rejects(prompt(agent, session.sessionId), error =>
      error.code === -32603 &&
      error.message === "Исчерпан пятичасовой лимит ZCode. Повторите запрос после сброса квоты."
    );
  });
}
for (const [mode, message, expected, code] of [
  ["quota-event", "Insufficient Start Plan balance. Switch models or subscribe to a Coding Plan.", "Недостаточно токенов в Start Plan. Выберите другую модель или переключитесь на Coding Plan.", "1005"],
  ["quota-event", "ZCode account request failed: timeout", "Истекло время ожидания ответа от сервиса аккаунтов ZCode. Проверьте подключение к сети и повторите запрос.", "model_request_failed"],
  ["quota-rpc", "Cannot connect to API: Connect Timeout Error (attempted address: zcode.z.ai:443, timeout: 10000ms)", "Не удалось подключиться к API за отведённое время. Проверьте подключение к сети и повторите запрос.", "model_request_failed"],
  ["quota-event", "[1301][System detected potentially unsafe or sensitive content in input or generation. Please avoid using prompts that may generate sensitive content. Thank you for your cooperation.][test-request-id]", "Z.ai остановил запрос или генерацию ответа по правилам обработки содержимого (код 1301)."],
  ["quota-event", "Today's free usage is used up. It resets at 00:00 UTC, in 9 h 55 min.", "Исчерпана суточная бесплатная квота провайдера. Она обновится в 00:00 UTC. После сброса продолжите в этом чате."],
  ["quota-event", "Today's free usage is used up.", "Исчерпана суточная бесплатная квота провайдера. Продолжите в этом чате после сброса квоты."],
  ["quota-rpc", "MiMo V2.6 Pro is not part of the free tier. Add credits to use every model.", "Выбранная модель недоступна на бесплатном тарифе провайдера. Выберите бесплатную модель или пополните баланс у провайдера."],
  ["quota-event", "TLS validation failed for the provider request.", "Ошибка проверки TLS-сертификата при запросе к провайдеру. Проверьте системные корневые сертификаты, антивирус или прокси.", "MODEL_TLS_VALIDATION_FAILED"],
]) {
  test(`ACP explains provider rejection: ${message}`, async t => {
    const agent = start(t, mode, {
      FAKE_PROVIDER_MESSAGE: message + " sensitive fixture detail",
      ...(code ? { FAKE_PROVIDER_CODE: code } : {}),
    });
    const session = await open(agent);
    await assert.rejects(prompt(agent, session.sessionId), { code: -32603, message: expected });
  });
}
for(const mode of ["malformed","exit"])test(`Native ${mode} fails promptly`,async t=>{const a=start(t,mode);await assert.rejects(open(a),/closed/);});
test("Quota commands do not need Node, start sessions or mix plan sources",()=>{
  const root=fs.mkdtempSync(path.join(os.tmpdir(),"zcode-rust-quotas-"));try{
    const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>!/^ZCODE_/.test(k)));Object.assign(env,{ZCODE_NATIVE_ENTRY:fixture,ZCODE_STORAGE_DIR:root,ZCODE_NODE:"does-not-exist"});
    for(const plan of ["coding","start"]){const data=JSON.parse(execFileSync(binary,["usage","--plan",plan,"--json"],{env,windowsHide:true,encoding:"utf8"}));assert.equal(data.status,"unauthenticated");assert.equal(data.planLabel,plan==="start"?"Start Plan":"Coding Plan");}
    assert.equal(JSON.parse(execFileSync(binary,["account-scope"],{env,encoding:"utf8",windowsHide:true})).scope,"signed-out");
  }finally{assert.equal(path.dirname(root),path.resolve(os.tmpdir()));fs.rmSync(root,{recursive:true,force:true});}
});

test("session/new reports unreadable credentials for plan-only sessions and keeps API providers usable", async t => {
  for (const mode of ["account-only", "normal"]) {
    const a = start(t, mode, { ZCODE_BUILTIN_PROVIDER_CONFIG_FILE: fileURLToPath(new URL("../package.json", import.meta.url)) });
    const storage = path.join(a.root, ".zcode", "v2");
    fs.mkdirSync(storage, { recursive: true });
    fs.writeFileSync(path.join(storage, "credentials.json"), JSON.stringify({ "oauth:active_provider": "enc:unsupported" }));
    if (mode === "account-only") {
      await assert.rejects(open(a), /Invalid or unsupported encrypted ZCode credential/);
    } else {
      assert.ok((await open(a)).models.availableModels.length);
    }
  }
});
