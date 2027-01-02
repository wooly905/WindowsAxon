"use strict";

const element = (id) => document.getElementById(id);
const rows = (id, values) => {
  element(id).replaceChildren(...values.map((text) => {
    const li = document.createElement("li");
    li.textContent = text;
    return li;
  }));
};

async function refresh() {
  try {
    const response = await fetch("/api/nodes");
    if (!response.ok) throw new Error("HTTP " + response.status);
    const { count, nodes } = await response.json();
    element("nodes-status").textContent = count + " online";
    rows("nodes", nodes.map(({ name, osDescription }) => osDescription ? name + " · " + osDescription : name));
  } catch (error) {
    element("nodes-status").textContent = String(error);
  }
}

element("files").addEventListener("submit", async (event) => {
  event.preventDefault();
  const token = element("token");
  const authorization = "Bearer " + token.value;
  token.value = "";
  rows("stored", []);
  try {
    const response = await fetch("/api/files", { headers: { Authorization: authorization } });
    if (!response.ok) throw new Error("HTTP " + response.status);
    const { count, files } = await response.json();
    element("files-status").textContent = count + " stored";
    rows("stored", files.map((file) => `${file.fileName} · ${file.sizeBytes} bytes · ${file.uploadedBy} · ${file.id}`));
  } catch (error) {
    element("files-status").textContent = String(error);
  }
});

refresh();
setInterval(refresh, 5000);
