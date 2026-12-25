// Stands in for app/dist/relay.cjs in tools/smoke.ps1: same lock file, status.json and stop as the relay, no Teams. What it
// reports comes from control.json in the data folder, read four times a second:
//   state, detail, account, busy, mail   what goes in status.json        silent   writes no status.json
//   exit                     exits with this code            deaf     ignores the request to stop
//   login                    exit code of "relay.cjs login"
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");

const packaged = path.join(__dirname, "..", "version.txt");

if (fs.existsSync("relay.env")) process.loadEnvFile("relay.env");
const state = path.resolve(process.env.STATE_DIR || "state");
fs.mkdirSync(state, { recursive: true });
const lock = path.join(state, "relay.lock");
const control = () => {
  try {
    return JSON.parse(fs.readFileSync("control.json", "utf8"));
  } catch {
    return {};
  }
};

if (process.argv[2] === "login") {
  console.log("fake: sign-in window open");
  const wait = setInterval(() => {
    const { login } = control();
    if (typeof login !== "number") return;
    clearInterval(wait);
    process.exit(login);
  }, 250);
} else {
  try {
    fs.writeFileSync(lock, JSON.stringify({ pid: process.pid, mode: "relay", since: new Date().toISOString() }), { flag: "wx" });
  } catch {
    const holder = JSON.parse(fs.readFileSync(lock, "utf8"));
    let alive = true;
    try {
      process.kill(holder.pid, 0);
    } catch {
      alive = false;
    }
    if (alive) {
      console.error(`relay: the relay is running on this profile (pid ${holder.pid})`);
      process.exit(1);
    }
    fs.writeFileSync(lock, JSON.stringify({ pid: process.pid, mode: "relay", since: new Date().toISOString() }));
  }
  const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  console.log(`fake: start pid=${process.pid} child=${child.pid} package=${fs.existsSync(packaged) ? fs.readFileSync(packaged, "utf8") : ""} engine=${process.env.RELAY_ENGINE ?? ""} engine_dir=${path.relative(__dirname, process.env.RELAY_ENGINE_DIR ?? "") || "own"} node=${process.version} flags=${process.execArgv.join(",")}`);
  const release = () => fs.rmSync(lock, { force: true });
  process.on("SIGINT", () => {
    if (control().deaf) return console.log("fake: stop ignored");
    console.log("fake: stopping");
    child.kill();
    release();
    process.exit(0);
  });
  setInterval(() => {
    const c = control();
    if (typeof c.exit === "number") {
      release();
      process.exit(c.exit);
    }
    fs.utimesSync(lock, new Date(), new Date());
    if (c.silent) return;
    const file = path.join(state, "status.json");
    const status = { v: 1, state: c.state ?? "connecting", detail: c.detail ?? "", account: c.account ?? "", engine: process.env.RELAY_ENGINE ?? "rust", busy: c.busy === true, pid: process.pid, build: "fake", at: new Date().toISOString(), lastSync: null, tokenUntil: null, ...(c.mail && { mail: c.mail }) };
    fs.writeFileSync(`${file}.tmp`, JSON.stringify(status));
    try {
      fs.renameSync(`${file}.tmp`, file);
    } catch {
      // being read right now: written again on the next round
    }
  }, 250);
}
