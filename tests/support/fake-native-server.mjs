import fs from "node:fs";
import readline from "node:readline";

const mode = process.env.FAKE_NATIVE_MODE || "normal";
const write = m => process.stdout.write(JSON.stringify(m) + "\n");
const held = [];
const input = readline.createInterface({ input: process.stdin });
let sessionId, eventSeq = 0, pendingPermission;
const model = { providerId: mode === "account-only" ? "account:zai-start-plan" : "fake", modelId: "offline" };
let selectedModel = { ...model, options: { reasoningLevel: "high" } }, selectedMode = "build";
const snapshot = () => ({
  session: { sessionId, mode: selectedMode }, messages: [], runtime: { eventSeq },
  settings: { model: { current: selectedModel, available: [{ ref: model, label: "Offline fixture", reasoning: { levels: [{ value: "low", label: "Low" }, { value: "high", label: "High" }, { value: "max", label: "Max" }], defaultLevel: "high" } }] }, mode: { current: selectedMode }, thoughtLevel: { enabled: false, available: [] } },
});
const event = (type, payload = {}) => write({ method: "session/event", params: { sessionId, seq: ++eventSeq, type, payload } });
const late = mode.startsWith("late-");
let sends = 0;
const marker = name => process.env.ZCODE_DATA_BASE_DIR + "/" + name;
function frame(turnId, type, payload = {}, seq = ++eventSeq) {
  if (process.env.FAKE_NATIVE_TRACE) fs.appendFileSync(process.env.FAKE_NATIVE_TRACE,
    JSON.stringify({sessionId, seq, turnId, type}) + "\n");
  write({method:"session/event", params:{sessionId, seq, turnId, type, payload}});
}
function background(id, source = {}) {
  frame(id, "turn.started", source);
  frame(id, "model.streaming", {kind:"reasoning_delta",delta:"private"});
  frame(id, "model.streaming", {kind:"text_delta",delta:"LA"});
  frame(id, "model.streaming", {kind:"text_delta",delta:"duplicate"}, eventSeq);
  frame(id, "model.streaming", {kind:"text_delta",delta:"TE"});
  frame(id, "turn.completed", {resultType:"success",response:"LATE"});
}
function latePrompt({inputId}) {
  const turn = "fg-" + ++sends;
  if (sends === 2 && mode === "late-race") {
    background("foreign", {inputId:"foreign-input"});
    frame("fg-1","turn.completed",{response:"old"});
    background("independent", {inputSource:"background_task",inputId:"other"});
    const params = {sessionId,turnId:"independent",toolCallId:"tool",requestId:"req",options:[{kind:"allow_once",optionId:"once"}]};
    write({id:"perm",method:"interaction/requestPermission",params});
    write({id:"ask",method:"interaction/requestUserInput",params});
  }
  frame(turn, "turn.started", {inputId});
  if (sends === 2) frame("foreign","turn.completed",{resultType:"cancelled"});
  frame(turn, "turn.completed", {resultType:"success",response:sends === 1 ? "FIRST" : "NEXT"});
  if (sends !== 1 || mode === "late-race") return;
  if (mode === "late-immediate") return background("bg");
  const timer = setInterval(() => {
    if (!fs.existsSync(marker("release-late"))) return;
    clearInterval(timer);
    if (mode === "late-cancel") {
      frame("pending","turn.started",{inputSource:"background_task"});
      frame("pending","model.streaming",{kind:"text_delta",delta:"partial"});
      write({id:"cancel-barrier",method:"interaction/requestPermission",params:{sessionId,turnId:"pending",toolCallId:"late"}});
      return;
    }
    frame("obsolete", "session.closed", {}, 1);
    frame("control", "turn.started", {executionKind:"controlOnly"});
    frame("control", "turn.completed", {response:"hidden"});
    background("bg");
    background("bg"); // new sequence numbers, same turn
    frame("bad", "turn.started");
    frame("bad", "model.streaming", {kind:"text_delta", delta:"partial"});
    frame("bad", "turn.failed");
    frame("stopped","turn.started");
    frame("stopped","turn.completed",{response:"cancelled",resultType:"cancelled"});
    if (mode === "late-fallback") {
      frame("fallback", "turn.started", {inputSource:"background_task",inputVisibility:"model-only",input:"private"});
      frame("fallback", "turn.completed", {response:"FALLBACK",resultType:"success"});
    }
  },10);
}
input.on("line", line => {
  const m = JSON.parse(line);
  if (Object.hasOwn(m, "jsonrpc")) { write({ id: m.id, error: { code: -32600, message: "No jsonrpc field in ZCode Protocol" } }); return; }
  if (!m.method) {
    if (late) {
      fs.writeFileSync(marker(m.id), m.result?.decision ?? m.result?.action ?? "error");
      return;
    }
    if (mode.startsWith("input-")) {
      event("turn.completed", {response: JSON.stringify(m.result ?? m.error), resultType: "success"});
      return;
    }
    if (pendingPermission) { write({ method: "fixture/permission", params: m }); event("turn.completed", { response: m.result?.decision || "error", resultType: "success" }); pendingPermission = false; }
    else write({ method: "fixture/reply", params: m });
    return;
  }
  if (mode === "malformed") { process.stdout.write("not-json\n"); return; }
  if (mode === "oversize") { process.stdout.write("x".repeat(2048)); return; }
  if (mode === "exit") { process.exit(3); }
  if (m.method === "fixture/hang") return;
  if (m.method === "fixture/peer") { write({ id: m.id, result: {} }); write({ id: "peer-1", method: "unknown/interaction", params: {} }); return; }
  if (m.method === "fixture/utf8") {
    const buffer = Buffer.from(JSON.stringify({ id: m.id, result: "Привет 🌍" }) + "\n");
    const split = buffer.indexOf(Buffer.from("П")) + 1;
    process.stdout.write(buffer.subarray(0, split));
    setTimeout(() => process.stdout.write(buffer.subarray(split)), 10);
    return;
  }
  if (m.method === "fixture/reverse") {
    held.push(m);
    if (held.length === 2) for (const request of held.reverse()) write({ id: request.id, result: request.params });
    return;
  }
  if (late && m.method === "session/close") {
    background("after-close");
  }
  if (late && m.method === "session/list") {
    write({id:m.id,result:{sessions:m.params.sessionIds.map(sessionId=>({sessionId}))}});
    return;
  }
  if (late && m.method === "session/resume") {
    sessionId = m.params.sessionId;
    const message = (id,role,text,info={}) => ({info:{id,role,...info}, parts:[{type:"text",text}]});
    const last = message("a2","assistant","LATE");
    write({id:m.id,result:{...snapshot(),messages:[
      message("a1","assistant","FIRST"),
      message("u2","user","private",{visibility:"model-only"}),
      last,last
    ]}});
    return;
  }
  if (m.method === "session/create" || m.method === "session/resume") {
    if (mode === "mcp") {
      const { writeFileSync } = process.getBuiltinModule("node:fs");
      writeFileSync(process.env.ZCODE_DATA_BASE_DIR + "/received.json", JSON.stringify(m.params.mcpServers));
    }
    sessionId = m.params.sessionId;
    selectedMode = m.params.mode || "build";
    if (m.params.model) selectedModel = m.params.model;
    if (process.env.FAKE_NATIVE_DELAY) { setTimeout(() => write({ id: m.id, result: snapshot() }), 80); return; }
    write({ id: m.id, result: snapshot() }); return;
  }
  if (m.method === "session/read") { write({ id: m.id, result: snapshot() }); return; }
  if (m.method === "session/setModel") {
    if (!m.params.model.options?.reasoningLevel) { write({ id: m.id, error: { code: -32603, message: "Reasoning level is required" } }); return; }
    selectedModel = m.params.model; write({ id: m.id, result: snapshot() }); return;
  }
  if (m.method === "session/setMode") { selectedMode = m.params.mode; write({ id: m.id, result: snapshot() }); return; }
  if (m.method === "session/subscribe") { write({ id: m.id, result: { sessionId, eventSeq, events: [] } }); return; }
  if (m.method === "session/send") {
    const quotaError = {
      type: "model_rate_limited",
      message: "do-not-leak-fixture-secret",
      underlyingErrorMessage: process.env.FAKE_PROVIDER_MESSAGE || "Usage limit reached for 5 hour. Your limit will reset at 20:00.",
      attribution: { source: "provider", providerErrorCode: process.env.FAKE_PROVIDER_CODE || "1308", statusCode: 429 },
    };
    if (mode === "quota-rpc") {
      write({ id: m.id, error: { code: -32603, message: "native failure", data: { error: quotaError } } });
      return;
    }
    if (mode === "error") { write({ id: m.id, error: { code: -32000, message: "do-not-leak-fixture-secret" } }); return; }
    write({ id: m.id, result: { accepted: true, sessionId, stateRevision: 1 } });
    if (late) return latePrompt(m.params);
    if (mode.startsWith("input-")) {
      // Each native turn has a fresh identity, including after cancellation.
      const turnId = "turn-" + ++sends;
      write({method:"session/event",params:{sessionId,seq:++eventSeq,type:"turn.started",turnId,payload:{}}});
      const questions = [
        {question:"Which target?", options:[{label:"Local",value:"local",description:"This computer",preview:"preview"}]},
        {question:"Which tests?",multiSelect:true,options:[{label:"Unit",value:"Unit"},{label:"Wire",value:"Wire"}]},
        {question:"Notes?",options:[]},
      ];
      const params = {
        sessionId, requestId:"request-1",toolCallId:"tool-1",turnId:mode==="input-stale"?"old":turnId,
        ...(mode==="input-questions"
          ? {toolName:"AskUserQuestion",schema:{toolName:"AskUserQuestion"},questions,input:{questions}}
          : {toolName:"ExitPlanMode",schema:{interaction:"plan_approval",toolName:"ExitPlanMode"},
             input:{plan:"1. Review\n2. Implement",private:"fixture-only"},questions:[{question:"Review this implementation plan."}]})
      };
      if (mode==="input-unknown") params.schema.interaction="mcp_elicitation";
      for (const id of ["server-1","server-2"]) write({id,method:"interaction/requestUserInput",params});
      return;
    }
    if (mode === "echo-input") {
      event("turn.completed", { response: m.params.content, resultType: "success" });
      return;
    }
    if (mode === "quota-event") {
      event("turn.failed", { error: quotaError, inputId: m.params.inputId, turnPhase: "model" });
      return;
    }
    if (mode === "wait") return;
    if (mode === "tool-cards") {
      for (const [id, name, input, result] of [
        ["bash", "Bash", { command: "echo first && echo second" }, { success: true, content: "first\nsecond\n" }],
        ["read", "Read", { file_path: "report.txt" }, { success: true, content: "1\tbefore\n2\tafter" }],
        ["edit", "Edit", { file_path: "report.txt" }, { success: true, display: { kind: "file_diff", filePath: "report.txt", structuredPatch: [{ lines: [" same", "-old", "+new"] }] } }],
        ["failure", "Bash", { command: "exit 2" }, { success: false, content: "failure" }],
      ]) {
        event("model.streaming", { kind: "tool_call", toolCallId: id, toolName: name, input });
        event("tool.updated", { kind: "scheduled", toolCallId: id, toolName: name, inputOmitted: true, inputRef: "model_stream" });
        event("tool.updated", { kind: "result", toolCallId: id, result });
      }
      event("turn.completed", { response: "done", resultType: "success" });
      return;
    }
    if (mode === "permission") {
      pendingPermission = true;
      write({ id: "approval", method: "interaction/requestPermission", params: { sessionId, toolCallId: "tool1", toolName: "write", input: { path: "x" }, options: [
        { optionId: "once", name: "Allow once", kind: "allow_once" }, { optionId: "always", name: "Always", kind: "allow_always" }, { optionId: "deny", name: "Deny", kind: "deny" },
      ] } }); return;
    }
    event("message.upserted", { type: "user", content: "must not be echoed as assistant" });
    event("model.streaming", { kind: "reasoning_delta", delta: "Thinking" });
    event("model.streaming", { kind: "text_delta", delta: "Привет" });
    event("model.streaming", { kind: "text_delta", delta: " 🌍" });
    event("tool.updated", { kind: "scheduled", toolCallId: "t1", toolName: "read", input: { path: "AGENTS.md" } });
    event("tool.updated", { kind: "result", toolCallId: "t1", result: { content: "ok" } });
    event("turn.completed", { response: "Привет 🌍", resultType: "success" }); return;
  }
  if (mode === "late-cancel" && m.method === "session/stop") {
    frame("pending","turn.completed",{response:"after stop",resultType:"success"});
    frame("pending","turn.started",{});
    frame("pending","turn.completed",{response:"after stop",resultType:"success"});
    fs.writeFileSync(marker("stopped"),"yes");
  }
  if (m.method === "session/stop") { event("turn.completed", { response: "", resultType: "cancelled" }); }
  write({ id: m.id, result: m.params });
});
input.on("close", () => process.exit(0));
