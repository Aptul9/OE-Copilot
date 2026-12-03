import fs from "node:fs";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { GET } from "../src/app/api/chiamate-preparate/route";
import { azzeraMemoria } from "@/lib/core/agente";
import { chiama } from "@/lib/core/api";
import { chiudiArchivio } from "@/lib/core/archivio";
import { raccogli } from "@/lib/core/eventi";
import { azzeraFeed } from "@/lib/core/ics";
import { fissaOra } from "@/lib/core/orologio";
import { loadConfig } from "@/lib/core/stato";
import { avviaAgenteFinto, CHIAVE_AGENTE, cartellaDati, copiaIcs, type AgenteFinto } from "./agente-condivisione";

// "Prepara call" sulla scheda di una riunione: la voce resta nella configurazione (chiamate_preparate) e Everflow la legge da
// /api/chiamate-preparate con la chiave dell'agente, per preparare la chat prima della call.

const SERCO = "antonio@serco.example";
let dati: string;
let agente: AgenteFinto;

beforeEach(async () => {
  dati = cartellaDati();
  copiaIcs(dati, "builtin::festivita-it", "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n");
  agente = await avviaAgenteFinto([
    { account: SERCO, title: "Riunione di team", start: "2026-10-13T09:00:00", end: "2026-10-13T10:00:00", organizer: "Anna", online_url: "https://teams.example/j/1" },
  ]);
  process.env.OE_DATI = dati;
  process.env.AGENTE_URL = agente.url;
  process.env.AGENTE_CHIAVE = CHIAVE_AGENTE;
  delete process.env.GATEWAY_DB;
  for (const m of ["log", "info", "warn", "error"] as const) vi.spyOn(console, m).mockImplementation(() => {});
  fissaOra(Date.UTC(2026, 9, 13, 6, 0, 0));
  azzeraMemoria();
  azzeraFeed();
});

afterEach(async () => {
  await agente.chiudi();
  chiudiArchivio();
  fissaOra(null);
  fs.rmSync(dati, { recursive: true, force: true });
  for (const n of ["OE_DATI", "AGENTE_URL", "AGENTE_CHIAVE"]) delete process.env[n];
  vi.restoreAllMocks();
});

// come la manda la pagina: orari già passati all'ora del dispositivo
const evento = (id: string, extra: Record<string, unknown> = {}) => ({
  id, title: "Riunione di team", start: "2026-10-13T07:00:00.000Z", end: "2026-10-13T08:00:00.000Z", allDay: false, account: SERCO, alias: "Serco",
  calendar: "Calendario", organizer: "Anna", organizer_email: "anna@serco.example", online_url: "https://teams.example/j/1", web_link: null, ...extra,
});

type Risposta = { ok: boolean; error?: string; chiave?: string; chiamate_preparate?: Record<string, unknown>[] };

describe("prepara_chiamata e annulla_chiamata", () => {
  it("segna, segna di nuovo lo stesso evento (una voce sola), annulla", async () => {
    const r = (await chiama("prepara_chiamata", [evento("ev-1")])) as Risposta;
    expect(r.ok).toBe(true);
    expect(r.chiave).toBe("ev-1");
    expect(r.chiamate_preparate).toEqual([
      {
        chiave: "ev-1", id: "ev-1", title: "Riunione di team", start: "2026-10-13T07:00:00.000Z", end: "2026-10-13T08:00:00.000Z", account: SERCO, alias: "Serco",
        calendar: "Calendario", organizer: "Anna", organizer_email: "anna@serco.example", online_url: "https://teams.example/j/1", web_link: "", segnata_il: "2026-10-13T06:00:00.000Z",
      },
    ]);
    const di_nuovo = (await chiama("prepara_chiamata", [evento("ev-1", { title: "Riunione spostata" })])) as Risposta;
    expect(di_nuovo.chiamate_preparate).toHaveLength(1);
    expect(loadConfig().chiamate_preparate).toMatchObject([{ chiave: "ev-1", title: "Riunione spostata" }]);
    await chiama("prepara_chiamata", [evento("ev-2")]);
    expect(await chiama("annulla_chiamata", ["ev-1"])).toMatchObject({ ok: true, chiamate_preparate: [{ chiave: "ev-2" }] });
    expect(loadConfig().chiamate_preparate).toHaveLength(1);
  });

  it("un evento di tutto il giorno, personale o senza id non si segna e non cambia niente", async () => {
    for (const e of [evento("ev-1", { allDay: true }), evento("ev-1", { is_local: true }), evento("", {}), { title: "x" }, "non un evento"]) {
      const r = (await chiama("prepara_chiamata", [e])) as Risposta;
      expect(r.ok).toBe(false);
      expect(r.error).toBeTruthy();
    }
    expect(loadConfig().chiamate_preparate).toBeUndefined();
  });
});

describe("GET /api/chiamate-preparate", () => {
  const chiedi = (q: string, intestazioni: Record<string, string> = { authorization: `Bearer ${CHIAVE_AGENTE}` }) =>
    GET(new Request(`http://gateway:3000/api/chiamate-preparate?${q}`, { headers: intestazioni }));
  const SETTIMANA = "da=2026-10-12T00:00:00Z&a=2026-10-19T00:00:00Z";

  it("solo con la chiave dell'agente, mai da una pagina web", async () => {
    expect((await chiedi(SETTIMANA, {})).status).toBe(401);
    const sbagliata = await chiedi(SETTIMANA, { authorization: "Bearer sbagliata" });
    expect(sbagliata.status).toBe(401);
    expect(sbagliata.headers.get("www-authenticate")).toMatch(/^Bearer/);
    expect((await chiedi(SETTIMANA, { authorization: `Bearer ${CHIAVE_AGENTE}`, origin: "https://evil.test" })).status).toBe(403);
    process.env.AGENTE_CHIAVE = "";
    expect((await chiedi(SETTIMANA, { authorization: "Bearer " })).status).toBe(401);
  });

  it("intervallo mancante, illeggibile o più lungo di 31 giorni: 400", async () => {
    for (const q of ["", "da=2026-10-12T00:00:00Z", "da=ieri&a=oggi", "da=2026-10-19T00:00:00Z&a=2026-10-12T00:00:00Z", "da=2026-10-01T00:00:00Z&a=2026-11-02T00:00:00Z"]) {
      expect((await chiedi(q)).status, q).toBe(400);
    }
  });

  it("la voce segnata con l'evento di adesso; quella di un evento che non c'è più è sparita", async () => {
    const [eventi] = await raccogli(loadConfig(), "2026-10-13T00:00:00", "2026-10-14T00:00:00");
    const id = eventi[0].id as string;
    await chiama("prepara_chiamata", [evento(id, { title: "Titolo vecchio" })]);
    await chiama("prepara_chiamata", [evento("non-esiste")]);
    const r = await chiedi(SETTIMANA);
    expect(r.status).toBe(200);
    const corpo = (await r.json()) as { completo: boolean; chiamate: Record<string, unknown>[] };
    expect(corpo.completo).toBe(true);
    expect(corpo.chiamate).toMatchObject([
      { chiave: id, title: "Riunione di team", start: "2026-10-13T09:00:00", inizio_utc: "2026-10-13T07:00:00Z", fine_utc: "2026-10-13T08:00:00Z", sparita: false, parziale: false },
      { chiave: "non-esiste", inizio_utc: "2026-10-13T07:00:00Z", sparita: true, parziale: false },
    ]);
  });

  it("una voce il cui id non c'è più segue un'altra copia della stessa riunione, se nessuna copia è segnata da sé", async () => {
    const [eventi] = await raccogli(loadConfig(), "2026-10-13T00:00:00", "2026-10-14T00:00:00");
    const id = eventi[0].id as string;
    await chiama("prepara_chiamata", [evento("copia", { title: "FW: Riunione di team" })]);
    await chiama("prepara_chiamata", [evento(id)]);
    const prima = (await (await chiedi(SETTIMANA)).json()) as { chiamate: Record<string, unknown>[] };
    expect(prima.chiamate).toMatchObject([{ chiave: "copia", sparita: true }, { chiave: id, sparita: false }]);
    await chiama("annulla_chiamata", [id]);
    const dopo = (await (await chiedi(SETTIMANA)).json()) as { chiamate: Record<string, unknown>[] };
    expect(dopo.chiamate).toMatchObject([{ chiave: "copia", title: "Riunione di team", start: "2026-10-13T09:00:00", inizio_utc: "2026-10-13T07:00:00Z", sparita: false }]);
  });

  it("l'agente non risponde: parziale, e niente è dato per sparito", async () => {
    await chiama("prepara_chiamata", [evento("non-esiste")]);
    agente.giu = true;
    azzeraMemoria();
    const corpo = (await (await chiedi(SETTIMANA)).json()) as { completo: boolean; chiamate: Record<string, unknown>[] };
    expect(corpo.completo).toBe(false);
    expect(corpo.chiamate).toMatchObject([{ chiave: "non-esiste", sparita: false, parziale: true }]);
  });

  it("una voce fuori dall'intervallo non esce", async () => {
    await chiama("prepara_chiamata", [evento("lontana", { start: "2026-12-01T09:00:00Z", end: "2026-12-01T10:00:00Z" })]);
    expect(((await (await chiedi(SETTIMANA)).json()) as { chiamate: unknown[] }).chiamate).toEqual([]);
  });
});
