// Drives the app window through the debugging port of WebView2 (Windows).
import { writeFileSync } from "node:fs";

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

export async function openWindow(port) {
  let page;
  for (let i = 0; i < 300 && !page; i++) {
    try {
      const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
      page = pages.find((p) => p.type === "page" && !p.url.startsWith("about:"));
    } catch {
      // not up yet
    }
    if (!page) await sleep(200);
  }
  if (!page) throw new Error("the app did not open a window");

  const socket = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((done, fail) => ((socket.onopen = done), (socket.onerror = fail)));
  const waiting = new Map();
  const problems = [];
  let id = 0;
  socket.onmessage = ({ data }) => {
    const m = JSON.parse(data);
    if (m.id) {
      waiting.get(m.id)(m);
      waiting.delete(m.id);
    } else if (m.method === "Runtime.exceptionThrown") {
      problems.push(m.params.exceptionDetails.exception?.description ?? m.params.exceptionDetails.text);
    } else if (m.method === "Log.entryAdded" && m.params.entry.level === "error") {
      problems.push(m.params.entry.text);
    }
  };
  const send = (method, params = {}) =>
    new Promise((done) => {
      waiting.set(++id, done);
      socket.send(JSON.stringify({ id, method, params }));
    });
  await send("Runtime.enable");
  await send("Log.enable");

  const js = async (expression) => {
    const { result } = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description ?? "script error");
    return result.result.value;
  };
  const until = async (what, expression, ms = 20000) => {
    for (const end = Date.now() + ms; Date.now() < end; await sleep(50)) if (await js(expression)) return;
    throw new Error(`waited too long for ${what}. On screen:\n${await js("document.body.innerText")}`);
  };
  return {
    problems,
    js,
    until,
    /** Wait until a text is on screen. */
    shows: (text, ms) => until(`"${text}"`, `document.body.innerText.includes(${JSON.stringify(text)})`, ms),
    gone: (text, ms) => until(`"${text}" to go away`, `!document.body.innerText.includes(${JSON.stringify(text)})`, ms),
    /** Click the visible button that starts with a text. */
    click: async (text, inside = "body") => {
      const button =
        `[...document.querySelectorAll(${JSON.stringify(`${inside} button`)})]` +
        `.find((b) => b.offsetParent && !b.disabled && b.innerText.trim().startsWith(${JSON.stringify(text)}))`;
      await until(`the button "${text}"`, `!document.body.classList.contains("busy") && !!${button}`);
      await js(`${button}.click()`);
    },
    fill: (selector, value) => js(`document.querySelector(${JSON.stringify(selector)}).value = ${JSON.stringify(value)}`),
    screenshot: async (file) => {
      await sleep(250);
      const { result } = await send("Page.captureScreenshot", { format: "png" });
      writeFileSync(file, Buffer.from(result.data, "base64"));
    },
    theme: (value) => send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value }] }),
    close: () => socket.close(),
  };
}
