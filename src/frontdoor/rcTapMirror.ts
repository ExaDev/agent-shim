import type { RcSessionTransition } from "./rcEventLog";
import type { RcMirrorHub } from "./rcMirrorHub";

/** What the door's session tracker feeds the mirror: the worker events it reads off a real-login session's own traffic, and the transitions it files. */
export interface RcTapMirror {
  /** One payload of a session's worker event batch, with the identity the session's requests were attributed to. A session with no known identity is not mirrored, since no grant can be read for it. */
  readonly workerEvent: (session: string, identity: string | undefined, payload: Readonly<Record<string, unknown>>) => void;
  /** One tracker transition: a session ending ends its mirrors. */
  readonly transition: (transition: RcSessionTransition) => void;
}

/**
 * Feeds a mirror hub from the traffic the door already taps for sessions on a real login. The first worker event of a session with a known identity announces it to the hub, which opens a mirror under each login that granted that identity `remote-control`; every later event is relayed, and the tracker ending the session ends its mirrors. It only reads what the tracker observed, so the session's own claude.ai view is untouched.
 */
export function createRcTapMirror(hub: RcMirrorHub): RcTapMirror {
  const announced = new Set<string>();
  return {
    workerEvent: (session, identity, payload) => {
      if (identity === undefined) {
        return;
      }
      if (!announced.has(session)) {
        announced.add(session);
        hub.sessionStarted(session, identity, undefined);
      }
      hub.workerEvent(session, payload);
    },
    transition: (transition) => {
      if (transition.kind === "session-ended" && announced.delete(transition.session)) {
        hub.sessionEnded(transition.session);
      }
    },
  };
}
