import { chiamatePreparate, chiaveValida, leggiIntervallo } from "@/lib/core/chiamate";

// Per Everflow: le riunioni segnate con "Prepara call". Entra solo chi ha la chiave dell'agente (Bearer AGENTE_CHIAVE) e mai una pagina
// web (una richiesta con Origin si rifiuta). Parametri: da e a, date e ore ISO, al più 31 giorni.
export const dynamic = "force-dynamic";

const risposta = (stato: number, corpo: unknown, extra: Record<string, string> = {}) =>
  Response.json(corpo, { status: stato, headers: { "Cache-Control": "no-store", ...extra } });

export async function GET(req: Request) {
  if (req.headers.has("origin")) return risposta(403, { error: "Richieste da pagine web non ammesse" });
  if (!chiaveValida(req.headers.get("authorization"))) return risposta(401, { error: "Missing or invalid Bearer token" }, { "WWW-Authenticate": 'Bearer realm="oe-copilot"' });
  const r = leggiIntervallo(new URL(req.url).searchParams);
  if ("errore" in r) return risposta(400, { error: r.errore });
  return risposta(200, await chiamatePreparate(r));
}
