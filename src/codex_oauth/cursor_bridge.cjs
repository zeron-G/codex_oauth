/* One SDK run per process. stdin/stdout carry private JSON lines to the calling host. */
const { createRequire } = require("node:module");
const { createInterface } = require("node:readline");
const { mkdtemp, rm } = require("node:fs/promises");
const { tmpdir, homedir } = require("node:os");
const { join, resolve } = require("node:path");
const { randomUUID } = require("node:crypto");

const emit = (event) => process.stdout.write(JSON.stringify(event) + "\n");
const pending = new Map();
let run, agent, dir, stopping = false;

async function stop(code) {
  if (stopping) return;
  stopping = true;
  for (const { reject } of pending.values()) reject(new Error("Host closed"));
  pending.clear();
  try {
    if (run?.status === "running") await run.cancel();
    await agent?.close();
  } finally {
    if (dir) await rm(dir, { recursive: true, force: true });
    process.stdout.write("", () => process.exit(code));
  }
}

async function start(req) {
  const sdkDir = process.env.CODEX_OAUTH_CURSOR_SDK_DIR || join(process.env.LOCALAPPDATA || join(homedir(), ".local", "share"), "codex-oauth", "cursor-sdk");
  let sdk;
  try {
    sdk = createRequire(join(resolve(sdkDir), "package.json"))("@cursor/sdk");
  } catch {
    throw new Error("sdk_unavailable");
  }
  if (req.action === "login") {
    await sdk.Cursor.auth.login();
    emit({type: "done", content: "Cursor login completed."});
    return;
  }
  if ((await sdk.Cursor.auth.status()).status !== "logged-in") throw new Error("login_required");
  if (req.action === "models") {
    emit({type: "models", data: (await sdk.Cursor.models.list()).map(({id}) => ({id}))});
    return;
  }
  const customTools = Object.create(null);
  for (const {function: fn} of req.tools) {
    customTools[fn.name] = {
      description: fn.description || fn.name,
      inputSchema: fn.parameters || {type: "object", properties: {}},
      execute(args) {
        const id = randomUUID();
        return new Promise((resolve, reject) => {
          pending.set(id, {resolve, reject});
          emit({type: "tool", id, name: fn.name, arguments: JSON.stringify(args)});
        });
      },
    };
  }
  dir = await mkdtemp(join(tmpdir(), "codex-oauth-cursor-"));
  agent = await sdk.Agent.create({
    model: {id: req.model},
    tools: req.tools.length ? ["mcp"] : [],
    local: {cwd: dir, customTools, settingSources: []},
    ...(req.system ? {systemPrompt: req.system} : {}),
  });
  run = await agent.send(req.prompt);
  for await (const event of run.stream()) {
    if (event.type === "assistant") {
      for (const part of event.message.content) {
        if (part.type === "text" && part.text) emit({type: "text", delta: part.text});
      }
    }
  }
  const result = await run.wait();
  if (result.status !== "finished") throw new Error("run_failed");
  emit({type: "done", content: result.result || "", model: result.model?.id || req.model,
        usage: result.usage && {input_tokens: result.usage.inputTokens, output_tokens: result.usage.outputTokens,
                                total_tokens: result.usage.totalTokens}});
}

const input = createInterface({input: process.stdin, crlfDelay: Infinity});
let started = false;
input.on("line", (line) => {
  try {
    const req = JSON.parse(line);
    if (!started) {
      started = true;
      start(req).catch((err) => {
        const known = ["sdk_unavailable", "login_required", "run_failed"];
        emit({type: "error", code: known.includes(err.message) ? err.message : "sdk_error"});
      }).finally(() => stop(0));
    } else {
      const call = pending.get(req.id);
      if (!call) throw new Error("Unknown tool result");
      pending.delete(req.id);
      call.resolve(req.content);
    }
  } catch {
    emit({type: "error", code: "protocol_error"});
    void stop(1);
  }
});
input.on("close", () => void stop(0));
