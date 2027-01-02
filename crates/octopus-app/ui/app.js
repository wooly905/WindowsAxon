"use strict";

const { invoke, Channel } = window.__TAURI__.core;
const byId = (id) => document.getElementById(id);
const productName = document.title;
const conversation = byId("conversation");
const chatStatus = byId("chat-status");
const prompt = byId("prompt");
const approval = byId("approval");
const computerList = byId("online-computer-list");
const copyConversation = byId("copy-conversation");
const chatViews = new Map();
const peerChatKey = (peer) => peer ? JSON.stringify([peer.name, peer.nodeId]) : "";
let currentChat = chatView(null);
let settings;
let savedCredentials = { apiKeys: [], hubToken: false, pairKey: false };
let savingSettings = false;

function chatView(peer) {
  const key = peerChatKey(peer);
  if (!chatViews.has(key)) {
    chatViews.set(key, { peer, turns: [], draft: "", status: "", channel: null, approval: null, resetting: false });
  }
  return chatViews.get(key);
}

function hasActiveReplies() {
  return [...chatViews.values()].some((view) => view.channel !== null);
}

function showUpdate(version) {
  byId("update-status").textContent = version ? "Version " + version + " is available." : "No Rust update available.";
  byId("update-install").hidden = !version;
  byId("update-skip").hidden = !version;
}
async function checkUpdate(automatic) {
  try {
    const version = await invoke("check_update", { automatic });
    if (version || !automatic) showUpdate(version);
  } catch (error) {
    byId("update-status").textContent = String(error);
  }
}
byId("update-check").addEventListener("click", () => checkUpdate(false));
byId("update-skip").addEventListener("click", async () => {
  try {
    await invoke("skip_update");
    showUpdate(null);
  } catch (error) {
    byId("update-status").textContent = String(error);
  }
});
byId("update-install").addEventListener("click", async () => {
  if (hasActiveReplies()) return;
  const install = byId("update-install");
  install.disabled = true;
  byId("update-status").textContent = "Downloading and verifying the installer…";
  try {
    await invoke("install_update");
  } catch (error) {
    byId("update-status").textContent = String(error);
    install.disabled = false;
  }
});
checkUpdate(true);

function showView(name) {
  document.querySelectorAll(".page").forEach((page) => { page.hidden = page.id !== name; });
  document.querySelectorAll("[data-view]").forEach((button) => {
    if (button.dataset.view === name) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  });
  if (name === "chat" && currentChat.channel === null) prompt.focus();
  if (name === "history") refreshHistory();
  refreshMesh();
}

function copyOnClick(button, getText) {
  const title = button.title;
  let reset;
  let latestClick = 0;
  button.addEventListener("click", async () => {
    const click = ++latestClick;
    const status = byId("clipboard-status");
    status.textContent = "";
    clearTimeout(reset);
    let state;
    let message;
    try {
      await navigator.clipboard.writeText(getText());
      state = "copied";
      message = "Copied to clipboard.";
    } catch {
      state = "failed";
      message = "Could not copy to the clipboard.";
    }
    if (click !== latestClick) return;
    button.dataset.copyState = state;
    button.title = message;
    status.textContent = message;
    reset = setTimeout(() => {
      delete button.dataset.copyState;
      button.title = title;
    }, 2000);
  });
}

function turnText(turn) {
  const request = turn.querySelector(".user-message").innerText;
  const reply = turn.querySelector(".answer").innerText;
  const speaker = turn.querySelector(".peer-source")?.textContent ?? productName;
  return reply.trim() ? `You:\n${request}\n\n${speaker}:\n${reply}` : `You:\n${request}`;
}

function addCopyMessage(message, kind) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "copy-button copy-message copy-" + kind;
  button.setAttribute("aria-label", "Copy " + kind + " to clipboard");
  button.title = "Copy " + kind;
  const icon = document.createElement("span");
  icon.className = "icon";
  icon.setAttribute("aria-hidden", "true");
  button.append(icon);
  copyOnClick(button, () => message.innerText);
  message.after(button);
}

copyOnClick(copyConversation, () => currentChat.turns.map(turnText).join("\n\n"));

async function refreshHistory() {
  const history = byId("history-turns");
  history.replaceChildren();
  try {
    const turns = await invoke("chat_history");
    if (!turns.length) history.textContent = "No conversation history in the last eight hours.";
    for (const { prompt, html, time, status } of turns) {
      const turn = document.createElement("article");
      turn.className = "turn";
      const when = document.createElement("time");
      when.textContent = time;
      const message = document.createElement("div");
      message.className = "user-message";
      message.textContent = prompt;
      const reply = document.createElement("div");
      reply.className = "answer";
      if (html) reply.innerHTML = html;
      else reply.textContent = status;
      turn.append(when, message, reply);
      addCopyMessage(message, "request");
      if (html) addCopyMessage(reply, "response");
      history.append(turn);
    }
  } catch (error) {
    history.textContent = String(error);
  }
}

let taskBookmark = 0;
async function refreshScheduleAlerts() {
  const notice = byId("schedule-warning");
  try {
    const result = await invoke("scheduled_alerts", { bookmark: taskBookmark });
    taskBookmark = result.bookmark;
    if (result.messages.length) {
      notice.dataset.historyWarning = "false";
      notice.textContent = result.messages.length === 1 ? result.messages[0]
        : result.messages.length + " scheduled task failures. Latest: " + result.messages[0];
    } else if (!notice.textContent || notice.dataset.historyWarning === "true") {
      notice.textContent = result.warning ?? "";
      notice.dataset.historyWarning = String(Boolean(result.warning));
    }
  } catch (error) {
    notice.textContent = "Scheduled task monitoring is limited. " + error;
    notice.dataset.historyWarning = "true";
  }
  notice.hidden = !notice.textContent;
}
refreshScheduleAlerts();
setInterval(refreshScheduleAlerts, 30 * 60 * 1000);

document.querySelectorAll("[data-view]").forEach((button) => {
  button.addEventListener("click", () => showView(button.dataset.view));
});

function syncChatControls() {
  const busy = currentChat.channel !== null;
  byId("send").disabled = busy || currentChat.resetting || savingSettings;
  byId("new-chat").disabled = busy || currentChat.resetting || savingSettings;
  byId("save-settings").disabled = hasActiveReplies() || !settings || savingSettings;
  byId("stop-chat").hidden = !busy;
  copyConversation.disabled = currentChat.turns.length === 0;
  renderApproval();
  updateComputerButtons();
}

function renderConversation() {
  conversation.querySelectorAll(".turn").forEach((turn) => turn.remove());
  conversation.append(...currentChat.turns);
  byId("empty-chat").hidden = currentChat.turns.length > 0;
  copyConversation.disabled = currentChat.turns.length === 0;
  prompt.value = currentChat.draft;
  chatStatus.textContent = currentChat.status;
}

function clearChat(view) {
  view.turns = [];
  view.draft = "";
  setChatStatus(view, "");
  if (view === currentChat) renderConversation();
}

function setChatStatus(view, status) {
  view.status = status;
  if (view === currentChat) chatStatus.textContent = status;
}

function selectChatPeer(peer) {
  const next = chatView(peer);
  if (currentChat === next) return;
  currentChat.draft = prompt.value;
  currentChat = next;
  renderConversation();
  byId("chat-title").textContent = peer ? "Chat with " + peer.name : "Chat";
  byId("current-model").hidden = Boolean(peer);
  prompt.placeholder = "Message " + (peer?.name ?? productName);
  syncChatControls();
}

byId("new-chat").addEventListener("click", async () => {
  const view = currentChat;
  view.resetting = true;
  syncChatControls();
  try {
    await invoke("new_chat", { targetPeer: view.peer });
    clearChat(view);
    if (view === currentChat) showView("chat");
  } catch (error) {
    setChatStatus(view, String(error));
  } finally {
    view.resetting = false;
    syncChatControls();
  }
});

function startTurn(view, text) {
  const turn = document.createElement("article");
  turn.className = "turn";
  const user = document.createElement("div");
  user.className = "user-message";
  user.textContent = text;
  const answer = document.createElement("div");
  answer.className = "answer streaming";
  turn.append(user, answer);
  addCopyMessage(user, "request");
  addCopyMessage(answer, "response");
  view.turns.push(turn);
  byId("empty-chat").hidden = true;
  conversation.append(turn);
  conversation.scrollTop = conversation.scrollHeight;
  return { turn, answer, tool: null, peer: null };
}

function handleChatEvent(view, event, entry) {
  const visible = view === currentChat;
  const nearBottom = visible && conversation.scrollHeight - conversation.scrollTop - conversation.clientHeight < 45;
  switch (event.kind) {
    case "peer":
      entry.peer = event.name;
      setChatStatus(view, "Waiting for " + event.name);
      break;
    case "text":
      entry.answer.append(document.createTextNode(event.text));
      setChatStatus(view, "Responding");
      break;
    case "tool": {
      const tool = document.createElement("details");
      tool.className = "tool";
      const name = document.createElement("summary");
      name.textContent = event.name;
      tool.append(name);
      entry.turn.insertBefore(tool, entry.answer);
      entry.tool = tool;
      setChatStatus(view, event.name);
      break;
    }
    case "result": {
      const output = document.createElement("pre");
      output.textContent = event.text;
      entry.tool.append(output);
      event.images.forEach((bytes, index) => {
        const image = document.createElement("img");
        image.alt = event.name + " output " + (index + 1);
        image.src = "data:image/png;base64," + bytes;
        entry.tool.append(image);
      });
      entry.tool = null;
      break;
    }
    case "approval":
      view.approval = { ...event, submitting: false };
      setChatStatus(view, "Waiting for approval");
      syncChatControls();
      break;
    case "answer":
      entry.answer.classList.remove("streaming");
      entry.answer.innerHTML = event.html;
      if (entry.peer) {
        const source = document.createElement("div");
        source.className = "peer-source";
        source.textContent = "Reply from " + entry.peer;
        entry.turn.insertBefore(source, entry.answer);
      }
      setChatStatus(view, "");
      break;
    case "error":
    case "stopped":
      setChatStatus(view, event.text ?? "Stopped");
      break;
    case "done":
      view.channel = null;
      view.approval = null;
      syncChatControls();
      if (visible && !byId("chat").hidden) prompt.focus();
      break;
  }
  if (nearBottom) conversation.scrollTop = conversation.scrollHeight;
}

byId("composer").addEventListener("submit", async (event) => {
  event.preventDefault();
  const view = currentChat;
  const text = prompt.value.trim();
  if (!text || view.channel !== null || view.resetting || savingSettings) return;
  const entry = startTurn(view, text);
  const events = new Channel((message) => handleChatEvent(view, message, entry));
  view.channel = events.id;
  syncChatControls();
  setChatStatus(view, "Connecting");
  view.draft = "";
  prompt.value = "";
  try {
    await invoke("send_message", { prompt: text, events, targetPeer: view.peer });
  } catch (error) {
    setChatStatus(view, String(error));
    if (!view.draft) view.draft = text;
    if (view === currentChat && !prompt.value) prompt.value = text;
    view.channel = null;
    syncChatControls();
  }
});

prompt.addEventListener("keydown", (event) => {
  if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
    event.preventDefault();
    byId("composer").requestSubmit();
  }
});
byId("stop-chat").addEventListener("click", async () => {
  const view = currentChat;
  try {
    if (view.channel !== null) await invoke("stop_chat", { channel: view.channel });
  } catch (error) {
    setChatStatus(view, String(error));
  }
});

function renderApproval() {
  const pending = currentChat.approval;
  approval.hidden = !pending;
  if (!pending) return;
  byId("approval-name").textContent = pending.name;
  byId("approval-note").textContent = pending.note ?? "";
  byId("approval-arguments").textContent = pending.arguments;
  byId("remember").hidden = !pending.remember;
  approval.querySelectorAll("button").forEach((button) => { button.disabled = pending.submitting; });
}

approval.querySelectorAll("[data-choice]").forEach((button) => {
  button.addEventListener("click", async () => {
    const view = currentChat;
    const pending = view.approval;
    if (!pending || pending.submitting) return;
    pending.submitting = true;
    renderApproval();
    try {
      await invoke("answer_approval", { channel: view.channel, id: pending.id, choice: button.dataset.choice });
      if (view.approval === pending) view.approval = null;
    } catch (error) {
      if (view.approval === pending) {
        setChatStatus(view, String(error));
        pending.submitting = false;
      }
    }
    syncChatControls();
  });
});

const terminalOutput = byId("terminal-output");
const terminalInput = byId("terminal-input");
let terminalChannel;

function showShell(running) {
  byId("terminal-start").disabled = running;
  byId("terminal-stop").disabled = !running;
  byId("terminal-run").disabled = !running;
  terminalInput.disabled = !running;
}

function printShell(text) {
  terminalOutput.append(document.createTextNode(text));
  while (terminalOutput.childNodes.length > 2000) terminalOutput.firstChild.remove();
  terminalOutput.scrollTop = terminalOutput.scrollHeight;
}

byId("terminal-start").addEventListener("click", async () => {
  const events = new Channel((event) => {
    if (terminalChannel !== events) return;
    printShell(event.kind === "exit" ? "\n" + event.text + "\n" : event.text);
    if (event.kind === "exit") showShell(false);
  });
  showShell(true);
  terminalChannel = events;
  try {
    await invoke("terminal_start", { events });
    terminalInput.focus();
  } catch (error) {
    showShell(false);
    printShell(String(error) + "\n");
  }
});
byId("terminal-stop").addEventListener("click", () => invoke("terminal_stop").catch((error) => {
  printShell(String(error) + "\n");
}));
byId("terminal-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const line = terminalInput.value;
  if (!line.trim()) return;
  terminalInput.value = "";
  printShell("> " + line + "\n");
  try {
    await invoke("terminal_send", { line });
  } catch (error) {
    printShell(String(error) + "\n");
  }
});

const approvalLevel = byId("approval-level");
const settingsStatus = byId("settings-status");
const describeLevel = {
  Ask: "Ask for routine tools and apply tool-specific rules.",
  Read: "Allow routine reads. Ask for changes and sensitive access.",
  Local: "Allow routine reads and local changes. Ask for higher-risk actions.",
  All: "Allow tools to run automatically."
};

document.querySelectorAll("[data-settings]").forEach((button) => {
  button.addEventListener("click", () => {
    document.querySelectorAll("[data-settings]").forEach((tab) => {
      byId(tab.dataset.settings).hidden = tab !== button;
      if (tab === button) tab.setAttribute("aria-current", "page");
      else tab.removeAttribute("aria-current");
    });
    byId("settings-form").hidden = button.dataset.settings === "appearance";
    if (button.dataset.settings === "skills") refreshSkills();
    refreshMesh();
  });
});

const appearance = byId("appearance");
const paletteKey = "windowsaxon.colorPalette";
try {
  const stored = localStorage.getItem(paletteKey);
  const selected = [...appearance.querySelectorAll('input[name="color-palette"]')]
    .find((option) => option.value === stored);
  if (selected) {
    selected.checked = true;
    document.documentElement.dataset.palette = selected.value;
  }
} catch {
  byId("appearance-status").textContent = "Could not read the saved color theme.";
}

appearance.addEventListener("change", (event) => {
  const palette = event.target.value;
  document.documentElement.dataset.palette = palette;
  const status = byId("appearance-status");
  try {
    localStorage.setItem(paletteKey, palette);
    status.textContent = "";
  } catch {
    status.textContent = "Could not save the color theme for the next launch.";
  }
});

function setOptions(id, values) {
  byId(id).replaceChildren(...values.map((value) => {
    const option = document.createElement("option");
    option.value = value;
    return option;
  }));
}

function showEndpoint() {
  const { Chat, Endpoints } = settings.Models;
  const entry = Object.hasOwn(Endpoints, Chat.Endpoint) ? Endpoints[Chat.Endpoint] : {};
  byId("base-url").value = entry.BaseUrl ?? "";
  byId("api").value = entry.Api ?? "Automatic";
  showCredential("api-key", savedCredentials.apiKeys.includes(Chat.Endpoint));
  setOptions("model-list", ["auto", ...(entry.Models ?? [])]);
}

function showCredential(id, saved) {
  const input = byId(id);
  input.value = "";
  input.disabled = false;
  input.placeholder = saved ? (id === "mesh-key" ? "Saved. Leave blank to keep." : "Saved for this URL. Leave blank to keep.") : "";
  const remove = byId(id + "-remove");
  if (remove) {
    remove.checked = false;
    byId(id + "-remove-field").hidden = !saved;
  }
}

function editedCredential(id) {
  return byId(id + "-remove")?.checked ? "" : byId(id).value.trim() || null;
}

for (const id of ["api-key", "mesh-token"]) {
  const remove = byId(id + "-remove");
  remove.addEventListener("change", () => { byId(id).disabled = remove.checked; });
}

function showLevel() {
  byId("approval-description").textContent = describeLevel[approvalLevel.value];
}

function meshFields(mesh) {
  const label = String(mesh.Mode ?? (mesh.Enabled ? "CentralServer" : "Disabled")).trim().toLowerCase();
  const modes = ["Disabled", "CentralServer", "PeerToPeer"];
  return {
    Mode: modes.find((mode, index) => mode.toLowerCase() === label || String(index) === label) ?? "",
    NodeName: mesh.NodeName ?? "",
    HubUrl: mesh.HubUrl ?? "",
    Consensus: mesh.Consensus ?? null
  };
}

function showMeshFields() {
  const mode = byId("mesh-mode").value;
  byId("mesh-name-field").hidden = mode === "Disabled";
  byId("mesh-url-field").hidden = mode !== "CentralServer";
  byId("mesh-token-field").hidden = mode !== "CentralServer";
  byId("mesh-key-field").hidden = mode !== "PeerToPeer";
  byId("mesh-token-remove-field").hidden = mode !== "CentralServer" || !savedCredentials.hubToken;
  byId("mesh-raft-toggle").hidden = mode !== "PeerToPeer";
  byId("mesh-raft-fields").hidden = mode !== "PeerToPeer" || !byId("mesh-raft-enabled").checked;
}

function editedMesh(previous) {
  const mode = byId("mesh-mode").value;
  const consensus = mode === "PeerToPeer" && byId("mesh-raft-enabled").checked ? {
    ...previous.Consensus,
    ClusterId: byId("mesh-cluster").value.trim(),
    VoterId: byId("mesh-voter").value.trim(),
    Voters: byId("mesh-voters").value.split(/[\n,]/).map((name) => name.trim()).filter(Boolean)
  } : null;
  const values = {
    Mode: mode,
    NodeName: byId("mesh-name").value.trim(),
    HubUrl: byId("mesh-url").value.trim(),
    Consensus: consensus
  };
  const original = meshFields(previous);
  if (JSON.stringify(values) === JSON.stringify(original)) return previous;
  return { ...previous, ...values, Enabled: false };
}

function showRaftStatus(raft) {
  byId("mesh-raft-status").hidden = !raft;
  if (!raft) return;
  const leader = raft.leaderId ? "Leader " + raft.leaderId : "Leader unavailable";
  const role = raft.role === "Leader" && !raft.ready ? "Leader (pending commit)" : raft.role;
  byId("mesh-raft-role").textContent = [raft.clusterId, raft.voterId, role, leader].join(" · ");
  byId("mesh-raft-commit").textContent = [
    "Term " + raft.term, "Commit index " + raft.commitIndex,
    raft.onlineVoters + "/" + raft.totalVoters + " voters online"
  ].join(" · ");
  const result = byId("mesh-raft-result");
  result.hidden = !raft.result;
  result.textContent = raft.result ? "Local result at " + raft.result.index + "\n" + JSON.stringify(raft.result.value, null, 2) : "";
}

function updateComputerButtons() {
  for (const button of computerList.querySelectorAll("button")) {
    const view = chatViews.get(button.dataset.peerKey);
    const activity = view?.approval ? "approval" : view && view.channel !== null ? "reply" : "";
    button.setAttribute("aria-pressed", String(view === currentChat));
    button.dataset.activity = activity;
    const description = activity === "approval" ? "Waiting for approval" : activity === "reply" ? "Reply in progress" : "";
    button.title = description;
    if (description) button.setAttribute("aria-description", description);
    else button.removeAttribute("aria-description");
  }
}

function showComputers(localNode, peers, connected) {
  const rows = [
    { peer: null, label: localNode ? localNode + " (this computer)" : "This computer", online: connected },
    ...peers.map((peer) => ({ peer, label: peer.name, online: connected }))
  ];
  const online = new Set(peers.map(peerChatKey));
  for (const [key, view] of chatViews) {
    if (view.peer && !online.has(key) && (view === currentChat || view.turns.length || view.draft)) {
      rows.push({ peer: view.peer, label: view.peer.name + " (disconnected)", online: false });
    }
  }
  const key = JSON.stringify(rows);
  if (computerList.dataset.rows === key) return;
  computerList.dataset.rows = key;
  computerList.replaceChildren(...rows.map(({ peer, label, online }) => {
    const item = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    button.dataset.peerKey = peerChatKey(peer);
    button.dataset.online = String(online);
    button.textContent = label;
    button.addEventListener("click", () => {
      selectChatPeer(peer);
      showView("chat");
      conversation.scrollTop = conversation.scrollHeight;
    });
    item.append(button);
    return item;
  }));
  updateComputerButtons();
}

async function refreshMesh() {
  const sidebar = byId("online-computers");
  const hint = byId("peer-hint");
  sidebar.hidden = !settings || meshFields(settings.Models.Chat.Mesh).Mode === "Disabled";
  if (sidebar.hidden) hint.hidden = true;
  const details = !byId("settings").hidden && !byId("mesh").hidden;
  if (sidebar.hidden && !details) return;
  try {
    const snapshot = await invoke("mesh_status");
    const peers = snapshot.peers.filter((peer) => !peer.isSelf).map((peer) => ({
      name: peer.displayName, nodeId: peer.nodeId ?? null
    }));
    if (!sidebar.hidden) {
      const status = snapshot.connected ? peers.length + 1 + " online" : snapshot.status;
      hint.hidden = Boolean(currentChat.peer) || !snapshot.connected || !peers.length;
      const statusLine = byId("online-computers-status");
      if (statusLine.textContent !== status) statusLine.textContent = status;
      showComputers(snapshot.localNode, peers, snapshot.connected);
      byId("online-computers-empty").hidden = !snapshot.connected || peers.length > 0;
    }
    if (details) {
      byId("mesh-status").textContent = [snapshot.localNode, snapshot.status].filter(Boolean).join(" · ");
      showRaftStatus(snapshot.raft);
    }
  } catch (error) {
    if (!sidebar.hidden) {
      hint.hidden = true;
      byId("online-computers-status").textContent = String(error);
      showComputers(null, [], false);
      byId("online-computers-empty").hidden = true;
    }
    if (details) {
      byId("mesh-status").textContent = String(error);
      showRaftStatus(null);
    }
  }
}

function showSettings() {
  const config = settings.Models.Chat;
  byId("model").value = config.Model;
  byId("step-mode").value = config.StepMode;
  byId("instructions").value = config.PersonalInstructions ?? "";
  approvalLevel.value = config.ApprovalLevel ?? (config.ApproveAllTools ? "All" : config.AutoApproveTools ? "Read" : "Ask");
  byId("private-hosts").value = config.AllowedPrivateHosts.join("\n");
  showMcp(structuredClone(config.McpServers));
  const mesh = meshFields(config.Mesh);
  byId("mesh-mode").value = mesh.Mode;
  byId("mesh-name").value = mesh.NodeName;
  byId("mesh-url").value = mesh.HubUrl;
  showCredential("mesh-token", savedCredentials.hubToken);
  showCredential("mesh-key", savedCredentials.pairKey);
  byId("mesh-raft-enabled").checked = Boolean(mesh.Consensus);
  byId("mesh-cluster").value = mesh.Consensus?.ClusterId ?? "";
  byId("mesh-voter").value = mesh.Consensus?.VoterId ?? "";
  byId("mesh-voters").value = (mesh.Consensus?.Voters ?? []).join("\n");
  byId("current-model").textContent = config.Model;
  syncChatControls();
  showEndpoint();
  showLevel();
  showMeshFields();
  refreshMesh();
}

approvalLevel.addEventListener("change", showLevel);
byId("mesh-mode").addEventListener("change", showMeshFields);
byId("mesh-raft-enabled").addEventListener("change", showMeshFields);
setInterval(refreshMesh, 1000);
byId("settings-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  if (!settings || savingSettings || hasActiveReplies()) return;
  savingSettings = true;
  syncChatControls();
  try {
    const updated = structuredClone(settings);
    const models = updated.Models;
    const name = models.Chat.Endpoint;
    const model = byId("model").value.trim();
    const baseUrl = new URL(byId("base-url").value.trim());
    if (!model) throw new Error("Enter a model name.");
    if (!["http:", "https:"].includes(baseUrl.protocol) || baseUrl.username || baseUrl.password) {
      throw new Error("Enter an HTTP or HTTPS endpoint without credentials in the URL.");
    }
    const previous = Object.hasOwn(models.Endpoints, name) ? models.Endpoints[name] : {};
    models.Endpoints = {
      ...models.Endpoints,
      [name]: { ...previous, BaseUrl: baseUrl.href, Api: byId("api").value }
    };
    commitMcp();
    const mcp = structuredClone(mcpServers);
    const mesh = editedMesh(models.Chat.Mesh);
    Object.assign(models.Chat, {
      Model: model,
      StepMode: byId("step-mode").value,
      PersonalInstructions: byId("instructions").value || null,
      ApprovalLevel: approvalLevel.value,
      AutoApproveTools: approvalLevel.value !== "Ask",
      ApproveAllTools: approvalLevel.value === "All",
      AllowedPrivateHosts: byId("private-hosts").value.split("\n").map((host) => host.trim()).filter(Boolean),
      McpServers: mcp,
      Mesh: mesh
    });
    const mode = byId("mesh-mode").value;
    const loaded = await invoke("save_settings", { settings: JSON.stringify(updated), credentials: {
      apiKey: editedCredential("api-key"),
      hubToken: mode === "CentralServer" ? editedCredential("mesh-token") : null,
      pairKey: mode === "PeerToPeer" ? editedCredential("mesh-key") : null
    } });
    applySettings(loaded);
    selectChatPeer(null);
    clearChat(currentChat);
    chatViews.clear();
    chatViews.set("", currentChat);
    settingsStatus.textContent = "Saved";
  } catch (error) {
    settingsStatus.textContent = String(error);
  } finally {
    savingSettings = false;
    syncChatControls();
  }
});

let mcpServers = [];
let mcpIndex = -1;

function showMcp(servers, selected = 0) {
  mcpServers = servers;
  mcpIndex = servers.length ? Math.min(selected, servers.length - 1) : -1;
  const list = byId("mcp-server");
  list.replaceChildren(...servers.map((server, index) => new Option(server.Name || "New server", index)));
  list.disabled = mcpIndex < 0;
  list.selectedIndex = mcpIndex;
  byId("mcp-json").disabled = mcpIndex < 0;
  byId("mcp-json").value = mcpIndex < 0 ? "" : JSON.stringify(servers[mcpIndex], null, 2);
  byId("mcp-remove").disabled = mcpIndex < 0;
}

function commitMcp() {
  if (mcpIndex < 0) return;
  const server = JSON.parse(byId("mcp-json").value);
  if (typeof server?.Name !== "string" || !server.Name.trim()) throw new Error("Enter the MCP server name.");
  mcpServers[mcpIndex] = server;
}

byId("mcp-server").addEventListener("change", (event) => {
  const next = event.target.selectedIndex;
  try {
    commitMcp();
    showMcp(mcpServers, next);
  } catch (error) {
    event.target.selectedIndex = mcpIndex;
    settingsStatus.textContent = String(error);
  }
});

byId("mcp-new").addEventListener("click", () => {
  try {
    commitMcp();
    mcpServers.push({ Name: "", Url: null, Command: null, Args: [], Headers: {}, Enabled: true });
    showMcp(mcpServers, mcpServers.length - 1);
    byId("mcp-json").focus();
  } catch (error) {
    settingsStatus.textContent = String(error);
  }
});

byId("mcp-remove").addEventListener("click", () => {
  if (mcpIndex >= 0) {
    mcpServers.splice(mcpIndex, 1);
    showMcp(mcpServers, Math.max(mcpIndex - 1, 0));
  }
});

let selectedSkill = null;
let skills = [];

function newSkill() {
  selectedSkill = null;
  byId("skill-select").value = "";
  byId("skill-name").value = "";
  byId("skill-name").readOnly = false;
  byId("skill-source").value = "---\nname: example\ndescription: What this skill does\n---\n\nDescribe the steps here.";
  byId("skill-source").readOnly = false;
  byId("skill-delete").disabled = true;
  byId("skill-save").disabled = false;
}

async function selectSkill(name) {
  const skill = skills.find((entry) => entry.name === name);
  if (!skill) return newSkill();
  selectedSkill = skill;
  byId("skill-name").value = skill.name;
  byId("skill-name").readOnly = true;
  byId("skill-source").readOnly = skill.builtIn;
  byId("skill-source").value = await invoke("skill_read", { name });
  byId("skill-save").disabled = skill.builtIn;
  byId("skill-delete").disabled = skill.builtIn;
}

async function refreshSkills(name = byId("skill-select").value) {
  try {
    skills = await invoke("skill_list");
    const list = byId("skill-select");
    list.replaceChildren(new Option("New skill", ""), ...skills.map((skill) => new Option(skill.name, skill.name)));
    list.value = name;
    await selectSkill(name);
  } catch (error) {
    byId("skill-status").textContent = String(error);
  }
}

byId("skill-select").addEventListener("change", (event) => selectSkill(event.target.value).catch((error) => {
  byId("skill-status").textContent = String(error);
}));
byId("skill-new").addEventListener("click", newSkill);
byId("skill-save").addEventListener("click", async () => {
  const name = byId("skill-name").value.trim();
  try {
    await invoke("skill_save", { name, source: byId("skill-source").value, replace: Boolean(selectedSkill) });
    await refreshSkills(name);
    byId("skill-status").textContent = "Saved. Applies to new chats.";
  } catch (error) {
    byId("skill-status").textContent = String(error);
  }
});
byId("skill-delete").addEventListener("click", async () => {
  if (!selectedSkill || selectedSkill.builtIn || !confirm("Remove this personal skill?")) return;
  try {
    await invoke("skill_delete", { name: selectedSkill.name });
    await refreshSkills("");
    byId("skill-status").textContent = "Skill moved to skills-trash.";
  } catch (error) {
    byId("skill-status").textContent = String(error);
  }
});

function applySettings(loaded) {
  settings = loaded.settings;
  savedCredentials = loaded.credentials;
  byId("version").textContent = loaded.version;
  showSettings();
}

syncChatControls();
invoke("load_settings").then(applySettings).catch((error) => {
  settingsStatus.textContent = String(error);
  setChatStatus(currentChat, String(error));
});
