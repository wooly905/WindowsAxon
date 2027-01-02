import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { mkdir, mkdtemp, readFile, readdir, realpath, rm, stat, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { basename, isAbsolute, join, relative, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const [mode, appExe, hubExe] = process.argv.slice(2);
assert.ok(["CentralServer", "PeerToPeer", "Raft"].includes(mode) && appExe && hubExe,
  "Usage: node mesh-transfer.mjs <CentralServer|PeerToPeer|Raft> <app.exe> <hub.exe>");
const tempRoot = await realpath(tmpdir());
const scratch = await mkdtemp(join(tempRoot, "octopus-ab-transfer-"));
const testId = randomUUID().replaceAll("-", "").slice(0, 10);
const names = ["TestComputerA-" + testId, "TestComputerB-" + testId];
const target = "Octopus/test-file-ab/" + randomUUID();
const secret = randomUUID().replaceAll("-", "");
const toolRequests = new Map();
const outputs = new Map();
const processes = [];
const sockets = [];
let credentialCreated = false;
let modelFailure;
const server = createServer(async (req, res) => {
  try {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const message = JSON.parse(Buffer.concat(chunks)).messages.at(-1);
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    if (message.role === "tool") {
      outputs.set(message.tool_call_id, message.content);
      event({ content: "Tool finished." }, "stop");
    } else if (message.content === "Check remote conversation") {
      assert.equal(req.url, "/b/v1/chat/completions");
      event({ content: "Reply from the second desktop." }, "stop");
    } else {
      const task = toolRequests.get(message.content);
      assert.ok(task, "Only declared fixture cases are allowed");
      const id = "tool-" + randomUUID();
      task.resultId = id;
      event({ tool_calls: [{
        index: 0, id, type: "function", function: {
          name: task.name,
          arguments: JSON.stringify(task.args)
        }
      }] }, "tool_calls");
    }
    res.end("data: [DONE]\n\n");

    function event(delta, finish_reason) {
      res.write("data: " + JSON.stringify({ choices: [{ delta, finish_reason }] }) + "\n\n");
    }
  } catch (error) {
    modelFailure = error;
    res.destroy();
  }
});

async function waitFor(probe, what, timeout = 20000) {
  const end = Date.now() + timeout;
  let cause;
  while (Date.now() < end) {
    if (modelFailure) throw modelFailure;
    try {
      const value = await probe();
      if (value) return value;
    } catch (error) { cause = error; }
    await delay(75);
  }
  throw new Error("Timed out waiting for " + what, { cause });
}

function start(executable, args, options = {}) {
  const child = spawn(executable, args, { windowsHide: true, stdio: ["ignore", "pipe", "pipe"], ...options });
  const proc = { child, stdout: "", stderr: "" };
  processes.push(proc);
  child.stdout.on("data", (data) => { proc.stdout += data; });
  child.stderr.on("data", (data) => { proc.stderr += data; });
  child.on("error", (error) => { proc.stderr += error.message; });
  return proc;
}

async function launchDesktop(dir, mesh, modelUrl) {
  await mkdir(dir, { recursive: true });
  await writeFile(join(dir, "settings.json"), JSON.stringify({
    Models: {
      Endpoints: { fixture: { BaseUrl: modelUrl, Api: "ChatCompletions" } },
      Chat: { Endpoint: "fixture", Model: "fixture", StepMode: "Native", Thinking: false, ApprovalLevel: "Read", Mesh: mesh }
    }
  }));
  const app = start(appExe, ["--data-dir", dir], {
    env: {
      ...process.env,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-address=127.0.0.1 --remote-debugging-port=0"
    }
  });
  app.desktop = true;
  const portFile = join(dir, "tauri-webview", "EBWebView", "DevToolsActivePort");
  const page = await waitFor(async () => {
    const [port] = (await readFile(portFile, "utf8")).split(/\r?\n/);
    const pages = await (await fetch("http://127.0.0.1:" + port + "/json/list")).json();
    return pages.find((entry) => entry.type === "page" && entry.url.includes("tauri.localhost"));
  }, mesh.NodeName + " WebView");
  const socket = new WebSocket(page.webSocketDebuggerUrl);
  sockets.push(socket);
  await new Promise((done, fail) => {
    socket.addEventListener("open", done, { once: true });
    socket.addEventListener("error", fail, { once: true });
  });
  let serial = 0;
  const pending = new Map();
  socket.addEventListener("message", ({ data }) => {
    const reply = JSON.parse(data);
    pending.get(reply.id)?.(reply);
  });
  app.evaluate = async (expression) => {
    const id = ++serial;
    let timer;
    try {
      const reply = await new Promise((done, fail) => {
        pending.set(id, done);
        timer = setTimeout(() => fail(new Error("WebView evaluation timed out.")), 5000);
        socket.send(JSON.stringify({ id, method: "Runtime.evaluate", params: { expression, returnByValue: true, awaitPromise: true } }));
      });
      if (reply.error || reply.result.exceptionDetails) {
        throw new Error(reply.error?.message ?? reply.result.exceptionDetails.text);
      }
      return reply.result.result.value;
    } finally {
      clearTimeout(timer);
      pending.delete(id);
    }
  };
  await waitFor(() => app.evaluate("document.getElementById('current-model')?.textContent === 'fixture'"), mesh.NodeName + " settings loaded");
  return app;
}

const sha = (bytes) => createHash("sha256").update(bytes).digest("hex");
const fixture = Buffer.alloc(17 * 1024 * 1024 + 13);
for (let i = 0; i < fixture.length; i++) fixture[i] = i % 251;
const small = Buffer.from("Octopus file transfer test\n繁體中文\n", "utf8");

const status = (app) => app.evaluate("window.__TAURI__.core.invoke('mesh_status')");
const send = (app, text) => app.evaluate("document.getElementById('prompt').value = "
  + JSON.stringify(text) + "; document.getElementById('send').click()");
const idle = (app) => app.evaluate("document.getElementById('stop-chat').hidden");
const click = (app, selector) => app.evaluate("document.querySelector(" + JSON.stringify(selector) + ").click()");

try {
  execFileSync("cmdkey.exe", ["/generic:" + target, "/user:Octopus", "/pass:" + secret], { windowsHide: true, stdio: "ignore" });
  credentialCreated = true;
  await new Promise((done, fail) => { server.once("error", fail); server.listen(0, "127.0.0.1", done); });
  const modelUrl = "http://127.0.0.1:" + server.address().port;
  const options = { Mode: mode === "Raft" ? "PeerToPeer" : mode };
  if (mode === "CentralServer") {
    const hub = start(hubExe, ["--listen", "127.0.0.1:0", "--known-nodes", join(scratch, "known-nodes.json")], {
      env: { ...process.env, Hub__Token: secret, Hub__Files__Path: join(scratch, "hub-files") }
    });
    const port = await waitFor(() => hub.stdout.match(/Listening on 127\.0\.0\.1:(\d+)/)?.[1], "Octopus Hub startup");
    await waitFor(async () => (await fetch("http://127.0.0.1:" + port + "/health")).ok, "Octopus Hub health");
    Object.assign(options, { HubUrl: "ws://127.0.0.1:" + port + "/ws", Token: "credential:" + target });
  } else {
    options.PairKey = "credential:" + target;
  }

  const dirA = join(scratch, "A");
  const dirB = join(scratch, "B");
  const networking = (name) => ({
    ...options,
    NodeName: name,
    ...(mode === "Raft" ? { Consensus: { ClusterId: "octopus-" + testId, VoterId: name, Voters: names } } : {})
  });
  const [a, b] = await Promise.all([
    launchDesktop(dirA, networking(names[0]), modelUrl + "/a/v1"),
    launchDesktop(dirB, networking(names[1]), modelUrl + "/b/v1")
  ]);
  for (const [app, peerName] of [[a, names[1]], [b, names[0]]]) {
    const advertised = await waitFor(async () => {
      const view = await status(app);
      return view.connected && view.peers.find((peer) => peer.displayName === peerName);
    }, peerName + " advertised");
    assert.ok(advertised.services.includes("file.transfer.segments"));
    if (mode === "CentralServer") assert.ok(advertised.services.includes("mesh.binary-streams"));
  }

  const inbox = join(dirB, "received");
  await mkdir(inbox, { recursive: true });
  const largeName = "transfer-large.bin";
  const existing = join(inbox, largeName);
  await writeFile(existing, "existing receiver file");
  const installedInput = join(dirA, largeName);
  await writeFile(installedInput, fixture);
  const smallInput = join(dirA, "transfer-small.txt");
  await writeFile(smallInput, small);

  async function runTool(app, name, args, choice = "allow", whilePending) {
    const tag = "fixture-" + randomUUID();
    const task = { name, args };
    toolRequests.set(tag, task);
    await send(app, tag);
    if (choice) {
      await waitFor(() => app.evaluate("!document.getElementById('approval').hidden"
        + " && document.getElementById('approval-name').textContent === " + JSON.stringify(name)), name + " approval");
      const submitted = JSON.parse(await app.evaluate("document.getElementById('approval-arguments').textContent"));
      assert.deepEqual(submitted, args);
      if (whilePending) await whilePending();
      await click(app, "[data-choice=" + choice + "]");
    }
    const result = await waitFor(() => outputs.get(task.resultId), name + " tool result", 55000);
    await waitFor(() => idle(app), name + " app completion");
    return result;
  }

  const sendFile = (path, choice, whilePending) =>
    runTool(a, "mesh_send_file", { targetNode: names[1], sourcePath: path }, choice, whilePending);
  const denied = await sendFile(smallInput, "deny", async () => {
    await waitFor(() => a.evaluate("document.getElementById('online-computer-list').textContent.includes("
      + JSON.stringify(names[1]) + ")"), "second desktop in sidebar");
    await a.evaluate("Array.from(document.querySelectorAll('#online-computer-list button'))"
      + ".find((button) => button.textContent === " + JSON.stringify(names[1]) + ").click()");
    await send(a, "Check remote conversation");
    await waitFor(() => a.evaluate("document.querySelector('#conversation .answer')?.textContent.includes('Reply from the second desktop.')"),
      "reply while the original approval is pending");
    await waitFor(() => idle(a), "remote conversation complete");
    await click(a, '#online-computer-list button[data-peer-key=""]');
    assert.equal(await a.evaluate("document.getElementById('approval').hidden"), false);
  });
  assert.match(denied, /denied/i);
  assert.deepEqual(await readdir(inbox), [largeName]);
  console.log("PASS " + mode + " deny blocks delivery");

  for (const [path, bytes] of [[smallInput, small], [installedInput, fixture]]) {
    const receipt = JSON.parse(await sendFile(path));
    assert.equal(receipt.targetNode, names[1]);
    assert.equal(receipt.fileName, basename(path));
    assert.equal(receipt.bytesTransferred, bytes.length);
    assert.equal(receipt.sha256, sha(bytes));
    assert.match(receipt.traceId, /^[0-9a-f]{32}$/);
    assert.equal(resolve(receipt.savedPath, "..").toLowerCase(), resolve(inbox).toLowerCase());
    assert.equal((await stat(receipt.savedPath)).size, bytes.length);
    assert.deepEqual(await readFile(receipt.savedPath), bytes);
    assert.equal(await readFile(existing, "utf8"), "existing receiver file");
    assert.equal((await readdir(inbox)).some((file) => file.endsWith(".part")), false);
    console.log(JSON.stringify({ result: "PASS", mode, from: "A", to: "B", file: basename(path), bytes: bytes.length,
      sha256: receipt.sha256, savedAs: basename(receipt.savedPath), traceId: receipt.traceId }));
  }

  const artifacts = join(dirB, "artifacts-received");
  await mkdir(artifacts);
  const published = JSON.parse(await runTool(a, "mesh_artifact_publish", { sourcePath: smallInput }));
  const artifact = JSON.parse(await runTool(b, "mesh_artifact_fetch",
    { handleUri: published.handle, destinationPath: join(artifacts, "fetched.txt") }));
  assert.equal(artifact.sha256, sha(small));
  assert.deepEqual(await readFile(artifact.savedPath), small);

  if (mode === "CentralServer") {
    const uploaded = JSON.parse(await runTool(a, "hub_file_upload", { sourcePath: installedInput }));
    const listed = JSON.parse(await runTool(b, "hub_file_list", {}, null));
    assert.ok(listed.files.some((file) => file.id === uploaded.id));
    const downloads = join(dirB, "hub-received");
    await mkdir(downloads);
    const downloaded = JSON.parse(await runTool(b, "hub_file_download",
      { fileId: uploaded.id, destinationFolder: downloads }));
    assert.deepEqual(await readFile(downloaded.savedPath), fixture);
    assert.equal(JSON.parse(await runTool(a, "hub_file_delete", { fileId: uploaded.id })).deleted, true);
    assert.equal(JSON.parse(await runTool(b, "hub_file_list", {}, null)).count, 0);
  } else if (mode === "Raft") {
    await waitFor(async () => {
      const leader = (await status(a)).raft?.leaderId;
      return names.includes(leader) && (await status(b)).raft?.leaderId === leader;
    }, "Raft leader on both desktops");
    const value = { source: "Octopus test" };
    const result = JSON.parse(await runTool(a, "result_publish_latest", { resultJson: JSON.stringify(value) }));
    assert.equal(result.success, true);
    assert.deepEqual(JSON.parse(await runTool(b, "result_get_latest", {})), value);
  }
} catch (error) {
  for (const proc of processes) {
    if (proc.stderr) console.error(proc.stderr.replaceAll(secret, "[test credential]"));
  }
  throw error;
} finally {
  sockets.forEach((socket) => socket.close());
  for (const proc of processes.filter((entry) => entry.desktop)) {
    const child = proc.child;
    if (child.pid && child.exitCode === null && child.signalCode === null) {
      try {
        execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command",
          "(Get-Process -Id " + child.pid + ").CloseMainWindow() | Out-Null"],
          { windowsHide: true, stdio: "ignore", timeout: 5000 });
        await waitFor(() => child.exitCode !== null || child.signalCode !== null, "desktop close", 5000);
      } catch {}
    }
  }
  for (const { child } of processes) {
    if (child.pid && child.exitCode === null && child.signalCode === null) {
      const exited = new Promise((done) => child.once("exit", done));
      child.kill();
      await exited;
    }
  }
  server.closeAllConnections();
  server.close();
  if (credentialCreated) {
    execFileSync("cmdkey.exe", ["/delete:" + target], { windowsHide: true, stdio: "ignore" });
  }
  const within = relative(tempRoot, await realpath(scratch));
  assert.match(within, /^octopus-ab-transfer-[a-z0-9]+$/i);
  assert.equal(isAbsolute(within), false);
  await rm(scratch, { recursive: true, force: true, maxRetries: 12, retryDelay: 100 });
}
