// The mail of a relay end to end, on a Windows PC with WSL: the real relay (Windows, dist/relay.cjs) and the real web app,
// MCP and calendar agent (Linux binaries in WSL), with a fake Microsoft (microsoft.mjs) and Everflow's own mail source
// as the reader. No window opens, nothing reaches a real service.
//   node scripts/relay-mail-e2e/run.mjs
//     E2E_BIN         folder in WSL with agente (--features oe-rete/rete-prova), communication-mcp (--features test-hosts)
//                     and teamsrelay-web
//     E2E_EVERFLOW    checkout of Everflow with its node_modules
//     E2E_RELAY       the relay bundle, teams-relay/app/dist/relay.cjs by default
//     E2E_COMPAT=1    only: does Teams' side work between this relay and this web app, one of them from before the mail
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const here = import.meta.dirname;
const APP = path.resolve(here, "../../teams-relay/app");
const { E2E_BIN: BIN, E2E_EVERFLOW: EVERFLOW, E2E_RELAY: RELAY = path.join(APP, "dist/relay.cjs"), E2E_COMPAT: COMPAT } = process.env;
const P = { microsoft: 18600, web: 18610, mcp: 18611, agent: 18612, relay: 18613 };
const Z = "zurich@corp.example";
const A = "server@corp.example";
const MCP_TOKEN = "m".repeat(40);
const CLIENT = "c".repeat(40);
const READER = "e".repeat(40);
const KEY = "agent-key-of-the-test";
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "relay-mail-e2e-"));
const wsl = (p) => p.replace(/^(\w):/, (_, d) => `/mnt/${d.toLowerCase()}`).replaceAll("\\", "/");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const nowS = () => Math.floor(Date.now() / 1000);

const running = [];
const output = { web: "", mcp: "", agent: "", relay: "", microsoft: "" };
function start(name, command, args, env, cwd = dir) {
  const p = spawn(command, args, { cwd, env, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
  for (const s of [p.stdout, p.stderr]) s.on("data", (d) => (output[name] += d));
  running.push(p);
  return p;
}
const linux = (name, env, ...args) => start(name, "wsl.exe", ["-e", "env", "-i", ...Object.entries(env).map(([k, v]) => `${k}=${v}`), ...args], process.env);
async function until(what, check, ms = 30_000) {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(200)) {
    const v = await (async () => check())().catch(() => null);
    if (v) return v;
  }
  throw new Error(`timed out: ${what}`);
}
const ok = (what) => console.log(`ok  ${what}`);

const microsoft = async (what, o) => (await fetch(`http://127.0.0.1:${P.microsoft}/control/${what}`, { method: "POST", body: JSON.stringify(o ?? {}) })).json();
const web = (p, o = {}) => fetch(`http://127.0.0.1:${P.web}${p}`, o);
const mailboxes = async () => (await (await web("/api/mail/accounts", { headers: { Authorization: `Bearer ${MCP_TOKEN}` } })).json()).accounts;

async function call(name, args, extra = {}) {
  const params = { name, arguments: args, _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": { elicitation: { form: {} } } }, ...extra };
  const r = await fetch(`http://127.0.0.1:${P.mcp}/mcp`, {
    method: "POST",
    headers: { Authorization: `Bearer ${CLIENT}`, "Content-Type": "application/json", Accept: "application/json, text/event-stream", "MCP-Protocol-Version": "2026-07-28" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params }),
  });
  const line = (await r.text()).split("\n").find((l) => l.startsWith("data: "));
  return JSON.parse(line.slice(6)).result;
}
const tool = async (name, args) => JSON.parse((await call(name, args)).content[0].text);
async function approve(name, args) {
  const form = await call(name, args);
  assert.equal(form.resultType, "input_required", JSON.stringify(form).slice(0, 300));
  const r = await call(name, args, { requestState: form.requestState, inputResponses: { approval: { action: "accept", content: { decision: "send" } } } });
  return { form: form.inputRequests.approval.params.message, receipt: JSON.parse(r.content[0].text) };
}

function relay(token, stateDir) {
  return start("relay", process.execPath, ["--require", path.join(here, "preload.cjs"), RELAY], {
    ...process.env, NODE_PATH: path.join(APP, "node_modules"), E2E_MICROSOFT: `http://127.0.0.1:${P.microsoft}`,
    STATE_DIR: stateDir, RELAY_APP_DIR: APP, RELAY_PORT: String(P.relay), HOST_LABEL: "e2e-pc", RELAY_ENGINE: "rust", RELAY_ENGINE_DIR: path.join(dir, "no-engine"),
    SERVER_URL: `http://127.0.0.1:${P.web}`, SERVER_TOKEN: token, BROWSER_CHANNEL: "chrome",
    BROWSER_ARGS: `--proxy-server=http://127.0.0.1:${P.microsoft} --ignore-certificate-errors`,
  });
}

async function servers() {
  spawnSync("wsl.exe", ["-e", "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=login.microsoftonline.com", "-keyout", wsl(path.join(dir, "key.pem")), "-out", wsl(path.join(dir, "cert.pem"))], { windowsHide: true });
  start("microsoft", "wsl.exe", ["-e", "bash", "-lc", `exec node '${wsl(path.join(here, "microsoft.mjs"))}' ${P.microsoft} '${wsl(path.join(dir, "cert.pem"))}' '${wsl(path.join(dir, "key.pem"))}'`], process.env);
  await until("fake Microsoft", async () => (await fetch(`http://127.0.0.1:${P.microsoft}/`)).ok);
  const state = `/tmp/relay-mail-e2e-${process.pid}`;
  spawnSync("wsl.exe", ["-e", "mkdir", "-p", state], { windowsHide: true });
  fs.mkdirSync(path.join(dir, "ui"));
  fs.writeFileSync(path.join(dir, "ui/404.html"), "<html><head></head><body>404</body></html>");
  linux("web", { UI_DIR: wsl(path.join(dir, "ui")), HOSTNAME: "127.0.0.1", PORT: P.web, APP_DB: `${state}/web/app.db`, APP_URL: `http://127.0.0.1:${P.web}`, BETTER_AUTH_SECRET: "s".repeat(40), ADMIN_EMAIL: "admin@e2e.example", ADMIN_PASSWORD: "a-long-password", MCP_TOKEN, CONTROL_SOCKET: `${state}/none.sock` }, process.env.E2E_WEB ?? `${BIN}/teamsrelay-web`);
  await until("web app", async () => (await web("/healthz")).status < 500);
  if (COMPAT) return;
  const put = (name, v) => (fs.writeFileSync(path.join(dir, name), JSON.stringify(v)), wsl(path.join(dir, name)));
  const tokens = put("tokens.json", { accounts: { [A]: { provider: "microsoft", client_id: "27922004-5251-4030-b22d-91ecd9a37ea4", refresh_token: `SERVERRT.${A}.1` } } });
  spawnSync("wsl.exe", ["-e", "cp", tokens, `${state}/tokens.json`], { windowsHide: true });
  const fonti = put("fonti.json", [{ tipo: "rele", id: `rele::${Z}`, nome: "Zurich", account: Z }]);
  linux("agent", { API_KEY: KEY, PORTA: P.agent, FONTI: fonti, TOKENS: `${state}/tokens.json`, TOKEN_POSTA: `${state}/tp.json`, ACCESSI: `${state}/acc.json`, BATTITO: `${state}/bat.json`, ANDROID_DB: `${state}/none`, TZ: "Europe/Rome", OE_RETE_PROVA: `http://127.0.0.1:${P.microsoft}`, RELE_URL: `http://127.0.0.1:${P.mcp}` }, `${BIN}/agente`);
  linux("mcp", { MCP_HTTP_TOKEN: CLIENT, COMMUNICATION_ID_KEY: CLIENT, EVERFLOW_TOKEN: READER, MCP_HTTP_HOSTS: `127.0.0.1:${P.mcp}`, PORT: P.mcp, OUTLOOK_MCP_BROKER_URL: `http://127.0.0.1:${P.agent}/api/token-posta`, OUTLOOK_MCP_BROKER_KEY: KEY, OUTLOOK_MCP_TEAMS_URL: `http://127.0.0.1:${P.web}/mcp`, OUTLOOK_MCP_TEAMS_TOKEN: MCP_TOKEN, MCP_PUBLIC_URL: "https://mcp.e2e.example/communication", SCHEDULE_FILE: `${state}/scheduled.json`, OUTLOOK_MCP_TEST_REST: `http://127.0.0.1:${P.microsoft}/outlook.office.com/api/v2.0` }, `${BIN}/communication-mcp`);
  await until("MCP", async () => (await fetch(`http://127.0.0.1:${P.mcp}/healthz`)).ok);
  await until("agent", async () => (await fetch(`http://127.0.0.1:${P.agent}/api/salute`)).status === 401);
}

// Three accounts on another computer, as added in the app: the relay is the one of slot 3
async function slot3() {
  const origin = { Origin: `http://127.0.0.1:${P.web}`, "Content-Type": "application/json" };
  const r = await web("/api/auth/sign-in/email", { method: "POST", headers: origin, body: JSON.stringify({ email: "admin@e2e.example", password: "a-long-password" }) });
  assert.equal(r.status, 200, await r.text());
  const cookie = r.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
  const all = [];
  for (let i = 0; i < 3; i++) all.push(await (await web("/api/accounts", { method: "POST", headers: { ...origin, cookie }, body: '{"relay":true}' })).json());
  assert.equal(all[2].slot, 3);
  return { token: all[2].token, others: all, cookie };
}

function stateDir() {
  const s = path.join(dir, "state");
  fs.mkdirSync(s);
  fs.writeFileSync(path.join(s, "token"), "r".repeat(32));
  const expiresOn = nowS() + 20 * 3600;
  // Teams signed in, its engine missing on purpose: the mail works without it
  fs.writeFileSync(path.join(s, "light-token.json"), JSON.stringify({ refreshToken: "SECRETRT.teams.1", clientId: "5e3ce6c0-2b1f-4285-8d4b-75ee78787346", tenantId: "11111111-2222-3333-4444-555555555555", region: "emea", expiresOn }));
  fs.writeFileSync(path.join(s, "mail-token.json"), JSON.stringify({ refreshToken: `SECRETRT.${Z}.1`, tenantId: "11111111-2222-3333-4444-555555555555", address: Z, expiresOn }));
  return s;
}
const status = (s) => JSON.parse(fs.readFileSync(path.join(s, "status.json"), "utf8"));

async function compat() {
  await servers();
  const { token, cookie } = await slot3();
  const s = stateDir();
  relay(token, s);
  const st = await until("a sync the server took", () => (status(s).lastSync ? status(s) : null));
  await sleep(4000);
  const list = await (await web("/api/accounts", { headers: { cookie } })).json();
  const row = (list.accounts ?? list).find((a) => a.slot === 3);
  const m = await web("/api/mail/accounts", { headers: { Authorization: `Bearer ${MCP_TOKEN}` } });
  console.log(JSON.stringify({ relayBuild: st.build, lastSync: !!st.lastSync, statusMail: status(s).mail ?? "not in status.json", serverSeesComputer: JSON.stringify(row).includes("e2e-pc"), mailRoute: m.status, mailboxes: m.status === 200 ? (await m.json()).accounts : null }));
  assert.ok(JSON.stringify(row).includes("e2e-pc"));
}

async function main() {
  await servers();
  const { token, others } = await slot3();
  const s = stateDir();
  let pc = relay(token, s);
  await until("the mailbox online", async () => (await mailboxes())[0]?.status === "ok");
  assert.deepEqual(await mailboxes(), [{ address: Z, slot: 3, online: true, status: "ok", message: "" }]);
  await until("status.json", () => status(s).mail === "ok");
  ok(`relay connected: slot 3, status.json mail=${status(s).mail} while Teams' engine is missing (state=${status(s).state})`);

  const subject = "Secret subject 4711";
  for (let i = 1; i <= 3; i++) await microsoft("mail", { upn: Z, subject: `${subject} ${i}`, text: `private text ${i}` });
  const first = await microsoft("mail", { upn: Z, subject: "with a file", text: "see attached" });
  await microsoft("file", { upn: Z, id: first, name: "plan.bin", size: 5_000_000 });
  await microsoft("mail", { upn: A, subject: "for the server", text: "x" });

  const accounts = (await tool("communication_accounts", {})).accounts.filter((a) => a.provider === "outlook");
  assert.deepEqual(accounts.map((a) => [a.account_id, a.status]), [[`outlook:${A}`, "ok"], [`outlook:${Z}`, "ok"]]);
  ok(`accounts: ${accounts.map((a) => a.account_id).join(", ")}`);

  await microsoft("log");
  const id = `outlook:${Z}`;
  const list = (await tool("email_list", { account_id: id, limit: 3, unread_only: true })).data.items;
  assert.equal(list.length, 3);
  const found = (await tool("email_search", { account_id: id, query: `${subject} 2` })).data.items;
  assert.equal(found.length, 1);
  const read = (await tool("email_read", { account_id: id, message_id: found[0].id })).data;
  assert.equal(read.Body.Content, "private text 2");
  await tool("email_manage", { account_id: id, message_id: found[0].id, action: "read" });
  assert.equal((await tool("email_list", { account_id: id, unread_only: true })).data.items.length, 3);
  const folders = (await tool("email_folders", { account_id: id })).data.items.map((f) => f.display_name);
  assert.deepEqual(folders, ["Inbox", "SentItems", "Drafts"]);
  let log = await microsoft("log");
  assert.ok(log.length && log.every((e) => e.via === "relay"));
  ok(`list, search, read, mark read, folders: ${log.length} requests, all from the PC`);

  const withFile = (await tool("email_search", { account_id: id, query: "with a file" })).data.items[0];
  const files = (await tool("email_attachments", { account_id: id, message_id: withFile.id })).data.items;
  const { download_url } = (await tool("email_attachment", { account_id: id, attachment_id: files[0].id, download: true })).data;
  const at = Date.now();
  const bytes = await (await fetch(download_url.replace(/^https?:\/\/[^/]+(\/communication)?/, `http://127.0.0.1:${P.mcp}`))).arrayBuffer();
  assert.equal(bytes.byteLength, 5_000_000);
  ok(`5,000,000 byte attachment downloaded in ${Date.now() - at} ms`);

  await microsoft("log");
  // 6,000,000 base64 characters is the most a tool call carries per file: 5 MB in two files, one of them in ranges
  const data = Buffer.alloc(4_400_000, "a").toString("base64");
  const args = { account_id: id, to: ["bob@x.example"], subject: "Offer 4711", text: "Hello Bob", files: [{ name: "big.bin", mime_type: "", data }, { name: "small.bin", mime_type: "", data: Buffer.alloc(842_880, "b").toString("base64") }] };
  const { form, receipt } = await approve("email_send", args);
  assert.ok(form.startsWith(`From: ${Z}\nTo: bob@x.example\nSubject: Offer 4711\nAttachments: big.bin, small.bin`), form);
  assert.equal(receipt.data.status, "confirmed");
  const sent = (await microsoft("box", { upn: Z })).find((m) => m.folder === "SentItems");
  assert.deepEqual(sent.files, [["big.bin", 4_400_000], ["small.bin", 842_880]]);
  log = await microsoft("log");
  const ranges = log.filter((e) => e.path === "upload");
  assert.deepEqual(ranges.map((e) => [e.via, e.range, e.auth]), [["relay", "bytes 0-3145727/4400000", false], ["relay", "bytes 3145728-4399999/4400000", false]]);
  assert.ok(log.every((e) => e.via === "relay"));
  ok(`sent through the approval form with 5 MB in two files: receipt ${receipt.data.status}, ranges ${ranges.map((e) => e.range.split(" ")[1]).join(", ")}`);

  // the other mailbox still goes with the server's token
  await tool("email_list", { account_id: `outlook:${A}` });
  assert.ok((await microsoft("log")).filter((e) => e.path).every((e) => e.via === "server" && e.upn === A));
  ok("the mailbox of the server is read from the server, as before");

  // an access token refused, then the refresh token too: the hidden browser signs in again
  await microsoft("revoke", { upn: Z });
  assert.equal((await tool("email_list", { account_id: id, limit: 1 })).data.items.length, 1);
  log = await microsoft("log");
  assert.deepEqual(log.map((e) => e.status ?? e.grant), [401, "refresh_token", 200]);
  ok("access token refused by Outlook: renewed on the PC, same call answered");
  await microsoft("revoke", { upn: Z, refresh: true });
  const refused = await tool("email_list", { account_id: id });
  assert.equal(refused.code, "MAILBOX_SIGN_IN");
  await until("the sign-in of the hidden browser", async () => !(await tool("email_list", { account_id: id, limit: 1 })).code, 60_000);
  log = await microsoft("log");
  assert.deepEqual(log.filter((e) => e.via === "browser").map((e) => [e.client, e.prompt, e.upn]), [["9199bf20-a13f-4107-85dc-02114787ef48", "none", Z]]);
  ok(`refresh token ended: "${refused.message}"; the hidden browser signed in again, mail back`);

  // Everflow's own source, over its own transport
  const load = (f) => import(pathToFileURL(path.join(EVERFLOW, "src/watchers", f)).href);
  const { createOeMailState, httpOeCall, scanOeMail } = await load("oemail.ts");
  const state = createOeMailState({ accounts: [A, Z], since: new Date(Date.now() - 3600_000).toISOString() });
  const everflow = async () => {
    const out = [];
    const errors = [];
    await scanOeMail(httpOeCall({ url: `http://127.0.0.1:${P.mcp}`, token: READER }), state, (r) => out.push(r), undefined, undefined, (e) => errors.push([e.account, e.code, e.status, e.reason]));
    return { mails: out.filter((r) => r.message_id), last: out.at(-1), errors };
  };
  await sleep(5200); // the MCP keeps the list of mailboxes 5 s: the refusal above is still in it
  let e = await everflow();
  assert.deepEqual([e.errors, e.last.failed], [[], undefined]);
  assert.equal(e.mails.filter((m) => m.account === Z && !m.sender_is_me).length, 4);
  assert.equal(e.mails.filter((m) => m.account === Z && m.sender_is_me).length, 1);
  assert.equal(e.mails.filter((m) => m.account === A).length, 1);
  ok(`Everflow: ${e.mails.length} mails of both mailboxes, no error, checkpoint ${e.last.checkpoint}`);
  const held = state.floors.get(Z);

  const events = async () => (await (await fetch(`http://127.0.0.1:${P.agent}/api/eventi?inizio=2026-12-28T00:00:00&fine=2026-12-29T00:00:00`, { headers: { Authorization: `Bearer ${KEY}` } })).json());
  const titles = (v) => v.eventi.map((x) => x.title).sort();
  assert.deepEqual(titles(await events()), [`Meeting of ${A}`, `Meeting of ${Z}`]);
  const evs = await tool("calendar_events", { account_id: id, start: "2026-12-28T00:00:00Z", end: "2026-12-29T00:00:00Z" });
  assert.equal(evs.events.length, 1);
  ok("calendar: the agent reads both, the MCP too");

  // the PC goes off
  pc.kill();
  await until("offline", async () => (await mailboxes())[0].status === "offline");
  const t0 = Date.now();
  const off = await tool("email_list", { account_id: id });
  const took = Date.now() - t0;
  assert.equal(off.code, "MAILBOX_OFFLINE");
  assert.ok(took < 2000);
  assert.ok((await tool("email_list", { account_id: `outlook:${A}` })).data.items.length);
  ok(`PC off: "${off.message}" in ${took} ms, the other mailbox works`);
  await microsoft("mail", { upn: Z, subject: "while off", text: "arrived with the PC off" });
  await microsoft("mail", { upn: A, subject: "server meanwhile", text: "x" });
  await sleep(5000); // the list the MCP keeps
  e = await everflow();
  assert.deepEqual(e.last.failed, [Z]);
  assert.equal(state.floors.get(Z), held);
  assert.equal(e.last.checkpoint, held);
  assert.deepEqual(e.mails.map((m) => m.conversation_title), ["server meanwhile"]);
  ok(`Everflow with the PC off: ${JSON.stringify(e.errors)}, its checkpoint stays ${held}, the other mailbox read`);
  await sleep(15_500); // the cache of the agent
  assert.deepEqual(titles(await events()), [`Meeting of ${A}`, `Meeting of ${Z}`]);
  ok("calendar with the PC off: the events of the last read stay");

  // and comes back
  pc = relay(token, s);
  await until("the mailbox back", async () => (await mailboxes())[0].status === "ok");
  await sleep(5200);
  e = await everflow();
  assert.deepEqual([e.errors, e.last.failed], [[], undefined]);
  assert.deepEqual(e.mails.map((m) => m.conversation_title), ["while off"]);
  ok("PC back: Everflow reads the mail that came meanwhile, nothing lost");

  // another relay token does not get this mailbox: said here with the real relay on the token of slot 1
  pc.kill();
  await until("offline", async () => (await mailboxes())[0].status === "offline");
  output.relay = "";
  pc = relay(others[0].token, s);
  await until("the refusal", () => output.relay.includes("another account serves this mailbox"));
  assert.deepEqual((await mailboxes()).map((m) => [m.slot, m.status]), [[3, "offline"]]);
  ok("the token of slot 1 cannot serve the mailbox of slot 3");

  const logs = Object.entries(output).filter(([k]) => k !== "microsoft");
  for (const [name, all] of logs) {
    assert.ok(all.length > 0, name);
    // the start of a download link, cut at 100 characters by the MCP: not a token, and no use without its end
    const text = all.replace(/\/files\/eyJ\w{90,95}(?= )/g, "/files/...");
    // the calendar agent names its own sources by label only; no address, subject, text or credential in any of them
    for (const secret of [/SECRET\w*/, /4711/, /private text/, /while off/, new RegExp(Z), /bob@x/, new RegExp(token), /eyJ/, /authtoken/]) assert.doesNotMatch(text, secret, `${name}: ${secret}`);
  }
  ok(`logs of ${logs.map(([k, v]) => `${k} (${v.split("\n").length} lines)`).join(", ")}: no token, address, subject or text`);
  // the files of the server hold tokens of its own mailbox (SERVER...), none of this one (SECRET...)
  const grep = spawnSync("wsl.exe", ["-e", "bash", "-c", `grep -rlaE 'SECRET' /tmp/relay-mail-e2e-${process.pid}; true`], { windowsHide: true, encoding: "utf8" });
  assert.equal(grep.stdout.trim(), "");
  ok("no token of the mailbox in any file of the server");
}

try {
  await (COMPAT ? compat() : main());
  console.log("PASS");
} catch (e) {
  console.error(e);
  for (const [k, v] of Object.entries(output)) console.error(`--- ${k}\n${v.split("\n").slice(-25).join("\n")}`);
  process.exitCode = 1;
} finally {
  for (const p of running) p.kill();
  spawnSync("wsl.exe", ["-e", "bash", "-c", `pkill -f '${P.microsoft} ' ; pkill -x agente; pkill -x communication-m; pkill -x teamsrelay-web; rm -rf /tmp/relay-mail-e2e-${process.pid}; true`], { windowsHide: true });
  await sleep(3000);
  // a WSL process of the run may still sit in it: left to the temp folder then
  try {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 });
  } catch {
    console.error(`left behind: ${dir}`);
  }
  process.exit();
}
