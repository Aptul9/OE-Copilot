// The address Teams reaches this worker at, as the calling stack reads it: an observable of the web client. Trouter gives
// another one when its connection was made again, and a call in progress moves its links there.
const TROUTER_URL = /^https:\/\/[a-z0-9.-]+\.trouter\.teams\.microsoft\.com(:\d+)?\//i;

export const trouterUrlOk = (url) => TROUTER_URL.test(url);

// `connected`: the state of the service whose address counts
export function trouterUrlOf(service, first, connected) {
  let url = first;
  const listeners = new Set();
  service.onStateChanged((state, next) => {
    if (state !== connected || !next || next === url || !trouterUrlOk(next)) return;
    url = next;
    for (const listener of [...listeners]) listener(url);
  });
  const trouterUrl = () => url;
  for (const k of ["changed", "on", "once", "onAsync", "onceAsync", "changedAsync"]) {
    trouterUrl[k] = (listener) => {
      if (k === "changed") listeners.add(listener);
      return { dispose: () => void listeners.delete(listener) };
    };
    trouterUrl[k].off = (listener) => void listeners.delete(listener);
  }
  return { trouterUrl, getTrouterUrlAsync: async () => url };
}
