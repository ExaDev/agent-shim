//! Structured front-door replacement reason, signal, and exit log line formatters.

/// Closed set of reasons a launcher asks a running front door to retire or hand over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacementReason {
    RestartCommand,
    UpdateRestart,
    ProtocolOlder,
    ProbeFailedRestart,
    ProbeFailedIdle,
}

impl ReplacementReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RestartCommand => "restart-command",
            Self::UpdateRestart => "update-restart",
            Self::ProtocolOlder => "protocol-older",
            Self::ProbeFailedRestart => "probe-failed-restart",
            Self::ProbeFailedIdle => "probe-failed-idle",
        }
    }
}

/// Deliberate caller-requested replacement reason (`agent-shim frontdoor restart` or `update`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestedReplacementReason {
    RestartCommand,
    UpdateRestart,
}

impl From<RequestedReplacementReason> for ReplacementReason {
    fn from(reason: RequestedReplacementReason) -> Self {
        match reason {
            RequestedReplacementReason::RestartCommand => Self::RestartCommand,
            RequestedReplacementReason::UpdateRestart => Self::UpdateRestart,
        }
    }
}

/// Process signals exchanged during replacement escalation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplacementSignal {
    SigUsr2,
    SigTerm,
    SigKill,
}

impl ReplacementSignal {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SigUsr2 => "SIGUSR2",
            Self::SigTerm => "SIGTERM",
            Self::SigKill => "SIGKILL",
        }
    }
}

/// Facts logged by a launcher before signalling a running front door.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplacementFacts {
    pub reason: ReplacementReason,
    pub signal: ReplacementSignal,
    pub launcher_pid: u32,
    pub launcher_protocol: u64,
    pub door_pid: u32,
    pub door_protocol: u64,
    pub live_sessions: usize,
}

/// Facts logged by the front door itself upon receiving a retirement or handover signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoorExitFacts {
    pub tunnels: usize,
    /// `None` when the session registry could not be listed.
    pub live_sessions: Option<usize>,
    pub protocol: u64,
    pub uptime_seconds: u64,
}

/// Formats `launcher <pid>: replacing front door; ...` matching `replacementLine`.
#[must_use]
pub fn replacement_line(facts: ReplacementFacts) -> String {
    format!(
        "launcher {}: replacing front door; reason={} signal={} door={} doorProtocol={} launcherProtocol={} liveSessions={}",
        facts.launcher_pid,
        facts.reason.as_str(),
        facts.signal.as_str(),
        facts.door_pid,
        facts.door_protocol,
        facts.launcher_protocol,
        facts.live_sessions
    )
}

fn counted(live_sessions: Option<usize>) -> String {
    live_sessions.map_or_else(|| "unknown".to_owned(), |count| count.to_string())
}

/// Formats `frontdoor <pid>: received <signal>; retiring; ...` matching `retireLine`.
#[must_use]
pub fn retire_line(door_pid: u32, signal: &str, facts: DoorExitFacts) -> String {
    format!(
        "frontdoor {door_pid}: received {signal}; retiring; tunnelsOpen={} liveSessions={} protocol={} uptimeSeconds={}",
        facts.tunnels,
        counted(facts.live_sessions),
        facts.protocol,
        facts.uptime_seconds
    )
}

/// Formats `frontdoor <pid>: received SIGINT again; exiting now; ...` matching `exitNowLine`.
#[must_use]
pub fn exit_now_line(door_pid: u32, facts: DoorExitFacts) -> String {
    format!(
        "frontdoor {door_pid}: received SIGINT again; exiting now; tunnelsDropped={} liveSessions={}",
        facts.tunnels,
        counted(facts.live_sessions)
    )
}

/// Formats `frontdoor <pid>: received SIGTERM again; already retiring` matching `alreadyRetiringLine`.
#[must_use]
pub fn already_retiring_line(door_pid: u32) -> String {
    format!("frontdoor {door_pid}: received SIGTERM again; already retiring")
}

/// Formats `frontdoor <pid>: received SIGUSR2; handing the listeners to a successor; ...`.
#[must_use]
pub fn handover_line(door_pid: u32, facts: DoorExitFacts) -> String {
    format!(
        "frontdoor {door_pid}: received SIGUSR2; handing the listeners to a successor; tunnelsOpen={} liveSessions={} protocol={} uptimeSeconds={}",
        facts.tunnels,
        counted(facts.live_sessions),
        facts.protocol,
        facts.uptime_seconds
    )
}

/// Formats `frontdoor <pid>: received SIGUSR2 again; already handing over or retiring`.
#[must_use]
pub fn already_handing_over_line(door_pid: u32) -> String {
    format!("frontdoor {door_pid}: received SIGUSR2 again; already handing over or retiring")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_replacement_and_exit_lines_identically_to_ts() {
        assert_eq!(
            replacement_line(ReplacementFacts {
                reason: ReplacementReason::ProtocolOlder,
                signal: ReplacementSignal::SigTerm,
                launcher_pid: 101,
                launcher_protocol: 12,
                door_pid: 99,
                door_protocol: 10,
                live_sessions: 3,
            }),
            "launcher 101: replacing front door; reason=protocol-older signal=SIGTERM door=99 doorProtocol=10 launcherProtocol=12 liveSessions=3"
        );
        assert_eq!(
            handover_line(
                99,
                DoorExitFacts {
                    tunnels: 2,
                    live_sessions: Some(4),
                    protocol: 12,
                    uptime_seconds: 600,
                }
            ),
            "frontdoor 99: received SIGUSR2; handing the listeners to a successor; tunnelsOpen=2 liveSessions=4 protocol=12 uptimeSeconds=600"
        );
        assert_eq!(
            already_handing_over_line(99),
            "frontdoor 99: received SIGUSR2 again; already handing over or retiring"
        );
        assert_eq!(
            already_retiring_line(99),
            "frontdoor 99: received SIGTERM again; already retiring"
        );
    }
}
