//! Native OS-thread front-door event-loop stall watchdog and load-aware scheduling share math.

use agent_shim_core::spawn_fault;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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

const MACOS_SAMPLER: &str = "/usr/bin/sample";
const MACOS_SYSCTL: &str = "/usr/sbin/sysctl";
/// The sampler's start-up and symbolication are allowed what a launcher allows the door itself to answer, one probe deadline.
const SAMPLER_OVERHEAD_MS: u64 = 2 * DOOR_WATCHDOG_CHECK_MS;
/// How often a running sampler is looked at.
const SAMPLER_POLL: Duration = Duration::from_millis(20);

/// 1-minute load average and CPU core count used to weight time budgets against host contention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MachineLoadReading {
    pub load_average: f64,
    pub cpus: usize,
}

/// Fraction of one core left to a runnable thread (`1.0` when `load_average <= cpus`, else `cpus / load_average`).
#[must_use]
pub fn processor_share(reading: MachineLoadReading) -> f64 {
    let cpus = reading.cpus.max(1) as f64;
    if !reading.load_average.is_finite() || reading.load_average <= cpus {
        1.0
    } else {
        cpus / reading.load_average
    }
}

/// The host's one, five and fifteen minute load averages, or zeros where the platform keeps none, as Node's `os.loadavg` gives them.
#[must_use]
pub fn read_load_averages() -> [f64; 3] {
    let text = if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/loadavg").ok()
    } else if cfg!(target_os = "macos") {
        // No safe call reads them there, and they are only read once the loop has gone silent.
        Command::new(MACOS_SYSCTL)
            .args(["-n", "vm.loadavg"])
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
    } else {
        None
    };
    text.and_then(|text| parse_load_averages(&text))
        .unwrap_or_default()
}

/// The first three numbers of `/proc/loadavg`, or of `sysctl`'s `{ 1.0 2.0 3.0 }`.
fn parse_load_averages(text: &str) -> Option<[f64; 3]> {
    let mut figures = text
        .split_whitespace()
        .filter_map(|word| word.parse::<f64>().ok());
    Some([figures.next()?, figures.next()?, figures.next()?])
}

/// Reads the host's current 1-minute load average and logical CPU count.
#[must_use]
pub fn read_machine_load() -> MachineLoadReading {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let [load_average, ..] = read_load_averages();
    MachineLoadReading { load_average, cpus }
}

/// The line that says where a stalled door was held. The door is native code throughout, which nothing can pause from inside the process to name a frame, so it is always the one a stall inside a native call gets; the native sample that follows it names the frames.
#[must_use]
pub fn main_thread_line(waited_ms: u64) -> String {
    format!(
        "the main thread could not be paused within {waited_ms}ms, so it was idle in the event loop or blocked inside a native call"
    )
}

/// How to capture the native stack of a stalled door with the platform's own sampler.
#[derive(Clone, Debug)]
pub struct NativeSample {
    pub command: PathBuf,
    /// Arguments, with `{pid}`, `{seconds}` and `{file}` replaced.
    pub args: Vec<String>,
    /// Where each capture is written, as `<pid>.txt`.
    pub directory: PathBuf,
    pub seconds: u64,
    /// The time allowed for the sampler's start-up and symbolication.
    pub overhead: Duration,
    /// How many captures are kept, newest first.
    pub keep: usize,
}

/// The capture a door logging to `log_path` takes on this platform: macOS has a sampler, and no other platform does.
#[must_use]
pub fn native_sample(log_path: &Path) -> Option<NativeSample> {
    cfg!(target_os = "macos").then(|| NativeSample {
        command: PathBuf::from(MACOS_SAMPLER),
        args: ["{pid}", "{seconds}", "-file", "{file}"]
            .map(str::to_owned)
            .to_vec(),
        directory: log_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join("stall-samples"),
        seconds: DOOR_WATCHDOG_CHECK_MS.div_ceil(1_000).max(1),
        overhead: Duration::from_millis(SAMPLER_OVERHEAD_MS),
        keep: DOOR_RESPAWN_MAX_GENERATIONS as usize + 1,
    })
}

/// Captures the stack of `pid` and returns the line that says where it was written, or why there is none. The wait is the sampling time and its overhead, stretched by the `share` of a processor the machine's load leaves the sampler, after which it is ended.
#[must_use]
pub fn take_native_sample(sample: &NativeSample, pid: u32, share: f64) -> String {
    if let Err(error) = std::fs::create_dir_all(&sample.directory) {
        return format!("could not sample the main thread natively: {error}");
    }
    let file = sample.directory.join(format!("{pid}.txt"));
    let args = sample.args.iter().map(|arg| {
        arg.replace("{pid}", &pid.to_string())
            .replace("{seconds}", &sample.seconds.to_string())
            .replace("{file}", &file.to_string_lossy())
    });
    let spawned = Command::new(&sample.command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let reason = spawn_fault::failure("spawn", &sample.command.to_string_lossy(), &error);
            return format!("could not sample the main thread natively: {reason}");
        }
    };
    let budget = Duration::from_secs(sample.seconds) + sample.overhead;
    let deadline_ms = (budget.as_secs_f64() * 1_000.0 / share).ceil();
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_ms / 1_000.0);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(SAMPLER_POLL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return format!(
                    "the native sampler did not finish within {deadline_ms}ms, so no native stack was written"
                );
            }
            Err(error) => return format!("could not sample the main thread natively: {error}"),
        }
    };
    if !status.success() || !file.exists() {
        let mut said = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut said);
        }
        let said = said.trim();
        let detail = if said.is_empty() {
            String::new()
        } else {
            format!(": {said}")
        };
        return format!(
            "the native sampler {} and wrote no native stack{detail}",
            ending_of(status)
        );
    }
    let written = format!(
        "native stack of the blocked main thread written to {}",
        file.display()
    );
    match prune_samples(&sample.directory, sample.keep) {
        Ok(()) => written,
        Err(error) => format!("{written}; older stacks could not be pruned: {error}"),
    }
}

fn ending_of(status: ExitStatus) -> String {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        // The numbers POSIX fixes, which are the ones a sampler can plausibly end by.
        let name = [
            (1, "SIGHUP"),
            (2, "SIGINT"),
            (6, "SIGABRT"),
            (9, "SIGKILL"),
            (11, "SIGSEGV"),
            (15, "SIGTERM"),
        ]
        .into_iter()
        .find_map(|(number, name)| (number == signal).then(|| name.to_owned()))
        .unwrap_or_else(|| format!("signal {signal}"));
        return format!("was ended by {name}");
    }
    format!("exited with status {}", status.code().unwrap_or_default())
}

/// Removes all but the newest `keep` captures.
fn prune_samples(directory: &Path, keep: usize) -> std::io::Result<()> {
    let mut samples = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "txt") {
            samples.push((std::fs::metadata(&path)?.modified()?, path));
        }
    }
    samples.sort_by_key(|sample| std::cmp::Reverse(sample.0));
    for (_, path) in samples.into_iter().skip(keep) {
        std::fs::remove_file(path)?;
    }
    Ok(())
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
    /// Held for the test that waits on the loop's beats.
    #[cfg(test)]
    beat: Arc<AtomicU64>,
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
                    // Woken early by `stop`, so a door that retires is not held until the next check.
                    std::thread::park_timeout(check_interval);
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
            #[cfg(test)]
            beat,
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
            handle.thread().unpark();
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

    #[test]
    fn load_averages_are_read_from_both_kernels_texts() {
        for text in ["1.50 2.00 2.50 3/900 1234\n", "{ 1.50 2.00 2.50 }\n"] {
            assert_eq!(parse_load_averages(text), Some([1.5, 2.0, 2.5]), "{text}");
        }
        assert_eq!(parse_load_averages("1.50"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_platforms_own_sampler_and_load_figures_are_read() {
        let load_average = read_load_averages()[0];
        assert!(load_average > 0.0);
        // The sampler's budget is stretched by the load it runs under, as the door stretches it.
        let share = processor_share(MachineLoadReading {
            load_average,
            cpus: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        });
        let directory =
            std::env::temp_dir().join(format!("agent-shim-sampler-{}", std::process::id()));
        let sample = native_sample(&directory.join("frontdoor.log")).expect("macOS has a sampler");
        let said = take_native_sample(&sample, std::process::id(), share);
        assert!(
            said.starts_with("native stack of the blocked main thread written to "),
            "{said}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn a_native_sample_is_kept_or_its_absence_is_explained() {
        let directory =
            std::env::temp_dir().join(format!("agent-shim-watchdog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let sample = |script: &str| NativeSample {
            command: PathBuf::from("/bin/sh"),
            args: ["-c", script, "sampler", "{file}"]
                .map(str::to_owned)
                .to_vec(),
            directory: directory.clone(),
            seconds: 0,
            overhead: Duration::from_secs(5),
            keep: 2,
        };
        for pid in [1, 2, 3] {
            assert_eq!(
                take_native_sample(&sample("echo frames > \"$1\""), pid, 1.0),
                format!(
                    "native stack of the blocked main thread written to {}",
                    directory.join(format!("{pid}.txt")).display()
                )
            );
        }
        assert_eq!(std::fs::read_dir(&directory).expect("read").count(), 2);
        assert_eq!(
            take_native_sample(&sample("echo refused >&2; exit 3"), 4, 1.0),
            "the native sampler exited with status 3 and wrote no native stack: refused"
        );
        let slow = NativeSample {
            overhead: Duration::from_millis(40),
            ..sample("exec sleep 5")
        };
        assert_eq!(
            take_native_sample(&slow, 5, 0.5),
            "the native sampler did not finish within 80ms, so no native stack was written"
        );
        let absent = NativeSample {
            command: PathBuf::from("/nonexistent/sampler"),
            ..sample("")
        };
        assert_eq!(
            take_native_sample(&absent, 6, 1.0),
            "could not sample the main thread natively: spawn /nonexistent/sampler ENOENT"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Neither half depends on how promptly a loaded host schedules the test: the first waits on the beat counter itself under a bound no load reaches, the second waits for the report however late the checks come.
    #[tokio::test]
    async fn os_thread_watchdog_stays_quiet_when_beating_and_fires_on_stall() {
        let idle = || MachineLoadReading {
            load_average: 1.0,
            cpus: 4,
        };
        let healthy = DoorWatchdog::start(WatchdogConfig {
            stall_bound: Duration::from_secs(600),
            check_interval: Duration::from_millis(10),
            read_load: Arc::new(idle),
            on_stall: Arc::new(|report| panic!("a beating loop was called stalled: {report:?}")),
            ..WatchdogConfig::default()
        });
        tokio::time::timeout(Duration::from_secs(60), async {
            while healthy.beat.load(Ordering::Relaxed) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the loop beats");
        healthy.stop();

        // A check later than twice its interval restarts the count, so the interval is long beside the delays a loaded host adds.
        let (reports, seen) = std::sync::mpsc::channel();
        let hung = DoorWatchdog::start(WatchdogConfig {
            stall_bound: Duration::from_millis(400),
            check_interval: Duration::from_millis(200),
            beat_enabled: false,
            read_load: Arc::new(idle),
            on_stall: Arc::new(move |report| {
                let _ = reports.send(report);
            }),
            log: Arc::new(|_| {}),
        });
        let report = seen
            .recv_timeout(Duration::from_secs(120))
            .expect("a silent loop is reported");
        hung.stop();
        assert!(report.scheduled_silence_ms >= 400);
    }

    #[tokio::test]
    async fn a_loop_the_machine_starved_is_kept_and_its_return_is_logged() {
        let (lines, logged) = std::sync::mpsc::channel();
        let starved = DoorWatchdog::start(WatchdogConfig {
            stall_bound: Duration::from_millis(100),
            check_interval: Duration::from_millis(50),
            beat_enabled: false,
            read_load: Arc::new(|| MachineLoadReading {
                load_average: 1e9,
                cpus: 1,
            }),
            on_stall: Arc::new(|report| panic!("a starved loop was called stalled: {report:?}")),
            log: Arc::new(move |line| {
                let _ = lines.send(line.to_owned());
            }),
        });
        let next = || {
            logged
                .recv_timeout(Duration::from_secs(120))
                .expect("the wait and its end are logged")
        };
        let waits = next();
        assert!(waits.contains("has not run for"), "{waits}");
        starved.beat.fetch_add(1, Ordering::Relaxed);
        let ran = next();
        assert!(ran.contains("ran again after"), "{ran}");
        starved.stop();
    }

    #[tokio::test]
    async fn stopping_the_watchdog_does_not_wait_out_its_check() {
        let check_interval = Duration::from_secs(60);
        let watchdog = DoorWatchdog::start(WatchdogConfig {
            check_interval,
            ..WatchdogConfig::default()
        });
        let (stopped, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            watchdog.stop();
            let _ = stopped.send(());
        });
        seen.recv_timeout(check_interval / 10)
            .expect("a door that retires is not held until the next check");
    }
}
