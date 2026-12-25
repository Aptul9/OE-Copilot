// Loaded before the calling worker by its tests (node --import): what the worker asks of Teams goes to the fake service of
// the test on 127.0.0.1, with the host it was for in a header, and nothing else leaves.
const port = process.env.FAKE_TEAMS_PORT;
const realFetch = globalThis.fetch;
const RealWebSocket = globalThis.WebSocket;

globalThis.fetch = async (input, init) => {
  const request = new Request(input, init);
  const url = new URL(request.url);
  const headers = new Headers(request.headers);
  headers.set("x-fake-host", url.host);
  const body = ["GET", "HEAD"].includes(request.method) ? undefined : await request.arrayBuffer();
  return realFetch(`http://127.0.0.1:${port}${url.pathname}${url.search}`, { method: request.method, headers, body, signal: request.signal });
};

globalThis.WebSocket = class extends RealWebSocket {
  constructor(url) {
    const u = new URL(url);
    super(`ws://127.0.0.1:${port}${u.pathname}${u.search}`);
  }
};
