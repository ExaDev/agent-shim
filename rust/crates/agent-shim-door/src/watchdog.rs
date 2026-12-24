//! Native OS-thread front-door event-loop stall watchdog and load-aware scheduling share
//! math matching `src/frontdoor/watchdog.ts` and `src/frontdoor/machineLoad.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::task::JoinHandle as TokioJoinHandle;

/// Main event-loop silence bound before the watchdog intervenes (`2 * 3 * 2_000ms = 12_000ms`).
pub const DOOR_STALL_BOUND_MS: u64 = 12_000;
/// Cadence at which the OS watchdog thread samples the Tokio loop beat counter (`PROBE_TIMEOUT_MS / 2`).
pub const DOOR_WATCHDOG_CHECK_MS: u64 = 1_000;
/// Env var telling a respawned door which stalled supervisor PID to wait on before binding.
pub const DOOR_AWAIT_PID_ENV: &str = "AGENT_SHIM_FRONTDOOR_AWAIT_PID";
/// Env var tracking consecutive watchdog respawn count.
pub const DOOR_RESPAWN_GENERATION_ENV: &str = "AGENT_SHIM_FRONTDOOR_RESPAWN_GENERATION";
/// Env var carrying computed pre-bind cooldown for high-generation respawns.
pub const DOOR_RESPAWN_DELAY_ENV: &str = "AGENT_SHIM_FRONTDOOR_RESPAWN_DELAY_MS";
/// Consecutive respawn threshold beyond which pre-bind cooldown grows linearly up to [`DOOR_RESPAWN_COOLDOWN_CAP_MS`].
pub const DOOR_RESPAWN_MAX_GENERATIONS: u32 = 3;
/// Longest respawn cooldown (`DOOR_STALL_BOUND_MS * DOOR_RESPAWN_MAX_GENERATIONS = 36_000ms`).
pub const DOOR_RESPAWN_COOLDOWN_CAP_MS: u64 =
    DOOR_STALL_BOUND_MS * (DOOR_RESPAWN_MAX_GENERATIONS as u64);

/// 1-minute load average and CPU core count used to weight time budgets against host contention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MachineLoadReading {
    pub load_average: f64,
    pub cpus: usize,
}

/// Fraction of one core left to a runnable thread (`1.0` when `load_average <= cpus`, else
/// `cpus / load_average`), matching `processorShare` in `src/frontdoor/machineLoad.ts`.
#[must_use]
pub fn processor_share(reading: MachineLoadReading) -> f64 {
    let cpus = reading.cpus.max(1) as f64;
    if !reading.load_average.is_finite() || reading.load_average <= cpus {
        1.0
    } else {
        cpus / reading.load_average
    }
}

/// Reads the host's current 1-minute load average and logical CPU count.
#[must_use]
pub fn read_machine_load() -> MachineLoadReading {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    #[cfg(target_os = "linux")]
    let load_average = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|raw| raw.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    #[cfg(not(target_os = "linux"))]
    let load_average = 0.0;
    MachineLoadReading { load_average, cpus }
}

/// Delay in milliseconds a respawn of `generation` waits before binding listeners.
#[must_use]
pub fn respawn_delay_ms(generation: u32) -> u64 {
    let excess = u64::from(generation.saturating_sub(DOOR_RESPAWN_MAX_GENERATIONS));
    (excess.saturating_mul(DOOR_STALL_BOUND_MS)).min(DOOR_RESPAWN_COOLDOWN_CAP_MS)
}

/// Diagnostic snapshot reported when the watchdog observes a stall exceeding `stall_bound`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StallReport {
    pub scheduled_silence_ms: u64,
    pub wall_silence_ms: u64,
    pub load: MachineLoadReading,
}

/// Configuration for [`DoorWatchdog`].
pub struct WatchdogConfig {
    pub stall_bound: Duration,
    pub check_interval: Duration,
    pub beat_enabled: bool,
    pub read_load: Arc<dyn Fn() -> MachineLoadReading + Send + Sync>,
    pub on_stall: Arc<dyn Fn(StallReport) + Send + Sync>,
    /// Where the waits a starved machine causes, and their end, are recorded.
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for WatchdogConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchdogConfig")
            .field("stall_bound", &self.stall_bound)
            .field("check_interval", &self.check_interval)
            .field("beat_enabled", &self.beat_enabled)
            .finish_non_exhaustive()
    }
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            stall_bound: Duration::from_millis(DOOR_STALL_BOUND_MS),
            check_interval: Duration::from_millis(DOOR_WATCHDOG_CHECK_MS),
            beat_enabled: true,
            read_load: Arc::new(read_machine_load),
            on_stall: Arc::new(|_| {}),
            log: Arc::new(|_| {}),
        }
    }
}

/// Native OS monitor thread + Tokio main-loop heartbeat detecting blocked event loops even
/// when the Tokio runtime itself can no longer schedule tasks.
pub struct DoorWatchdog {
    stopped: Arc<AtomicBool>,
    beater_task: std::sync::Mutex<Option<TokioJoinHandle<()>>>,
    thread: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for DoorWatchdog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoorWatchdog")
            .field("stopped", &self.stopped.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl DoorWatchdog {
    /// Spawns the async beat ticker on the current Tokio runtime plus a dedicated OS thread
    /// sampling the beat counter every `config.check_interval`.
    #[must_use]
    pub fn start(config: WatchdogConfig) -> Self {
        let beat = Arc::new(AtomicU64::new(0));
        let stopped = Arc::new(AtomicBool::new(false));

        let beater_task = if config.beat_enabled {
            let beat_clone = Arc::clone(&beat);
            let stopped_clone = Arc::clone(&stopped);
            let tick_every = (config.check_interval / 2).max(Duration::from_millis(1));
            Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(tick_every);
                while !stopped_clone.load(Ordering::Relaxed) {
                    ticker.tick().await;
                    beat_clone.fetch_add(1, Ordering::Relaxed);
                }
            }))
        } else {
            None
        };

        let stopped_thread = Arc::clone(&stopped);
        let beat_thread = Arc::clone(&beat);
        let check_interval = config.check_interval.max(Duration::from_millis(1));
        let stall_bound = config.stall_bound;
        let read_load = Arc::clone(&config.read_load);
        let on_stall = Arc::clone(&config.on_stall);
        let log = Arc::clone(&config.log);

        let handle = std::thread::Builder::new()
            .name("frontdoor-watchdog".to_owned())
            .spawn(move || {
                let pause_threshold = check_interval.saturating_mul(2);
                let mut last_beat = beat_thread.load(Ordering::Relaxed);
                let mut last_check_at = Instant::now();
                let mut last_change_at = last_check_at;
                let mut scheduled_ms = 0.0_f64;
                // Set once a silence has outlasted the bound in wall time while the counted time has not, so the wait is logged once and so is its end.
                let mut waiting_out_starvation = false;
                let bound_ms = stall_bound.as_secs_f64() * 1000.0;

                while !stopped_thread.load(Ordering::Relaxed) {
                    std::thread::sleep(check_interval);
                    if stopped_thread.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    let since_last_check = now.duration_since(last_check_at);
                    last_check_at = now;

                    // A moved counter ends a wait. A check that came late restarts the clock too, since system sleep is not an event-loop stall, but leaves the wait pending.
                    let current_beat = beat_thread.load(Ordering::Relaxed);
                    if current_beat != last_beat || since_last_check > pause_threshold {
                        if current_beat != last_beat && waiting_out_starvation {
                            log(&format!(
                                "the front door's event loop ran again after {}ms; the machine's load had starved it, so the watchdog kept the door",
                                now.duration_since(last_change_at).as_millis()
                            ));
                            waiting_out_starvation = false;
                        }
                        last_beat = current_beat;
                        last_change_at = now;
                        scheduled_ms = 0.0;
                        continue;
                    }

                    let load = read_load();
                    let share = processor_share(load);
                    scheduled_ms += since_last_check.as_secs_f64() * 1000.0 * share;
                    let silent = now.duration_since(last_change_at);
                    if scheduled_ms < bound_ms {
                        if silent >= stall_bound && !waiting_out_starvation {
                            waiting_out_starvation = true;
                            log(&format!(
                                "the front door's event loop has not run for {}ms, but the machine's load ({:.1} across {} cpus) left it only {}ms of processor time, so the watchdog waits until it has had {}ms rather than replacing a door the machine did not schedule",
                                silent.as_millis(),
                                load.load_average,
                                load.cpus,
                                scheduled_ms.round(),
                                stall_bound.as_millis()
                            ));
                        }
                    } else {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let report = StallReport {
                            scheduled_silence_ms: scheduled_ms.round() as u64,
                            wall_silence_ms: u64::try_from(silent.as_millis()).unwrap_or(u64::MAX),
                            load,
                        };
                        on_stall(report);
                        break;
                    }
                }
            })
            .expect("spawn frontdoor watchdog thread");

        Self {
            stopped,
            beater_task: std::sync::Mutex::new(beater_task),
            thread: std::sync::Mutex::new(Some(handle)),
        }
    }

    /// Stops the beat task and joins the watchdog OS thread cleanly. Idempotent.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.beater_task.lock()
            && let Some(task) = g.take()
        {
            task.abort();
        }
        if let Ok(mut g) = self.thread.lock()
            && let Some(handle) = g.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for DoorWatchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_share_and_respawn_delay_match_ts_formulas() {
        assert!(
            (processor_share(MachineLoadReading {
                load_average: 2.0,
                cpus: 4
            }) - 1.0)
                .abs()
                < 1e-12
        );
        assert!(
            (processor_share(MachineLoadReading {
                load_average: 8.0,
                cpus: 4
            }) - 0.5)
                .abs()
                < 1e-12
        );

        assert_eq!(respawn_delay_ms(0), 0);
        assert_eq!(respawn_delay_ms(3), 0);
        assert_eq!(respawn_delay_ms(4), DOOR_STALL_BOUND_MS);
        assert_eq!(respawn_delay_ms(5), 2 * DOOR_STALL_BOUND_MS);
        assert_eq!(respawn_delay_ms(99), DOOR_RESPAWN_COOLDOWN_CAP_MS);
    }

    #[tokio::test]
    async fn os_thread_watchdog_stays_quiet_when_beating_and_fires_on_stall() {
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        let healthy = DoorWatchdog::start(WatchdogConfig {
            stall_bound: Duration::from_millis(60),
            check_interval: Duration::from_millis(10),
            beat_enabled: true,
            read_load: Arc::new(|| MachineLoadReading {
                load_average: 1.0,
                cpus: 4,
            }),
            on_stall: Arc::new(move |_| {
                fired_clone.store(true, Ordering::SeqCst);
            }),
            log: Arc::new(|_| {}),
        });
        tokio::time::sleep(Duration::from_millis(90)).await;
        healthy.stop();
        assert!(!fired.load(Ordering::SeqCst));

        // Now simulate a frozen main loop (no beats): OS thread triggers stall callback.
        let stalled = Arc::new(AtomicBool::new(false));
        let stalled_clone = Arc::clone(&stalled);
        let hung = DoorWatchdog::start(WatchdogConfig {
            stall_bound: Duration::from_millis(45),
            check_interval: Duration::from_millis(10),
            beat_enabled: false,
            read_load: Arc::new(|| MachineLoadReading {
                load_average: 1.0,
                cpus: 4,
            }),
            on_stall: Arc::new(move |report| {
                assert!(report.scheduled_silence_ms >= 45);
                stalled_clone.store(true, Ordering::SeqCst);
            }),
            log: Arc::new(|_| {}),
        });
        for _ in 0..20 {
            if stalled.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        hung.stop();
        assert!(stalled.load(Ordering::SeqCst));
    }
}
