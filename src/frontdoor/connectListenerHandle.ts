import type * as net from "node:net";

import type { ConnectServerHandle } from "./connect";
import type { RcSelfHostSurface } from "./rcSelfHost";
import type { LiveSessionRegistry } from "./liveSessionRegistry";
import { removeFrontDoorSession } from "./state";
import type { FarmFs } from "../launcher/ports";
import type { LayoutPaths } from "../paths";

/**
 * The handle `startConnectListener` hands the supervisor for one connect surface: the port and listening socket `server` already carries, and `close`/`drain` extended to also retire the self-hosted Remote Control surface (which holds no socket of its own and so is never closed by closing `server` alone) and, on drain, forget the transparent surface's own minted session, since the successor mints its own and this one would otherwise hold its idle clock open.
 */
export function connectListenerHandle(
  server: ConnectServerHandle,
  rcSelfHostSurface: RcSelfHostSurface | undefined,
  transparentCapability: string | undefined,
  paths: LayoutPaths,
  farmFs: FarmFs,
  sessionRegistry: Pick<LiveSessionRegistry, "forget">,
): { readonly port: number; readonly listening: net.Server; readonly close: () => Promise<void>; readonly drain: () => Promise<void> } {
  return {
    port: server.port,
    listening: server.listening,
    close: async () => {
      rcSelfHostSurface?.close();
      await server.close();
    },
    drain: async () => {
      if (transparentCapability !== undefined) {
        removeFrontDoorSession(farmFs, paths.frontdoorSessionsDir, process.pid);
        sessionRegistry.forget([process.pid]);
      }
      await server.drain();
      rcSelfHostSurface?.close();
    },
  };
}
