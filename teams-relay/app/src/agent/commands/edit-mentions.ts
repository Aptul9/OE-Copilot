import { EditMentionArgs, parseArgs } from "@/shared/slot-db/commands";
import { editWithMentions } from "../teams/mentions";
import { afterMessageAction } from "./finish";
import type { Handler } from "./index";

// arg1: chat, arg2: {mid, parts}. Own messages only; text and people tagged with @, each picked in the Teams list.
export const editMentions: Handler = async (a, { ts, arg1: chat, arg2 }) => {
  const { mid, parts } = parseArgs(EditMentionArgs, arg2);
  if (!mid || !parts.length) return "failed";
  return afterMessageAction(a, chat, await editWithMentions(a.tp, chat, mid, parts), ts);
};
