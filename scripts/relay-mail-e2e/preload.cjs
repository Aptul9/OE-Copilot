// Loaded into the relay by run.mjs: its fetches to Microsoft go to microsoft.mjs, any other host but this computer fails.
const base = process.env.E2E_MICROSOFT;
const real = globalThis.fetch;
globalThis.fetch = (input, init = {}) => {
  const url = new URL(input instanceof Request ? input.url : String(input));
  if (url.hostname === "127.0.0.1") return real(input, init);
  if (!["outlook.office.com", "login.microsoftonline.com"].includes(url.hostname)) return Promise.reject(new TypeError(`e2e: no way to ${url.hostname}`));
  return real(`${base}/${url.hostname}${url.pathname}${url.search}`, { ...init, headers: { ...init.headers, "x-e2e-relay": "1" } });
};
