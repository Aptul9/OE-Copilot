"use client";
import { useCallback, useEffect, useState } from "react";
import { CheckIcon, LoaderCircleIcon, MailIcon, MessageCircleIcon, RefreshCwIcon, SmartphoneIcon, TriangleAlertIcon } from "lucide-react";
import { Logo } from "@/shared/accounts/Identity";
import { ICON_BUTTON } from "@/shared/accounts/AccountPanel";
import { labelFor, type AccountLabels } from "@/shared/accounts/model";
import { api } from "@/lib/oe/api";
import type { AccountGoogle, RinnovoGoogle, ServizioGoogle } from "@/lib/oe/types";

const SERVIZI: { provider: ServizioGoogle; label: string; Icon: typeof MailIcon }[] = [
  { provider: "gmail", label: "Gmail", Icon: MailIcon },
  { provider: "gchat", label: "Chat", Icon: MessageCircleIcon },
];
const APERTO = new Set(["queued", "running"]);
// a finished sign-in stays on the row this long, so its outcome is seen
const RESTA_S = 120;

// Google's number matching: the phone offers a few numbers, the right one is on the sign-in page, which the server reports
function Telefono({ messaggio }: { messaggio: string }) {
  const numero = /then (\d{1,3})\b/.exec(messaggio)?.[1];
  return numero ? (
    <span>
      On your phone tap Yes, then <span className="rounded bg-primary px-1.5 py-0.5 text-sm font-bold text-primary-foreground">{numero}</span>
    </span>
  ) : (
    <span>Approve the sign-in on your phone</span>
  );
}

function Avanzamento({ r }: { r: RinnovoGoogle }) {
  const telefono = /phone/i.test(r.message);
  if (r.phase === "failed")
    return (
      <p role="alert" className="flex items-start gap-1.5 text-xs text-destructive">
        <TriangleAlertIcon aria-hidden="true" className="mt-px size-3.5 shrink-0" />
        {r.message || "Sign-in failed"}
      </p>
    );
  if (r.phase === "done")
    return (
      <p role="status" className="flex items-center gap-1.5 text-xs">
        <CheckIcon aria-hidden="true" className="size-3.5 shrink-0 text-success" />
        Signed in again
      </p>
    );
  return (
    <p role="status" className={`flex items-center gap-1.5 text-xs ${telefono ? "font-medium text-primary" : "text-muted-foreground"}`}>
      {telefono ? (
        <SmartphoneIcon aria-hidden="true" className="size-3.5 shrink-0 animate-pulse motion-reduce:animate-none" />
      ) : (
        <LoaderCircleIcon aria-hidden="true" className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none" />
      )}
      {telefono ? <Telefono messaggio={r.message} /> : r.phase === "queued" ? "Waiting for the server to start the sign-in..." : r.message || "Signing in..."}
    </p>
  );
}

/** Le caselle Google che l'agente tiene (Gmail, Chat) con il loro stato, e "Sign in again", che fa il programma sul server. */
export function GoogleAccounts() {
  const [accounts, setAccounts] = useState<AccountGoogle[] | null>(null);
  const [renewals, setRenewals] = useState<RinnovoGoogle[]>([]);
  const [labels, setLabels] = useState<AccountLabels>();
  const [errore, setErrore] = useState("");
  const [inviando, setInviando] = useState("");

  const carica = useCallback(async () => {
    const r = await api("get_google_accounts");
    if (!r.ok) {
      setErrore(r.error || "Google accounts unavailable");
      setAccounts((a) => a ?? []);
      return;
    }
    setErrore("");
    setAccounts(r.accounts);
    setRenewals(r.renewals);
    setLabels(r.labels);
  }, []);

  const aperto = renewals.some((r) => APERTO.has(r.phase));
  useEffect(() => {
    void carica();
    // every few seconds while a sign-in runs, so the phone prompt shows when it is sent
    const t = setInterval(() => void carica(), aperto ? 3000 : 15000);
    return () => clearInterval(t);
  }, [carica, aperto]);

  const rinnova = async (account: string, provider: ServizioGoogle) => {
    setInviando(`${account}|${provider}`);
    try {
      const r = await api("renew_google", account, provider);
      if (!r.ok) setErrore(r.error || "Sign-in could not start");
      await carica();
    } finally {
      setInviando("");
    }
  };

  const indirizzi = [...new Set((accounts ?? []).map((a) => a.account.toLowerCase()))].sort((a, b) =>
    (labelFor(a, labels).name ?? a).localeCompare(labelFor(b, labels).name ?? b, undefined, { sensitivity: "base" }),
  );
  const ora = Date.now() / 1000;

  return (
    <section className="overflow-hidden rounded-xl border bg-card text-card-foreground" aria-label="Google accounts" data-google-accounts>
      <header className="border-b px-3 py-2">
        <h2 className="text-sm font-semibold">Google accounts</h2>
      </header>
      {errore && (
        <p role="alert" className="flex items-start gap-2 border-b bg-destructive/10 px-3 py-2 text-xs text-destructive">
          <TriangleAlertIcon aria-hidden="true" className="size-3.5 shrink-0" />
          {errore}
        </p>
      )}
      {accounts === null && (
        <p role="status" className="flex items-center gap-2 px-3 py-2 text-xs text-muted-foreground">
          <LoaderCircleIcon aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" />
          Loading accounts...
        </p>
      )}
      {accounts?.length === 0 && !errore && <p className="px-3 py-6 text-center text-sm text-muted-foreground">No Google accounts connected.</p>}
      <ul className="divide-y">
        {indirizzi.map((indirizzo) => {
          const { name, logo } = labelFor(indirizzo, labels);
          const nome = name ?? indirizzo;
          return (
            <li key={indirizzo} data-account={indirizzo} className="flex flex-wrap items-start gap-x-3 gap-y-2 px-3 py-2">
              <Logo name={nome} src={logo} />
              <div className="min-w-0 flex-1">
                <p className="truncate text-sm font-medium">{nome}</p>
                {name && <p className="truncate text-xs text-muted-foreground">{indirizzo}</p>}
              </div>
              <div className="flex basis-full flex-col gap-1.5 pl-10 sm:basis-auto sm:pl-0">
                {SERVIZI.map(({ provider, label, Icon }) => {
                  const a = accounts?.find((x) => x.provider === provider && x.account.toLowerCase() === indirizzo);
                  if (!a) return null;
                  const r = renewals.find((x) => x.provider === provider && x.account.toLowerCase() === indirizzo);
                  const mostra = r && (APERTO.has(r.phase) || ora - r.updated < RESTA_S);
                  const corre = !!r && APERTO.has(r.phase);
                  const ok = a.status === "ok";
                  return (
                    <div key={provider} className="flex flex-col gap-1">
                      <div className="flex items-center justify-end gap-2">
                        <Icon aria-hidden="true" className="size-3.5 text-muted-foreground" />
                        <span className="text-xs">{label}</span>
                        <span aria-hidden="true" className={`size-1.5 rounded-full ${ok ? "bg-success" : "bg-destructive"}`} />
                        <span className={`text-xs ${ok ? "sr-only" : "text-destructive"}`}>{ok ? "Connected" : "Sign-in needed"}</span>
                        <button
                          type="button"
                          className={`${ICON_BUTTON} ${ok ? "text-muted-foreground hover:bg-accent hover:text-foreground" : "text-destructive hover:bg-destructive/10"}`}
                          aria-label={`Sign in again: ${label} of ${nome}`}
                          title="Sign in again"
                          disabled={corre || inviando === `${indirizzo}|${provider}`}
                          onClick={() => void rinnova(indirizzo, provider)}
                        >
                          <RefreshCwIcon aria-hidden="true" className={`size-4 ${corre ? "animate-spin motion-reduce:animate-none" : ""}`} />
                        </button>
                      </div>
                      {mostra && <Avanzamento r={r} />}
                    </div>
                  );
                })}
              </div>
            </li>
          );
        })}
      </ul>
    </section>
  );
}
