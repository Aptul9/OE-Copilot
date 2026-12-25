"use client";

import { LinkIcon } from "lucide-react";
import { useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Spinner } from "@/components/ui/spinner";
import { meetingLinkIn, noLinkText } from "@/lib/meeting";

// The Join a meeting button of the sidebar header, with the dialog that takes a pasted link. The link lives in the state of
// this component only: it is checked with the grammar of the web app, handed to onJoin once, and gone from the field as the
// request leaves. The surface renders it for the selected account while that account can join; another account or a
// loss of Join drops it, with the dialog and the text, and the request uses the account captured when the dialog opened.
// With `asked`, a link another page sent, the dialog starts open on it; onAsked tells that it closed or went.
export function JoinLink({
  acc,
  accountName,
  onJoin,
  asked = "",
  onAsked,
}: {
  acc: number;
  accountName: string;
  onJoin: (link: string, acc: number) => Promise<boolean>;
  asked?: string;
  onAsked?: () => void;
}) {
  const [open, setOpen] = useState(!!asked);
  const [captured, setCaptured] = useState(acc);
  const [text, setText] = useState(asked);
  const [invalid, setInvalid] = useState(false);
  const [busy, setBusy] = useState(false);
  // a second tap before the page shows the first
  const sending = useRef(false);

  function show(o: boolean) {
    if (o) setCaptured(acc);
    else {
      setText("");
      setInvalid(false);
      onAsked?.();
    }
    setOpen(o);
  }

  function submit() {
    if (sending.current) return;
    const link = meetingLinkIn(text);
    if (!link) {
      setInvalid(true);
      return;
    }
    sending.current = true;
    setBusy(true);
    const sent = onJoin(link, captured);
    setText("");
    void sent.finally(() => {
      sending.current = false;
      setBusy(false);
    });
  }

  return (
    <>
      <Button variant="ghost" size="icon" className="size-10 shrink-0 md:size-9" title="Join a meeting" aria-label="Join a meeting" onClick={() => show(true)}>
        <LinkIcon />
      </Button>
      <Dialog open={open} onOpenChange={show}>
        <DialogContent>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              submit();
            }}
          >
            <DialogHeader>
              <DialogTitle>Join a meeting</DialogTitle>
              <DialogDescription>{`Audio only, on ${accountName}. You join muted. The sound of the meeting comes to this app.`}</DialogDescription>
            </DialogHeader>
            <div className="py-4">
              <Input
                value={text}
                onChange={(e) => {
                  setText(e.target.value);
                  setInvalid(false);
                }}
                placeholder="Paste a Teams link, or a meeting ID and passcode"
                aria-label="Teams meeting link"
                aria-invalid={invalid}
                inputMode="url"
                autoComplete="off"
                autoCapitalize="off"
                spellCheck={false}
                className="h-10 md:h-9"
              />
              {invalid && (
                <p role="alert" className="mt-2 text-sm text-destructive">
                  {noLinkText(text)}
                </p>
              )}
            </div>
            <DialogFooter>
              <Button type="submit" className="h-10 md:h-9" disabled={busy || !text}>
                {busy ? <Spinner /> : null}
                Join
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </>
  );
}
