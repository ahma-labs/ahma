// How a view asks the server for something: send the intent, and when the server
// refuses, show its own words. The page never retries and never reads the code.

import { ApiError, postIntent } from "./api.ts";
import { notify } from "./view/toast.ts";
import type { WireIntent } from "./wire.ts";

/**
 * Resolves true when the server did not refuse the intent: it was taken (204),
 * or it was the first press of an answer that is saved (202, SPEC R-GUI.16),
 * which saves nothing and has nothing to say. The step it opened arrives as the
 * changed question.
 */
export async function send(intent: WireIntent): Promise<boolean> {
  try {
    await postIntent(intent);
    return true;
  } catch (err) {
    if (err instanceof ApiError) {
      if (err.status !== 401) notify(err.message); // 401 returns to pairing instead
    } else {
      notify("Something went wrong sending that.");
    }
    return false;
  }
}
