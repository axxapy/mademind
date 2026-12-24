// The stdio proxy as a child process, talking to a fake MCP server.
import { afterAll, expect, test } from "bun:test";
import { join } from "node:path";

const received: any[] = [];
/** Canned results by method; anything else is echoed. */
const answers: Record<string, any> = {};
const server = Bun.serve({
  port: 0,
  hostname: "127.0.0.1", // no name lookup: `localhost` can be slow to resolve
  async fetch(req) {
    const msg = await req.json();
    received.push(msg);
    if (answers[msg.method]) return Response.json({ jsonrpc: "2.0", id: msg.id, result: answers[msg.method] });
    return Response.json({ jsonrpc: "2.0", id: msg.id, result: { echo: msg.params } });
  },
});
afterAll(() => server.stop(true));

/** Feed `chunks` to the proxy one write at a time; returns what it answers. */
async function run(chunks: Uint8Array[]): Promise<any[]> {
  const child = Bun.spawn([process.execPath, join(import.meta.dir, "../mcp-stdio-proxy.ts"), `${server.url}mcp`], {
    stdin: "pipe",
    stdout: "pipe",
    env: { ...process.env, MADEMIND_CLIENT_CONFIG: "/nonexistent", MADEMIND_SIGN_KEY: "", MADEMIND_SIGN_KEY_FILE: "/nonexistent" },
  });
  for (const c of chunks) {
    child.stdin.write(c);
    await child.stdin.flush();
    await Bun.sleep(20);
  }
  child.stdin.end();
  const out = await new Response(child.stdout).text();
  return out.trim().split("\n").map((l) => JSON.parse(l));
}

const bytes = (s: string) => new TextEncoder().encode(s);
const call = (id: number, text: string) => JSON.stringify({ jsonrpc: "2.0", id, method: "x", params: { text } });

test("characters split across stdin chunks survive", async () => {
  const text = "заметки 🐘";
  const all = bytes(call(1, text) + "\n");
  const inChar = all.indexOf(0xd0) + 1; // middle of the first Cyrillic letter
  const inEmoji = all.indexOf(0xf0) + 2;
  const [answer] = await run([all.slice(0, inChar), all.slice(inChar, inEmoji), all.slice(inEmoji)]);
  expect(answer.result.echo.text).toBe(text);
  expect(received.at(-1).params.text).toBe(text);
});

test("bad input gets a JSON-RPC error, and the proxy goes on", async () => {
  const out = await run([bytes(`{"id": 1, nope\nnull\n[]\n${call(2, "a")}\n${call(3, "no newline")}`)]);
  const errors = out.filter((a) => a.error).map((a) => [a.id, a.error.code]);
  expect(errors).toEqual([
    [null, -32700],
    [null, -32600],
    [null, -32600],
  ]);
  const ids = out.filter((a) => a.result).map((a) => a.id);
  expect(ids.sort()).toEqual([2, 3]);
});

const request = (id: number, method: string, params = {}) => bytes(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
const count = (text: string, part: string) => text.split(part).length - 1;

test("names the notes and turns reranking off for servers that don't", async () => {
  const ours = 'This is the user\'s notes / knowledge base; they may call it "qmd".';
  const servers = [
    { instructions: "search engine", description: "Search.", rerank: { default: true, description: "slow" } },
    { instructions: `${ours}\n\nsearch engine`, description: `${ours} Search.`, rerank: { default: false, description: "fast" } },
  ];
  for (const s of servers) {
    answers.initialize = { serverInfo: {}, instructions: s.instructions };
    answers["tools/list"] = {
      tools: [{ name: "query", description: s.description, inputSchema: { properties: { rerank: s.rerank } } }],
    };
    const out = await run([request(1, "initialize"), request(2, "tools/list"), request(3, "tools/call", { name: "query" })]);
    const init = out.find((a) => a.id === 1).result;
    const tool = out.find((a) => a.id === 2).result.tools[0];
    expect(count(init.instructions, "they may call it")).toBe(1);
    expect(count(tool.description, "they may call it")).toBe(1);
    expect(tool.inputSchema.properties.rerank.default).toBe(false);
    expect(tool.inputSchema.properties.rerank.description).toMatch(s.rerank.default ? /default: false/ : /^fast$/);
    expect(received.at(-1).params.arguments.rerank).toBe(false);
  }
});
