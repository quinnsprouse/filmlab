import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const USAGE = `usage: node native/scripts/mcp.mjs <tool> ['{"arg": 1}']
       node native/scripts/mcp.mjs discover | tools | skills | resources | prompts
       node native/scripts/mcp.mjs skill <uri> | read <uri> | prompt <name> ['{"arg": "x"}']
       node native/scripts/mcp.mjs --rpc <method> ['{"param": 1}']
Calls a running Filmlab's MCP server and prints the answer. Tool images are saved to FILMLAB_MCP_IMAGES (default the
system temp folder) and their paths printed. The server is FILMLAB_MCP_PORT when set, else the one
~/Library/Application Support/Filmlab/mcp.json names while its app runs, else port 47428.`;

const VERSION = "2026-07-28";
const DEFAULT_URL = "http://127.0.0.1:47428/mcp";
const images = process.env.FILMLAB_MCP_IMAGES || path.join(process.env.TMPDIR || "/tmp", "filmlab-mcp");

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return e.code === "EPERM";
  }
}

function serverUrl() {
  if (process.env.FILMLAB_MCP_PORT) return `http://127.0.0.1:${process.env.FILMLAB_MCP_PORT}/mcp`;
  const file = path.join(os.homedir(), "Library/Application Support/Filmlab/mcp.json");
  try {
    const { url, pid } = JSON.parse(fs.readFileSync(file, "utf8"));
    if (url && Number.isInteger(pid) && alive(pid)) return url;
  } catch {}
  return DEFAULT_URL;
}

function parseJson(text, what) {
  try {
    return JSON.parse(text);
  } catch (e) {
    console.error(`${what} is not JSON: ${e.message}`);
    process.exit(2);
  }
}

function need(value, what) {
  if (!value) {
    console.error(`missing ${what}\n${USAGE}`);
    process.exit(2);
  }
  return value;
}

function request(args) {
  const [first, second, third] = args;
  switch (first) {
    case "discover":
      return { method: "server/discover", params: {} };
    case "tools":
      return { method: "tools/list", params: {} };
    case "skills":
      return { method: "skills/list", params: {} };
    case "skill":
      return { method: "skills/get", params: { uri: need(second, "skill uri") } };
    case "resources":
      return { method: "resources/list", params: {} };
    case "read": {
      const uri = need(second, "resource uri");
      return { method: "resources/read", name: uri, params: { uri } };
    }
    case "prompts":
      return { method: "prompts/list", params: {} };
    case "prompt": {
      const prompt = need(second, "prompt name");
      return { method: "prompts/get", name: prompt, params: { name: prompt, arguments: parseJson(third ?? "{}", "prompt arguments") } };
    }
    case "--rpc": {
      const rpc = need(second, "method");
      const params = parseJson(third ?? "{}", "params");
      const routed = { "tools/call": params.name, "prompts/get": params.name, "resources/read": params.uri }[rpc];
      return { method: rpc, name: routed, params };
    }
    default:
      return { method: "tools/call", name: first, params: { name: first, arguments: parseJson(second ?? "{}", "tool arguments") } };
  }
}

const args = process.argv.slice(2);
if (!args[0] || args[0] === "--help" || args[0] === "-h") {
  console.error(USAGE);
  process.exit(2);
}
const { method, name, params } = request(args);
const tool = method === "tools/call" ? name : undefined;
const headers = {
  "Content-Type": "application/json",
  Accept: "application/json, text/event-stream",
  "MCP-Protocol-Version": VERSION,
  "Mcp-Method": method,
};
if (name) headers["Mcp-Name"] = name;
const res = await fetch(serverUrl(), {
  method: "POST",
  headers,
  body: JSON.stringify({
    jsonrpc: "2.0",
    id: 1,
    method,
    params: {
      ...params,
      _meta: {
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { name: "filmlab-mcp-cli", version: "1" },
      },
    },
  }),
  signal: AbortSignal.timeout(300000),
});
const text = await res.text();
const data = res.headers.get("content-type")?.includes("text/event-stream")
  ? text
      .split(/\r?\n/)
      .filter((l) => l.startsWith("data:"))
      .map((l) => l.slice(5).trim())
      .filter(Boolean)
      .at(-1)
  : text;
const reply = JSON.parse(data);
if (reply.error) {
  console.error(JSON.stringify(reply.error));
  process.exit(1);
}
if (args[0] === "read") {
  for (const part of reply.result.contents) console.log(part.text ?? part.blob);
  process.exit(0);
}
if (!tool || args[0] === "--rpc") {
  console.log(JSON.stringify(reply.result, null, 2));
  process.exit(0);
}
const stamp = new Date().toISOString().replace(/[:.]/g, "-");
for (const [i, part] of reply.result.content.entries()) {
  if (part.type === "text") console.log(part.text);
  if (part.type === "image") {
    fs.mkdirSync(images, { recursive: true });
    const file = path.join(images, `${stamp}-${tool}-${i}.${part.mimeType === "image/png" ? "png" : "jpg"}`);
    fs.writeFileSync(file, Buffer.from(part.data, "base64"));
    console.log(`image: ${file}`);
  }
}
process.exit(reply.result.isError ? 1 : 0);
