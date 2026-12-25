// Stands in for the site a relay joins (SERVER_URL), for tools/test-installer.ps1 and tools/update-smoke.ps1:
//   node tests/fake-site.mjs <port> <token> <file>
// Answers the calls of app/src/local/server-link.ts and writes one line for each: method, path, 401 without the token.
import fs from "node:fs";
import http from "node:http";

const [port, token, file] = process.argv.slice(2);
http
  .createServer((req, res) => {
    const { pathname, searchParams } = new URL(req.url ?? "", "http://x");
    const good = req.headers.authorization === `Bearer ${token}`;
    req.resume().on("end", () => {
      fs.appendFileSync(file, `${req.method} ${pathname}${good ? "" : " 401"}\n`);
      const answer = (body, wait = 0) => setTimeout(() => res.writeHead(good ? 200 : 401, { "Content-Type": "application/json" }).end(JSON.stringify(body)), wait);
      if (pathname === "/api/relay/commands") return answer({ added: 1, devices: 0, viewing: null, commands: [] }, searchParams.get("wait") === "0" ? 0 : 5000);
      if (pathname === "/api/relay/have") return answer({ media: [], files: [] });
      if (pathname === "/api/relay/push") return answer({ sent: 0 });
      answer({ ok: true });
    });
  })
  .listen(Number(port), "127.0.0.1");
