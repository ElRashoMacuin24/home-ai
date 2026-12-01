const STORAGE_KEY = "localHealthCapture";
const REQUEST_FILTER = { urls: ["http://127.0.0.1/health"], types: ["main_frame"] };
const MAX_OBSERVATIONS = 128;
const MAX_PENDING_REQUESTS = 16;
const MAX_QUEUED_EVENTS = 256;
const MAX_TIMING_MS = 86_400_000;

let queue = Promise.resolve();
let queuedEvents = 0;

function serialized(operation) {
  const result = queue.then(operation);
  queue = result.catch(() => {});
  return result;
}

function observe(operation) {
  if (queuedEvents >= MAX_QUEUED_EVENTS) return;
  queuedEvents += 1;
  serialized(operation)
    .catch(() => {})
    .finally(() => { queuedEvents -= 1; });
}

async function readCapture() {
  const state = await chrome.storage.session.get(STORAGE_KEY);
  return state[STORAGE_KEY];
}

async function saveCapture(capture) {
  await chrome.storage.session.set({ [STORAGE_KEY]: capture });
}

function isHealthPage(url) {
  if (typeof url !== "string") return false;
  const match = /^http:\/\/127\.0\.0\.1:([1-9][0-9]{0,4})\/health$/.exec(url);
  return Boolean(match && Number(match[1]) <= 65535 && Number(match[1]) !== 80);
}

function isHealthNavigation(details) {
  return details.type === "main_frame"
    && (details.method === "GET" || details.method === "HEAD")
    && isHealthPage(details.url);
}

function matchesCapture(capture, details) {
  return capture?.target?.tabId === details.tabId && capture.target.url === details.url;
}

chrome.webRequest.onBeforeRequest.addListener((details) => {
  if (!isHealthNavigation(details) || !Number.isFinite(details.timeStamp)) return;
  observe(async () => {
    const capture = await readCapture();
    if (!matchesCapture(capture, details) || capture.pending.length >= MAX_PENDING_REQUESTS) return;
    if (capture.pending.some(({ id }) => id === details.requestId)) return;
    capture.pending.push({ id: details.requestId, timeStamp: details.timeStamp });
    await saveCapture(capture);
  });
}, REQUEST_FILTER);

function finishNavigation(details, status) {
  if (!isHealthNavigation(details)) return;
  observe(async () => {
    const capture = await readCapture();
    if (!matchesCapture(capture, details)) return;
    const index = capture.pending.findIndex(({ id }) => id === details.requestId);
    if (index < 0) return;
    const [started] = capture.pending.splice(index, 1);
    if (status !== null) {
      const elapsed = details.timeStamp - started.timeStamp;
      const time = Number.isFinite(elapsed) && elapsed >= 0 && elapsed <= MAX_TIMING_MS
        ? Math.round(elapsed * 10) / 10 : -1;
      capture.observations.push({ method: details.method, status, time });
    }
    if (capture.observations.length >= MAX_OBSERVATIONS) stop(capture);
    await saveCapture(capture);
  });
}

chrome.webRequest.onCompleted.addListener((details) => {
  const status = Number.isInteger(details.statusCode) && details.statusCode >= 100 && details.statusCode <= 599
    ? details.statusCode : 0;
  finishNavigation(details, status);
}, REQUEST_FILTER);
chrome.webRequest.onErrorOccurred.addListener((details) => finishNavigation(details, 0), REQUEST_FILTER);
chrome.webRequest.onBeforeRedirect.addListener((details) => finishNavigation(details, null), REQUEST_FILTER);

function stop(capture) {
  capture.target = null;
  capture.pending = [];
}

chrome.tabs.onRemoved.addListener((tabId) => {
  observe(async () => {
    const capture = await readCapture();
    if (capture?.target?.tabId !== tabId) return;
    stop(capture);
    await saveCapture(capture);
  });
});

chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (typeof change.url !== "string") return;
  observe(async () => {
    const capture = await readCapture();
    if (capture?.target?.tabId !== tabId || capture.target.url === change.url) return;
    stop(capture);
    await saveCapture(capture);
  });
});

async function handleMessage(command) {
  let capture = await readCapture();
  switch (command) {
    case "start": {
      if (capture?.target) throw new Error("Stop the current capture first.");
      const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
      if (!tab || !Number.isInteger(tab.id) || !isHealthPage(tab.url)) {
        throw new Error("Open a local HTTP /health page on 127.0.0.1 with an explicit non-default port.");
      }
      capture = { target: { tabId: tab.id, url: tab.url }, pending: [], observations: [] };
      await saveCapture(capture);
      break;
    }
    case "stop":
      if (capture?.target) {
        stop(capture);
        await saveCapture(capture);
      }
      break;
    case "export":
      if (capture?.target) throw new Error("Stop capture before exporting.");
      return capture?.observations ?? [];
    case "status": break;
    default: throw new Error("Unknown capture action.");
  }
  return { active: Boolean(capture?.target), count: capture?.observations.length ?? 0 };
}

chrome.runtime.onMessage.addListener((command, sender, respond) => {
  if (sender.url !== chrome.runtime.getURL("popup.html")) return false;
  serialized(() => handleMessage(command)).then(
    (value) => respond({ value }),
    ({ message }) => respond({ error: message }),
  );
  return true;
});
