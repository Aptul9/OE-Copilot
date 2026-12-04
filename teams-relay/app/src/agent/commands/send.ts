import type { SentResult } from "@/shared/slot-db/commands";
import { cmdResultKey } from "@/shared/slot-db/state";
import { saveOpenChat } from "../jobs/conversation";
import { sendText } from "../teams/actions";
import { afterMessageAction } from "./finish";
import type { Handler } from "./index";

// arg1: chat, arg2: text. Done once Teams shows the message sent; refused when Teams shows another chat or the
// compose box holds a draft. The chat is saved as soon as the message went, and again at the end. The id Teams gave
// the message goes in cmd_result:<id>.
export const send: Handler = async (a, { id, ts, arg1: chat, arg2: text }) =>
  afterMessageAction(
    a,
    chat,
    await sendText(
      a.tp,
      chat,
      text,
      () => saveOpenChat(a, chat),
      (mid) => a.store.setState(cmdResultKey(id), JSON.stringify({ mid } satisfies SentResult)),
    ),
    ts,
  );
