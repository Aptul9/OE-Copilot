import crypto from "node:crypto";
import { config } from "../config";
import { ANNULLATO_RE, titoloBase, type Ev } from "./caselle";
import { raccogli, tuttiAccesi } from "./eventi";
import { ErroreData, iso, istante, naiveLocale, parseBound, piuGiorni, type Naive } from "./fuso";
import { loadConfig } from "./stato";

// Le riunioni segnate con "Prepara call" (prepara_chiamata in api.ts), come le legge Everflow da /api/chiamate-preparate per preparare la
// chat prima della call. Il gateway in Rust fa lo stesso in chiamate.rs.

const GIORNO = 86_400_000;
const GIORNI_MAX = 31;
/** I campi della voce che l'evento letto adesso aggiorna: una riunione spostata porta l'orario e il titolo nuovi. */
const CAMPI_EVENTO = ["title", "start", "end", "account", "alias", "calendar", "organizer", "organizer_email", "online_url", "web_link"];

/** Bearer con AGENTE_CHIAVE, confronto in tempo costante; senza chiave configurata non entra nessuno. */
export function chiaveValida(autorizzazione: string | null): boolean {
  const segreto = config.agenteChiave;
  if (!segreto || !autorizzazione) return false;
  const m = /^Bearer\s+(\S+)\s*$/i.exec(autorizzazione);
  if (!m?.[1]) return false;
  const a = Buffer.from(m[1], "utf8");
  const b = Buffer.from(segreto, "utf8");
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}

export type Intervallo = { da: Naive; a: Naive };

/** `da` e `a`, date e ore ISO (con lo scarto, o in ora di Roma): `a` dopo `da`, al più 31 giorni. */
export function leggiIntervallo(q: URLSearchParams): Intervallo | { errore: string } {
  const [da, a] = [q.get("da"), q.get("a")];
  if (!da || !a) return { errore: "da, a: servono due date e ore ISO" };
  let inizio: Naive, fine: Naive;
  try {
    inizio = parseBound(da);
    fine = parseBound(a);
  } catch (e) {
    if (!(e instanceof ErroreData)) throw e;
    return { errore: "da, a: servono due date e ore ISO" };
  }
  const durata = istante(fine) - istante(inizio);
  if (durata <= 0 || durata > GIORNI_MAX * GIORNO) return { errore: `a: dopo da, al più ${GIORNI_MAX} giorni` };
  return { da: inizio, a: fine };
}

/** L'istante di un orario dell'evento o della voce (con lo scarto, o in ora di Roma); null se non si legge. */
function msDi(testo: unknown): number | null {
  try {
    return istante(naiveLocale(String(testo ?? "")));
  } catch (e) {
    if (e instanceof ErroreData) return null;
    throw e;
  }
}

const utc = (ms: number | null) => (ms === null ? null : new Date(ms).toISOString().slice(0, 19) + "Z");

/** Il titolo con cui si riconoscono due copie della stessa riunione, come in senzaDoppioni: senza FW/RE, in minuscolo. */
const titoloCopia = (t: unknown) => titoloBase(String(t || "").trim()).toLowerCase();

/**
 * Le voci segnate dell'intervallo: quelle con l'inizio segnato da un giorno prima di `da` fino ad `a`, o il cui evento comincia adesso fra
 * `da` e `a`. Si legge da un giorno prima, così si ritrova anche la riunione appena prima di `da`. Una voce il cui id non c'è più segue
 * un'altra copia della stessa riunione (stesso titolo, stessi orari), purché nessuna copia sia segnata da sé: la stessa riunione arriva da più
 * caselle, e la lettura può tenerne una diversa da quella segnata. `sparita` solo se tutte le sorgenti hanno risposto: l'evento non c'è più,
 * o è annullato; altrimenti `parziale`.
 */
export async function chiamatePreparate({ da, a }: Intervallo): Promise<{ completo: boolean; chiamate: Record<string, unknown>[] }> {
  const cfg = loadConfig();
  const primo = piuGiorni(da, -1);
  const [eventi, errori, meta] = await raccogli(tuttiAccesi(cfg), iso(primo), iso(a), false);
  const completo = !errori.length && !meta.outlook_starting && !meta.stale;
  const perId = new Map<unknown, Ev>();
  for (const e of eventi) if (!perId.has(e.id)) perId.set(e.id, e);
  const [primoMs, daMs, aMs] = [istante(primo), istante(da), istante(a)];
  const voci = Array.isArray(cfg.chiamate_preparate) ? cfg.chiamate_preparate : [];
  const segnati = new Set(voci.map((v) => v?.id).filter((id) => typeof id === "string"));
  const copia = (v: { title?: unknown; start?: unknown; end?: unknown }) => {
    const [titolo, inizio, fine] = [titoloCopia(v.title), msDi(v.start), msDi(v.end)];
    if (inizio === null) return undefined;
    const copie = eventi.filter((e) => titoloCopia(e.title) === titolo && msDi(e.start) === inizio && msDi(e.end) === fine);
    return copie.some((e) => segnati.has(e.id)) ? undefined : copie[0];
  };
  const chiamate: Record<string, unknown>[] = [];
  for (const v of voci) {
    if (!v || typeof v !== "object") continue;
    const ev = perId.get(v.id) ?? copia(v);
    const segnato = msDi(v.start);
    const ora = ev ? msDi(ev.start) : null;
    if (!((segnato !== null && segnato >= primoMs && segnato <= aMs) || (ora !== null && ora >= daMs && ora <= aMs))) continue;
    const voce: Record<string, unknown> = { ...v };
    if (ev) for (const k of CAMPI_EVENTO) if (ev[k] !== undefined) voce[k] = ev[k];
    voce.inizio_utc = utc(msDi(voce.start));
    voce.fine_utc = utc(msDi(voce.end));
    voce.sparita = completo && (!ev || ANNULLATO_RE.test(String(ev.title || "")));
    voce.parziale = !completo;
    chiamate.push(voce);
  }
  return { completo, chiamate };
}
