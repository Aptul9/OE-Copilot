"use client";

import { VideoIcon } from "lucide-react";
import { useState } from "react";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";

// The Join button in the header of a meeting chat, with the confirmation it asks first. The surface renders it only while
// the chat can be joined: once it cannot, the button goes and the confirmation with it.
export function JoinMeeting({ chat, onJoin }: { chat: string; onJoin: () => void }) {
  const [ask, setAsk] = useState(false);
  return (
    <>
      <Button variant="ghost" size="icon" className="size-10 md:size-9" title={`Join ${chat}`} aria-label={`Join ${chat}`} onClick={() => setAsk(true)}>
        <VideoIcon />
      </Button>
      <AlertDialog open={ask} onOpenChange={setAsk}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{`Join ${chat}?`}</AlertDialogTitle>
            <AlertDialogDescription>Audio only. You join muted. The sound of the meeting comes to this app.</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={onJoin}>Join</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  );
}
