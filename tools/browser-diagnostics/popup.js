const status = document.querySelector("#status");
const start = document.querySelector("#start");
const stop = document.querySelector("#stop");
const exportButton = document.querySelector("#export");

async function request(command) {
  const response = await chrome.runtime.sendMessage(command);
  if (!response) throw new Error("Capture service is unavailable.");
  if (response.error) throw new Error(response.error);
  return response.value;
}

function downloadHar(observations) {
  const log = {
    version: "1.2",
    creator: { name: "Home AI Local Health Capture", version: "1.0.0" },
    entries: observations.map(({ time, method, status: statusCode }) => ({
      request: { method, url: "http://127.0.0.1/" },
      response: { status: statusCode },
      time,
    })),
  };
  const url = URL.createObjectURL(new Blob([JSON.stringify({ log }, null, 2)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = "local-health-capture.har";
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

async function update(command) {
  start.disabled = stop.disabled = exportButton.disabled = true;
  let message;
  try {
    if (command === "export") downloadHar(await request(command));
    const state = await request(command === "export" ? "status" : command);
    message = state.active ? "Capturing. Reload the selected tab to measure it." : `Capture stopped. ${state.count} recorded.`;
    start.disabled = state.active;
    stop.disabled = !state.active;
    exportButton.disabled = state.active || state.count === 0;
  } catch (error) {
    message = error.message;
    const state = await request("status").catch(() => null);
    if (state) {
      start.disabled = state.active;
      stop.disabled = !state.active;
      exportButton.disabled = state.active || state.count === 0;
    }
  }
  status.textContent = message;
}

start.addEventListener("click", () => update("start"));
stop.addEventListener("click", () => update("stop"));
exportButton.addEventListener("click", () => update("export"));
update("status");
