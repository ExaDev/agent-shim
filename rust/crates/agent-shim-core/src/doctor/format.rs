//! Human-readable formatting for [`super::report::DoctorReport`].

use super::report::{DoctorReport, DoctorSection, DoctorSeverity};

/// Ordered section list printed by `agent-shim doctor`.
pub const SECTION_ORDER: [DoctorSection; 20] = [
    DoctorSection::AmbientCredential,
    DoctorSection::BinaryDiscovery,
    DoctorSection::ClaudeShim,
    DoctorSection::PathResolution,
    DoctorSection::LegacyName,
    DoctorSection::ConfigProfile,
    DoctorSection::Identity,
    DoctorSection::SignIn,
    DoctorSection::FarmLinks,
    DoctorSection::Pool,
    DoctorSection::Provider,
    DoctorSection::Keychain,
    DoctorSection::DirectoryRules,
    DoctorSection::GlobalConfig,
    DoctorSection::Models,
    DoctorSection::RouteOverrides,
    DoctorSection::Headroom,
    DoctorSection::Frontdoor,
    DoctorSection::CategoriesLocal,
    DoctorSection::ActiveIdentity,
];

/// Section heading printed ahead of that section's findings.
#[must_use]
pub const fn section_title(section: DoctorSection) -> &'static str {
    match section {
        DoctorSection::Models => "Virtual models",
        DoctorSection::RouteOverrides => "Route overrides",
        DoctorSection::AmbientCredential => "Ambient-credential exposure",
        DoctorSection::BinaryDiscovery => "Claude Code binary discovery",
        DoctorSection::ClaudeShim => "`claude` command shim",
        DoctorSection::PathResolution => "PATH resolution",
        DoctorSection::LegacyName => "Former `claude-use` name",
        DoctorSection::ConfigProfile => "Configuration profiles",
        DoctorSection::Identity => "Identities",
        DoctorSection::SignIn => "Sign-in",
        DoctorSection::FarmLinks => "Farm links",
        DoctorSection::Pool => "Pools",
        DoctorSection::Provider => "Providers",
        DoctorSection::Keychain => "macOS Keychain",
        DoctorSection::DirectoryRules => "Directory rules",
        DoctorSection::GlobalConfig => "Global config",
        DoctorSection::Headroom => "Headroom daemon",
        DoctorSection::Frontdoor => "Front door",
        DoctorSection::CategoriesLocal => "categories.local.json",
        DoctorSection::ActiveIdentity => "Active identity",
    }
}

const fn severity_prefix(severity: DoctorSeverity) -> &'static str {
    match severity {
        DoctorSeverity::Pass => "[PASS]",
        DoctorSeverity::Warn => "[WARN]",
        DoctorSeverity::Fail => "[FAIL]",
    }
}

/// Renders a full [`DoctorReport`] as plain-text lines in the order `agent-shim doctor` prints them.
#[must_use]
pub fn format_doctor_report(report: &DoctorReport) -> Vec<String> {
    let mut lines = Vec::new();
    for section in SECTION_ORDER {
        let section_findings: Vec<_> = report
            .findings
            .iter()
            .filter(|finding| finding.section == section)
            .collect();
        if section_findings.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(format!("{}:", section_title(section)));
        for finding in section_findings {
            let subject = finding
                .subject
                .as_deref()
                .map_or_else(String::new, |s| format!("{s}: "));
            lines.push(format!(
                "  {} {}{}",
                severity_prefix(finding.severity),
                subject,
                finding.message
            ));
        }
    }
    let fail_count = report
        .findings
        .iter()
        .filter(|finding| finding.severity == DoctorSeverity::Fail)
        .count();
    lines.push(String::new());
    lines.push(if report.ok {
        "All checks passed.".to_owned()
    } else {
        format!("{fail_count} check(s) failed.")
    });
    lines
}
