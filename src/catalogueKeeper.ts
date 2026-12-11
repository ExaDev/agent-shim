import { holdFrom } from "./elapsedWindow";
import { CATALOGUE_RETRY_MS, catalogueMatchesSettings, catalogueSettingsFingerprint, isCatalogueStale, isRedirectedFailure, parseCatalogueCache, parseCatalogueSettings, type CatalogueCache } from "./providerCatalogue";
import { isHttpProvider } from "./config/schema";
import type { Provider } from "../wasm/schemas.js";
import { quotedForLog } from "./frontdoor/loggedText";
import { quietLog } from "./keepTicking";
import { UnreadableCatalogueError, catalogueReadFault } from "./storedCatalogue";

/** What the keeper needs from its surroundings; every effect is injected so the schedule can be tested without a door, a clock or a network. */
export interface CatalogueKeeperDeps {
  readonly supervisorPid: number;
  /** Every provider definition that is currently readable, by name. */
  readonly providers: () => readonly (readonly [string, Provider])[];
  /** The text of `name`'s catalogue cache file, or undefined when it has none. A file that exists and cannot be read throws: the keeper records that against the one provider and goes on with the others. */
  readonly readCache: (name: string, provider: Provider) => string | undefined;
  /** The text of the file holding the digest of the settings `name`'s catalogue was fetched under, or undefined when it has none (an `http` provider's catalogue is used only with a digest that matches the provider's own). */
  readonly readSettings: (name: string) => string | undefined;
  /** Fetches `name`'s catalogue and stores it; rejects when it cannot. Runs outside the door's own process. */
  readonly refresh: (name: string) => Promise<void>;
  readonly credentialFingerprint?: (provider: Provider) => string | undefined;
  readonly nowMs: () => number;
  readonly log: (message: string) => void;
  /** Records a provider's refresh state; a failed refresh also gives why (the error message), and its `failure` says whether it was a redirect and under which settings, which `doctor` and the launcher's wait read. */
  readonly publishStatus?: (name: string, status: "running" | "ready" | "failed", fingerprint?: string, reason?: string, failure?: Readonly<{ readonly redirected?: true; readonly settings?: string }>) => void;
}

/** A tick of the catalogue keeper: starts a refresh for every provider whose catalogue is missing or stale. */
export interface CatalogueKeeper {
  readonly tick: () => void;
  readonly status: (name: string) => "running" | "failed" | undefined;
}

/** The provider names that opted into a catalogue, which are the only ones the keeper fetches. */
function cataloguedProviders(providers: readonly (readonly [string, Provider])[]): readonly (readonly [string, Provider])[] {
  return providers.filter(([, provider]) => provider.kind === "codex" || ((provider.kind === undefined || provider.kind === "http") && provider.catalogue !== undefined));
}

/**
 * Keeps each opted-in provider's catalogue current: a tick starts a refresh for every provider with no usable cache or a stale one, one at a time per provider, and a failed refresh is not retried until `CATALOGUE_RETRY_MS` has passed. A failed listing of the providers is logged and refreshes nothing that tick; a failure reading one provider's files, or writing its status (`publish`), is logged and the other providers are still refreshed; a log line that cannot be written is dropped (`quietLog`); a provider is marked running only with the refresh it guards, cleared however the refresh ends.
 */
export function createCatalogueKeeper(deps: Readonly<CatalogueKeeperDeps>): CatalogueKeeper {
  // Every line the keeper logs is about a failure it is handling, and a log write fails under the same shortage (EMFILE, ENOSPC): through `quietLog` it cannot throw out of a catch, so the handling, the running mark's clearing included, goes on.
  const log = quietLog(deps.log);
  const running = new Set<string>();
  const credentialFailures = new Set<string>();
  const unreadable = new Set<string>();
  // What a failed refresh recorded, so the failure can be published again exactly as it was.
  const failedAt = new Map<string, { readonly at: number; readonly fingerprint: string | undefined; readonly settings: string | undefined; readonly reason: string; readonly redirected: boolean }>();
  /** Writes one provider's status, logging a write that fails rather than letting it end the tick or the refresh chain: the status is advisory, and the next tick writes it again. */
  const publish = (name: string, write: () => void): void => {
    try {
      write();
    } catch (error) {
      log(`catalogue status of provider ${quotedForLog(name)} could not be written (${catalogueReadFault(error)})`);
    }
  };
  return {
    status: (name) => running.has(name) ? "running" : failedAt.has(name) || credentialFailures.has(name) || unreadable.has(name) ? "failed" : undefined,
    tick: () => {
      const now = deps.nowMs();
      let providers: readonly (readonly [string, Provider])[];
      try {
        providers = deps.providers();
      } catch (error) {
        // The providers could not be listed: `listProviders` throws a listing or provider read that failed for the moment, and an error that is no file fault. Nothing is refreshed this tick, and the next tick lists them again. A providers directory that is absent or cannot be listed lists no providers rather than reaching here (`listProviderNames`).
        log(`catalogue keeper could not list the providers (${catalogueReadFault(error)})`);
        return;
      }
      for (const [name, provider] of cataloguedProviders(providers)) {
        if (provider.kind === "codex" && deps.credentialFingerprint === undefined) throw new Error("Codex catalogue needs an account fingerprint reader");
        let cache: CatalogueCache | undefined;
        let digestMatches: boolean;
        try {
          cache = parseCatalogueCache(deps.readCache(name, provider));
          digestMatches = cache === undefined || !isHttpProvider(provider) || catalogueMatchesSettings(parseCatalogueSettings(deps.readSettings(name)), cache, provider);
        } catch (error) {
          // One provider's stored files that cannot be read (permissions, a directory in their place) are that provider's failure alone: the fault's class or code is recorded, never the error's message, which names a path, and the other providers are still refreshed.
          const fault = catalogueReadFault(error);
          unreadable.add(name);
          publish(name, () => deps.publishStatus?.(name, "failed", undefined, `stored catalogue cannot be read (${fault})`));
          log(`catalogue files of provider ${name} cannot be read (${fault})`);
          continue;
        }
        const wasUnreadable = unreadable.delete(name);
        const recordedFailure = failedAt.get(name);
        // A failure's backoff restarts when the clock has stepped back behind it, so a failing provider is refreshed once a window and not on every tick for as long as the step lasts.
        const backoff = recordedFailure === undefined ? undefined : holdFrom(recordedFailure.at, now, CATALOGUE_RETRY_MS);
        const lastFailure = recordedFailure === undefined || backoff === undefined ? undefined : { ...recordedFailure, at: backoff.sinceMs };
        if (recordedFailure !== undefined && lastFailure !== undefined && lastFailure.at !== recordedFailure.at) {
          failedAt.set(name, lastFailure);
        }
        // What the refresh depends on besides the account: a failure of the provider as it was says nothing about the provider as it is edited now.
        const settings = isHttpProvider(provider) ? catalogueSettingsFingerprint(provider) : undefined;
        let current: string | undefined;
        try {
          current = deps.credentialFingerprint?.(provider);
        } catch (error) {
          credentialFailures.add(name);
          publish(name, () => deps.publishStatus?.(name, "failed"));
          log(`catalogue credential for provider ${name} failed: ${error instanceof UnreadableCatalogueError ? `its login cannot be read (${catalogueReadFault(error)})` : error instanceof Error ? error.message : String(error)}`);
          continue;
        }
        credentialFailures.delete(name);
        const changed = provider.kind === "codex" && deps.credentialFingerprint !== undefined && (current === undefined || cache?.credentialFingerprint !== current || cache.supervisorPid !== deps.supervisorPid);
        // Whether the stored catalogue can be used as it is: it is current, belongs to the account and fits the provider as it is now.
        const usable = cache !== undefined && digestMatches && !isCatalogueStale(cache, now) && !changed;
        const due = (cache === undefined || isCatalogueStale(cache, now) || changed || !digestMatches) && (lastFailure === undefined || lastFailure.fingerprint !== current || lastFailure.settings !== settings || backoff?.held !== true);
        if (!due || running.has(name)) {
          if (!running.has(name)) {
            if (usable && (wasUnreadable || recordedFailure !== undefined)) {
              // A catalogue that is current and fits the provider as it is now is not refreshed, so nothing would else replace what was recorded for the provider before: a failure recorded while its files could not be read, or a refresh that failed under settings it no longer has. Its status is ready.
              failedAt.delete(name);
              publish(name, () => {
                if (current === undefined) deps.publishStatus?.(name, "ready");
                else deps.publishStatus?.(name, "ready", current);
              });
            } else if (wasUnreadable && recordedFailure !== undefined) {
              // The files are readable again but there is no catalogue to use and the refresh's failure is still being waited out: the failure it recorded is its status again, not ready.
              publish(name, () => deps.publishStatus?.(name, "failed", recordedFailure.fingerprint, recordedFailure.reason, { ...(recordedFailure.redirected ? { redirected: true as const } : {}), ...(recordedFailure.settings === undefined ? {} : { settings: recordedFailure.settings }) }));
            }
          }
          continue;
        }
        // The provider is marked running only with the refresh it guards, and the mark is cleared in the same chain however it ends, so no failure (of the status write, of the refresh, thrown or rejected, or of the log line about either) leaves it marked and the next tick skipping it.
        running.add(name);
        publish(name, () => {
          if (current === undefined) deps.publishStatus?.(name, "running");
          else deps.publishStatus?.(name, "running", current);
        });
        let refreshing: Promise<void>;
        try {
          refreshing = deps.refresh(name);
        } catch (error) {
          refreshing = Promise.reject(error instanceof Error ? error : new Error(String(error)));
        }
        void refreshing
          .then(() => {
            failedAt.delete(name);
            publish(name, () => deps.publishStatus?.(name, "ready"));
          })
          .catch((error: unknown) => {
            const reason = error instanceof Error ? error.message : String(error);
            failedAt.set(name, { at: deps.nowMs(), fingerprint: current, settings, reason, redirected: isRedirectedFailure(error) });
            publish(name, () => deps.publishStatus?.(name, "failed", current, reason, { ...(isRedirectedFailure(error) ? { redirected: true as const } : {}), ...(settings === undefined ? {} : { settings }) }));
            log(`catalogue refresh for provider ${name} failed: ${reason}`);
          })
          .finally(() => {
            running.delete(name);
          });
      }
    },
  };
}
