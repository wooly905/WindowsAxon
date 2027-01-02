import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const options = process.argv.slice(2);
const exe = resolve(options.find((option) => !option.startsWith("--")) ?? "target/debug/octopus-app.exe");
const profile = await mkdtemp(join(tmpdir(), "octopus-app-smoke-"));
const verifyDesktopExtras = options.includes("--desktop-extras");
const modelEndpoint = verifyDesktopExtras ? "desktop" : "local";
const backupUrl = "https://backup.example.invalid/v1";
const settings = join(profile, "settings.json");
const denied = join(profile, "denied");
const approved = join(profile, "approved");
const textFile = join(profile, "large.txt");
const fileText = "Large tool output.\n".repeat(600);
const toolRequests = {
  calc: { name: "calc_evaluate", arguments: { expression: "6 * 7" } },
  read: { name: "fs_read_text", arguments: { path: textFile } },
  deny: { name: "fs_create_dir", arguments: { path: denied } },
  allow: { name: "fs_create_dir", arguments: { path: approved } },
  stop: { name: "fs_create_dir", arguments: { path: denied } }
};
const requests = [];
const managedCredentials = new Set();
let lastAuthorization;
let finishStream;
const server = createServer(async (req, res) => {
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const request = JSON.parse(Buffer.concat(chunks));
  lastAuthorization = req.headers.authorization;
  requests.push(request);
  const messages = request.messages;
  const current = messages.at(-1);
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  const event = (delta, finish_reason = null) => {
    res.write("data: " + JSON.stringify({ choices: [{ delta, finish_reason }] }) + "\n\n");
  };
  if (current.role === "tool") {
    const summary = current.content === fileText ? "Read complete." : current.content;
    event({ content: "Tool result: **" + summary + "**" }, "stop");
  } else if (Object.hasOwn(toolRequests, current.content)) {
    const { name, arguments: args } = toolRequests[current.content];
    event({ tool_calls: [{ index: 0, id: "tool-" + requests.length, type: "function",
      function: { name, arguments: JSON.stringify(args) } }] }, "tool_calls");
  } else {
    event({ content: "# Live answer\n\n" });
    await new Promise((resolve) => { finishStream = resolve; });
    event({ content: "**Done**\n\n```text\n繁體中文\n  indented\n```\n\n<script>globalThis.injected = true</script>" }, "stop");
  }
  res.end("data: [DONE]\n\n");
});

async function waitFor(fn, label) {
  const deadline = Date.now() + 20_000;
  let error;
  while (Date.now() < deadline) {
    try {
      const value = await fn();
      if (value) return value;
    } catch (caught) {
      error = caught;
    }
    await delay(60);
  }
  throw new Error("Timed out waiting for " + label, { cause: error });
}

let child;
let socket;
let appLog = "";
try {
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  await writeFile(textFile, fileText);
  await writeFile(settings, JSON.stringify({
    LegacyValue: { preserved: true },
    Models: {
      Endpoints: {
        [modelEndpoint]: { BaseUrl: "http://127.0.0.1:" + port + "/v1", Api: "ChatCompletions" },
        backup: { BaseUrl: backupUrl }
      },
      Chat: { Endpoint: modelEndpoint, Model: "fixture", StepMode: "Native", Thinking: false, ApprovalLevel: "Read" }
    }
  }));
  child = spawn(exe, ["--data-dir", profile], {
    env: {
      ...process.env,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-address=127.0.0.1 --remote-debugging-port=0"
    },
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"]
  });
  child.on("error", (error) => { appLog += error.message; });
  child.stderr.on("data", (bytes) => { appLog += bytes; });
  const portFile = join(profile, "tauri-webview", "EBWebView", "DevToolsActivePort");
  const target = await waitFor(async () => {
    const [port] = (await readFile(portFile, "utf8")).split(/\r?\n/);
    const response = await fetch("http://127.0.0.1:" + port + "/json/list");
    return (await response.json()).find((page) => page.type === "page" && page.url.includes("tauri.localhost"));
  }, "the Octopus WebView");
  socket = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", reject, { once: true });
  });
  let serial = 0;
  const calls = new Map();
  socket.addEventListener("message", ({ data }) => {
    const message = JSON.parse(data);
    if (calls.has(message.id)) calls.get(message.id)(message);
  });
  async function evaluate(expression) {
    const id = ++serial;
    let timer;
    try {
      const reply = await new Promise((resolve, reject) => {
        calls.set(id, resolve);
        timer = setTimeout(() => reject(new Error("WebView evaluation timed out")), 6000);
        socket.send(JSON.stringify({
          id, method: "Runtime.evaluate", params: { expression, returnByValue: true, awaitPromise: true }
        }));
      });
      if (reply.error || reply.result.exceptionDetails) {
        throw new Error(JSON.stringify(reply.error ?? reply.result.exceptionDetails));
      }
      return reply.result.result.value;
    } finally {
      clearTimeout(timer);
      calls.delete(id);
    }
  }
  const click = (selector) => evaluate("document.querySelector(" + JSON.stringify(selector) + ").click()");
  const ui = (code, label) => waitFor(() => evaluate(code), label);
  const copyText = async (selector) => {
    await evaluate("globalThis.copiedText = null");
    await click(selector);
    return ui("globalThis.copiedText", "copied conversation text");
  };
  const setField = (id, value) => evaluate("document.getElementById(" + JSON.stringify(id) + ").value = " + JSON.stringify(value));
  async function trackSavedKey(select, label) {
    return waitFor(async () => {
      const saved = JSON.parse(await readFile(settings, "utf8"));
      const reference = select(saved.Models);
      if (!/^credential:WindowsAxon\/rust-desktop\/[a-f\d]{32}$/.test(reference ?? "")) return false;
      managedCredentials.add(reference.slice("credential:".length));
      return reference;
    }, label);
  }
  const send = (text) => evaluate(
    "document.getElementById('prompt').value = " + JSON.stringify(text) + "; document.getElementById('send').click()"
  );
  const done = () => ui("document.getElementById('stop-chat').hidden", "the completed response");
  const approve = async (choice) => {
    await ui("!document.getElementById('approval').hidden", "the approval prompt");
    assert.equal(await evaluate("document.getElementById('approval-name').textContent"), "fs_create_dir");
    await click("[data-choice=" + choice + "]");
    await done();
  };
  await ui("document.getElementById('current-model').textContent.includes('fixture')", "settings loaded");
  assert.equal(await evaluate("document.title"), "Octopus");
  assert.equal(await evaluate("document.querySelector('.brand-name').textContent"), "Octopus");
  assert.equal(await evaluate("document.getElementById('prompt').placeholder"), "Message Octopus");
  assert.equal(await evaluate("document.getElementById('current-model').textContent"), "fixture");
  assert.equal(await evaluate("isSecureContext && typeof navigator.clipboard.writeText === 'function'"), true);
  assert.equal(await evaluate("document.getElementById('copy-conversation').disabled"), true);
  await evaluate(`Object.defineProperty(navigator.clipboard, "writeText", {
    value: async (text) => { globalThis.copiedText = text; }
  })`);
  await send("hello");
  await ui("document.querySelector('.answer.streaming')?.textContent.includes('Live answer')", "streamed text");
  finishStream();
  await done();
  assert.equal(await evaluate("document.querySelector('.answer h1').textContent"), "Live answer");
  assert.equal(await evaluate("document.querySelector('.answer strong').textContent"), "Done");
  assert.equal(await evaluate("document.querySelector('.answer script') === null"), true);

  await send("calc");
  await done();
  assert.equal(requests.at(-1).messages.at(-1).content, "42.0");
  assert.ok(requests.at(-1).messages.some((message) => message.content === "hello"));
  assert.equal(await evaluate("document.querySelector('.tool pre').textContent"), "42.0");
  assert.equal(await evaluate(`(() => {
    const turn = document.querySelector("#conversation .turn:last-child");
    const request = turn.querySelector(".user-message").getBoundingClientRect();
    const requestCopy = turn.querySelector(".copy-request").getBoundingClientRect();
    const answer = turn.querySelector(".answer").getBoundingClientRect();
    const responseCopy = turn.querySelector(".copy-response").getBoundingClientRect();
    const copy = document.getElementById("copy-conversation").getBoundingClientRect();
    const model = document.getElementById("current-model").getBoundingClientRect();
    return Math.abs(requestCopy.right - request.right) < 1 && requestCopy.top >= request.bottom
      && Math.abs(responseCopy.left - answer.left) < 1 && responseCopy.top >= answer.bottom
      && Math.abs(copy.top + copy.height / 2 - model.top - model.height / 2) < 1;
  })()`), true);
  const copyGlyph = (selector) => evaluate("getComputedStyle(document.querySelector("
    + JSON.stringify(selector + " .icon") + "), '::before').content");
  assert.equal(await copyGlyph("#copy-conversation"), JSON.stringify("\uE8C8"));
  const requestCopy = "#conversation .turn:last-child .copy-request";
  const responseCopy = "#conversation .turn:last-child .copy-response";
  assert.equal(await copyGlyph(requestCopy), JSON.stringify("\uE8C8"));
  assert.equal(await copyGlyph(responseCopy), JSON.stringify("\uE8C8"));
  assert.equal(await copyText(requestCopy), "calc");
  assert.equal(await evaluate("document.getElementById('clipboard-status').textContent"), "Copied to clipboard.");
  assert.equal(await copyGlyph(requestCopy), JSON.stringify("\uE73E"));
  assert.equal(await copyGlyph(responseCopy), JSON.stringify("\uE8C8"));
  assert.equal(await copyText(responseCopy), "Tool result: 42.0");
  assert.equal(await copyGlyph(responseCopy), JSON.stringify("\uE73E"));
  const transcript = await copyText("#copy-conversation");
  assert.match(transcript, /^You:\nhello\n\nOctopus:\nLive answer/);
  assert.ok(transcript.includes("繁體中文\n  indented"));
  assert.ok(transcript.endsWith("You:\ncalc\n\nOctopus:\nTool result: 42.0"));
  console.log("PASS: separate request and response copy icons and the entire local conversation");

  await send("read");
  await done();
  assert.equal(requests.at(-1).messages.at(-1).content, fileText);
  assert.equal(await evaluate("Array.from(document.querySelectorAll('.tool pre')).at(-1).textContent"), fileText);

  await send("deny");
  await approve("deny");
  assert.equal(existsSync(denied), false);
  assert.match(requests.at(-1).messages.at(-1).content, /denied/);
  await send("allow");
  await approve("allow");
  assert.equal(existsSync(approved), true);
  assert.match(requests.at(-1).messages.at(-1).content, /Created directory/);

  await send("stop");
  await ui("!document.getElementById('approval').hidden", "the pending approval");
  await click("#stop-chat");
  await done();
  assert.equal(existsSync(denied), false);
  assert.equal(await evaluate("document.getElementById('approval').hidden"), true);

  async function invokeTool(prompt, name, args, choice = "allow") {
    toolRequests[prompt] = { name, arguments: args };
    await send(prompt);
    if (choice) {
      await ui(`!document.getElementById('approval').hidden && document.getElementById('approval-name').textContent === ${JSON.stringify(name)}`,
        name + " approval");
      await click("[data-choice=" + choice + "]");
    }
    await done();
    return requests.at(-1).messages.at(-1).content;
  }
  if (verifyDesktopExtras) {
    await click("[data-view=history]");
    await ui("document.getElementById('history-turns').textContent.includes('42')", "persisted tool answer in chat history").catch(async (error) => {
      const persisted = await evaluate("document.getElementById('history-turns').textContent");
      throw new Error(error.message + ": " + persisted.slice(0, 600));
    });
    assert.equal(await copyText("#history-turns .turn:first-child .copy-request"), "hello");
    assert.match(await copyText("#history-turns .turn:first-child .copy-response"), /^Live answer/);
    console.log("PASS: copy a saved request and response separately from History");
    await click("[data-view=settings]");
    await click("[data-settings=skills]");
    await ui("document.getElementById('skill-select').options.length > 0", "Skills page");
    const skillText = "---\nname: smoke-workflow\ndescription: Test workflow\n---\nApply the smoke workflow.";
    await evaluate(`document.getElementById('skill-name').value = 'smoke-workflow';
      document.getElementById('skill-source').value = ${JSON.stringify(skillText)}`);
    await click("#skill-save");
    await ui("document.getElementById('skill-select').value === 'smoke-workflow'", "personal skill saved");
    assert.equal(await readFile(join(profile, "skills", "smoke-workflow", "SKILL.md"), "utf8"), skillText);
    await click("#new-chat");
    await ui("!document.querySelector('#conversation .turn') && !document.getElementById('send').disabled",
      "local chat ready after reset");
    toolRequests["read-smoke-skill"] = { name: "load_skill", arguments: { skillName: "smoke-workflow" } };
    const skillContent = await invokeTool("read-smoke-skill", "load_skill", { skillName: "smoke-workflow" }, null);
    assert.match(skillContent, /Apply the smoke workflow/);
    await click("[data-view=settings]");
    await click("[data-settings=mcp]");
    await click("#mcp-new");
    const server = { Name: "disabled-fixture", Url: "http://127.0.0.1:1/mcp", Enabled: false, LegacyField: 42 };
    await evaluate(`document.getElementById('mcp-json').value = ${JSON.stringify(JSON.stringify(server))}`);
    await click("#save-settings");
    await waitFor(async () => JSON.parse(await readFile(settings)).Models.Chat.McpServers.some((entry) => entry.LegacyField === 42),
      "new MCP server saved with unknown field");
    await ui("document.getElementById('mcp-server').selectedIndex === 0", "MCP refreshed");
    await click("#mcp-remove");
    await click("#save-settings");
    await waitFor(async () => JSON.parse(await readFile(settings)).Models.Chat.McpServers.length === 0, "MCP server removed");
    await ui("!document.getElementById('save-settings').disabled", "MCP settings reloaded");
    console.log("PASS: persisted chat history, personal skill editing and loading, and MCP management");

    await click("[data-settings=models]");
    const apiKey = "test-api-" + randomUUID();
    const editedUrl = "http://127.0.0.1:" + port + "/edited-v1";
    assert.equal(await evaluate("document.querySelector('#models #endpoint, #models #endpoint-list') === null"), true);
    assert.equal(await evaluate("document.getElementById('api-key').type"), "password");
    await setField("base-url", editedUrl);
    await setField("model", "fixture-updated");
    await setField("api-key", apiKey);
    await click("#save-settings");
    const savedKey = await trackSavedKey((models) => models.Endpoints[modelEndpoint].ApiKey, "saved API key");
    await ui("document.getElementById('api-key').value === ''", "masked saved API key");
    const saved = JSON.parse(await readFile(settings, "utf8")).Models;
    assert.equal(saved.Chat.Endpoint, modelEndpoint);
    assert.equal(saved.Chat.Model, "fixture-updated");
    assert.equal(saved.Endpoints[modelEndpoint].BaseUrl, editedUrl);
    assert.equal(saved.Endpoints.backup.BaseUrl, backupUrl);
    assert.equal(await evaluate("window.__TAURI__.core.invoke('load_settings').then(({settings, credentials}) => !settings.Models.Endpoints.desktop.ApiKey && credentials.apiKeys.includes('desktop'))"), true);
    assert.ok(!(await readFile(settings, "utf8")).includes(apiKey));
    await click("#save-settings");
    await ui("!document.getElementById('save-settings').disabled", "unchanged API key save");
    assert.equal(JSON.parse(await readFile(settings, "utf8")).Models.Endpoints[modelEndpoint].ApiKey, savedKey);
    await click("[data-view=chat]");
    await send("calc");
    await done();
    assert.equal(requests.at(-1).model, "fixture-updated");
    assert.ok(lastAuthorization === "Bearer " + apiKey, "model request used the saved API key");
    await click("[data-view=settings]");
    await click("#api-key-remove");
    await click("#save-settings");
    await waitFor(async () => JSON.parse(await readFile(settings, "utf8")).Models.Endpoints[modelEndpoint].ApiKey === null, "cleared API key");
    console.log("PASS: direct API key entry, reuse, model authorization and removal from settings");
  }

  await click("[data-view=terminal]");
  await click("#terminal-start");
  await ui("!document.getElementById('terminal-input').disabled", "PowerShell input");
  await evaluate("document.getElementById('terminal-input').value = '20 + 22'; document.getElementById('terminal-run').click()");
  await ui("document.getElementById('terminal-output').textContent.split(/\\r?\\n/).includes('42')", "PowerShell result");
  await click("#terminal-stop");
  await ui("document.getElementById('terminal-input').disabled", "PowerShell stopped");

  await click("[data-view=settings]");
  await click("[data-settings=approvals]");
  await evaluate("document.getElementById('approval-level').value = 'Ask'; document.getElementById('save-settings').click()");
  const saved = await waitFor(async () => {
    const current = JSON.parse(await readFile(settings, "utf8"));
    return current.Models.Chat.ApprovalLevel === "Ask" && current;
  }, "Ask approval settings saved");
  assert.deepEqual(saved.LegacyValue, { preserved: true });
  await click("[data-view=chat]");
  await send("calc");
  await ui("!document.getElementById('approval').hidden", "Ask requires approval for calculations");
  assert.deepEqual(requests.at(-1).messages.filter((message) =>
    message.role !== "system" && message.role !== "developer"), [{ role: "user", content: "calc" }]);
  assert.equal(await evaluate("document.getElementById('approval-name').textContent"), "calc_evaluate");
  await click("[data-choice=allow]");
  await done();
  assert.equal(requests.at(-1).messages.at(-1).content, "42.0");

  await click("[data-view=terminal]");
  await click("#terminal-start");
  await evaluate("document.getElementById('terminal-input').value = '$PID'; document.getElementById('terminal-run').click()");
  const shellPid = await ui(
    "Number(document.getElementById('terminal-output').textContent.match(/\\n(\\d+)\\r?\\n$/)?.[1])",
    "PowerShell process ID"
  );
  const powershell = join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
  const close = spawn(powershell, [
    "-NoProfile", "-NonInteractive", "-Command", "(Get-Process -Id " + child.pid + ").CloseMainWindow()"
  ], { windowsHide: true });
  await new Promise((resolve, reject) => {
    close.once("error", reject);
    close.once("exit", (code) => code === 0 ? resolve() : reject(new Error("CloseMainWindow failed")));
  });
  await waitFor(() => child.exitCode === 0, "graceful desktop shutdown");
  assert.throws(() => process.kill(shellPid, 0), { code: "ESRCH" });
  console.log("PASS: WebView2 launch, streaming Markdown, conversation, real tools, approval, cancellation, PowerShell, settings and shutdown");
} catch (error) {
  process.exitCode = 1;
  console.error(error, appLog);
} finally {
  finishStream?.();
  socket?.close();
  if (child?.pid && child.exitCode === null && child.signalCode === null) {
    const exited = new Promise((resolve) => child.once("exit", resolve));
    child.kill();
    await exited;
  }
  server.closeAllConnections();
  server.close();
  for (const target of managedCredentials) {
    execFileSync("cmdkey.exe", ["/delete:" + target], { windowsHide: true, stdio: "ignore" });
  }
  await rm(profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
