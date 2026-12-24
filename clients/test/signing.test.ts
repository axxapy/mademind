// Every signed request must differ from the last, and still mean the same.
import { afterAll, beforeEach, expect, test } from "bun:test";
import { createHash, createPublicKey, verify } from "node:crypto";

const SEED = "07".repeat(32);
process.env.MADEMIND_CLIENT_CONFIG = "/nonexistent/client.json";
process.env.MADEMIND_CLIENT_ID = "laptop";
process.env.MADEMIND_SIGN_KEY = SEED + "00".repeat(32);

const { createPrivateKey } = await import("node:crypto");
const der = Buffer.from("302e020100300506032b657004220420" + SEED, "hex");
const publicKey = createPublicKey(createPrivateKey({ key: der, format: "der", type: "pkcs8" }));

interface Seen {
  target: string;
  body: string;
}
const seen: Seen[] = [];
const signatures = new Set<string>();
let replays = 0;
const server = Bun.serve({
  port: 0,
  hostname: "127.0.0.1", // no name lookup: `localhost` can be slow to resolve
  async fetch(req) {
    const target = req.url.slice(server.url.origin.length);
    const body = await req.text();
    const h = (n: string) => req.headers.get(`x-mademind-${n}`) ?? "";
    const digest = createHash("sha256").update(body).digest("hex");
    const msg = `mademind-auth-v1\nlaptop\n${h("timestamp")}\n${req.method} ${target}\n${digest}`;
    if (!verify(null, Buffer.from(msg), publicKey, Buffer.from(h("signature"), "base64")))
      return new Response("bad signature", { status: 401 });
    if (signatures.has(h("signature"))) {
      replays++;
      return new Response("replayed signature", { status: 401 });
    }
    signatures.add(h("signature"));
    seen.push({ target, body });
    return Response.json({ results: [] });
  },
});
process.env.MADEMIND_URL = server.url.origin;
afterAll(() => server.stop(true));
beforeEach(() => {
  seen.splice(0);
  replays = 0;
});

const pathOf = (target: string) => {
  expect(target).toStartWith("/file?path=");
  return decodeURIComponent(target.slice("/file?path=".length));
};

test("lib/auth.ts: parallel identical requests all pass", async () => {
  const { signedFetch } = await import("../lib/auth.ts");
  const path = "notes/Заметки/a b%.md";
  const file = `${server.url.origin}/file?path=${encodeURIComponent(path)}`;
  const body = JSON.stringify({ searches: [] });
  const all = await Promise.all(
    Array.from({ length: 20 }, () => [
      signedFetch(`${server.url.origin}/query`, { method: "POST", body }),
      signedFetch(file),
    ]).flat(),
  );
  expect(all.map((r) => r.status)).toEqual(Array(40).fill(200));
  expect(replays).toBe(0); // unique at the first try, not signed again
  for (const s of seen) {
    if (s.body) expect(JSON.parse(s.body)).toEqual({ searches: [] });
    else expect(pathOf(s.target)).toBe(path);
  }
});

test("lib/auth.ts: a request with nothing to vary is signed again", async () => {
  const { signedFetch } = await import("../lib/auth.ts");
  const get = () => signedFetch(`${server.url.origin}/health`);
  const all = await Promise.all([get(), get()]);
  expect(all.map((r) => r.status)).toEqual([200, 200]);
});

test("pi extension: parallel identical tool calls all pass", async () => {
  const { mock } = await import("bun:test");
  const any = () => ({});
  mock.module("typebox", () => ({
    Type: { Object: any, String: any, Number: any, Boolean: any, Array: any, Optional: any },
  }));
  const { default: extension } = await import("../pi-extension/mademind.ts");
  const tools: Record<string, any> = {};
  extension({ registerTool: (t: any) => (tools[t.name] = t) } as any);
  const path = "notes/Заметки/a_b (1).md";
  const texts = await Promise.all(
    Array.from({ length: 10 }, () => [
      tools.mademind_search.execute("", { query: "x" }),
      tools.mademind_read.execute("", { path }),
    ]).flat(),
  );
  for (const t of texts) expect(t.content[0].text).not.toContain("replayed");
  expect(seen.length).toBe(20);
  expect(replays).toBe(0);
  for (const s of seen) if (!s.body) expect(pathOf(s.target)).toBe(path);
});
