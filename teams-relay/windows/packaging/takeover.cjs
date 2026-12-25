// The parts of takeover.ps1 that read JSON of pm2 (its keys differ only by case, which Windows PowerShell refuses) and
// SQLite. It sits in relay/ of the package, where better-sqlite3 is found.
const fs = require("node:fs");
const path = require("node:path");

const [what, ...args] = process.argv.slice(2);
const list = (file) => (fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, "utf8")) : []);

const commands = {
  // where the state is, the engine set in relay.env, what else pm2 runs. Nothing else of relay.env is shown.
  facts(folder, dump, app) {
    const env = require("node:util").parseEnv(fs.readFileSync(path.join(folder, "relay.env"), "utf8"));
    const state = env.STATE_DIR || (Number(env.INSTANCE) > 0 ? `state-${env.INSTANCE}` : "state");
    const others = list(dump).map((p) => p.name).filter((name) => name !== app);
    console.log(JSON.stringify({ stateDir: path.resolve(folder, state), engine: env.RELAY_ENGINE ?? "", others: others.join(", ") }));
  },
  // a whole copy also of a database with a write-ahead log, checked after it is written
  async backup(from, to) {
    const Database = require("better-sqlite3");
    if (!fs.existsSync(from)) return console.log("no relay.db yet, nothing to copy");
    const db = new Database(from, { readonly: true });
    await db.backup(to);
    db.close();
    const copy = new Database(to, { readonly: true });
    const check = copy.pragma("integrity_check", { simple: true });
    copy.close();
    if (check !== "ok") throw new Error(`the copy of relay.db is damaged: ${check}`);
    console.log(`relay.db copied (${fs.statSync(to).size} bytes, integrity ok)`);
  },
  // the entry of the app from the list saved before goes back in the current list
  merge(current, before, app) {
    const entry = list(before).filter((p) => p.name === app);
    if (!entry.length) throw new Error(`${app} is not in ${before}`);
    fs.writeFileSync(current, JSON.stringify([...list(current).filter((p) => p.name !== app), ...entry], null, 2));
  },
};
Promise.resolve(commands[what](...args)).catch((e) => {
  console.error(e.message);
  process.exit(1);
});
