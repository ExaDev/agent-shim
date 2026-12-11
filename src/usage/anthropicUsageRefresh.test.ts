import { describe, expect, it, vi } from "vitest";

import type { Pool } from "../../wasm/schemas.js";
import { ANTHROPIC_USAGE_FRESHNESS_MS, createAnthropicUsageRefresher, isAnthropicUsageProbeable, isAnthropicUsageStale, poolIdentityNames, unifiedFromReportedLimits, type AnthropicUsageRefresherDeps, type ReportedRateLimits } from "./anthropicUsageRefresh";
import type { PoolMember } from "./pick";
import { SEVEN_DAY_WINDOW_MS } from "./windowLengths";
import type { AccountMetadata, UnifiedRateLimit, UsageSnapshot } from "./schema";
import { USAGE_SCHEMA_VERSION } from "./schema";

const NOW_MS = Date.parse("2026-10-08T10:00:00.000Z");
const ONE_MS = 1;
const PERCENT_WINDOWS = 100;
const SUBSCRIPTION: AccountMetadata = { organizationRateLimitTier: "default_claude_max_5x" };
const PAY_PER_USE: AccountMetadata = { organizationRateLimitTier: "zero" };
const PERCENT_USED = 24;
const FRACTION_USED = 0.24;

function snapshot(observedAtMs: number | undefined, account: Readonly<AccountMetadata> = SUBSCRIPTION): UsageSnapshot {
  return {
    schemaVersion: USAGE_SCHEMA_VERSION,
    identity: "work",
    updatedAt: new Date(NOW_MS).toISOString(),
    account,
    providers: {
      anthropic: {
        lastRequestAt: new Date(NOW_MS).toISOString(),
        lastStatus: 200,
        ...(observedAtMs === undefined ? {} : { rateLimit: { observedAt: new Date(observedAtMs).toISOString(), headers: {}, unified: { fiveHour: { utilization: FRACTION_USED } } } }),
      },
    },
  };
}

/** A pool member as ranking loads it; `account` null leaves the member with no account of its own, so the plan comes from its snapshot. */
function member(identity: string, usage: UsageSnapshot | undefined, account: AccountMetadata | null = SUBSCRIPTION): PoolMember {
  return { identity, records: [], ...(usage === undefined ? {} : { snapshot: { ...usage, identity } }), ...(account === null ? {} : { account }) };
}

describe("an answer without plan windows", () => {
  const answeredAt = (offsetMs: number): UsageSnapshot => {
    const base = snapshot(NOW_MS - SEVEN_DAY_WINDOW_MS);
    return { ...base, providers: { anthropic: { ...base.providers.anthropic, rateLimit: { observedAt: new Date(NOW_MS - SEVEN_DAY_WINDOW_MS).toISOString(), headers: {}, unified: { fiveHour: { utilization: FRACTION_USED } }, planWindowsUnavailableAt: new Date(NOW_MS + offsetMs).toISOString() } } } };
  };

  it("counts the question as asked, so a state the endpoint cannot refresh is not probed again until the no-plan-windows period passes", () => {
    const noWindowsFreshnessMs = SEVEN_DAY_WINDOW_MS / PERCENT_WINDOWS;
    expect(isAnthropicUsageStale(member("work", answeredAt(-noWindowsFreshnessMs + ONE_MS)), NOW_MS)).toBe(false);
    expect(isAnthropicUsageStale(member("work", answeredAt(-noWindowsFreshnessMs)), NOW_MS)).toBe(true);
  });
});

describe("unifiedFromReportedLimits", () => {
  it("converts percentages to fractions and normalises the reset instants to UTC milliseconds", () => {
    const unified = unifiedFromReportedLimits({
      five_hour: { utilization: PERCENT_USED, resets_at: "2026-10-08T10:59:58.695666+00:00" },
      seven_day: { utilization: 16, resets_at: "2026-10-11T12:59:58.695696+01:00" },
    });

    expect(unified).toEqual({
      fiveHour: { utilization: FRACTION_USED, resetsAt: "2026-10-08T10:59:58.695Z" },
      sevenDay: { utilization: 0.16, resetsAt: "2026-10-11T11:59:58.695Z" },
    });
  });

  it("marks a window that is entirely used as refused, and no other window with a status", () => {
    const unified = unifiedFromReportedLimits({ five_hour: { utilization: 100, resets_at: "2026-10-08T10:59:58.000Z" }, seven_day: { utilization: 99, resets_at: null } });

    expect(unified?.fiveHour?.status).toBe("rejected");
    expect(unified?.sevenDay).toEqual({ utilization: 0.99 });
  });

  it("is undefined when the endpoint reported no plan window", () => {
    expect(unifiedFromReportedLimits(null)).toBeUndefined();
    expect(unifiedFromReportedLimits({ five_hour: null, seven_day: { utilization: null, resets_at: null } })).toBeUndefined();
  });

  it("drops a reset instant that is not a date rather than recording it", () => {
    expect(unifiedFromReportedLimits({ five_hour: { utilization: PERCENT_USED, resets_at: "soon" } })).toEqual({ fiveHour: { utilization: FRACTION_USED } });
  });
});

describe("unifiedFromReportedLimits, extra usage", () => {
  const ENTERPRISE_USED_MINOR = 84_900;
  const ENTERPRISE_LIMIT_MINOR = 200_000;
  const ENTERPRISE_UTILISATION_PERCENT = 42.45;
  const CLOSE_DIGITS = 10;
  const enterprise = (overrides: Readonly<Partial<NonNullable<ReportedRateLimits["extra_usage"]>>> = {}): ReportedRateLimits => ({
    five_hour: null,
    seven_day: null,
    extra_usage: { is_enabled: true, monthly_limit: ENTERPRISE_LIMIT_MINOR, used_credits: ENTERPRISE_USED_MINOR, utilization: ENTERPRISE_UTILISATION_PERCENT, currency: "USD", ...overrides },
  });

  it("reads the allowance of an account with no plan window: the fraction used and the spend in money", () => {
    const unified = unifiedFromReportedLimits(enterprise());
    expect(unified).toMatchObject({ overageStatus: "allowed", extraUsageSpend: { usedMinor: ENTERPRISE_USED_MINOR, limitMinor: ENTERPRISE_LIMIT_MINOR, currency: "USD" } });
    expect(unified?.overageUtilization).toBeCloseTo(ENTERPRISE_UTILISATION_PERCENT / PERCENT_WINDOWS, CLOSE_DIGITS);
  });

  it("marks an allowance whose cap is reached, or that is switched off, as rejected", () => {
    expect(unifiedFromReportedLimits(enterprise({ utilization: PERCENT_WINDOWS }))?.overageStatus).toBe("rejected");
    expect(unifiedFromReportedLimits(enterprise({ is_enabled: false, monthly_limit: null, used_credits: null, utilization: null }))).toEqual({ overageStatus: "rejected" });
  });

  it("states a spend without a cap when the allowance has none, and none without a currency", () => {
    expect(unifiedFromReportedLimits(enterprise({ monthly_limit: null }))?.extraUsageSpend).toEqual({ usedMinor: ENTERPRISE_USED_MINOR, currency: "USD" });
    expect(unifiedFromReportedLimits(enterprise({ currency: null }))?.extraUsageSpend).toBeUndefined();
  });

  it("keeps the plan windows beside the allowance", () => {
    const reported: ReportedRateLimits = { ...enterprise(), five_hour: { utilization: PERCENT_USED, resets_at: "2026-10-08T10:59:58.695666+00:00" } };
    expect(unifiedFromReportedLimits(reported)).toMatchObject({ fiveHour: { utilization: FRACTION_USED }, overageStatus: "allowed" });
  });

  it("answers nothing for an account with neither a plan window nor an allowance", () => {
    expect(unifiedFromReportedLimits({ five_hour: null, seven_day: null, extra_usage: null })).toBeUndefined();
    expect(unifiedFromReportedLimits(null)).toBeUndefined();
  });
});

describe("isAnthropicUsageProbeable", () => {
  it("asks the usage endpoint about a subscription account, including one metered only by extra usage, whose spend the endpoint reports", () => {
    const base = snapshot(NOW_MS);
    const meteredByExtraUsage: UsageSnapshot = { ...base, providers: { anthropic: { ...base.providers.anthropic, rateLimit: { observedAt: new Date(NOW_MS).toISOString(), headers: {}, unified: { overageStatus: "allowed", overageUtilization: 0.42 } } } } };
    expect(isAnthropicUsageProbeable(member("work", meteredByExtraUsage))).toBe(true);
    expect(isAnthropicUsageProbeable(member("work", snapshot(undefined)))).toBe(true);
  });

  it("does not ask about a pay-per-use account", () => {
    expect(isAnthropicUsageProbeable(member("work", snapshot(NOW_MS, PAY_PER_USE), PAY_PER_USE))).toBe(false);
  });
});

describe("isAnthropicUsageStale", () => {
  it("is fresh while the recorded state is younger than one percent of the five-hour window", () => {
    expect(isAnthropicUsageStale(member("work", snapshot(NOW_MS - ANTHROPIC_USAGE_FRESHNESS_MS + ONE_MS)), NOW_MS)).toBe(false);
  });

  it("is stale from exactly that age, and when a rate-limit state was never observed", () => {
    expect(isAnthropicUsageStale(member("work", snapshot(NOW_MS - ANTHROPIC_USAGE_FRESHNESS_MS)), NOW_MS)).toBe(true);
    expect(isAnthropicUsageStale(member("work", snapshot(undefined)), NOW_MS)).toBe(true);
  });

  it("asks again about an answer with no plan windows only after one percent of the seven-day window", () => {
    const noWindows = (observedAtMs: number): UsageSnapshot => ({ ...snapshot(observedAtMs), providers: { anthropic: { rateLimit: { observedAt: new Date(observedAtMs).toISOString(), headers: {} } } } });
    const sevenDayFreshnessMs = SEVEN_DAY_WINDOW_MS / PERCENT_WINDOWS;

    expect(isAnthropicUsageStale(member("work", noWindows(NOW_MS - ANTHROPIC_USAGE_FRESHNESS_MS)), NOW_MS)).toBe(false);
    expect(isAnthropicUsageStale(member("work", noWindows(NOW_MS - sevenDayFreshnessMs + ONE_MS)), NOW_MS)).toBe(false);
    expect(isAnthropicUsageStale(member("work", noWindows(NOW_MS - sevenDayFreshnessMs)), NOW_MS)).toBe(true);
  });

  it("is stale for a subscription member that has made no request, which has nothing recorded yet", () => {
    expect(isAnthropicUsageStale(member("work", undefined), NOW_MS)).toBe(true);
    expect(isAnthropicUsageProbeable(member("work", undefined))).toBe(true);
  });

  it("is never stale for a pay-per-use member, which has no plan windows", () => {
    expect(isAnthropicUsageStale(member("work", snapshot(undefined, PAY_PER_USE), PAY_PER_USE), NOW_MS)).toBe(false);
  });

  it("reads the plan from the snapshot's account when the member carries none", () => {
    expect(isAnthropicUsageStale(member("work", snapshot(undefined, PAY_PER_USE), null), NOW_MS)).toBe(false);
    expect(isAnthropicUsageStale(member("work", snapshot(undefined, SUBSCRIPTION), null), NOW_MS)).toBe(true);
  });
});

describe("poolIdentityNames", () => {
  const pools: Record<string, Pool> = {
    subs: { identities: ["a", { identity: "b", when: { branch: "main" } }, "pool:fleet"] },
    fleet: { identities: ["b", "c", "pool:subs"] },
  };

  it("lists each identity once across nested pools, and tolerates a cycle and an undefined pool", () => {
    expect(poolIdentityNames(pools, "subs")).toEqual(["a", "b", "c"]);
    expect(poolIdentityNames(pools, "missing")).toEqual([]);
  });
});

describe("createAnthropicUsageRefresher", () => {
  const UNIFIED: UnifiedRateLimit = { fiveHour: { utilization: FRACTION_USED } };

  function harness(overrides: Partial<AnthropicUsageRefresherDeps> = {}) {
    let nowMs = NOW_MS;
    const probe = vi.fn<AnthropicUsageRefresherDeps["probe"]>(async () => await Promise.resolve(UNIFIED));
    const record = vi.fn<AnthropicUsageRefresherDeps["record"]>();
    const log = vi.fn<AnthropicUsageRefresherDeps["log"]>();
    const refresher = createAnthropicUsageRefresher({ probe, record, now: () => nowMs, log, concurrency: 8, ...overrides });
    return {
      refresher,
      probe,
      record,
      log,
      advance: (ms: number) => {
        nowMs += ms;
      },
    };
  }

  it("records the fetched state with the instant it was fetched", async () => {
    const { refresher, record } = harness();

    expect(await refresher.refresh("work")).toEqual({ status: "refreshed" });

    expect(record).toHaveBeenCalledWith("work", { observedAt: new Date(NOW_MS).toISOString(), headers: {}, unified: UNIFIED });
  });

  it("probes only the stale members, all at once", async () => {
    const { refresher, probe } = harness();

    await refresher.refreshStale([member("stale-a", snapshot(undefined)), member("fresh", snapshot(NOW_MS)), member("stale-b", snapshot(NOW_MS - ANTHROPIC_USAGE_FRESHNESS_MS)), member("unused", undefined), member("pay", snapshot(undefined, PAY_PER_USE), PAY_PER_USE)]);

    expect(probe.mock.calls.map(([identity]) => identity)).toEqual(["stale-a", "stale-b", "unused"]);
  });

  it("never has more probes in flight than the configured concurrency, and still probes every stale member", async () => {
    const CONCURRENCY = 2;
    const MEMBERS = 5;
    let running = 0;
    let peak = 0;
    const probe = vi.fn<AnthropicUsageRefresherDeps["probe"]>(async () => {
      running += 1;
      peak = Math.max(peak, running);
      await Promise.resolve();
      running -= 1;
      return UNIFIED;
    });
    const { refresher } = harness({ probe, concurrency: CONCURRENCY });

    await refresher.refreshStale(Array.from({ length: MEMBERS }, (_, index) => member(`m${String(index)}`, snapshot(undefined))));

    expect(probe).toHaveBeenCalledTimes(MEMBERS);
    expect(peak).toBe(CONCURRENCY);
  });

  it("shares one fetch between concurrent requests for the same identity", async () => {
    const { refresher, probe } = harness();

    await Promise.all([refresher.refresh("work"), refresher.refresh("work")]);

    expect(probe).toHaveBeenCalledTimes(1);
  });

  it("reports an answer without plan windows as unavailable, and records that it was asked so it is not asked again at once", async () => {
    const { refresher, record } = harness({
      probe: async () => {
        await Promise.resolve();
        return undefined;
      },
    });

    expect(await refresher.refresh("work")).toEqual({ status: "unavailable" });
    expect(record).toHaveBeenCalledWith("work", { observedAt: new Date(NOW_MS).toISOString(), headers: {} });
  });

  it("logs a failed fetch and leaves the member alone, never throwing", async () => {
    const { refresher, log } = harness({
      probe: async () => await Promise.reject(new Error("the launch was refused")),
    });

    await expect(refresher.refreshStale([member("work", snapshot(undefined))])).resolves.toBeUndefined();

    expect(log).toHaveBeenCalledWith("usage: refreshing the Anthropic usage of work failed: the launch was refused");
  });

  it("does not retry a failed member until one freshness period has passed, and retries it then", async () => {
    const probe = vi.fn<AnthropicUsageRefresherDeps["probe"]>().mockRejectedValueOnce(new Error("down")).mockResolvedValue(UNIFIED);
    const { refresher, advance } = harness({ probe });
    const stale = [member("work", snapshot(undefined))];
    await refresher.refreshStale(stale);

    advance(ANTHROPIC_USAGE_FRESHNESS_MS - ONE_MS);
    await refresher.refreshStale(stale);
    expect(probe).toHaveBeenCalledTimes(1);

    advance(ONE_MS);
    await refresher.refreshStale(stale);
    expect(probe).toHaveBeenCalledTimes(2);
  });
});
