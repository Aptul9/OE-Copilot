import { AgenteNonDisponibile, azzeraMemoria, chiedi, inoltriSostituiti, invia } from "./agente";
import type { Ev } from "./caselle";
import { aggiornaCondivisione, creaCondivisione, elencoCondivisioni, eliminaCondivisione, revocaCondivisione, ruotaCondivisione } from "./condivisione";
import { calendariCaselle, calendariExtra, chiaveEliminato, occupato, raccogli, tuttiAccesi } from "./eventi";
import { aggiungiFeed, rimuoviFeed } from "./ics";
import { aggiungiEvento, eliminaEvento } from "./locali";
import { adesso } from "./orologio";
import { leggiPromemoria, provaPromemoria, salvaPromemoria } from "./promemoria";
import { aggiornaLogo, anteprimaLogo, caricaLogo, esitoNegativo, impostaLogo, interfacciaConLoghi, leggiVoci, pulisciLoghi, rinominaLogo, togliLogo } from "./loghi";
import { disiscrivi, iscrivi } from "./promemoria-push";
import { ErroreValore, isDict, messaggio, pyBool, pyStr, testoPulito } from "./py";
import {
  aliasPerAccount,
  confrontaPunti,
  type Config,
  impostaAcceso,
  loadConfig,
  membriGruppo,
  modificaConfig,
  ordineCalendario,
  rinominaNeiGruppi,
} from "./stato";
import { personalizzazione } from "./personalizzazione";
import { dimenticaDisponibilita } from "../disponibilita";
import { aggiornaEtichette, etichetteAccount, indirizziElenco, mandaEtichette } from "./etichette";

// I metodi di app.Api che il servizio Python ui esponeva alla pagina, scritti qui (era app.py, fino al commit 142e789): la lettura e la
// scrittura. Il gateway li serve da sé. Ogni metodo riceve gli argomenti della lista JSON e restituisce quello che finisce nel corpo della risposta.

/** Un argomento mancante o di un altro tipo: Python lo diceva con un TypeError, qui lo stesso con un testo suo. */
export class ErroreArgomenti extends Error {}

const GIORNI_MAX = 62;

/** int(valore) per un valore JSON: numeri (troncati), testi di sole cifre, booleani; il resto è un errore. */
function pyInt(v: unknown): number {
  if (typeof v === "boolean") return v ? 1 : 0;
  if (typeof v === "number" && Number.isFinite(v)) return Math.trunc(v);
  if (typeof v === "string" && /^\s*[+-]?\d+\s*$/.test(v)) return Number(v);
  throw new ErroreArgomenti("int() non riceve questo valore");
}

/** date.fromisoformat (Python 3.12) di un testo: AAAA-MM-GG o AAAAMMGG. */
function pyData(v: unknown): { a: number; m: number; g: number } {
  const m = /^(\d{4})-?(\d{2})-?(\d{2})$/.exec(pyStr(v));
  if (!m) throw new ErroreArgomenti("Invalid isoformat string");
  const [a, mo, g] = [Number(m[1]), Number(m[2]), Number(m[3])];
  const d = new Date(Date.UTC(a, mo - 1, g));
  if (d.getUTCFullYear() !== a || d.getUTCMonth() !== mo - 1 || d.getUTCDate() !== g) throw new ErroreArgomenti("day is out of range for month");
  return { a, m: mo, g };
}

/** Tutte le sorgenti di calendari: le caselle (se l'agente non risponde si va avanti senza) e le altre voci. */
async function tutteLeSorgenti(cfg: Config): Promise<Ev[]> {
  let caselle: Ev[] = [];
  try {
    caselle = await calendariCaselle(cfg);
  } catch (e) {
    if (!(e instanceof AgenteNonDisponibile)) throw e;
  }
  return [...caselle, ...calendariExtra(cfg)];
}

/** Il nome mostrato di un calendario: l'alias, se no l'account. */
const nomeMostrato = (c: Ev): string => c.alias || c.account;

/** Dopo aver letto le sorgenti (che è lento e può assegnare colori), si cambia l'elenco dei calendari spenti sulla configurazione di adesso. */
function cambiaSpenti(daCambiare: (cfg: Config, spenti: Set<string>) => void): void {
  modificaConfig((cfg) => {
    const spenti = new Set<string>(Array.isArray(cfg.disabled_calendars) ? cfg.disabled_calendars : []);
    daCambiare(cfg, spenti);
    cfg.disabled_calendars = [...spenti].sort(confrontaPunti);
  });
}

/** Accende le aziende per cui `accesa(nome)` è vera e spegne tutte le altre. */
async function accendiSolo(accesa: (nome: string) => boolean): Promise<void> {
  const tutti = await tutteLeSorgenti(loadConfig());
  cambiaSpenti((_, spenti) => {
    for (const c of tutti) {
      if (accesa(nomeMostrato(c))) spenti.delete(c.id);
      else spenti.add(c.id);
    }
  });
}

/** Il corpo di un risultato che dice "no" con il testo che la pagina mostra: gli errori di Python che finivano in {"ok": False, "error": ...}. */
function rifiuto(nome: string, e: unknown): { ok: false; error: string } {
  if (!(e instanceof ErroreValore)) console.error(`${nome}: eccezione`, e);
  return { ok: false, error: messaggio(e) };
}

export const apiTs = {
  /** La configurazione di chi usa l'app: i valori predefiniti con sopra quelli salvati. */
  async get_config() {
    return loadConfig();
  },

  /** Le impostazioni dell'interfaccia (sigle, loghi, schede): arrivano da personalizzazione.json, nel codice non ci sono nomi di aziende. I loghi scelti dalla finestra Calendari ci stanno sopra. */
  async get_personalizzazione() {
    return { interfaccia: interfacciaConLoghi(personalizzazione().interfaccia) };
  },

  /** Calendari delle caselle + quelli sottoscritti da link ICS e quelli locali. */
  async get_calendars(force: unknown = false) {
    const t0 = Date.now();
    const cfg = loadConfig();
    let cals: Ev[] = [];
    let errore: string | null = null;
    try {
      cals = await calendariCaselle(cfg, pyBool(force));
    } catch (e) {
      if (e instanceof AgenteNonDisponibile) console.warn(`get_calendars: caselle non disponibili: ${e.message}`);
      else console.error("get_calendars: eccezione", e);
      errore = messaggio(e);
    }
    // Dopo le caselle, non prima: il pallino di un'azienda inoltrata dipende da com'è andata la lettura della casella che ne ospita le copie.
    // I calendari da link e locali restano leggibili anche senza le caselle.
    const extra = calendariExtra(cfg);
    void aggiornaEtichette(() => chiedi("/api/auth/shared"));
    console.info(`get_calendars: ${cals.length} delle caselle + ${extra.length} extra in ${((Date.now() - t0) / 1000).toFixed(1)}s`);
    // Ordine scelto dall'utente per nome mostrato; stabile per il resto
    const calendars = [...cals, ...extra].sort((a, b) => ordineCalendario(a.alias || a.account || "") - ordineCalendario(b.alias || b.account || ""));
    return { calendars, error: errore };
  },

  /**
   * `perPromemoria` (app Android e Windows): tutti i calendari, anche quelli spenti nella barra laterale, che filtra solo la vista.
   * `spenti`: i calendari spenti di chi chiede (la pagina li tiene nel dispositivo) al posto di quelli salvati, che restano ai link condivisi.
   */
  async get_events(startIso: string, endIso: string, perPromemoria?: unknown, spenti?: unknown) {
    const t0 = Date.now();
    try {
      let cfg = loadConfig();
      if (Array.isArray(spenti) && spenti.every((id) => typeof id === "string")) cfg = { ...cfg, disabled_calendars: spenti };
      const [events, errors, meta] = await raccogli(perPromemoria === true ? tuttiAccesi(cfg) : cfg, startIso, endIso);
      console.info(`get_events: ${events.length} eventi in ${((Date.now() - t0) / 1000).toFixed(1)}s (stale=${meta.stale}, errori: ${JSON.stringify(errors)})`);
      return { events, errors, ...meta };
    } catch (e) {
      console.error("get_events: eccezione", e);
      return { events: [] as Ev[], errors: [messaggio(e)], stale: false, stale_at: null, outlook_starting: false };
    }
  },

  /** Cosa può sapere la pagina pubblica dei `giorni` giorni da `da` (AAAA-MM-GG): gli orari occupati, le festività, e se tutto ha risposto bene. */
  async get_disponibilita(da: unknown, giorni: unknown = 7, gruppo: unknown = "") {
    let primo, n;
    try {
      primo = pyData(da);
      n = pyInt(giorni);
      if (n < 1 || n > GIORNI_MAX) throw new ErroreArgomenti("giorni");
    } catch (e) {
      if (e instanceof ErroreArgomenti) return { ok: false, error: "Intervallo non valido" };
      throw e;
    }
    try {
      const [impegni, festivita, completo] = await occupato(loadConfig(), primo, n, pyBool(gruppo) ? pyStr(gruppo) : "");
      return { ok: true, impegni, festivita, completo };
    } catch (e) {
      if (e instanceof Error && e.message === "Gruppo non trovato") return { ok: false, error: e.message };
      console.error("get_disponibilita: eccezione", e);
      return { ok: false, error: "Calendari non leggibili" };
    }
  },

  // ---- Scritture ----------------------------------------------------------------------------------------------------
  /** Unisce `nuova` alla configurazione: le voci che ci sono cambiano, le altre restano. */
  async save_config(nuova: unknown) {
    const voci = pyBool(nuova) ? nuova : {};
    if (!isDict(voci)) throw new TypeError("cannot convert dictionary update sequence element #0 to a sequence");
    modificaConfig((cfg) => void Object.assign(cfg, voci));
    return { ok: true };
  },

  async set_calendar_enabled(calId: unknown, acceso: unknown) {
    modificaConfig((cfg) => impostaAcceso(cfg, pyStr(calId), pyBool(acceso)));
    return { ok: true };
  },

  /** Accende o spegne in blocco tutti i calendari di un account: anche le voci che arrivano dal calendario locale, non solo caselle e link. */
  async set_account_enabled(account: unknown, acceso: unknown) {
    const tutti = await tutteLeSorgenti(loadConfig());
    const ids = tutti.filter((c) => c.account === account).map((c) => c.id as string);
    if (ids.length) modificaConfig((cfg) => ids.forEach((id) => impostaAcceso(cfg, id, pyBool(acceso))));
    return { ok: true };
  },

  /** Accende o spegne TUTTI i calendari di un'azienda, in qualunque casella: nella barra laterale è una voce sola e deve comandarli tutti. */
  async set_azienda_enabled(azienda: unknown, acceso: unknown) {
    const tutti = await tutteLeSorgenti(loadConfig());
    const suoi = tutti.filter((c) => nomeMostrato(c) === azienda);
    cambiaSpenti((_, spenti) => {
      for (const c of suoi) {
        if (pyBool(acceso)) spenti.delete(c.id);
        else spenti.add(c.id);
      }
    });
    console.info(`set_azienda_enabled: ${pyStr(azienda)} -> ${pyBool(acceso) ? "acceso" : "spento"} (${suoi.length} calendari)`);
    return { ok: true, calendari: suoi.length };
  },

  /** Lascia accesa una sola azienda, o tutte se `azienda` è vuota. */
  async mostra_solo_azienda(azienda: unknown) {
    await accendiSolo((nome) => !pyBool(azienda) || nome === azienda);
    console.info(`mostra_solo_azienda: ${pyBool(azienda) ? pyStr(azienda) : "tutte"}`);
    return { ok: true };
  },

  /** Lascia accese le aziende di un gruppo (config "gruppi_calendari"), spegne le altre. */
  async mostra_solo_gruppo(gruppo: unknown) {
    const membri = membriGruppo(loadConfig(), pyStr(gruppo));
    if (membri === null) return { ok: false, error: "Gruppo non trovato" };
    await accendiSolo((nome) => membri.has(nome));
    console.info(`mostra_solo_gruppo: ${pyStr(gruppo)} (${membri.size} aziende)`);
    return { ok: true };
  },

  /** Il nome da mostrare per un account. Vuoto = torna a quello automatico. Le aziende nei gruppi, e il loro logo, seguono il nuovo nome. */
  async set_account_alias(account: unknown, alias: unknown) {
    modificaConfig((cfg) => {
      if (!isDict(cfg.account_aliases)) cfg.account_aliases = {};
      const scelti = cfg.account_aliases as Record<string, string>;
      const conto = account as string;
      const prima = aliasPerAccount(cfg, [conto])[conto];
      const nuovo = testoPulito(alias);
      if (nuovo) scelti[conto] = nuovo;
      else delete scelti[conto];
      const dopo = aliasPerAccount(cfg, [conto])[conto];
      rinominaNeiGruppi(cfg, prima, dopo);
      rinominaLogo(prima, dopo);
      // la scelta di "secondario" segue il nome, come i gruppi e il logo; se il nome nuovo ne ha già una vale quella
      const sec = isDict(cfg.secondari_scelti) ? (cfg.secondari_scelti as Record<string, boolean>) : null;
      if (prima !== dopo && sec && prima in sec) {
        if (!(dopo in sec)) sec[dopo] = sec[prima];
        delete sec[prima];
      }
    });
    pulisciLoghi();
    return { ok: true };
  },

  async add_ics_calendar(nome: unknown, url: unknown) {
    try {
      const feed = await aggiungiFeed(nome, url);
      console.info(`add_ics_calendar: aggiunto ${feed.name}`);
      return { ok: true, feed };
    } catch (e) {
      return rifiuto("add_ics_calendar", e);
    }
  },

  async remove_ics_calendar(feedId: unknown) {
    rimuoviFeed(feedId);
    return { ok: true };
  },

  async add_local_event(dati: unknown) {
    try {
      aggiungiEvento(dati);
      return { ok: true };
    } catch (e) {
      return rifiuto("add_local_event", e);
    }
  },

  async delete_local_event(uid: unknown) {
    eliminaEvento(uid);
    return { ok: true };
  },

  /**
   * Elimina dalla vista un evento delle caselle o dei link, che da qui non si possono cambiare: resta nella configurazione (eventi_eliminati)
   * e raccogli lo salta. `evento` è quello della pagina; per l'elenco Eliminati si tengono titolo, orari, azienda e quando.
   */
  async elimina_evento(evento: unknown) {
    const e = isDict(evento) ? evento : {};
    const chiave = chiaveEliminato(e);
    if (!chiave) return { ok: false, error: "Evento non riconosciuto" };
    const testo = (v: unknown) => (typeof v === "string" ? v.slice(0, 300) : "");
    const voce = { chiave, title: testo(e.title), start: testo(e.start), end: testo(e.end), allDay: e.allDay === true, alias: testo(e.alias || e.account), eliminato_il: new Date(adesso()).toISOString() };
    const eventi_eliminati = modificaConfig((cfg) => {
      const prima = Array.isArray(cfg.eventi_eliminati) ? cfg.eventi_eliminati.filter((v) => v?.chiave !== chiave) : [];
      return (cfg.eventi_eliminati = [...prima, voce]);
    });
    console.info(`elimina_evento: ${eventi_eliminati.length} eliminati`);
    return { ok: true, chiave, eventi_eliminati };
  },

  /** Rimette in vista un evento eliminato con elimina_evento. */
  async ripristina_evento(chiave: unknown) {
    const eventi_eliminati = modificaConfig((cfg) => (cfg.eventi_eliminati = Array.isArray(cfg.eventi_eliminati) ? cfg.eventi_eliminati.filter((v) => v?.chiave !== chiave) : []));
    return { ok: true, eventi_eliminati };
  },

  /**
   * "Prepara call": segna una riunione delle caselle o dei link perché Everflow ne prepari la chat (config chiamate_preparate, letta da
   * /api/chiamate-preparate). La chiave è l'id dell'evento, che resta lo stesso quando la riunione si sposta.
   */
  async prepara_chiamata(evento: unknown) {
    const e = isDict(evento) ? evento : {};
    const chiave = typeof e.id === "string" ? e.id : "";
    if (!chiave) return { ok: false, error: "Evento non riconosciuto" };
    if (e.allDay === true) return { ok: false, error: "Un evento di tutto il giorno non è una call" };
    if (e.is_local === true) return { ok: false, error: "Un evento personale non è una call" };
    const testo = (v: unknown) => (typeof v === "string" ? v.slice(0, 300) : "");
    const voce = {
      chiave, id: chiave, title: testo(e.title), start: testo(e.start), end: testo(e.end), account: testo(e.account), alias: testo(e.alias || e.account),
      calendar: testo(e.calendar), organizer: testo(e.organizer), organizer_email: testo(e.organizer_email), online_url: testo(e.online_url), web_link: testo(e.web_link),
      segnata_il: new Date(adesso()).toISOString(),
    };
    const chiamate_preparate = modificaConfig((cfg) => {
      const prima = Array.isArray(cfg.chiamate_preparate) ? cfg.chiamate_preparate.filter((v) => v?.chiave !== chiave) : [];
      return (cfg.chiamate_preparate = [...prima, voce]);
    });
    console.info(`prepara_chiamata: ${chiamate_preparate.length} segnate`);
    return { ok: true, chiave, chiamate_preparate };
  },

  /** Toglie il segno messo con prepara_chiamata. */
  async annulla_chiamata(chiave: unknown) {
    const chiamate_preparate = modificaConfig((cfg) => (cfg.chiamate_preparate = Array.isArray(cfg.chiamate_preparate) ? cfg.chiamate_preparate.filter((v) => v?.chiave !== chiave) : []));
    return { ok: true, chiamate_preparate };
  },

  // ---- Loghi delle aziende (loghi.ts) --------------------------------------------------------------------------------------
  /** I loghi scelti dalla finestra Calendari: nome mostrato -> indirizzo di partenza e data. Quelli di personalizzazione.json non ci sono. */
  async get_loghi() {
    return { loghi: leggiVoci() };
  },

  /** Scarica un indirizzo (qui, mai dal browser) e lo restituisce come immagine da mostrare: non salva niente. */
  async preview_logo(indirizzo: unknown) {
    try {
      return { ok: true, ...(await anteprimaLogo(indirizzo)) };
    } catch (e) {
      return esitoNegativo("preview_logo", e);
    }
  },

  /** Il logo di un nome mostrato da un indirizzo: scaricato qui una volta e servito da /logos/. Se qualcosa non va non cambia niente. */
  async set_logo(nome: unknown, indirizzo: unknown) {
    try {
      return { ok: true, logo: await impostaLogo(nome, indirizzo) };
    } catch (e) {
      return esitoNegativo("set_logo", e);
    }
  },

  /** Il logo di un nome mostrato da un file (base64), con le stesse regole e gli stessi limiti dell'indirizzo. */
  async upload_logo(nome: unknown, base64: unknown) {
    try {
      return { ok: true, logo: caricaLogo(nome, base64) };
    } catch (e) {
      return esitoNegativo("upload_logo", e);
    }
  },

  /** Rilegge l'indirizzo del logo scelto per un nome. */
  async refresh_logo(nome: unknown) {
    try {
      return { ok: true, logo: await aggiornaLogo(nome) };
    } catch (e) {
      return esitoNegativo("refresh_logo", e);
    }
  },

  /** Toglie la scelta fatta da qui: torna il logo di personalizzazione.json, o le iniziali. */
  async remove_logo(nome: unknown) {
    try {
      togliLogo(nome);
      return { ok: true };
    } catch (e) {
      return esitoNegativo("remove_logo", e);
    }
  },

  // ---- Promemoria dal server (promemoria.ts) ------------------------------------------------------------------------------
  /** Le impostazioni, i canali configurati sul server e l'ultimo problema. */
  async get_promemoria() {
    return leggiPromemoria();
  },

  /** Cambia le impostazioni dei promemoria; un campo che manca resta com'è. */
  async set_promemoria(impostazioni: unknown) {
    return salvaPromemoria(impostazioni);
  },

  /** Manda su un canale il testo fisso di prova, mai dati di un evento. */
  async prova_promemoria(canale: unknown) {
    return provaPromemoria(canale);
  },

  /** Salva l'iscrizione di un browser alle notifiche (quello che la pagina riceve da PushSubscription.toJSON()). */
  async iscrivi_push(iscrizione: unknown) {
    return iscrivi(iscrizione);
  },

  /** Toglie l'iscrizione di un browser: l'indirizzo che la pagina ha della sua. */
  async disiscrivi_push(endpoint: unknown) {
    return disiscrivi(endpoint);
  },

  // ---- Condivisione del calendario con un altro OE Copilot (condivisione.ts, e /condividi/<testo>.ics in lib/condividi.ts) -----------------------
  /** I link di condivisione, con il loro indirizzo (il testo segreto sta lì dentro e basta). */
  async get_condivisioni() {
    return elencoCondivisioni();
  },

  /** Crea un link: nome di chi lo riceve, livello, cosa condividere, giorni indietro e avanti, nome del calendario. */
  async add_condivisione(dati: unknown) {
    return creaCondivisione(dati);
  },

  /** Cambia i campi dati di un link; quelli che mancano restano come sono. */
  async update_condivisione(id: unknown, dati: unknown) {
    return aggiornaCondivisione(id, dati);
  },

  /** Revoca un link: smette di valere subito. */
  async revoke_condivisione(id: unknown) {
    return revocaCondivisione(id);
  },

  /** Toglie un link dall'elenco. */
  async delete_condivisione(id: unknown) {
    return eliminaCondivisione(id);
  },

  /** Cambia l'indirizzo di un link: il vecchio smette di valere subito. */
  async rotate_condivisione(id: unknown) {
    return ruotaCondivisione(id);
  },

  // ---- Accesso diretto alle caselle (OAuth2 Microsoft e Google) ------------------------------------------------------------
  /** Le caselle con lo stato dell'accesso; `inoltrate`: le aziende le cui copie arrivano in quella casella (personalizzazione.json). */
  async get_stato_caselle() {
    try {
      const r = await chiedi("/api/auth/stato");
      const p = personalizzazione();
      const sostituiti = inoltriSostituiti(loadConfig());
      const caselle = (Array.isArray(r.caselle) ? (r.caselle as Ev[]) : [])
        .filter((c) => c.account && !p.accountNascosti.has(String(c.account).toLowerCase()))
        .map((c) => ({
          ...c,
          inoltrate: [...p.aziendeInoltrate]
            .filter(([azienda, d]) => pyStr(d.via).toLowerCase() === String(c.account).toLowerCase() && !sostituiti.has(azienda))
            .map(([azienda]) => azienda),
        }));
      return { ok: true, caselle };
    } catch (e) {
      return { ok: false, caselle: [], error: messaggio(e) };
    }
  },

  /**
   * L'elenco unico degli account (agente, /api/auth/shared): ogni casella Microsoft con capacità e origine (null se non ha mai scelto),
   * accesso e account Teams che la usa; poi gli account Teams con il solo accesso del loro browser e quando TeamsRelay li ha mandati.
   */
  async connect_microsoft(account: unknown, capabilities: unknown) {
    try {
      const current = await chiedi("/api/auth/shared");
      if (!current.ok || !Array.isArray(current.signins)) throw new ErroreValore("Microsoft sign-in service is upgrading or unavailable");
      const r = await invia("/api/auth/shared", { account, operation: "connect", capabilities });
      return r.ok ? { ok: true } : { ok: false, error: String(r.errore || "Sign-in could not start") };
    } catch (e) { return { ok: false, error: messaggio(e) }; }
  },
  /** Ferma un accesso guidato in corso (o ne toglie uno fermo dall'elenco): TeamsRelay rende lo slot che aveva preso. */
  async cancel_microsoft_signin(account: unknown, id: unknown) {
    try {
      if (typeof account !== "string" || typeof id !== "string") throw new ErroreValore("Invalid sign-in");
      const r = await invia("/api/auth/shared", { account, id, operation: "signin-cancel" });
      return r.ok ? { ok: true } : { ok: false, error: String(r.errore || "Sign-in not cancelled") };
    } catch (e) { return { ok: false, error: messaggio(e) }; }
  },
  async manage_microsoft(account: unknown, operation: unknown, on?: unknown) {
    try {
      if (typeof account !== "string" || !["remove", "chat", "calls"].includes(String(operation))) throw new ErroreValore("Invalid operation");
      const r = await invia("/api/auth/shared", {account, operation, on});
      if (!r.ok) return {ok:false,error:String(r.errore || "Operation failed")};
      azzeraMemoria(); return {ok:true,pending:true};
    } catch(e) { return {ok:false,error:messaggio(e)}; }
  },
  async get_condivisione_microsoft() {
    try {
      const r = await chiedi("/api/auth/shared");
      if (!r.ok) return { ok: false, accounts: [], teamsOnly: [], teamsAt: 0, error: String(r.errore || "Stato degli account non letto") };
      const labels = etichetteAccount(indirizziElenco(r));
      await mandaEtichette(labels);
      return {
        ok: true,
        labels,
        accounts: Array.isArray(r.accounts) ? r.accounts : [],
        teamsOnly: Array.isArray(r.teamsOnly) ? r.teamsOnly : [],
        commands: Array.isArray(r.commands) ? r.commands : [],
        signins: Array.isArray(r.signins) ? r.signins : [],
        teamsAt: typeof r.teamsAt === "number" ? r.teamsAt : 0,
      };
    } catch (e) {
      return { ok: false, accounts: [], teamsOnly: [], teamsAt: 0, error: messaggio(e) };
    }
  },

  /** Le caselle Google dell'agente (Gmail e Chat) con i loro nuovi accessi chiesti, e i nomi e i loghi del calendario. */
  async get_google_accounts() {
    try {
      const r = await chiedi("/api/communication/google/accounts");
      return {
        ok: true,
        labels: etichetteAccount(indirizziElenco(r)),
        accounts: Array.isArray(r.accounts) ? r.accounts : [],
        renewals: Array.isArray(r.renewals) ? r.renewals : [],
      };
    } catch (e) {
      return { ok: false, accounts: [], renewals: [], error: messaggio(e) };
    }
  },
  /** Chiede un nuovo accesso per una casella Google: lo fa il programma sull'host, la pagina ne segue le fasi da get_google_accounts. */
  async renew_google(account: unknown, provider: unknown) {
    try {
      if (typeof account !== "string" || !["gmail", "gchat"].includes(String(provider))) throw new ErroreValore("Invalid account");
      const r = await invia("/api/communication/google/renew", { account, provider });
      return r.ok ? { ok: true, renewal: r.renewal ?? null } : { ok: false, error: String(r.errore || "Sign-in could not start") };
    } catch (e) { return { ok: false, error: messaggio(e) }; }
  },

  /**
   * Attiva o cambia l'account condiviso di una casella Microsoft con le capacità scelte (mail, calendar, chat), o lo spegne con null.
   * Tenant e object id li legge l'agente dal token della casella: la pagina manda solo indirizzo e capacità.
   */
  async set_condivisione_microsoft(account: unknown, capacita: unknown) {
    try {
      const casella = pyStr(account);
      if (capacita !== null && !Array.isArray(capacita)) throw new ErroreValore("capacità: un elenco, o null per spegnere");
      if (Array.isArray(capacita) && capacita.includes("chat")) {
        const latest = await chiedi("/api/auth/shared");
        if (!latest.ok) throw new ErroreValore("Teams report unavailable");
        const key = casella.trim().toLowerCase();
        const current = (latest.accounts as {account: string; shared?: {capabilities: string[]}}[]).find(a => a.account.trim().toLowerCase() === key);
        if (!current?.shared?.capabilities.includes("chat")) {
          const at = Number(latest.teamsAt);
          if (!at || Date.now() / 1000 - at > 600 || at > Date.now() / 1000) throw new ErroreValore("Teams report unavailable. Cannot enable safely.");
          const others = latest.teamsOnly as {email: string}[];
          if (others.some(t => t.email.trim().toLowerCase() === key)) throw new ErroreValore("Existing browser sign-in preserved. Shared Teams cannot take over this slot.");
        }
      }
      const r = await invia("/api/auth/shared", capacita === null ? { account: casella, enabled: false } : { account: casella, capabilities: capacita });
      if (!r.ok) return { ok: false, error: String(r.errore || "Condivisione non cambiata") };
      azzeraMemoria();
      console.info(`set_condivisione_microsoft: ${String(r.account)} ${capacita === null ? "spenta" : (capacita as unknown[]).join(",")}`);
      return { ok: true, account: String(r.account ?? ""), shared: r.shared ?? null };
    } catch (e) {
      return rifiuto("set_condivisione_microsoft", e);
    }
  },

  /** Rimuovi account: l'agente smette di leggere la casella e cancella l'accesso salvato. Nome, colore e logo restano per quando torna. */
  async rimuovi_casella(account: unknown) {
    try {
      const r = await invia("/api/auth/rimuovi", { account: pyStr(account) });
      if (!r.ok) return { ok: false, error: String(r.errore || "Casella non rimossa") };
      azzeraMemoria();
      console.info(`rimuovi_casella: ${String(r.account)}`);
      return { ok: true, account: String(r.account ?? "") };
    } catch (e) {
      return rifiuto("rimuovi_casella", e);
    }
  },

  async inizia_accesso_microsoft(email?: unknown, provider?: unknown, modo?: unknown) {
    try {
      const r = await invia("/api/auth/inizio", {
        email: typeof email === "string" ? email.trim() : "",
        provider: provider === "google" ? "google" : "microsoft",
        modo: modo === "device" ? "device" : "pkce",
      });
      if (!r.ok || typeof r.url !== "string") return { ok: false, error: String(r.errore || "Avvio login non riuscito") };
      return {
        ok: true,
        provider: (r.provider === "google" ? "google" : "microsoft") as "microsoft" | "google",
        modo: (r.modo === "device" ? "device" : "pkce") as "device" | "pkce",
        url: r.url,
        state: String(r.state ?? ""),
        user_code: typeof r.user_code === "string" ? r.user_code : undefined,
        intervallo_s: typeof r.intervallo_s === "number" ? r.intervallo_s : undefined,
        url_pkce: typeof r.url_pkce === "string" ? r.url_pkce : undefined,
      };
    } catch (e) {
      return rifiuto("inizia_accesso_microsoft", e);
    }
  },

  async controlla_accesso_casella(state: unknown) {
    try {
      const r = await invia("/api/auth/controlla", { state: typeof state === "string" ? state.trim() : "" });
      if (!r.ok) return { ok: false, error: String(r.errore || "Controllo accesso non riuscito") };
      if (r.stato === "completato") {
        azzeraMemoria();
        return { ok: true, stato: "completato" as const, account: String(r.account ?? ""), provider: String(r.provider ?? "microsoft") };
      }
      return { ok: true, stato: "in_attesa" as const };
    } catch (e) {
      return rifiuto("controlla_accesso_casella", e);
    }
  },

  async completa_accesso_casella(dati: unknown) {
    try {
      if (!isDict(dati)) return { ok: false, error: "Dati non validi" };
      const r = await invia("/api/auth/completa", dati);
      if (!r.ok) return { ok: false, error: String(r.errore || "Accesso non riuscito") };
      azzeraMemoria();
      return { ok: true, account: String(r.account ?? ""), provider: String(r.provider ?? "microsoft") };
    } catch (e) {
      return rifiuto("completa_accesso_casella", e);
    }
  },
};

export type NomeMetodoTs = keyof typeof apiTs;

/** I metodi che il gateway serve da sé. */
export const METODI_TS: ReadonlySet<string> = new Set(Object.keys(apiTs));

/** I metodi che cambiano gli orari occupati della pagina pubblica: eventi personali, calendari accesi, gruppi, caselle. */
export const CAMBIANO_DISPONIBILITA: ReadonlySet<string> = new Set([
  "add_local_event", "delete_local_event", "elimina_evento", "ripristina_evento", "save_config", "set_calendar_enabled", "set_account_enabled",
  "set_azienda_enabled", "mostra_solo_azienda", "mostra_solo_gruppo", "set_account_alias", "add_ics_calendar", "remove_ics_calendar", "rimuovi_casella",
]);

/** Chiama un metodo con gli argomenti della richiesta (la lista JSON). */
export async function chiama(metodo: NomeMetodoTs, args: unknown[]): Promise<unknown> {
  const f = apiTs[metodo] as (...a: unknown[]) => Promise<unknown>;
  try {
    return await f(...args);
  } finally {
    // la pagina pubblica tiene i blocchi pronti per ore: dopo un cambio li rilegge, così un evento che blocca il tempo si vede subito
    if (CAMBIANO_DISPONIBILITA.has(metodo)) dimenticaDisponibilita();
  }
}
