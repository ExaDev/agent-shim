//! The harness that runs the conformance corpus against the Rust crates.
//!
//! It is a plain `main` (the test target sets `harness = false`) so that, once a case fails, the output names the case id. A corpus case is run when every function its steps name is registered below, and counted as not yet run otherwise, so a module's cases start running in the change that ports it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agent_shim::parse::{Outcome, parse};
use agent_shim_core::activity::{
    ActivityLatest, ActivityState, activity_facts_of, bash_live_limit_ms, fold_activity,
    fold_activity_latest, limits_json as activity_limits_json, replay_memory_of,
};
use agent_shim_core::bar_grid::{BarCell, BarUnit, layout_bar_grid};
use agent_shim_core::colour::{ColourSetting, blend_rgb, rgb_of_hex, rgb_of_setting};
use agent_shim_core::context_frame::context_frame_of;
use agent_shim_core::cost::{CostedRecord, Price, Usage, door_cost_usd_of, format_usd};
use agent_shim_core::elements::{
    Context, account_segment, added_dirs_row, advisor_segment, agents_row, compactions_row,
    context_row, cost_segment, custom_line, daily_cost_segment, duration_segment, effort_segment,
    environment_row, extra_segment, git_files_row, headroom_segment, identity_segment, mcp_row,
    memory_row, model_segment, output_style_segment, project_segment, prompt_cache_row,
    provider_segment, quota_row, route_segment, session_name_segment, session_time_row, skills_row,
    speed_segment, todos_row, tokens_row, tools_row, vcs_segment, version_segment,
};
use agent_shim_core::enrich::{EnrichParams, enrich_statusline_payload};
use agent_shim_core::graphemes::graphemes_of;
use agent_shim_core::iso_time::parse_iso_ms;
use agent_shim_core::keys::{KEYS, format_statusline_keys};
use agent_shim_core::layout::RowOutput as DrawnOutput;
use agent_shim_core::layout::{
    DrawnRow, HeaderPart, RowOutput, RowsLayoutSettings, compact_units, header_units,
    layout_header, layout_rows, pack_lines,
};
use agent_shim_core::memory::{format_bytes, memory_use_from_meminfo, used_bytes_from_vm_stat};
use agent_shim_core::messages::{MessageError, around_value, paint_core, translate, write_around};
use agent_shim_core::model_id::parse_claude_model_id;
use agent_shim_core::numbers::written_percent;
use agent_shim_core::palette::{Palette, colour_enabled};
use agent_shim_core::payload::{parse_client_payload, view_of};
use agent_shim_core::platform::{
    Env, hides_subscription_windows, is_bedrock_model_id, model_platform_of,
};
use agent_shim_core::ports::{EntryKind, FileRange, Ports};
use agent_shim_core::project_path::{PathLevels, added_dir_names, format_project_path};
use agent_shim_core::reader::read_transcript;
use agent_shim_core::render::{RenderInput, render_statusline_block};
use agent_shim_core::resolve;
use agent_shim_core::sanitise::{
    bounded_visible_words, sanitise_display_text, strip_escape_sequences, visible_display_text,
};
use agent_shim_core::session::{
    LatestState, SessionState, fold_latest, fold_session, session_timing,
};
use agent_shim_core::session_format::{format_ago, format_elapsed, format_span};
use agent_shim_core::speed::{SpeedSample, speed_between};
use agent_shim_core::statusline_settings::{
    SettingsError, check_layer, merge_statusline_settings, resolve_statusline,
};
use agent_shim_core::style::{
    Bands, BarStyle, Gradient, OkRole, draw_bar, format_duration, format_tokens, status_color,
};
use agent_shim_core::tokens::{TokenState, fold_tokens};
use agent_shim_core::transcript_identity::read_transcript_identity;
use agent_shim_core::truncate::{truncate_to_columns, truncate_with_ellipsis};
use agent_shim_core::width::{draws_nothing, string_width};
use agent_shim_host::{HourCycle, WallClock, format_wall_clock, local_day};
use serde_json::{Value, json};

/// What the corpus writes where the program's version stands.
const VERSION_PLACEHOLDER: &str = "<version>";

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../conformance")
}

/// What the command line did for `args`, in the shape the cases record: what it printed, its status, and the arguments `run` forwarded to the launcher.
fn command_line(args: &[String]) -> Value {
    match parse(args, VERSION_PLACEHOLDER, &|_| None) {
        Outcome::Stopped {
            stdout,
            stderr,
            code,
        } => json!({ "stdout": stdout, "stderr": stderr, "code": code, "forwarded": null }),
        Outcome::Command(parsed) => {
            json!({ "stdout": "", "stderr": "", "code": 0, "forwarded": parsed.args })
        }
    }
}

/// Whether the function `name` is registered.
fn registered(name: &str) -> bool {
    matches!(
        name,
        "commandHelp"
            | "commandUsage"
            | "visibleLength"
            | "drawsNothing"
            | "graphemesOf"
            | "truncateToColumns"
            | "truncateWithEllipsis"
            | "writtenPercent"
            | "formatBytes"
            | "usedBytesFromVmStat"
            | "memoryUseFromMeminfo"
            | "modelPlatformOf"
            | "isBedrockModelId"
            | "hidesSubscriptionWindows"
            | "rgbOfHex"
            | "blendRgb"
            | "speedBetween"
            | "formatProjectPath"
            | "addedDirNames"
            | "sanitiseDisplayText"
            | "visibleDisplayText"
            | "boundedVisibleWords"
            | "stripEscapeSequences"
            | "checkStatuslineLayer"
            | "resolveStatusline"
            | "mergeStatuslineSettings"
            | "colourEnabled"
            | "rgbOfSetting"
            | "paletteAnsi"
            | "palettePaint"
            | "paletteRgb"
            | "paletteRgbOf"
            | "formatTokens"
            | "formatDuration"
            | "statusColor"
            | "drawBar"
            | "layoutBarGrid"
            | "headerUnits"
            | "layoutHeader"
            | "packLines"
            | "layoutRows"
            | "compactUnits"
            | "parseIsoMs"
            | "readIdentityScript"
            | "outputStyleSegment"
            | "dailyLedgerScript"
            | "dailyCostSegment"
            | "environmentRow"
            | "speedSegment"
            | "speedScript"
            | "renderBlock"
            | "enrichPayload"
            | "widthsOf"
            | "canonicaliseEntryKey"
            | "normaliseRelative"
            | "isExactPattern"
            | "literalPrefixOf"
            | "compileMatcher"
            | "patternCouldReachUnder"
            | "compareSpecificity"
            | "compareSpecificity.sign"
            | "sortBySpecificity"
            | "matchBranch"
            | "lineariseProfile"
            | "lineariseProfile.diagnosticCodes"
            | "lineariseProfile.hasDiagnostic"
            | "lineariseProfile.countOf"
            | "lineariseProfile.messageContains"
            | "lineariseProfile.orderIsUnique"
            | "profileLayers"
            | "profileLayers.layerField"
            | "profileLayers.firstLayer"
            | "walkDirectoryAncestors"
            | "walkDirectoryAncestors.last"
            | "assembleCascade"
            | "assembleCascade.layerField"
            | "assembleCascade.diagnosticCodes"
            | "assembleCascade.lastLayer"
            | "assembleCascade.firstLayerHolds"
            | "expandTilde"
            | "normaliseRulePath"
            | "isAncestorOrSelf"
            | "flattenLayers"
            | "flattenLayers.category"
            | "flattenLayers.hasCategory"
            | "flattenLayers.ruleCount"
            | "flattenLayers.rule"
            | "flattenLayers.diagnosticCodes"
            | "flattenLayers.diagnosticsOfCode"
            | "flattenLayers.diagnostic"
            | "flattenLayers.hasLaunchField"
            | "flattenLayers.launchStatuslineHolds"
            | "matchingRules"
            | "resolveAgentShimHome"
            | "buildLayoutPaths"
            | "isFileName"
            | "FileNameSchema.accepts"
            | "isStoredName"
            | "StoredNameSchema.accepts"
            | "profileFilePath"
            | "providerFilePath"
            | "requireNewProviderName"
            | "readUsageSnapshot"
            | "readAccountMetadata"
            | "sessionRecordsSince"
            | "lastMainLoopRecord"
            | "identityNameAndLabel"
            | "headroomSessionIdOf"
            | "headroomTargetOf"
            | "headroomSessionPath"
            | "headroomStatsOf"
            | "verifyHeadroomSocket"
            | "headroomSocketTarget"
            | "parseDuration"
            | "isDuration"
            | "evaluateWhen"
            | "evaluateWhen.reasonContains"
            | "resolveEntry"
            | "resolveEntry.hasDiagnostic"
            | "selectRule"
            | "resolveAll.decisionKeys"
            | "resolveAll.hasDiagnostic"
            | "resolveAll.countOf"
            | "planFarm"
            | "planFarm.kindOf"
            | "planFarm.reasonOf"
            | "planFarm.hasEntryUnder"
            | "planFarm.noneOmittedUnder"
            | "planFarm.linkRels"
            | "planFarm.hasLink"
            | "planFarm.linkTargetsAreCanonical"
            | "planFarm.precedes"
            | "buildChildIndex.get"
            | "planReconciliation"
            | "planReconciliation.actionFor"
            | "planReconciliation.actionsOfKind"
            | "planReconciliation.hasDiagnostic"
            | "topLevelNames"
            | "resolveDecisions"
            | "resolveDecisions.shared"
            | "resolveDecisions.decision"
            | "resolveDecisions.hasDecision"
            | "resolveDecisions.decisionsStartingWith"
            | "resolveDecisions.hasDiagnostic"
            | "resolveDecisions.layerSources"
            | "resolveDecisions.rulePatternsContaining"
            | "resolveDecisions.farmKind"
            | "resolveDecisions.farmMaterialises"
            | "resolveDecisions.hasLinkStartingWith"
            | "resolveDecisions.hasLinkTo"
            | "resolveDecisions.linkTargetsUnder"
            | "canonicalJson"
            | "within"
            | "holdFrom"
            | "shellQuoted"
            | "sameDirectory"
            | "ignoresCase"
            | "extraSegment"
            | "CategoryMapSchema.parse"
            | "EntriesSchema.accepts"
            | "ConfigProfileSchema.accepts"
            | "DirectoryRulesSchema.accepts"
            | "PortableConfigSchema.accepts"
            | "readConfigText"
            | "GlobalConfigSchema.accepts"
            | "IdentitySchema.accepts"
            | "aliasLegacyEnv"
            | "modelIdentity"
            | "addProviderCandidate"
            | "updateProviderCandidate"
            | "profileCategories"
            | "profileEntries"
            | "profileLaunch"
            | "profileMetadata"
            | "legacyProviderConversion"
            | "listProviderNames"
            | "poolCycleOf"
            | "validatePoolMembers"
            | "poolPolicyOf"
            | "isPoolChange"
            | "renameIdentityInPools"
            | "isPoolName"
            | "addDirectoryRule"
            | "updateDirectoryRule"
            | "removeDirectoryRule"
            | "renameIdentityInRules"
            | "renameAccountModelRefs"
            | "readIdentityRecords"
            | "duplicateIdentityNames"
            | "identityIdIn"
            | "identityNameIn"
            | "freeIdentityId"
            | "nameOfParsed"
            | "isResyncFarmOf"
            | "parseSelectorName"
            | "expandSelectorName"
            | "familyKeyOf"
            | "buildFamilies"
            | "familyRefsNamed"
            | "sharedFamilyKeys"
            | "expandFamilyMembers"
            | "familyKeyOfRef"
            | "familyCapabilities"
            | "familyMode"
            | "accountRefsOf"
            | "relateModels"
            | "relateWithAssertions"
            | "withoutContextMarker"
            | "namesAModel"
            | "claudeTierOf"
            | "claudeNameTier"
            | "isBareClaudeName"
            | "tierEnvVariable"
            | "selectMember"
            | "candidateOf"
            | "observationOf"
            | "blendedPricePerMTok"
            | "rewritePretty"
            | "mergePatchText"
            | "restoreIgnoredText"
            | "describeIgnoredKeys"
            | "aliasLegacyWireHeaders"
            | "isInvokedAsClaude"
            | "encodeProjectPath"
            | "splitOnWildcards"
            | "expandHome"
            | "encodeProjectPattern"
            | "detectEncodingAmbiguity"
            | "detectEncodingAmbiguity.hasReason"
            | "detectEncodingAmbiguity.byReason"
            | "detectEncodingAmbiguity.firstDetailContains"
            | "contextFrameScript"
            | "customLine"
            | "readTranscriptScript"
            | "activityLimits"
            | "bashLiveLimitMs"
            | "foldActivityLines"
            | "foldActivityAfter"
            | "activityFacts"
            | "foldSessionLines"
            | "sessionTiming"
            | "foldTranscriptTokens"
            | "durationSegment"
            | "sessionNameSegment"
            | "addedDirsRow"
            | "compactionsRow"
            | "memoryRow"
            | "tokensRow"
            | "formatElapsed"
            | "formatSpan"
            | "formatAgo"
            | "accountSegment"
            | "headroomSegment"
            | "todosRow"
            | "skillsRow"
            | "toolsRow"
            | "contextRow"
            | "quotaRow"
            | "vcsSegment"
            | "gitFilesRow"
            | "sessionTimeRow"
            | "promptCacheRow"
            | "formatWallClock"
            | "agentsRow"
            | "mcpRow"
            | "advisorSegment"
            | "modelSegment"
            | "routeSegment"
            | "parseClaudeModelId"
            | "versionSegment"
            | "effortSegment"
            | "providerSegment"
            | "identitySegment"
            | "projectSegment"
            | "costSegment"
            | "parseClientPayload"
            | "viewOf"
            | "formatStatuslineKeys"
            | "formatUsd"
            | "doorCostUsdOf"
            | "translate"
            | "paintCore"
            | "aroundValue"
            | "writeAround"
    )
}

fn text_arg(args: &[Value], index: usize) -> String {
    args.get(index)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn columns_arg(args: &[Value], index: usize) -> usize {
    args.get(index)
        .and_then(Value::as_u64)
        .and_then(|columns| usize::try_from(columns).ok())
        .unwrap_or_default()
}

/// A colour setting as a case writes it: a whole number is a palette index, text is a name or hex value.
fn colour_setting(value: &Value) -> Option<ColourSetting> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .and_then(|index| u32::try_from(index).ok())
            .map(ColourSetting::Index),
        Value::String(text) => Some(ColourSetting::Text(text.clone())),
        _ => None,
    }
}

/// The rows of a case: each named, and drawing bars (a prefix and a suffix each, drawn as hashes) or lines of text.
fn drawn_rows(value: &Value) -> Option<Vec<DrawnRow>> {
    value
        .as_array()?
        .iter()
        .map(|row| {
            let output = &row["output"];
            let drawn = if output["kind"].as_str()? == "bars" {
                RowOutput::Bars(
                    output["cells"]
                        .as_array()?
                        .iter()
                        .map(|cell| BarCell {
                            prefix: cell["prefix"].as_str().unwrap_or_default().to_owned(),
                            suffix: cell["suffix"].as_str().unwrap_or_default().to_owned(),
                            draw: Box::new(|cells| format!("[{}]", "#".repeat(cells))),
                        })
                        .collect(),
                )
            } else {
                RowOutput::Lines(
                    output["lines"]
                        .as_array()?
                        .iter()
                        .filter_map(|line| line.as_str().map(str::to_owned))
                        .collect(),
                )
            };
            Some(DrawnRow {
                name: row["name"].as_str()?.to_owned(),
                output: drawn,
            })
        })
        .collect()
}

/// A value of a message placeholder as JavaScript's `String` writes it.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other
            .as_f64()
            .map_or_else(|| other.to_string(), |number| format!("{number}")),
    }
}

/// The values of a message's placeholders, by name.
fn message_values(value: &Value) -> Option<std::collections::BTreeMap<String, String>> {
    Some(
        value
            .as_object()?
            .iter()
            .map(|(name, member)| (name.clone(), js_string(member)))
            .collect(),
    )
}

/// What a message function gives: the text, or an object that stands for the error it raised.
fn message_result(result: Result<String, MessageError>) -> Value {
    match result {
        Ok(text) => json!(text),
        Err(MessageError(message)) => {
            let name =
                if message.starts_with("no message ") || message.starts_with("no around-value") {
                    "RangeError"
                } else {
                    "TypeError"
                };
            json!({ "$throws": { "name": name, "message": message } })
        }
    }
}

fn number_arg(args: &[Value], index: usize) -> f64 {
    args.get(index).and_then(Value::as_f64).unwrap_or_default()
}

fn optional_text_arg(args: &[Value], index: usize) -> Option<String> {
    args.get(index).and_then(Value::as_str).map(str::to_owned)
}

fn env_arg(args: &[Value], index: usize) -> Env {
    args.get(index)
        .and_then(Value::as_object)
        .map(|members| {
            members
                .iter()
                .filter_map(|(name, value)| {
                    value.as_str().map(|text| (name.clone(), text.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rgb_arg(args: &[Value], index: usize) -> [u8; 3] {
    let channels: Vec<u8> = args
        .get(index)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|channel| {
                    channel
                        .as_u64()
                        .and_then(|number| u8::try_from(number).ok())
                })
                .collect()
        })
        .unwrap_or_default();
    [
        channels.first().copied().unwrap_or_default(),
        channels.get(1).copied().unwrap_or_default(),
        channels.get(2).copied().unwrap_or_default(),
    ]
}

fn sample_arg(args: &[Value], index: usize) -> Option<SpeedSample> {
    let sample = args.get(index).filter(|value| value.is_object())?;
    Some(SpeedSample {
        at: sample["at"].as_f64().unwrap_or_default(),
        output_tokens: sample["outputTokens"].as_f64(),
        transcript_bytes: sample["transcriptBytes"].as_f64(),
    })
}

/// The result of calling the registered function `name` with the case's arguments.
fn call(name: &str, args: &[Value]) -> Option<Value> {
    let strings: Vec<String> = args
        .iter()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    match name {
        "commandHelp" => {
            let mut with_help = strings;
            with_help.push("--help".to_owned());
            Some(command_line(&with_help))
        }
        "commandUsage" => Some(command_line(&strings)),
        "visibleLength" => Some(json!(string_width(&text_arg(args, 0)))),
        "drawsNothing" => Some(json!(draws_nothing(&text_arg(args, 0)))),
        "graphemesOf" => Some(json!(graphemes_of(&text_arg(args, 0)))),
        "truncateToColumns" => Some(json!(truncate_to_columns(
            &text_arg(args, 0),
            columns_arg(args, 1)
        ))),
        "truncateWithEllipsis" => Some(json!(truncate_with_ellipsis(
            &text_arg(args, 0),
            columns_arg(args, 1),
            &text_arg(args, 2)
        ))),
        "writtenPercent" => Some(json!(written_percent(number_arg(args, 0)))),
        "formatBytes" => Some(json!(format_bytes(number_arg(args, 0)))),
        "usedBytesFromVmStat" => Some(json!(used_bytes_from_vm_stat(&text_arg(args, 0)))),
        "memoryUseFromMeminfo" => Some(json!(memory_use_from_meminfo(&text_arg(args, 0)).map(
            |usage| json!({ "totalBytes": usage.total_bytes, "usedBytes": usage.used_bytes })
        ))),
        "modelPlatformOf" => Some(json!(
            model_platform_of(&env_arg(args, 0), optional_text_arg(args, 1).as_deref())
                .map(|platform| platform.label())
        )),
        "isBedrockModelId" => Some(json!(is_bedrock_model_id(
            optional_text_arg(args, 0).as_deref()
        ))),
        "hidesSubscriptionWindows" => Some(json!(hides_subscription_windows(
            &env_arg(args, 0),
            optional_text_arg(args, 1).as_deref()
        ))),
        "rgbOfHex" => Some(json!(rgb_of_hex(&text_arg(args, 0)))),
        "blendRgb" => Some(json!(blend_rgb(
            rgb_arg(args, 0),
            rgb_arg(args, 1),
            number_arg(args, 2)
        ))),
        "speedBetween" => {
            let current = sample_arg(args, 1)?;
            let result = speed_between(sample_arg(args, 0), current);
            Some(
                json!({ "remember": result.remember, "tokensPerSecond": result.tokens_per_second }),
            )
        }
        "formatProjectPath" => {
            let levels = match text_arg(args, 1).as_str() {
                "full" => PathLevels::Full,
                count => PathLevels::Last(count.parse().ok()?),
            };
            Some(json!(format_project_path(&text_arg(args, 0), levels)))
        }
        "addedDirNames" => {
            let dirs: Vec<String> = args
                .first()
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|dir| dir.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let (names, more) = added_dir_names(&dirs);
            Some(json!({ "more": more, "names": names }))
        }
        "checkStatuslineLayer" => Some(settings_result(check_layer(args.first()?))),
        "resolveStatusline" => {
            let layer = args.first().filter(|value| !value.is_null());
            let checked = match layer {
                Some(settings) => check_layer(settings).map(Some),
                None => Ok(None),
            };
            Some(settings_result(
                checked.and_then(|settings| resolve_statusline(settings.as_ref())),
            ))
        }
        "mergeStatuslineSettings" => {
            let base = args.first().filter(|value| !value.is_null());
            Some(merge_statusline_settings(base, args.get(1)?))
        }
        "colourEnabled" => Some(json!(colour_enabled(
            args.first()?.as_object()?.contains_key("NO_COLOR")
        ))),
        "rgbOfSetting" => {
            let value = args.first()?;
            if let Err(error) = check_layer(&json!({ "colours": { "context": value } })) {
                return Some(settings_result(Err(error)));
            }
            Some(json!(rgb_of_setting(&colour_setting(value)?)))
        }
        "paletteAnsi" | "palettePaint" | "paletteRgbOf" => {
            let colours = args.first()?.as_object()?.clone();
            let lookup = move |role: &str| colours.get(role).and_then(colour_setting);
            let role = if name == "paletteRgbOf" {
                args.get(1)?
            } else {
                args.get(2)?
            };
            let role = role.as_str()?;
            if lookup(role).is_none() {
                return Some(json!({ "$throws": { "name": "ZodError", "message": "" } }));
            }
            let enabled = name == "paletteRgbOf" || args.get(1)?.as_bool()?;
            let palette = Palette {
                colours: &lookup,
                enabled,
            };
            Some(match name {
                "paletteAnsi" => json!(palette.ansi(role)),
                "palettePaint" => json!(palette.paint(role, args.get(3)?.as_str()?)),
                _ => json!(palette.rgb_of(role)),
            })
        }
        "formatTokens" => Some(json!(format_tokens(args.first()?.as_f64()?))),
        "formatDuration" => Some(json!(format_duration(args.first()?.as_f64(), "available"))),
        "statusColor" | "drawBar" => {
            let spec = args.get(2)?;
            let colours = spec["colours"].as_object()?.clone();
            let lookup = move |role: &str| colours.get(role).and_then(colour_setting);
            let palette = Palette {
                colours: &lookup,
                enabled: spec["enabled"].as_bool()?,
            };
            let (filled, empty) = (spec["filled"].as_str()?, spec["empty"].as_str()?);
            let style = BarStyle {
                bands: Bands {
                    warn_at: spec["bands"]["warnAt"].as_f64()?,
                    critical_at: spec["bands"]["criticalAt"].as_f64()?,
                },
                palette: &palette,
                ok_role: if spec["okRole"].as_str()? == "context" {
                    OkRole::Context
                } else {
                    OkRole::Usage
                },
                gradient: match spec["gradient"].as_str()? {
                    "use" => Gradient::Use,
                    "width" => Gradient::Width,
                    _ => Gradient::Off,
                },
                band_fraction: spec["bandFraction"].as_f64(),
                filled,
                empty,
            };
            if name == "statusColor" {
                Some(json!(status_color(
                    args.first()?.as_f64()?,
                    args.get(1)?.as_bool()?,
                    &style
                )))
            } else {
                Some(json!(draw_bar(
                    args.first()?.as_f64()?,
                    usize::try_from(args.get(1)?.as_u64()?).ok()?,
                    &style
                )))
            }
        }
        "layoutBarGrid" => {
            let owned: Vec<Vec<Vec<BarCell>>> = args
                .first()?
                .as_array()?
                .iter()
                .map(|unit| {
                    unit.as_array().map(|groups| {
                        groups
                            .iter()
                            .map(|group| {
                                group
                                    .as_array()
                                    .map(|cells| {
                                        cells
                                            .iter()
                                            .map(|cell| BarCell {
                                                prefix: cell["prefix"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_owned(),
                                                suffix: cell["suffix"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_owned(),
                                                draw: Box::new(|cells| {
                                                    format!("[{}]", "#".repeat(cells))
                                                }),
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            })
                            .collect()
                    })
                })
                .collect::<Option<_>>()?;
            let units: Vec<BarUnit<'_>> = owned
                .iter()
                .map(|unit| unit.iter().map(Vec::as_slice).collect())
                .collect();
            let width = usize::try_from(args.get(1)?.as_u64()?).ok()?;
            let base = usize::try_from(args.get(3)?.as_u64()?).ok()?;
            Some(json!(layout_bar_grid(
                &units,
                width,
                args.get(2)?.as_str()?,
                base
            )))
        }
        "headerUnits" => {
            let parts: Vec<HeaderPart> = args
                .first()?
                .as_array()?
                .iter()
                .map(|part| HeaderPart {
                    name: part["name"].as_str().unwrap_or_default().to_owned(),
                    text: part["text"].as_str().unwrap_or_default().to_owned(),
                })
                .collect();
            Some(json!(header_units(
                &parts,
                args.get(1)?.as_str()? == "truncate"
            )))
        }
        "layoutHeader" | "packLines" => {
            let texts: Vec<String> = args
                .first()?
                .as_array()?
                .iter()
                .filter_map(|text| text.as_str().map(str::to_owned))
                .collect();
            let width = usize::try_from(args.get(1)?.as_u64()?).ok()?;
            let separator = args.get(2)?.as_str()?;
            Some(if name == "layoutHeader" {
                json!(layout_header(&texts, width, separator))
            } else {
                json!(pack_lines(&texts, width, separator))
            })
        }
        "canonicaliseEntryKey" => Some(
            match resolve::matching::canonicalise_entry_key(
                args.first()?.as_str()?,
                args.get(1)?.as_str()?,
            ) {
                Ok(key) => resolve::matching::canonical_key_json(&key),
                Err(error) => {
                    json!({ "$throws": { "name": "EntryKeyError", "message": error.message } })
                }
            },
        ),
        "normaliseRelative" => Some(json!(resolve::matching::normalise_relative(
            args.first()?.as_str()?
        ))),
        "isExactPattern" => Some(json!(resolve::matching::is_exact_pattern(
            args.first()?.as_str()?
        ))),
        "literalPrefixOf" => Some(json!(resolve::matching::literal_prefix_of(
            args.first()?.as_str()?
        ))),
        "compileMatcher" => Some(json!(
            resolve::matching::compile_matcher(args.first()?.as_str()?)
                .is_match(args.get(1)?.as_str()?)
        )),
        "patternCouldReachUnder" => Some(json!(resolve::matching::pattern_could_reach_under(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?
        ))),
        "compareSpecificity" | "compareSpecificity.sign" => {
            let (left, right) = (args.first()?, args.get(1)?);
            let (a, b) = (ranked(left)?, ranked(right)?);
            let difference = resolve::matching::compare_specificity(&a, &b);
            Some(json!(if name == "compareSpecificity" {
                difference
            } else {
                difference.signum()
            }))
        }
        "sortBySpecificity" => {
            let rules = args.first()?.as_array()?;
            let mut ranked_rules: Vec<resolve::matching::RankedRule<'_>> =
                rules.iter().map(ranked).collect::<Option<_>>()?;
            ranked_rules.sort_by(|a, b| resolve::matching::compare_specificity(b, a).cmp(&0));
            Some(json!(
                ranked_rules
                    .iter()
                    .map(|rule| rule.canonical_pattern)
                    .collect::<Vec<_>>()
            ))
        }
        "matchBranch" => Some(json!(resolve::matching::match_branch(
            args.first()?.as_str()?,
            args.get(1).and_then(Value::as_str),
            args.get(2).and_then(Value::as_bool).unwrap_or(false),
        ))),
        "lineariseProfile"
        | "lineariseProfile.diagnosticCodes"
        | "lineariseProfile.hasDiagnostic"
        | "lineariseProfile.countOf"
        | "lineariseProfile.messageContains"
        | "lineariseProfile.orderIsUnique" => {
            let held = args.get(1)?;
            let load = profile_loader(held);
            let linearised = resolve::extends::linearise_profile(args.first()?.as_str()?, &load);
            let code_of = |diagnostic: &resolve::types::Diagnostic| diagnostic.code;
            let wanted = args.get(2).and_then(Value::as_str);
            Some(match name {
                "lineariseProfile" => {
                    json!({ "order": linearised.order, "diagnostics": linearised.diagnostics.iter().map(resolve::types::Diagnostic::to_json).collect::<Vec<_>>() })
                }
                "lineariseProfile.diagnosticCodes" => json!(
                    linearised
                        .diagnostics
                        .iter()
                        .map(code_of)
                        .collect::<Vec<_>>()
                ),
                "lineariseProfile.hasDiagnostic" => json!(
                    linearised
                        .diagnostics
                        .iter()
                        .any(|diagnostic| Some(diagnostic.code) == wanted)
                ),
                "lineariseProfile.countOf" => json!(
                    linearised
                        .diagnostics
                        .iter()
                        .filter(|diagnostic| Some(diagnostic.code) == wanted)
                        .count()
                ),
                "lineariseProfile.messageContains" => json!(
                    linearised
                        .diagnostics
                        .iter()
                        .find(|diagnostic| Some(diagnostic.code) == wanted)
                        .is_some_and(|diagnostic| diagnostic
                            .message
                            .contains(args.get(3).and_then(Value::as_str).unwrap_or("")))
                ),
                _ => {
                    let mut seen = std::collections::BTreeSet::new();
                    json!(
                        linearised
                            .order
                            .iter()
                            .all(|name| seen.insert(name.clone()))
                    )
                }
            })
        }
        "profileLayers" | "profileLayers.layerField" | "profileLayers.firstLayer" => {
            let load = profile_loader(args.get(1)?);
            let made = resolve::extends::profile_layers(
                args.first()?.as_str()?,
                &load,
                args.get(2)?.as_i64()?,
            );
            let layers: Vec<Value> = made
                .layers
                .iter()
                .map(resolve::types::Layer::to_json)
                .collect();
            Some(match name {
                "profileLayers" => {
                    json!({ "layers": layers, "nextId": made.next_id, "diagnostics": made.diagnostics.iter().map(resolve::types::Diagnostic::to_json).collect::<Vec<_>>() })
                }
                "profileLayers.layerField" => {
                    let field = args.get(3)?.as_str()?;
                    Value::Array(layers.iter().map(|layer| at_path(layer, field)).collect())
                }
                _ => layers.first().cloned().unwrap_or(Value::Null),
            })
        }
        "expandTilde" => Some(json!(agent_shim_core::path_norm::expand_tilde(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?
        ))),
        "normaliseRulePath" => Some(json!(agent_shim_core::path_norm::normalise_rule_path(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?
        ))),
        "isAncestorOrSelf" => Some(json!(agent_shim_core::path_norm::is_ancestor_or_self(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?
        ))),
        "walkDirectoryAncestors" | "walkDirectoryAncestors.last" => {
            let options = args.get(1)?;
            let hidden: Vec<&str> = options["unreadable"]
                .as_array()
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let none_readable = options["allUnreadable"].as_bool() == Some(true);
            let readable = |dir: &str| !none_readable && !hidden.contains(&dir);
            let walked = resolve::walk::walk_directory_ancestors(
                args.first()?.as_str()?,
                options["home"].as_str()?,
                options["limit"].as_str(),
                &readable,
            );
            Some(if name == "walkDirectoryAncestors" {
                json!(walked)
            } else {
                walked
                    .last()
                    .map_or_else(|| json!({ "$undefined": true }), |last| json!(last))
            })
        }
        "assembleCascade"
        | "assembleCascade.layerField"
        | "assembleCascade.diagnosticCodes"
        | "assembleCascade.lastLayer"
        | "assembleCascade.firstLayerHolds" => {
            let spec = args.first()?;
            let load = profile_loader(&spec["profiles"]);
            let input = cascade_input(spec, &load);
            let assembled = resolve::walk::assemble_cascade(&input);
            let layers: Vec<Value> = assembled
                .layers
                .iter()
                .map(resolve::types::Layer::to_json)
                .collect();
            Some(match name {
                "assembleCascade" => {
                    let mut result = json!({ "layers": layers, "diagnostics": assembled.diagnostics.iter().map(resolve::types::Diagnostic::to_json).collect::<Vec<_>>() });
                    if let Some(pin) = &assembled.identity_pin {
                        result["identityPin"] = json!(pin);
                    }
                    if let Some(profile) = &assembled.directory_config_profile {
                        result["directoryConfigProfile"] = json!(profile);
                    }
                    result
                }
                "assembleCascade.layerField" => Value::Array(
                    layers
                        .iter()
                        .map(|layer| {
                            at_path(layer, args.get(1).and_then(Value::as_str).unwrap_or(""))
                        })
                        .collect(),
                ),
                "assembleCascade.diagnosticCodes" => json!(
                    assembled
                        .diagnostics
                        .iter()
                        .map(|diagnostic| diagnostic.code)
                        .collect::<Vec<_>>()
                ),
                "assembleCascade.lastLayer" => layers
                    .last()
                    .cloned()
                    .unwrap_or_else(|| json!({ "$undefined": true })),
                _ => json!(
                    layers
                        .first()
                        .is_some_and(|first| holds(first, args.get(1).unwrap_or(&Value::Null)))
                ),
            })
        }
        "flattenLayers"
        | "flattenLayers.category"
        | "flattenLayers.hasCategory"
        | "flattenLayers.ruleCount"
        | "flattenLayers.rule"
        | "flattenLayers.diagnosticCodes"
        | "flattenLayers.diagnosticsOfCode"
        | "flattenLayers.diagnostic"
        | "flattenLayers.hasLaunchField"
        | "flattenLayers.launchStatuslineHolds"
        | "matchingRules" => {
            let layers: Vec<resolve::types::Layer> = args
                .first()?
                .as_array()?
                .iter()
                .map(resolve::types::Layer::from_json)
                .collect::<Option<_>>()?;
            let flattened = match resolve::flatten::flatten_layers(&layers, args.get(1)?.as_str()?)
            {
                Ok(flattened) => flattened,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let third = args.get(2);
            let undefined = || json!({ "$undefined": true });
            Some(match name {
                "flattenLayers" => flattened.to_json(),
                "flattenLayers.category" => flattened
                    .categories
                    .iter()
                    .find(|(known, _)| Some(known.as_str()) == third.and_then(Value::as_str))
                    .map_or_else(undefined, |(_, value)| json!(value)),
                "flattenLayers.hasCategory" => json!(
                    flattened
                        .categories
                        .iter()
                        .any(|(known, _)| Some(known.as_str()) == third.and_then(Value::as_str))
                ),
                "flattenLayers.ruleCount" => json!(flattened.rules.len()),
                "flattenLayers.rule" => flattened
                    .rules
                    .iter()
                    .find(|(known, _)| Some(known.as_str()) == third.and_then(Value::as_str))
                    .map_or_else(undefined, |(_, rule)| rule.to_json()),
                "flattenLayers.diagnosticCodes" => json!(
                    flattened
                        .diagnostics
                        .iter()
                        .map(|diagnostic| diagnostic.code)
                        .collect::<Vec<_>>()
                ),
                "flattenLayers.diagnosticsOfCode" => Value::Array(
                    flattened
                        .diagnostics
                        .iter()
                        .filter(|diagnostic| Some(diagnostic.code) == third.and_then(Value::as_str))
                        .map(resolve::types::Diagnostic::to_json)
                        .collect(),
                ),
                "flattenLayers.diagnostic" => flattened
                    .diagnostics
                    .iter()
                    .find(|diagnostic| Some(diagnostic.code) == third.and_then(Value::as_str))
                    .map_or_else(undefined, resolve::types::Diagnostic::to_json),
                "flattenLayers.hasLaunchField" => json!(
                    flattened
                        .launch
                        .contains_key(third.and_then(Value::as_str)?)
                ),
                "flattenLayers.launchStatuslineHolds" => json!(
                    flattened
                        .launch
                        .get("statusline")
                        .is_some_and(|statusline| holds(statusline, third.unwrap_or(&Value::Null)))
                ),
                _ => json!(
                    resolve::flatten::matching_rules(&flattened, third?.as_str()?)
                        .iter()
                        .map(|rule| rule.canonical_pattern.clone())
                        .collect::<Vec<_>>()
                ),
            })
        }
        "buildLayoutPaths" => {
            Some(agent_shim_core::paths::LayoutPaths::build(args.first()?.as_str()?).to_json())
        }
        "resolveAgentShimHome" => {
            let env = args.first()?.as_object()?;
            let lookup = |name: &str| env.get(name).and_then(Value::as_str).map(str::to_owned);
            // The third argument says which directories exist: all of them, none, or a list.
            let exists = |path: &str| match args.get(2) {
                Some(Value::Bool(all)) => *all,
                Some(Value::Array(list)) => list.iter().any(|known| known.as_str() == Some(path)),
                _ => false,
            };
            Some(json!(agent_shim_core::paths::resolve_agent_shim_home(
                &lookup,
                args.get(1)?.as_str()?,
                &exists
            )))
        }
        "isFileName" | "FileNameSchema.accepts" => Some(json!(
            agent_shim_core::names::is_file_name(args.first()?.as_str()?)
        )),
        "isStoredName" | "StoredNameSchema.accepts" => Some(json!(
            agent_shim_core::names::is_stored_name(args.first()?.as_str()?)
        )),
        "profileFilePath" | "providerFilePath" => {
            let made = if name == "profileFilePath" {
                agent_shim_core::names::profile_file_path(
                    args.first()?.as_str()?,
                    args.get(1)?.as_str()?,
                    args.get(2).and_then(Value::as_str),
                )
            } else {
                agent_shim_core::names::provider_file_path(
                    args.first()?.as_str()?,
                    args.get(1)?.as_str()?,
                    args.get(2).and_then(Value::as_str),
                )
            };
            Some(match made {
                Ok(path) => json!(path),
                Err(error) => {
                    json!({ "$throws": { "name": error.name, "message": error.message } })
                }
            })
        }
        "requireNewProviderName" => Some(
            match agent_shim_core::names::require_new_provider_name(args.first()?.as_str()?) {
                Ok(()) => json!({ "$undefined": true }),
                Err(error) => {
                    json!({ "$throws": { "name": error.name, "message": error.message } })
                }
            },
        ),
        "readUsageSnapshot"
        | "readAccountMetadata"
        | "sessionRecordsSince"
        | "lastMainLoopRecord" => {
            let files: std::collections::BTreeMap<String, String> = args
                .first()?
                .as_object()?
                .iter()
                .filter_map(|(path, text)| Some((path.clone(), text.as_str()?.to_owned())))
                .collect();
            let ports = memory_ports(files);
            let (directory, rest) = (args.get(1)?.as_str()?, &args[2..]);
            let undefined = || json!({ "$undefined": true });
            Some(match name {
                "readUsageSnapshot" => agent_shim_core::usage_store::read_usage_snapshot(
                    &ports,
                    directory,
                    rest.first()?.as_str()?,
                )
                .unwrap_or_else(undefined),
                "readAccountMetadata" => agent_shim_core::usage_store::read_account_metadata(
                    &ports,
                    directory,
                    rest.first()?.as_str()?,
                )
                .unwrap_or_else(undefined),
                "sessionRecordsSince" => {
                    Value::Array(agent_shim_core::usage_store::session_records_since(
                        &ports,
                        directory,
                        rest.first()?.as_f64()?,
                        rest.get(1)?.as_str()?,
                    ))
                }
                _ => agent_shim_core::usage_store::last_main_loop_record(
                    &ports,
                    directory,
                    rest.first()?.as_f64()?,
                    rest.get(1)?.as_str()?,
                )
                .unwrap_or_else(undefined),
            })
        }
        "identityNameAndLabel" => {
            let files = text_files(args.first()?)?;
            let ports = memory_ports(files);
            Some(
                match agent_shim_core::identity_store::read_identity_name_and_label(
                    &ports,
                    args.get(1)?.as_str()?,
                    args.get(2)?.as_str()?,
                    &agent_shim_host::is_time_zone,
                ) {
                    agent_shim_core::identity_store::IdentityRead::Found { name, label } => {
                        match label {
                            Some(label) => json!({ "name": name, "label": label }),
                            None => json!({ "name": name }),
                        }
                    }
                    agent_shim_core::identity_store::IdentityRead::Absent => {
                        json!({ "$undefined": true })
                    }
                    agent_shim_core::identity_store::IdentityRead::Unchecked => {
                        json!({ "$unchecked": true })
                    }
                },
            )
        }
        "headroomSessionIdOf" => {
            let env = text_files(args.get(1)?)?;
            Some(
                agent_shim_core::headroom::headroom_session_id_of(args.first()?, &env)
                    .map_or_else(|| json!({ "$undefined": true }), |id| json!(id)),
            )
        }
        "headroomTargetOf" => {
            let env = text_files(args.first()?)?;
            Some(
                match agent_shim_core::headroom::headroom_target_of(&env, args.get(1)?.as_str()) {
                    Some(agent_shim_core::headroom::HeadroomTarget::Socket(path)) => {
                        json!({ "kind": "socket", "socketPath": path })
                    }
                    Some(agent_shim_core::headroom::HeadroomTarget::Http(url)) => {
                        json!({ "kind": "http", "baseUrl": url })
                    }
                    None => json!({ "$undefined": true }),
                },
            )
        }
        "headroomSessionPath" => Some(json!(agent_shim_core::headroom::headroom_session_path(
            args.first()?.as_str()?
        ))),
        "headroomStatsOf" => Some(
            agent_shim_core::headroom::headroom_stats_of(
                u16::try_from(args.first()?.as_u64()?).ok()?,
                args.get(1)?.as_str()?,
            )
            .map_or(Value::Null, |stats| stats.to_json()),
        ),
        "verifyHeadroomSocket" => {
            let trust = FakeSocketTrust::of(
                args.get(1)?,
                args.get(2)?.as_u64()?,
                args.get(3)?.as_str()? != "win32",
            );
            Some(
                match agent_shim_core::headroom::verified_headroom_socket(
                    args.first()?.as_str()?,
                    &trust,
                ) {
                    Some(path) => json!({ "socketPath": path }),
                    None => json!({ "refused": true }),
                },
            )
        }
        "headroomSocketTarget" => {
            let ports = memory_ports(text_files(args.first()?)?);
            let trust = FakeSocketTrust::of(args.get(2)?, args.get(3)?.as_u64()?, true);
            let paths = agent_shim_core::paths::LayoutPaths::build(args.get(1)?.as_str()?);
            Some(
                agent_shim_core::headroom::headroom_socket_target(&ports, &trust, &paths)
                    .map_or_else(|| json!({ "$undefined": true }), |path| json!(path)),
            )
        }
        "parseDuration" => Some(
            match resolve::conditions::parse_duration(args.first()?.as_str()?) {
                Ok(milliseconds) => json!(milliseconds),
                Err(message) => json!({ "$throws": { "name": "Error", "message": message } }),
            },
        ),
        "isDuration" => Some(json!(resolve::conditions::is_duration(
            args.first()?.as_str()?
        ))),
        "evaluateWhen" | "evaluateWhen.reasonContains" => {
            let given = args.get(1)?;
            let fact = given.get("fact");
            let context = resolve::conditions::ConditionContext {
                now_ms: given["nowMs"].as_f64()?,
                latest_mtime_ms: fact.and_then(|fact| fact["latestMtimeMs"].as_f64()),
                total_size_bytes: fact.and_then(|fact| fact["totalSizeBytes"].as_f64()),
                branch: given["branch"].as_str().map(str::to_owned),
                branch_detached: given["branchDetached"].as_bool().unwrap_or(false),
                env: given["env"]
                    .as_object()?
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                    .collect(),
            };
            let when = args
                .first()
                .filter(|when| !when.get("$undefined").is_some_and(|flag| flag == true));
            let evaluated = resolve::conditions::evaluate_when(when, &context);
            Some(if name == "evaluateWhen" {
                evaluated.to_json()
            } else {
                let wanted = args.get(2)?.as_str()?;
                json!(
                    matches!(&evaluated, resolve::conditions::WhenEvaluation::Indeterminate { reason, .. } if reason.contains(wanted))
                )
            })
        }
        "resolveEntry"
        | "resolveEntry.hasDiagnostic"
        | "resolveAll.decisionKeys"
        | "resolveAll.hasDiagnostic"
        | "resolveAll.countOf" => {
            let all = name.starts_with("resolveAll");
            let (layers_at, facts_at) = if all { (0, 1) } else { (1, 2) };
            let layers: Vec<resolve::types::Layer> = args
                .get(layers_at)?
                .as_array()?
                .iter()
                .map(resolve::types::Layer::from_json)
                .collect::<Option<_>>()?;
            let facts = entry_facts(args.get(facts_at)?)?;
            let flattened = match resolve::flatten::flatten_layers(&layers, &facts.home) {
                Ok(flattened) => flattened,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let names = resolve::decide::top_level_names(&facts);
            let classification = agent_shim_core::classify::classify_entries(
                &names,
                &agent_shim_core::classify::shipped_map(),
                None,
            );
            let code = args.get(facts_at + 1).and_then(Value::as_str);
            if all {
                let resolved = resolve::decide::resolve_all(&flattened, &facts, &classification);
                let raised = |wanted: Option<&str>| {
                    resolved
                        .diagnostics
                        .iter()
                        .filter(|diagnostic| Some(diagnostic.code) == wanted)
                        .count()
                };
                return Some(match name {
                    "resolveAll.decisionKeys" => {
                        let mut keys: Vec<&String> =
                            resolved.decisions.iter().map(|(key, _)| key).collect();
                        keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                        json!(keys)
                    }
                    "resolveAll.hasDiagnostic" => json!(raised(code) > 0),
                    _ => json!(raised(code)),
                });
            }
            let (decision, diagnostics) = resolve::decide::resolve_entry(
                args.first()?.as_str()?,
                &flattened,
                &facts,
                &classification,
            );
            Some(if name == "resolveEntry" {
                json!({ "decision": decision.to_json(&flattened), "diagnostics": diagnostics.iter().map(resolve::types::Diagnostic::to_json).collect::<Vec<_>>() })
            } else {
                json!(
                    diagnostics
                        .iter()
                        .any(|diagnostic| Some(diagnostic.code) == code)
                )
            })
        }
        "selectRule" => {
            let layers: Vec<resolve::types::Layer> = args
                .get(1)?
                .as_array()?
                .iter()
                .map(resolve::types::Layer::from_json)
                .collect::<Option<_>>()?;
            let flattened = match resolve::flatten::flatten_layers(&layers, args.get(2)?.as_str()?)
            {
                Ok(flattened) => flattened,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let given = args.get(3)?;
            let fact = given.get("fact");
            let context = resolve::conditions::ConditionContext {
                now_ms: given["nowMs"].as_f64()?,
                latest_mtime_ms: fact.and_then(|fact| fact["latestMtimeMs"].as_f64()),
                total_size_bytes: fact.and_then(|fact| fact["totalSizeBytes"].as_f64()),
                branch: given["branch"].as_str().map(str::to_owned),
                branch_detached: given["branchDetached"].as_bool().unwrap_or(false),
                env: given["env"]
                    .as_object()?
                    .iter()
                    .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                    .collect(),
            };
            let selection =
                resolve::decide::select_rule(args.first()?.as_str()?, &flattened, &context);
            let mut result = json!({ "eliminated": selection.eliminated.iter().map(|entry| json!({ "rule": flattened.rules[entry.rule].1.to_json(), "failed": entry.failed })).collect::<Vec<_>>() });
            if let Some(rule) = selection.rule {
                result["rule"] = flattened.rules[rule].1.to_json();
            }
            Some(result)
        }
        "buildChildIndex.get" => {
            let facts = entry_facts(args.first()?)?;
            let index = resolve::plan::build_child_index(&facts);
            Some(
                index
                    .get(args.get(1)?.as_str()?)
                    .map_or_else(|| json!({ "$undefined": true }), |children| json!(children)),
            )
        }
        "planFarm"
        | "planFarm.kindOf"
        | "planFarm.reasonOf"
        | "planFarm.hasEntryUnder"
        | "planFarm.noneOmittedUnder"
        | "planFarm.linkRels"
        | "planFarm.hasLink"
        | "planFarm.linkTargetsAreCanonical"
        | "planFarm.precedes" => {
            let layers: Vec<resolve::types::Layer> = args
                .first()?
                .as_array()?
                .iter()
                .map(resolve::types::Layer::from_json)
                .collect::<Option<_>>()?;
            let facts = entry_facts(args.get(1)?)?;
            let claude_home = args.get(1)?["claudeHome"].as_str()?;
            let flattened = match resolve::flatten::flatten_layers(&layers, &facts.home) {
                Ok(flattened) => flattened,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let classification = agent_shim_core::classify::classify_entries(
                &resolve::decide::top_level_names(&facts),
                &agent_shim_core::classify::shipped_map(),
                None,
            );
            let resolved = resolve::decide::resolve_all(&flattened, &facts, &classification);
            let plan =
                resolve::plan::plan_farm(&facts, &resolved.decisions, &flattened, claude_home);
            let third = args.get(2);
            let undefined = || json!({ "$undefined": true });
            Some(match name {
                "planFarm" => plan.to_json(),
                "planFarm.kindOf" => plan
                    .entries
                    .iter()
                    .find(|entry| Some(entry.rel()) == third.and_then(Value::as_str))
                    .map_or_else(undefined, |entry| json!(entry.kind())),
                "planFarm.reasonOf" => plan
                    .entries
                    .iter()
                    .find(|entry| Some(entry.rel()) == third.and_then(Value::as_str))
                    .and_then(|entry| entry.to_json().get("reason").cloned())
                    .unwrap_or_else(undefined),
                "planFarm.hasEntryUnder" => json!(plan.entries.iter().any(|entry| {
                    entry
                        .rel()
                        .starts_with(third.and_then(Value::as_str).unwrap_or(""))
                })),
                "planFarm.noneOmittedUnder" => json!(
                    plan.entries
                        .iter()
                        .filter(|entry| entry
                            .rel()
                            .starts_with(third.and_then(Value::as_str).unwrap_or("")))
                        .all(|entry| entry.kind() != "omit")
                ),
                "planFarm.linkRels" => {
                    json!(plan.links.iter().map(|(rel, _)| rel).collect::<Vec<_>>())
                }
                "planFarm.hasLink" => {
                    let wanted = third?;
                    json!(
                        plan.links
                            .iter()
                            .any(|(rel, target)| wanted["rel"].as_str() == Some(rel)
                                && wanted["target"].as_str() == Some(target))
                    )
                }
                "planFarm.linkTargetsAreCanonical" => {
                    json!(plan.links.iter().all(|(_, target)| {
                        target.starts_with(third.and_then(Value::as_str).unwrap_or(""))
                            && !target.contains("..")
                    }))
                }
                _ => {
                    let order: Vec<&str> = plan.entries.iter().map(|entry| entry.rel()).collect();
                    let at = |wanted: Option<&str>| {
                        order
                            .iter()
                            .position(|rel| Some(*rel) == wanted)
                            .map_or(-1, |position| i64::try_from(position).unwrap_or(-1))
                    };
                    json!(
                        at(third.and_then(Value::as_str)) < at(args.get(3).and_then(Value::as_str))
                    )
                }
            })
        }
        "planReconciliation"
        | "planReconciliation.actionFor"
        | "planReconciliation.actionsOfKind"
        | "planReconciliation.hasDiagnostic" => {
            let given = args.first()?;
            let listing = |key: &str| -> Option<Vec<resolve::reconcile::ListingEntry>> {
                given[key]
                    .as_array()?
                    .iter()
                    .map(resolve::reconcile::ListingEntry::from_json)
                    .collect()
            };
            let recorded: Option<Vec<String>> = given.get("manifest").map(|manifest| {
                manifest["materialised"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|rel| rel.as_str().map(str::to_owned))
                    .collect()
            });
            let plan = resolve::reconcile::plan_reconciliation(
                recorded.as_deref(),
                &listing("farmListing")?,
                &listing("canonicalListing")?,
            );
            let second = args.get(1).and_then(Value::as_str);
            Some(match name {
                "planReconciliation" => plan.to_json(),
                "planReconciliation.actionFor" => plan
                    .actions
                    .iter()
                    .find(|action| Some(action.rel()) == second)
                    .map_or_else(
                        || json!({ "$undefined": true }),
                        resolve::reconcile::ReconcileAction::to_json,
                    ),
                "planReconciliation.actionsOfKind" => Value::Array(
                    plan.actions
                        .iter()
                        .filter(|action| Some(action.kind()) == second)
                        .map(resolve::reconcile::ReconcileAction::to_json)
                        .collect(),
                ),
                _ => json!(
                    plan.diagnostics
                        .iter()
                        .any(|diagnostic| Some(diagnostic.code) == second)
                ),
            })
        }
        "topLevelNames" => Some(json!(resolve::decide::top_level_names(&entry_facts(
            args.first()?
        )?))),
        name if name == "resolveDecisions" || name.starts_with("resolveDecisions.") => {
            let spec = args.first()?;
            let load = profile_loader(&spec["profiles"]);
            let cascade = cascade_input(spec, &load);
            let facts = entry_facts(args.get(1)?)?;
            let defaults = agent_shim_core::classify::shipped_map();
            let input = resolve::pipeline::ResolveDecisionsInput {
                facts: &facts,
                claude_home: args.get(1)?["claudeHome"].as_str()?,
                cascade: &cascade,
                defaults: &defaults,
                overlay: None,
            };
            let state = match resolve::pipeline::resolve_decisions(&input) {
                Ok(state) => state,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let third = args.get(2);
            let text = third.and_then(Value::as_str);
            let undefined = || json!({ "$undefined": true });
            let decision_of = |rel: Option<&str>| {
                state
                    .decisions
                    .iter()
                    .find(|(known, _)| Some(known.as_str()) == rel)
                    .map(|(_, decision)| decision)
            };
            Some(match name {
                "resolveDecisions" => state.to_json(),
                "resolveDecisions.shared" => {
                    decision_of(text).map_or_else(undefined, |decision| json!(decision.shared))
                }
                "resolveDecisions.decision" => decision_of(text)
                    .map_or_else(undefined, |decision| decision.to_json(&state.flattened)),
                "resolveDecisions.hasDecision" => json!(decision_of(text).is_some()),
                "resolveDecisions.decisionsStartingWith" => json!(
                    state
                        .decisions
                        .iter()
                        .map(|(rel, _)| rel)
                        .filter(|rel| rel.starts_with(text.unwrap_or("")))
                        .collect::<Vec<_>>()
                ),
                "resolveDecisions.hasDiagnostic" => json!(
                    state
                        .diagnostics
                        .iter()
                        .any(|diagnostic| Some(diagnostic.code) == text)
                ),
                "resolveDecisions.layerSources" => json!(
                    state
                        .assembled
                        .layers
                        .iter()
                        .map(|layer| layer.source.as_str())
                        .collect::<Vec<_>>()
                ),
                "resolveDecisions.rulePatternsContaining" => json!(
                    state
                        .flattened
                        .rules
                        .iter()
                        .map(|(pattern, _)| pattern)
                        .filter(|pattern| pattern.contains(text.unwrap_or("")))
                        .collect::<Vec<_>>()
                ),
                "resolveDecisions.farmKind" => state
                    .farm
                    .entries
                    .iter()
                    .find(|entry| Some(entry.rel()) == text)
                    .map_or_else(undefined, |entry| json!(entry.kind())),
                "resolveDecisions.farmMaterialises" => json!(
                    state
                        .farm
                        .materialised
                        .iter()
                        .any(|rel| Some(rel.as_str()) == text)
                ),
                "resolveDecisions.hasLinkStartingWith" => json!(
                    state
                        .farm
                        .links
                        .iter()
                        .any(|(rel, _)| rel.starts_with(text.unwrap_or("")))
                ),
                "resolveDecisions.hasLinkTo" => json!(
                    state
                        .farm
                        .links
                        .iter()
                        .any(|(rel, _)| Some(rel.as_str()) == text)
                ),
                _ => json!(
                    state
                        .farm
                        .links
                        .iter()
                        .all(|(_, target)| target.starts_with(text.unwrap_or("")))
                ),
            })
        }
        "canonicalJson" => Some(json!(agent_shim_core::canonical_json::canonical_json(
            args.first()?
        ))),
        "within" => Some(json!(agent_shim_core::elapsed_window::within(
            args.first()?.as_f64()?,
            args.get(1)?.as_f64()?,
            args.get(2)?.as_f64()?
        ))),
        "holdFrom" => {
            let (held, since) = agent_shim_core::elapsed_window::hold_from(
                args.first()?.as_f64()?,
                args.get(1)?.as_f64()?,
                args.get(2)?.as_f64()?,
            );
            Some(json!({ "held": held, "sinceMs": since }))
        }
        "shellQuoted" => Some(json!(agent_shim_core::shell_quote::shell_quoted(
            args.first()?.as_str()?
        ))),
        "sameDirectory" => {
            agent_shim_host::same_directory(args.first()?.as_str()?, args.get(1)?.as_str()?)
                .ok()
                .map(|same| json!(same))
        }
        "ignoresCase" => agent_shim_host::ignores_case(args.first()?.as_str()?)
            .ok()
            .map(|ignores| json!(ignores)),
        "CategoryMapSchema.parse" => Some(
            agent_shim_core::config_schema::category_map(args.first()?).map_or_else(
                || json!({ "refused": true }),
                |data| json!({ "data": data }),
            ),
        ),
        "EntriesSchema.accepts" => Some(json!(agent_shim_core::config_schema::entries_accepted(
            args.first()?
        ))),
        "ConfigProfileSchema.accepts" => Some(json!(
            agent_shim_core::config_schema::config_profile_accepted(args.first()?)
        )),
        "DirectoryRulesSchema.accepts" => Some(json!(
            agent_shim_core::config_schema::directory_rules_accepted(args.first()?)
        )),
        "PortableConfigSchema.accepts" => Some(json!(
            agent_shim_core::config_schema::portable_config_accepted(args.first()?)
        )),
        "readConfigText" => Some(
            match agent_shim_core::config_read::read_config_text(args.first()?.as_str()?) {
                agent_shim_core::config_read::ConfigRead::Absent => json!({ "absent": true }),
                agent_shim_core::config_read::ConfigRead::NotJson => json!({ "notJson": true }),
                agent_shim_core::config_read::ConfigRead::Value {
                    value,
                    entry_order,
                    rule_entry_orders,
                } => {
                    json!({ "value": value, "entryOrder": entry_order, "ruleEntryOrders": rule_entry_orders })
                }
            },
        ),
        "GlobalConfigSchema.accepts" => Some(json!(
            agent_shim_core::config_schema::global_config_accepted(
                args.first()?,
                &agent_shim_host::is_time_zone
            )
        )),
        "IdentitySchema.accepts" => Some(json!(agent_shim_core::config_schema::identity_accepted(
            args.first()?,
            &agent_shim_host::is_time_zone
        ))),
        "rewritePretty" => Some(
            agent_shim_core::config_store::rewrite_pretty(args.first()?.as_str()?)
                .map_or(Value::Null, Value::String),
        ),
        "mergePatchText" => Some(
            agent_shim_core::config_store::merge_patch_text(
                args.first()?.as_str()?,
                args.get(1)?.as_str()?,
            )
            .map_or(Value::Null, Value::String),
        ),
        "restoreIgnoredText" => Some(
            agent_shim_core::config_store::restore_ignored_text(
                args.first()?.as_str()?,
                &ignored_keys(args.get(1)?),
            )
            .map_or(Value::Null, Value::String),
        ),
        "describeIgnoredKeys" => Some(json!(agent_shim_core::config_store::describe_ignored_keys(
            args.first()?.as_str()?,
            &ignored_keys(args.get(1)?)
        ))),
        "selectMember" => {
            let mode = agent_shim_core::selection::Mode::named(args.first()?.as_str()?)?;
            let candidates: Vec<agent_shim_core::selection::Evaluated> = args
                .get(1)?
                .as_array()?
                .iter()
                .map(evaluated_candidate)
                .collect::<Option<_>>()?;
            let options = args.get(2);
            let rotation = options
                .and_then(|options| options.get("rotation"))
                .and_then(Value::as_f64);
            let needs = options
                .and_then(|options| options.get("needs"))
                .map(|needs| {
                    Some(agent_shim_core::selection::RequestNeeds {
                        has_image: needs.get("hasImage")?.as_bool()?,
                        has_tools: needs.get("hasTools")?.as_bool()?,
                        thinking: needs.get("thinking")?.as_bool()?,
                        context_tokens: needs.get("contextTokens")?.as_f64()?,
                    })
                })
                .transpose_option()?;
            Some(
                agent_shim_core::selection::select_member(mode, &candidates, rotation, needs)
                    .to_json(),
            )
        }
        "candidateOf" => {
            let facts = args.get(2)?;
            let quota: Vec<(String, agent_shim_core::selection::WindowFacts)> = facts
                .get("quota")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, window)| {
                    Some((
                        name.clone(),
                        agent_shim_core::selection::WindowFacts {
                            remaining: window.get("remaining")?.as_f64()?,
                            hours_until_reset: window.get("hoursUntilReset")?.as_f64()?,
                        },
                    ))
                })
                .collect::<Option<_>>()?;
            let observation = facts.get("observation").map(observation_of_value);
            let price = facts.get("price").map(|price| {
                Some((
                    price.get("input")?.as_f64()?,
                    price.get("output")?.as_f64()?,
                ))
            });
            let facts = agent_shim_core::selection::CandidateFacts {
                quota,
                observation: observation.transpose_option()?,
                price: price.transpose_option()?,
            };
            Some(
                agent_shim_core::selection::candidate_of(
                    args.first()?.as_str()?,
                    args.get(1)?.as_f64()?,
                    &facts,
                    args.get(3)?.as_bool()?,
                )
                .to_json(),
            )
        }
        "observationOf" => {
            let records: Vec<agent_shim_core::selection::ObservedRecord> = args
                .first()?
                .as_array()?
                .iter()
                .map(|record| {
                    let usage = record.get("usage");
                    let tokens = usage.map(|usage| {
                        let field =
                            |name: &str| usage.get(name).and_then(Value::as_f64).unwrap_or(0.0);
                        (
                            field("inputTokens"),
                            field("outputTokens"),
                            field("cacheReadInputTokens"),
                        )
                    });
                    Some(agent_shim_core::selection::ObservedRecord {
                        completed: record.get("outcome")?.as_str()? == "completed",
                        latency_ms: record.get("latencyMs")?.as_f64()?,
                        tokens,
                    })
                })
                .collect::<Option<_>>()?;
            Some(agent_shim_core::selection::observation_of(&records).to_json())
        }
        "blendedPricePerMTok" => {
            let prices = args.first()?;
            let mix = args.get(1)?;
            let blended = agent_shim_core::selection::blended_price_per_m_tok(
                (
                    prices.get("input")?.as_f64()?,
                    prices.get("output")?.as_f64()?,
                ),
                (
                    mix.get("input")?.as_f64()?,
                    mix.get("output")?.as_f64()?,
                    mix.get("cacheRead")?.as_f64()?,
                ),
            );
            Some(blended.map_or(Value::Null, |price| json!(price)))
        }
        "familyKeyOf" => Some(json!(agent_shim_core::families::family_key_of(
            args.first()?.as_str()?
        ))),
        "buildFamilies" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            Some(Value::Array(
                agent_shim_core::families::build_families(&refs, &assertions, &settings)
                    .iter()
                    .map(agent_shim_core::families::Family::to_json)
                    .collect(),
            ))
        }
        "familyRefsNamed" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = agent_shim_core::families::build_families(&refs, &assertions, &settings);
            Some(
                agent_shim_core::families::family_named(&families, args.get(2)?.as_str()?)
                    .map_or(Value::Null, |family| json!(family.refs)),
            )
        }
        "sharedFamilyKeys" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = agent_shim_core::families::build_families(&refs, &assertions, &settings);
            Some(json!(
                agent_shim_core::families::shared_families(&families)
                    .iter()
                    .map(|family| family.key.clone())
                    .collect::<Vec<_>>()
            ))
        }
        "expandFamilyMembers" => {
            let (refs, assertions, settings) = family_inputs(args.get(1)?, args.get(2)?)?;
            let families = agent_shim_core::families::build_families(&refs, &assertions, &settings);
            let members: Vec<String> = string_list(args.first()?)?;
            Some(json!(agent_shim_core::families::expand_family_members(
                &members, &families
            )))
        }
        "familyKeyOfRef" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = agent_shim_core::families::build_families(&refs, &assertions, &settings);
            Some(
                agent_shim_core::families::family_of_ref(&families, args.get(2)?.as_str()?)
                    .map_or(Value::Null, |family| json!(family.key)),
            )
        }
        "familyCapabilities" => {
            let (vision, tools, thinking) =
                agent_shim_core::families::family_capabilities(args.first()?);
            Some(json!({ "vision": vision, "tools": tools, "thinking": thinking }))
        }
        "familyMode" => Some(json!(agent_shim_core::families::family_mode(args.first()?))),
        "accountRefsOf" => {
            let (_, assertions, settings) = family_inputs(&json!([]), args.first()?)?;
            Some(json!(agent_shim_core::families::account_refs_of(
                &assertions.same,
                &settings
            )))
        }
        "parseSelectorName" => Some(parsed_selector_json(
            &agent_shim_core::selectors::parse_selector_name(args.first()?.as_str()?),
        )),
        "expandSelectorName" => {
            let world = SelectorWorld(args.get(1)?.clone());
            let session = args.get(2)?.get("identityId").and_then(Value::as_str);
            Some(
                match agent_shim_core::selectors::expand_selector_name(
                    args.first()?.as_str()?,
                    &world,
                    session,
                ) {
                    agent_shim_core::selectors::Expansion::NotSelector => Value::Null,
                    agent_shim_core::selectors::Expansion::Refusal(text) => {
                        json!({ "refusal": text })
                    }
                    agent_shim_core::selectors::Expansion::Expanded {
                        name,
                        kind,
                        selector,
                        on_anthropic,
                    } => {
                        let mut members = serde_json::Map::new();
                        members.insert("name".to_owned(), json!(name));
                        members.insert("kind".to_owned(), json!(kind));
                        members.insert("selector".to_owned(), selector_json(&selector));
                        if on_anthropic {
                            members.insert("onAnthropic".to_owned(), json!(true));
                        }
                        Value::Object(members)
                    }
                },
            )
        }
        "readIdentityRecords" => {
            let port = RecordsWorld(Some(args.first()?.clone()));
            Some(records_json(
                &agent_shim_core::identity_records::read_identity_records(
                    &port,
                    args.get(1)?.as_str()?,
                ),
            ))
        }
        "duplicateIdentityNames" => {
            let records = records_of(args.first()?)?;
            Some(Value::Array(
                agent_shim_core::identity_records::duplicate_identity_names(&records)
                    .into_iter()
                    .map(|(name, ids)| json!({ "name": name, "ids": ids }))
                    .collect(),
            ))
        }
        "identityIdIn" => {
            let records = records_of(args.first()?)?;
            Some(
                match agent_shim_core::identity_records::identity_id_in(
                    &records,
                    args.get(1)?.as_str()?,
                ) {
                    Ok(id) => id.map_or(Value::Null, Value::String),
                    Err(duplicate) => {
                        json!({ "duplicate": duplicate.ids, "message": duplicate.message() })
                    }
                },
            )
        }
        "identityNameIn" => {
            let records = records_of(args.first()?)?;
            Some(
                agent_shim_core::identity_records::identity_name_in(
                    &records,
                    args.get(1)?.as_str()?,
                )
                .map_or(Value::Null, Value::String),
            )
        }
        "freeIdentityId" => {
            let taken = string_list(args.get(1)?)?;
            Some(json!(agent_shim_core::identity_records::free_identity_id(
                args.first()?.as_str()?,
                &|id| taken.iter().any(|known| known == id)
            )))
        }
        "nameOfParsed" => Some(
            match agent_shim_core::identity_records::name_of_parsed(args.first()?) {
                agent_shim_core::identity_records::NameRead::Name(name) => json!(name),
                _ => json!("unreadable"),
            },
        ),
        "isResyncFarmOf" => Some(json!(agent_shim_core::identity_records::is_resync_farm_of(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?,
            args.get(2)?.as_str()?
        ))),
        "poolCycleOf" => {
            let pools = pool_entries(args.first()?);
            Some(
                agent_shim_core::pools::pool_cycle_of(&pools, args.get(1)?.as_str()?)
                    .map_or(Value::Null, |cycle| json!(cycle)),
            )
        }
        "validatePoolMembers" => {
            let pools = pool_entries(args.first()?);
            let members = args.get(2)?.as_array()?;
            Some(
                match agent_shim_core::pools::validate_members(
                    &pools,
                    args.get(1)?.as_str()?,
                    members,
                ) {
                    Ok(()) => json!({ "ok": true }),
                    Err(refusal) => json!({ "refused": refusal }),
                },
            )
        }
        "poolPolicyOf" => Some(agent_shim_core::pools::pool_policy_of(args.first()?)),
        "isPoolChange" => Some(json!(agent_shim_core::pools::is_pool_change(args.first()?))),
        "renameIdentityInPools" => {
            let pools = pool_entries(args.first()?);
            Some(
                agent_shim_core::pools::rename_identity_in_pools(
                    &pools,
                    args.get(1)?.as_str()?,
                    args.get(2)?.as_str()?,
                )
                .map_or(Value::Null, |(renamed, names)| {
                    json!({
                        "pools": Value::Object(renamed.into_iter().collect()),
                        "renamedIn": names,
                    })
                }),
            )
        }
        "isPoolName" => Some(json!(agent_shim_core::config_schema::is_pool_name(
            args.first()?.as_str()?
        ))),
        "addDirectoryRule" => {
            let options = args.get(2)?;
            Some(edit_json(
                agent_shim_core::directory_rules::add_directory_rule(
                    args.first()?,
                    args.get(1)?.as_str()?,
                    options.get("configProfile").and_then(Value::as_str),
                    options.get("identity").and_then(Value::as_str),
                ),
            ))
        }
        "updateDirectoryRule" => {
            use agent_shim_core::directory_rules::Change;
            let options = args.get(2)?;
            let change = |field: &str| match options.get(field) {
                Some(Value::String(value)) => Some(Change::Set(value.as_str())),
                Some(Value::Bool(false)) => Some(Change::Clear),
                _ => None,
            };
            Some(edit_json(
                agent_shim_core::directory_rules::update_directory_rule(
                    args.first()?,
                    args.get(1)?.as_str()?,
                    change("configProfile"),
                    change("identity"),
                ),
            ))
        }
        "removeDirectoryRule" => Some(
            match agent_shim_core::directory_rules::remove_directory_rule(
                args.first()?,
                args.get(1)?.as_str()?,
            ) {
                Ok(rules) => rules,
                Err(refusal) => json!({ "refused": refusal }),
            },
        ),
        "renameIdentityInRules" => Some(
            agent_shim_core::directory_rules::rename_identity_in_rules(
                args.first()?,
                args.get(1)?.as_str()?,
                args.get(2)?.as_str()?,
            )
            .map_or(
                Value::Null,
                |(rules, renamed_at)| json!({ "rules": rules, "renamedAt": renamed_at }),
            ),
        ),
        "renameAccountModelRefs" => Some(
            agent_shim_core::model_refs::rename_account_model_refs(
                args.first()?,
                args.get(1)?.as_str()?,
                args.get(2)?.as_str()?,
            )
            .unwrap_or(Value::Null),
        ),
        "profileCategories" => {
            let profile = args.first()?;
            Some(
                match agent_shim_core::profile_edits::categories_patch(
                    profile,
                    args.get(1)?.as_object()?,
                ) {
                    Ok(change) => agent_shim_core::profile_edits::merged(profile, &change),
                    Err(refusal) => json!({ "refused": refusal }),
                },
            )
        }
        "profileEntries" => {
            let profile = args.first()?;
            let change =
                agent_shim_core::profile_edits::entries_patch(profile, args.get(1)?.as_object()?);
            Some(agent_shim_core::profile_edits::merged(profile, &change))
        }
        "profileLaunch" => {
            let profile = args.first()?;
            let change =
                agent_shim_core::profile_edits::launch_patch(profile, args.get(1)?.as_object()?);
            Some(agent_shim_core::profile_edits::merged(profile, &change))
        }
        "profileMetadata" => {
            let profile = args.first()?;
            let change = agent_shim_core::profile_edits::metadata_patch(args.get(1)?.as_object()?);
            Some(agent_shim_core::profile_edits::merged(profile, &change))
        }
        "legacyProviderConversion" => Some(
            agent_shim_core::provider_files::legacy_provider_conversion(args.first()?.as_str()?)
                .map_or(Value::Null, |conversion| {
                    json!({ "fields": conversion.fields, "replacement": conversion.replacement })
                }),
        ),
        "listProviderNames" => Some(json!(agent_shim_core::provider_files::provider_names(
            &string_list(args.first()?)?
        ))),
        "addProviderCandidate" => Some(
            match agent_shim_core::provider_edits::add_provider_candidate(args.first()?) {
                Ok(candidate) => candidate,
                Err(refusal) => json!({ "refused": refusal }),
            },
        ),
        "updateProviderCandidate" => Some(
            match agent_shim_core::provider_edits::update_provider_candidate(
                args.first()?,
                args.get(1)?.as_str()?,
                args.get(2)?,
            ) {
                Ok(candidate) => candidate,
                Err(refusal) => json!({ "refused": refusal }),
            },
        ),
        "modelIdentity" => {
            let identity = agent_shim_core::models::model_identity(args.first()?.as_str()?);
            Some(json!({
                "vendor": identity.vendor,
                "family": identity.family,
                "version": identity.version,
                "variant": identity.variant,
                "vendorConflict": identity.vendor_conflict,
                "familyAndVersion": identity.family_and_version,
            }))
        }
        "relateModels" => Some(json!(
            agent_shim_core::models::relate_models(args.first()?.as_str()?, args.get(1)?.as_str()?)
                .word()
        )),
        "relateWithAssertions" => {
            let assertions = args.get(2)?;
            let same: Vec<Vec<String>> = assertions
                .get("same")?
                .as_array()?
                .iter()
                .map(|group| {
                    group
                        .as_array()?
                        .iter()
                        .map(|name| name.as_str().map(str::to_owned))
                        .collect()
                })
                .collect::<Option<_>>()?;
            let distinct: Vec<(String, String)> = assertions
                .get("distinct")?
                .as_array()?
                .iter()
                .map(|pair| {
                    Some((
                        pair.get(0)?.as_str()?.to_owned(),
                        pair.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect::<Option<_>>()?;
            Some(json!(
                agent_shim_core::models::relate_with_assertions(
                    args.first()?.as_str()?,
                    args.get(1)?.as_str()?,
                    &agent_shim_core::models::IdentityAssertions { same, distinct },
                )
                .word()
            ))
        }
        "withoutContextMarker" => Some(json!(agent_shim_core::models::without_context_marker(
            args.first()?.as_str()?
        ))),
        "namesAModel" => Some(json!(agent_shim_core::models::names_a_model(
            args.first()?.as_str()?
        ))),
        "claudeTierOf" => Some(
            agent_shim_core::models::claude_tier_of(args.first()?.as_str()?)
                .map_or(Value::Null, |tier| json!(tier)),
        ),
        "claudeNameTier" => Some(
            agent_shim_core::models::claude_name_tier(args.first()?.as_str()?)
                .map_or(Value::Null, |tier| json!(tier)),
        ),
        "isBareClaudeName" => Some(json!(agent_shim_core::models::is_bare_claude_name(
            args.first()?.as_str()?
        ))),
        "tierEnvVariable" => Some(
            agent_shim_core::models::tier_env_variable(args.first()?.as_str()?)
                .map_or(Value::Null, |name| json!(name)),
        ),
        "aliasLegacyEnv" => {
            let mut env = text_files(args.first()?)?;
            let aliased = agent_shim_core::legacy::alias_legacy_env(&mut env);
            Some(json!({ "aliased": aliased, "env": env }))
        }
        "aliasLegacyWireHeaders" => Some(Value::Object(
            agent_shim_core::legacy::alias_legacy_wire_headers(args.first()?.as_object()?),
        )),
        "isInvokedAsClaude" => Some(json!(agent_shim_core::legacy::is_invoked_as_claude(
            args.first()?.as_str()?
        ))),
        "encodeProjectPath" => Some(json!(resolve::projects::encode_project_path(
            args.first()?.as_str()?
        ))),
        "splitOnWildcards" => Some(Value::Array(
            resolve::projects::split_on_wildcards(args.first()?.as_str()?)
                .into_iter()
                .map(|piece| match piece {
                    resolve::projects::PatternFragment::Literal(text) => {
                        json!({ "kind": "literal", "text": text })
                    }
                    resolve::projects::PatternFragment::Wildcard(token) => {
                        json!({ "kind": "wildcard", "text": token })
                    }
                })
                .collect(),
        )),
        "expandHome" => Some(json!(resolve::projects::expand_home(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?
        ))),
        "encodeProjectPattern" => Some(
            match resolve::projects::encode_project_pattern(
                args.first()?.as_str()?,
                args.get(1)?.as_str()?,
            ) {
                Ok(encoded) => json!(encoded),
                Err(error) => {
                    json!({ "$throws": { "name": "UnrootedProjectPathError", "message": error.message() } })
                }
            },
        ),
        "detectEncodingAmbiguity"
        | "detectEncodingAmbiguity.hasReason"
        | "detectEncodingAmbiguity.byReason"
        | "detectEncodingAmbiguity.firstDetailContains" => {
            let strings = |value: &Value| -> Option<Vec<String>> {
                value
                    .as_array()?
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect()
            };
            let fragments = strings(args.first()?)?;
            let home = args.get(1)?.as_str()?;
            let (existing, wanted) = match name {
                "detectEncodingAmbiguity.firstDetailContains" => {
                    (Some(strings(args.get(2)?)?), args.get(3)?.as_str())
                }
                _ => (None, args.get(2).and_then(Value::as_str)),
            };
            let found =
                resolve::projects::detect_encoding_ambiguity(&fragments, home, existing.as_deref());
            let of_reason = |found: &[resolve::projects::EncodingAmbiguity]| {
                found
                    .iter()
                    .filter(|item| item.to_json()["reason"].as_str() == wanted)
                    .count()
            };
            Some(match name {
                "detectEncodingAmbiguity" => Value::Array(
                    found
                        .iter()
                        .map(resolve::projects::EncodingAmbiguity::to_json)
                        .collect(),
                ),
                "detectEncodingAmbiguity.hasReason" => json!(of_reason(&found) > 0),
                "detectEncodingAmbiguity.byReason" => Value::Array(
                    found
                        .iter()
                        .map(resolve::projects::EncodingAmbiguity::to_json)
                        .filter(|item| item["reason"].as_str() == wanted)
                        .collect(),
                ),
                _ => json!(found.first()?.detail.contains(wanted?)),
            })
        }
        "widthsOf" => {
            let env: std::collections::BTreeMap<String, String> = args
                .get(1)?
                .as_object()?
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
            let widths = agent_shim_core::render::widths_of(
                args.first()?,
                &env,
                usize::try_from(args.get(2)?.as_u64()?).ok()?,
                args.get(3)?.as_bool()?,
            );
            Some(json!({ "terminal": widths.terminal, "line": widths.line }))
        }
        "enrichPayload" => {
            let spec = args.first()?;
            let env: std::collections::BTreeMap<String, String> = spec["env"]
                .as_object()
                .map(|map| {
                    map.iter()
                        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let params = EnrichParams {
                payload: &spec["payload"],
                env: &env,
                snapshot: spec.get("snapshot"),
                identity_name: spec["identityName"].as_str(),
                identity_label: spec["identityLabel"].as_str(),
                account: spec.get("account"),
                provider_name: spec["providerName"].as_str(),
                now_ms: spec["nowMs"].as_f64()?,
                headroom: spec.get("headroom"),
                routed_target: spec["routedTarget"].as_str(),
                model_choice: spec.get("modelChoice"),
                door_cost_usd: spec["doorCostUsd"].as_f64(),
            };
            let (payload, summary) = enrich_statusline_payload(&params);
            Some(json!({ "payload": payload, "summary": summary }))
        }
        "layoutRows" | "compactUnits" => {
            let rows = drawn_rows(args.first()?)?;
            if name == "compactUnits" {
                return Some(json!(compact_units(
                    &rows,
                    usize::try_from(args.get(1)?.as_u64()?).ok()?
                )));
            }
            let settings = args.get(1)?;
            let names = |value: &Value| -> Vec<String> {
                value
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .filter_map(|name| name.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let layout_settings = RowsLayoutSettings {
                merge_bars: settings["mergeBars"].as_bool()?,
                merge: settings["merge"].as_array()?.iter().map(names).collect(),
                right_align: names(&settings["rightAlign"]),
                bar_cells: usize::try_from(settings["barCells"].as_u64()?).ok()?,
            };
            Some(json!(layout_rows(
                &rows,
                &layout_settings,
                usize::try_from(args.get(2)?.as_u64()?).ok()?
            )))
        }
        "durationSegment" | "sessionNameSegment" | "addedDirsRow" | "compactionsRow"
        | "memoryRow" | "tokensRow" | "todosRow" | "skillsRow" | "mcpRow" | "toolsRow"
        | "contextRow" | "quotaRow" | "extraSegment" | "dailyCostSegment"
        | "outputStyleSegment" | "speedSegment" | "renderBlock" | "environmentRow"
        | "customLine" | "vcsSegment" | "gitFilesRow" | "sessionTimeRow" | "promptCacheRow"
        | "agentsRow" | "accountSegment" | "headroomSegment" | "advisorSegment"
        | "modelSegment" | "routeSegment" | "versionSegment" | "effortSegment"
        | "providerSegment" | "identitySegment" | "projectSegment" | "costSegment" => {
            let spec = args.first()?;
            let payload = parse_client_payload(&spec["payload"]);
            let layer = if spec["settings"].is_null() {
                None
            } else {
                Some(&spec["settings"])
            };
            let checked = match layer {
                Some(settings) => check_layer(settings).map(Some),
                None => Ok(None),
            };
            let settings = match checked.and_then(|checked| resolve_statusline(checked.as_ref())) {
                Ok(settings) => settings,
                Err(error) => return Some(settings_result(Err(error))),
            };
            let env: std::collections::BTreeMap<String, String> = spec["env"]
                .as_object()
                .map(|members| {
                    members
                        .iter()
                        .filter_map(|(key, value)| {
                            value.as_str().map(|text| (key.clone(), text.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let clock = WallClock {
                locale: spec["clock"]["locale"]
                    .as_str()
                    .unwrap_or("en-GB")
                    .to_owned(),
                time_zone: spec["clock"]["timeZone"]
                    .as_str()
                    .unwrap_or("UTC")
                    .to_owned(),
            };
            let wall_clock = |at: f64, now: f64, seconds: bool, cycle: &str| {
                let cycle = HourCycle::named(cycle).expect("a cycle the settings schema allows");
                format_wall_clock(at, now, &clock, seconds, cycle)
                    .expect("a locale and zone that exist")
            };
            let ports = FakePorts::of(spec);
            let identity = &spec["transcriptIdentity"];
            let context = Context {
                summary: &spec["summary"],
                payload: &payload,
                settings: &settings,
                colour_enabled: spec["colour"].as_bool()?,
                env: &env,
                served_model: identity["model"].as_str(),
                advisor_model: identity["advisor"].as_str(),
                now_ms: spec["now"].as_f64().unwrap_or(0.0),
                wall_clock: &wall_clock,
                terminal_width: spec["terminalWidth"]
                    .as_u64()
                    .and_then(|columns| usize::try_from(columns).ok())
                    .unwrap_or(80),
                ports: &ports,
                vcs: Default::default(),
                frame: Default::default(),
                width: spec["width"]
                    .as_u64()
                    .and_then(|width| usize::try_from(width).ok())
                    .unwrap_or(76),
                transcript: Some(&spec["transcript"]).filter(|transcript| transcript.is_object()),
                memory_use: spec["memoryUse"].as_object().and_then(|usage| {
                    Some((
                        usage.get("usedBytes")?.as_f64()?,
                        usage.get("totalBytes")?.as_f64()?,
                    ))
                }),
            };
            if name == "renderBlock" {
                let mut render_env = env.clone();
                if spec["colour"].as_bool() != Some(true) {
                    render_env.insert("NO_COLOR".to_owned(), "1".to_owned());
                }
                let input = RenderInput {
                    summary: &spec["summary"],
                    payload: &payload,
                    terminal_width: spec["terminalWidth"]
                        .as_u64()
                        .and_then(|columns| usize::try_from(columns).ok())
                        .unwrap_or(80),
                    line_width: spec["lineWidth"]
                        .as_u64()
                        .and_then(|columns| usize::try_from(columns).ok()),
                    now_ms: spec["now"].as_f64().unwrap_or(0.0),
                    settings: &settings,
                    ports: &ports,
                    env: &render_env,
                    wall_clock: &wall_clock,
                    memory_use: context.memory_use,
                    stacked_under_default: spec["stackedUnderDefault"].as_bool() == Some(true),
                };
                return Some(json!(render_statusline_block(&input)));
            }
            let view = view_of(&payload);
            if let Some(row) = match name {
                "addedDirsRow" => Some(added_dirs_row(&context)),
                "compactionsRow" => Some(compactions_row(&context)),
                "memoryRow" => Some(memory_row(&context)),
                "tokensRow" => Some(tokens_row(&context)),
                "environmentRow" => Some(environment_row(&context)),
                "todosRow" => Some(todos_row(&context)),
                "skillsRow" => Some(skills_row(&context)),
                "toolsRow" => Some(tools_row(&context)),
                "contextRow" => Some(context_row(&context)),
                "quotaRow" => Some(quota_row(&context)),
                "gitFilesRow" => Some(git_files_row(&context)),
                "sessionTimeRow" => Some(session_time_row(&context)),
                "promptCacheRow" => Some(prompt_cache_row(&context)),
                "agentsRow" => Some(agents_row(&context)),
                "mcpRow" => Some(mcp_row(&context)),
                _ => None,
            } {
                return Some(match row {
                    DrawnOutput::Lines(lines) => json!({ "kind": "text", "lines": lines }),
                    DrawnOutput::Bars(cells) => {
                        json!({ "kind": "bars", "cells": cells.iter().map(|cell| json!({ "prefix": cell.prefix, "suffix": cell.suffix, "bar": (cell.draw)(10) })).collect::<Vec<_>>() })
                    }
                });
            }
            let drawn = match name {
                "durationSegment" => duration_segment(&context),
                "sessionNameSegment" => session_name_segment(&context),
                "accountSegment" => account_segment(&context),
                "headroomSegment" => headroom_segment(&context),
                "vcsSegment" => vcs_segment(&context),
                "extraSegment" => extra_segment(&context),
                "outputStyleSegment" => output_style_segment(&context),
                "speedSegment" => speed_segment(&context),
                "dailyCostSegment" => daily_cost_segment(&context),
                "customLine" => custom_line(&context),
                "advisorSegment" => advisor_segment(&context),
                "modelSegment" => model_segment(&context, view["clientModelName"].as_str()),
                "routeSegment" => route_segment(&context),
                "versionSegment" => version_segment(&context),
                "effortSegment" => effort_segment(&context),
                "providerSegment" => provider_segment(&context),
                "identitySegment" => identity_segment(&context),
                "projectSegment" => project_segment(&context),
                _ => cost_segment(&context),
            };
            Some(json!(drawn))
        }
        "parseClaudeModelId" => Some(json!(parse_claude_model_id(args.first()?.as_str()?).map(
            |model| {
                let mut parts = serde_json::Map::new();
                parts.insert("family".to_owned(), json!(model.family));
                if let Some(version) = model.version {
                    parts.insert("version".to_owned(), json!(version));
                }
                Value::Object(parts)
            }
        ))),
        "formatWallClock" => {
            let clock = WallClock {
                locale: args.get(2)?.as_str()?.to_owned(),
                time_zone: args.get(3)?.as_str()?.to_owned(),
            };
            let cycle = HourCycle::named(args.get(5)?.as_str()?)?;
            Some(
                match format_wall_clock(
                    args.first()?.as_f64()?,
                    args.get(1)?.as_f64()?,
                    &clock,
                    args.get(4)?.as_bool()?,
                    cycle,
                ) {
                    Ok(text) => json!(text),
                    Err(error) => {
                        json!({ "$throws": { "name": "RangeError", "message": error.0 } })
                    }
                },
            )
        }
        "parseIsoMs" => {
            Some(parse_iso_ms(args.first()?.as_str()?).map_or(Value::Null, |ms| json!(ms)))
        }
        "contextFrameScript" => Some(context_frame_script(args.first()?)),
        "speedScript" => Some(speed_script(args.first()?)),
        "dailyLedgerScript" => Some(daily_ledger_script(args.first()?)),
        "readIdentityScript" => {
            let spec = args.first()?;
            let ports = MemoryPorts {
                files: Default::default(),
                modified: Default::default(),
                clock: Default::default(),
                reads: Default::default(),
            };
            if spec["missing"].as_bool() != Some(true) {
                ports.files.borrow_mut().insert(
                    TRANSCRIPT_PATH.to_owned(),
                    transcript_text(&spec["parts"]).into_bytes(),
                );
            }
            let identity = read_transcript_identity(&ports, TRANSCRIPT_PATH);
            let reads: Vec<Value> = ports
                .reads
                .borrow()
                .iter()
                .map(|(start, length)| json!([start, length]))
                .collect();
            let mut found = serde_json::Map::new();
            if let Some(model) = identity.model {
                found.insert("model".to_owned(), json!(model));
            }
            if let Some(advisor) = identity.advisor {
                found.insert("advisor".to_owned(), json!(advisor));
            }
            Some(json!({ "reads": reads, "identity": Value::Object(found) }))
        }
        "readTranscriptScript" => Some(read_transcript_script(args.first()?)),
        "activityLimits" => Some(activity_limits_json()),
        "bashLiveLimitMs" => {
            let env: std::collections::BTreeMap<String, String> = args
                .first()?
                .as_object()?
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
            Some(json!(bash_live_limit_ms(&env)))
        }
        "foldActivityLines" => Some(
            activity_records(args.first()?)
                .iter()
                .fold(ActivityState::default(), |state, record| {
                    fold_activity(&state, record)
                })
                .to_json(),
        ),
        "foldActivityAfter" => {
            let earlier = activity_records(args.get(1)?)
                .iter()
                .fold(ActivityState::default(), |state, record| {
                    fold_activity(&state, record)
                });
            Some(
                activity_records(args.first()?)
                    .iter()
                    .fold(replay_memory_of(&earlier.latest), |latest, record| {
                        fold_activity_latest(&latest, record)
                    })
                    .to_json(),
            )
        }
        "activityFacts" => {
            let state = activity_records(args.first()?)
                .iter()
                .fold(ActivityState::default(), |state, record| {
                    fold_activity(&state, record)
                });
            let newer = args.get(3).filter(|lines| !lines.is_null()).map(|lines| {
                activity_records(lines)
                    .iter()
                    .fold(ActivityLatest::default(), |latest, record| {
                        fold_activity_latest(&latest, record)
                    })
            });
            Some(
                activity_facts_of(
                    &state,
                    args.get(1)?.as_f64()?,
                    args.get(2)?.as_f64()?,
                    newer.as_ref(),
                )
                .to_json(),
            )
        }
        "foldSessionLines" => Some(
            transcript_records(args.first()?)
                .iter()
                .fold(SessionState::default(), |state, record| {
                    fold_session(&state, record)
                })
                .to_json(),
        ),
        "sessionTiming" => {
            let state = transcript_records(args.first()?)
                .iter()
                .fold(SessionState::default(), |state, record| {
                    fold_session(&state, record)
                });
            let newer = args.get(1).filter(|lines| !lines.is_null()).map(|lines| {
                transcript_records(lines)
                    .iter()
                    .fold(LatestState::default(), |latest, record| {
                        fold_latest(&latest, record)
                    })
            });
            Some(session_timing(&state, newer.as_ref()).to_json())
        }
        "foldTranscriptTokens" => {
            let mut state = TokenState::default();
            for line in args.first()?.as_array()?.iter().filter_map(Value::as_str) {
                if let Ok(record) = serde_json::from_str::<Value>(line)
                    && record.is_object()
                {
                    state = fold_tokens(&state, &record);
                }
            }
            Some(state.to_json())
        }
        "formatElapsed" => Some(json!(format_elapsed(args.first()?.as_f64()?))),
        "formatSpan" => Some(json!(format_span(args.first()?.as_f64()?))),
        "formatAgo" => Some(json!(format_ago(
            args.first()?.as_f64()?,
            args.get(1)?.as_str()?
        ))),
        "parseClientPayload" => Some(parse_client_payload(args.first()?)),
        "viewOf" => Some(view_of(&parse_client_payload(args.first()?))),
        "formatStatuslineKeys" => {
            let wanted: Option<Vec<&str>> = args
                .first()
                .and_then(Value::as_array)
                .map(|paths| paths.iter().filter_map(Value::as_str).collect());
            let keys: Vec<_> = KEYS
                .iter()
                .filter(|key| {
                    wanted
                        .as_ref()
                        .is_none_or(|paths| paths.contains(&key.path.as_str()))
                })
                .collect();
            Some(json!(format_statusline_keys(&keys)))
        }
        "formatUsd" => Some(json!(format_usd(args.first()?.as_f64()?))),
        "doorCostUsdOf" => {
            let records: Vec<CostedRecord> = args
                .first()?
                .as_array()?
                .iter()
                .map(|record| CostedRecord {
                    provider: record["provider"].as_str().unwrap_or_default().to_owned(),
                    model: record["model"].as_str().map(str::to_owned),
                    usage: record
                        .get("usage")
                        .filter(|usage| usage.is_object())
                        .map(|usage| Usage {
                            input_tokens: usage["inputTokens"].as_f64(),
                            output_tokens: usage["outputTokens"].as_f64(),
                            cache_creation_input_tokens: usage["cacheCreationInputTokens"].as_f64(),
                            cache_read_input_tokens: usage["cacheReadInputTokens"].as_f64(),
                        }),
                })
                .collect();
            let prices = args
                .get(1)?
                .as_object()?
                .iter()
                .map(|(name, price)| {
                    (
                        name.clone(),
                        Price {
                            input: price["input"].as_f64().unwrap_or_default(),
                            output: price["output"].as_f64().unwrap_or_default(),
                        },
                    )
                })
                .collect();
            Some(json!(door_cost_usd_of(&records, &prices)))
        }
        "translate" => {
            let language = args.first()?.as_str()?;
            if !["en", "zh-Hans", "zh-Hant"].contains(&language) {
                return Some(json!({ "$throws": { "name": "ZodError", "message": "" } }));
            }
            let values = message_values(args.get(2)?)?;
            Some(message_result(translate(
                language,
                args.get(1)?.as_str()?,
                &values,
            )))
        }
        "paintCore" => Some(json!(paint_core(args.first()?.as_str()?, &|text| format!(
            "<{text}>"
        )))),
        "aroundValue" => Some(message_result(around_value(
            args.first()?.as_str()?,
            args.get(1)?.as_str()?,
            &|text| format!("<{text}>"),
        ))),
        "writeAround" => {
            let language = args.first()?.as_str()?;
            let count = args.get(3).filter(|count| !count.is_null()).map(js_string);
            Some(message_result(write_around(
                language,
                args.get(1)?.as_str()?,
                args.get(2)?.as_str()?,
                &|text| format!("<{text}>"),
                count.as_deref(),
            )))
        }
        "paletteRgb" => {
            let lookup = |_: &str| None;
            let palette = Palette {
                colours: &lookup,
                enabled: args.first()?.as_bool()?,
            };
            Some(json!(palette.rgb(rgb_arg(args, 1))))
        }
        "sanitiseDisplayText" => Some(json!(sanitise_display_text(&text_arg(args, 0)))),
        "boundedVisibleWords" => Some(json!(bounded_visible_words(args.first()?.as_str()?))),
        "visibleDisplayText" => Some(json!(visible_display_text(args.first()?.as_str()?))),
        "stripEscapeSequences" => Some(json!(strip_escape_sequences(&text_arg(args, 0)))),
        _ => None,
    }
}

/// The value at a dotted path of keys, or `$undefined` where the path ends.
fn at_path(value: &Value, dotted: &str) -> Value {
    let mut current = value;
    for key in dotted.split('.') {
        match current.get(key) {
            Some(next) => current = next,
            None => return json!({ "$undefined": true }),
        }
    }
    current.clone()
}

/// Whether `actual` holds everything `expected` states: an object holds each member `expected` has, a list is equal member by member, anything else is the same value.
fn holds(actual: &Value, expected: &Value) -> bool {
    match expected {
        Value::Array(members) => actual.as_array().is_some_and(|list| {
            list.len() == members.len()
                && members
                    .iter()
                    .zip(list)
                    .all(|(member, item)| holds(item, member))
        }),
        Value::Object(members) => {
            actual.is_object()
                && members
                    .iter()
                    .all(|(key, member)| actual.get(key).is_some_and(|item| holds(item, member)))
        }
        _ => actual == expected,
    }
}

/// A configuration source as a case gives it: `{ config, entryOrder?, filepath }`, or `{ rule, entryOrder?, filepath }` for a directory rule.
fn config_source(value: &Value, key: &str) -> Option<resolve::walk::ConfigSource> {
    Some(resolve::walk::ConfigSource {
        config: value.get(key)?.clone(),
        entry_order: value
            .get("entryOrder")
            .and_then(Value::as_array)
            .map(|order| {
                order
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            }),
        filepath: value.get("filepath")?.as_str()?.to_owned(),
    })
}

/// The cascade input a case gives, over the loader for its profiles.
fn cascade_input<'a>(
    spec: &Value,
    load: resolve::extends::ProfileLoader<'a>,
) -> resolve::walk::CascadeInput<'a> {
    resolve::walk::CascadeInput {
        global_config: spec
            .get("globalConfig")
            .and_then(|global| config_source(global, "config")),
        base_config_profile: spec["baseConfigProfile"].as_str().map(str::to_owned),
        load_profile: load,
        levels: spec["levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|level| {
                Some(resolve::walk::DirectoryLevel {
                    dir: level["dir"].as_str()?.to_owned(),
                    portable: level
                        .get("portable")
                        .and_then(|source| config_source(source, "config")),
                    rules: level["rules"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|rule| config_source(rule, "rule"))
                        .collect(),
                    portable_local: level
                        .get("portableLocal")
                        .and_then(|source| config_source(source, "config")),
                })
            })
            .collect(),
        cli_override: spec
            .get("cliOverride")
            .map(|overrides| resolve::walk::CliOverride {
                categories: overrides.get("categories").cloned(),
                entries: overrides.get("entries").cloned(),
                entry_order: overrides
                    .get("entryOrder")
                    .and_then(Value::as_array)
                    .map(|order| {
                        order
                            .iter()
                            .filter_map(|name| name.as_str().map(str::to_owned))
                            .collect()
                    }),
                launch: overrides.get("launch").cloned(),
            }),
    }
}

/// `Option<Option<T>>` flattened the way a parse step reads it: a missing member is fine, a malformed one stops the case.
trait TransposeOption<T> {
    fn transpose_option(self) -> Option<Option<T>>;
}

impl<T> TransposeOption<T> for Option<Option<T>> {
    fn transpose_option(self) -> Option<Option<T>> {
        match self {
            None => Some(None),
            Some(None) => None,
            Some(Some(value)) => Some(Some(value)),
        }
    }
}

/// An observation as a case gives it.
fn observation_of_value(value: &Value) -> Option<agent_shim_core::selection::Observation> {
    let mix = value.get("tokenMix").map(|mix| {
        Some((
            mix.get("input")?.as_f64()?,
            mix.get("output")?.as_f64()?,
            mix.get("cacheRead")?.as_f64()?,
        ))
    });
    Some(agent_shim_core::selection::Observation {
        latency_ms: value.get("latencyMs").and_then(Value::as_f64),
        success_rate: value.get("successRate").and_then(Value::as_f64),
        token_mix: mix.transpose_option()?,
    })
}

/// A candidate and its capabilities as a case gives them.
fn evaluated_candidate(value: &Value) -> Option<agent_shim_core::selection::Evaluated> {
    let candidate = value.get("candidate")?;
    let capabilities = value.get("capabilities")?;
    let number = |name: &str| candidate.get(name).and_then(Value::as_f64);
    Some(agent_shim_core::selection::Evaluated {
        candidate: agent_shim_core::selection::Candidate {
            reference: candidate.get("ref")?.as_str()?.to_owned(),
            order: candidate.get("order")?.as_f64()?,
            available: candidate.get("available")?.as_bool()?,
            remaining_allowance: number("remainingAllowance"),
            hours_to_reset: number("hoursToReset"),
            pressure: number("pressure"),
            feasible: candidate.get("feasible")?.as_bool()?,
            latency_ms: number("latencyMs"),
            success_rate: number("successRate"),
            price_per_m_tok: number("pricePerMTok"),
            is_current: candidate.get("isCurrent")?.as_bool()?,
        },
        capabilities: agent_shim_core::selection::Capabilities {
            vision: capabilities.get("vision")?.as_bool()?,
            tools: capabilities.get("tools")?.as_bool()?,
            thinking: capabilities.get("thinking")?.as_bool()?,
        },
    })
}

/// A parsed selector as JSON: an absent kind is absent.
fn selector_json(selector: &agent_shim_core::selectors::Selector) -> Value {
    use agent_shim_core::selectors::Target;
    let mut members = serde_json::Map::new();
    if let Some(kind) = selector.kind {
        members.insert("kind".to_owned(), json!(kind.word()));
    }
    members.insert("name".to_owned(), json!(selector.name));
    members.insert(
        "target".to_owned(),
        match &selector.target {
            Target::None => json!({ "kind": "none" }),
            Target::Class(tier) => json!({ "kind": "class", "tier": tier }),
            Target::Model(model) => json!({ "kind": "model", "model": model }),
        },
    );
    Value::Object(members)
}

/// A parse of a model name as JSON.
fn parsed_selector_json(parsed: &agent_shim_core::selectors::Parsed) -> Value {
    use agent_shim_core::selectors::Parsed;
    match parsed {
        Parsed::NotSelector => Value::Null,
        Parsed::Refusal(text) => json!({ "refusal": text }),
        Parsed::Selector(selector) => json!({ "selector": selector_json(selector) }),
    }
}

/// The live state a selector case describes as plain data, answering every port from the case's tables.
struct SelectorWorld(Value);

impl SelectorWorld {
    fn table(&self, name: &str, key: &str) -> Option<&Value> {
        self.0.get(name)?.get(key)
    }

    fn lookup<T>(
        &self,
        name: &str,
        key: &str,
        found: impl Fn(&Value) -> T,
    ) -> agent_shim_core::selectors::Lookup<T> {
        use agent_shim_core::selectors::Lookup;
        match self.table(name, key) {
            None => Lookup::Absent,
            Some(entry) => match entry.get("invalid").and_then(Value::as_str) {
                Some(reason) => Lookup::Invalid(reason.to_owned()),
                None => Lookup::Found(found(entry)),
            },
        }
    }
}

impl agent_shim_core::selectors::SelectorPorts for SelectorWorld {
    fn profile(&self, name: &str) -> agent_shim_core::selectors::Lookup<Option<String>> {
        self.lookup("profiles", name, |entry| {
            entry
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }
    fn identity(&self, name: &str) -> agent_shim_core::selectors::Lookup<Option<String>> {
        self.lookup("identities", name, |entry| {
            entry
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }
    fn pool(&self, name: &str) -> agent_shim_core::selectors::Lookup<()> {
        self.lookup("pools", name, |_| ())
    }
    fn pool_pick(&self, name: &str) -> Result<String, String> {
        let pick = self.table("poolPicks", name);
        match pick
            .and_then(|pick| pick.get("identity"))
            .and_then(Value::as_str)
        {
            Some(identity) => Ok(identity.to_owned()),
            None => Err(pick
                .and_then(|pick| pick.get("refusal"))
                .and_then(Value::as_str)
                .unwrap_or("no pick")
                .to_owned()),
        }
    }
    fn provider(&self, name: &str) -> agent_shim_core::selectors::Lookup<()> {
        self.lookup("providers", name, |_| ())
    }
    fn provider_target(
        &self,
        provider: &str,
        target: &agent_shim_core::selectors::Target,
    ) -> Result<String, String> {
        use agent_shim_core::selectors::Target;
        let (key, rest) = match target {
            Target::None => (format!("{provider}|none"), "default".to_owned()),
            Target::Class(tier) => (format!("{provider}|class:{tier}"), (*tier).to_owned()),
            Target::Model(model) => (format!("{provider}|model:{model}"), model.clone()),
        };
        let set = self.table("providerTargets", &key);
        if let Some(refusal) = set
            .and_then(|set| set.get("refusal"))
            .and_then(Value::as_str)
        {
            return Err(refusal.to_owned());
        }
        if let Some(name) = set.and_then(|set| set.get("name")).and_then(Value::as_str) {
            return Ok(name.to_owned());
        }
        Ok(format!("{provider}/{rest}"))
    }
    fn family(&self, key: &str) -> bool {
        self.0
            .get("families")
            .and_then(Value::as_array)
            .is_some_and(|keys| keys.iter().any(|known| known.as_str() == Some(key)))
    }
    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String> {
        match self.table("sameLogin", &format!("{identity}|{session_identity_id}")) {
            None => Ok(false),
            Some(Value::Bool(same)) => Ok(*same),
            Some(other) => Err(other
                .get("refusal")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()),
        }
    }
    fn claude_name_of(&self, tier: &str) -> Option<String> {
        self.table("claudeNames", tier)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    fn route_provider(&self) -> Option<String> {
        self.0
            .get("routeProvider")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

/// Identity records as a case gives them: `{ id, name? }` objects.
fn records_of(value: &Value) -> Option<Vec<agent_shim_core::identity_records::IdentityRecord>> {
    value
        .as_array()?
        .iter()
        .map(|record| {
            Some(agent_shim_core::identity_records::IdentityRecord {
                id: record.get("id")?.as_str()?.to_owned(),
                name: record
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// Identity records as JSON: an unnamed record has no `name`.
fn records_json(records: &[agent_shim_core::identity_records::IdentityRecord]) -> Value {
    Value::Array(
        records
            .iter()
            .map(|record| match &record.name {
                Some(name) => json!({ "id": record.id, "name": name }),
                None => json!({ "id": record.id }),
            })
            .collect(),
    )
}

/// A filesystem a case describes as plain data: `dirs`, `names`, `same` and `symlinks`.
struct RecordsWorld(Option<Value>);

impl agent_shim_core::identity_records::RecordsPort for RecordsWorld {
    fn readdir(&self, directory: &str) -> Vec<String> {
        self.0
            .as_ref()
            .and_then(|world| world.get("dirs")?.get(directory))
            .and_then(string_list)
            .unwrap_or_default()
    }
    fn read_name(&self, identity_json: &str) -> agent_shim_core::identity_records::NameRead {
        use agent_shim_core::identity_records::NameRead;
        match self
            .0
            .as_ref()
            .and_then(|world| world.get("names")?.get(identity_json))
        {
            None | Some(Value::Null) => NameRead::Absent,
            Some(Value::String(name)) => NameRead::Name(name.clone()),
            Some(_) => NameRead::Unreadable,
        }
    }
    fn same_directory(&self, first: &str, second: &str) -> bool {
        first == second
            || self
                .0
                .as_ref()
                .and_then(|world| world.get("same")?.as_array())
                .is_some_and(|pairs| {
                    pairs.iter().any(|pair| {
                        let a = pair.get(0).and_then(Value::as_str);
                        let b = pair.get(1).and_then(Value::as_str);
                        (a == Some(first) && b == Some(second))
                            || (a == Some(second) && b == Some(first))
                    })
                })
    }
    fn is_symlink(&self, entry: &str) -> bool {
        self.0
            .as_ref()
            .and_then(|world| world.get("symlinks")?.as_array())
            .is_some_and(|links| links.iter().any(|link| link.as_str() == Some(entry)))
    }
}

/// The pools a case gives, as name and pool pairs.
fn pool_entries(value: &Value) -> Vec<(String, Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, pool)| (name.clone(), pool.clone()))
        .collect()
}

/// A rules edit as JSON: `{ rules, rule }` when it worked, `{ refused }` with the text when it did not.
fn edit_json(edit: Result<(Value, Value), String>) -> Value {
    match edit {
        Ok((rules, rule)) => json!({ "rules": rules, "rule": rule }),
        Err(refusal) => json!({ "refused": refusal }),
    }
}

/// A list of text a case gives.
fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// The refs, identity assertions and per-family settings a families case gives (`models` is the config's models block, or null).
type FamilyInputs = (
    Vec<String>,
    agent_shim_core::models::IdentityAssertions,
    Vec<(String, Value)>,
);

fn family_inputs(refs: &Value, models: &Value) -> Option<FamilyInputs> {
    let same: Vec<Vec<String>> = models
        .get("same")
        .map(|groups| groups.as_array()?.iter().map(string_list).collect())
        .unwrap_or_else(|| Some(Vec::new()))?;
    let distinct: Vec<(String, String)> = models
        .get("distinct")
        .map(|pairs| {
            pairs
                .as_array()?
                .iter()
                .map(|pair| {
                    Some((
                        pair.get(0)?.as_str()?.to_owned(),
                        pair.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_else(|| Some(Vec::new()))?;
    let settings: Vec<(String, Value)> = models
        .get("families")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, settings)| (key.clone(), settings.clone()))
        .collect();
    Some((
        string_list(refs)?,
        agent_shim_core::models::IdentityAssertions { same, distinct },
        settings,
    ))
}

/// The ignored keys a case lists as `{ path, keys, values }` objects.
fn ignored_keys(value: &Value) -> Vec<agent_shim_core::config_store::IgnoredKeys> {
    let strings = |entry: &Value, name: &str| -> Vec<String> {
        entry
            .get(name)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    };
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| agent_shim_core::config_store::IgnoredKeys {
            path: strings(entry, "path"),
            keys: strings(entry, "keys"),
            values: entry
                .get("values")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, held)| (name.clone(), held.clone()))
                .collect(),
        })
        .collect()
}

/// A case's argument with the corpus encodings read back: `$TMP` at the start of a text becomes the case's directory, `{ "$object": [[name, value], ...] }` becomes an object without the members that are `$undefined`.
fn decode(value: &Value, tmp: Option<&str>) -> Value {
    match value {
        Value::String(text) => match (tmp, text.strip_prefix("$TMP")) {
            (Some(directory), Some(rest)) => json!(format!("{directory}{rest}")),
            _ => value.clone(),
        },
        Value::Array(items) => Value::Array(items.iter().map(|item| decode(item, tmp)).collect()),
        Value::Object(members) => match members
            .get("$object")
            .filter(|_| members.len() == 1)
            .and_then(Value::as_array)
        {
            Some(pairs) => Value::Object(
                pairs
                    .iter()
                    .filter_map(|pair| {
                        Some((pair.get(0)?.as_str()?.to_owned(), decode(pair.get(1)?, tmp)))
                    })
                    .filter(|(_, member)| member.get("$undefined").is_none())
                    .collect(),
            ),
            None => Value::Object(
                members
                    .iter()
                    .map(|(name, member)| (name.clone(), decode(member, tmp)))
                    .collect(),
            ),
        },
        other => other.clone(),
    }
}

/// Writes a case's file tree under a fresh directory and returns it as a real path: a text is a file's contents, `{ "base64": ... }` its exact bytes, `{ "symlink": target }` a link and `{ "directory": true }` a directory.
fn materialise(files: &Value, id: &str) -> String {
    use std::os::unix::fs::symlink;
    let base = std::env::temp_dir().join(format!("agent-shim-corpus-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("a directory for the case's files");
    let root = fs::canonicalize(&base).expect("a real path for it");
    let entries: Vec<(&String, &Value)> = files.as_object().into_iter().flatten().collect();
    for (name, entry) in &entries {
        let target = root.join(name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("the parents of a file");
        }
        match entry {
            Value::String(contents) => fs::write(&target, contents).expect("a file"),
            other if other.get("directory").is_some() => {
                fs::create_dir_all(&target).expect("a directory")
            }
            other if other.get("base64").is_some() => {
                fs::write(
                    &target,
                    decode_base64(other["base64"].as_str().unwrap_or("")),
                )
                .expect("a file of exact bytes");
            }
            _ => {}
        }
    }
    let directory = root.to_string_lossy().into_owned();
    for (name, entry) in &entries {
        if let Some(link) = entry.get("symlink").and_then(Value::as_str) {
            let to = decode(&json!(link), Some(&directory));
            symlink(to.as_str().unwrap_or(""), root.join(name)).expect("a link");
        }
    }
    directory
}

/// Standard base64 with or without padding.
fn decode_base64(text: &str) -> Vec<u8> {
    let value = |byte: u8| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut bytes = Vec::new();
    let (mut buffer, mut bits) = (0_u32, 0_u32);
    for sextet in text.bytes().filter_map(value) {
        buffer = (buffer << 6) | u32::from(sextet);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push(u8::try_from((buffer >> bits) & 0xff).unwrap_or(0));
        }
    }
    bytes
}

/// The members of a case's object whose values are text, by name: the files a case holds, or the environment it gives.
fn text_files(value: &Value) -> Option<std::collections::BTreeMap<String, String>> {
    Some(
        value
            .as_object()?
            .iter()
            .filter_map(|(name, text)| Some((name.clone(), text.as_str()?.to_owned())))
            .collect(),
    )
}

/// Ports over the files a case holds.
fn memory_ports(files: std::collections::BTreeMap<String, String>) -> MemoryPorts {
    MemoryPorts {
        files: std::cell::RefCell::new(
            files
                .into_iter()
                .map(|(path, text)| (path, text.into_bytes()))
                .collect(),
        ),
        modified: Default::default(),
        clock: Default::default(),
        reads: Default::default(),
    }
}

/// The owner checks a case gives: what lies at each path, the user's id, and whether the platform has unix sockets.
struct FakeSocketTrust {
    stats: std::collections::BTreeMap<String, agent_shim_core::headroom::SocketPathStat>,
    uid: u32,
    unix_sockets: bool,
}

impl FakeSocketTrust {
    fn of(stats: &Value, uid: u64, unix_sockets: bool) -> Self {
        use agent_shim_core::headroom::{SocketPathKind, SocketPathStat};
        let stats = stats
            .as_object()
            .map(|held| {
                held.iter()
                    .filter_map(|(path, stat)| {
                        let kind = match stat["kind"].as_str()? {
                            "dir" => SocketPathKind::Directory,
                            "file" => SocketPathKind::File,
                            "socket" => SocketPathKind::Socket,
                            "symlink" => SocketPathKind::Symlink,
                            _ => SocketPathKind::Other,
                        };
                        Some((
                            path.clone(),
                            SocketPathStat {
                                kind,
                                uid: u32::try_from(stat["uid"].as_u64()?).ok()?,
                                mode: u32::try_from(stat["mode"].as_u64()?).ok()?,
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            stats,
            uid: u32::try_from(uid).unwrap_or(u32::MAX),
            unix_sockets,
        }
    }
}

impl agent_shim_core::headroom::SocketTrust for FakeSocketTrust {
    fn has_unix_sockets(&self) -> bool {
        self.unix_sockets
    }
    fn current_uid(&self) -> u32 {
        self.uid
    }
    fn lstat(&self, path: &str) -> Option<agent_shim_core::headroom::SocketPathStat> {
        self.stats.get(path).copied()
    }
}

/// The entry facts a case gives: the clock, the repository, the environment and the entries in the order listed.
fn entry_facts(value: &Value) -> Option<resolve::decide::EntryFacts> {
    Some(resolve::decide::EntryFacts {
        now_ms: value["nowMs"].as_f64()?,
        home: value["home"].as_str()?.to_owned(),
        branch: value["branch"].as_str().map(str::to_owned),
        branch_detached: value["branchDetached"].as_bool(),
        env: value["env"]
            .as_object()?
            .iter()
            .filter_map(|(name, text)| Some((name.clone(), text.as_str()?.to_owned())))
            .collect(),
        entries: value["entries"]
            .as_array()?
            .iter()
            .map(|pair| {
                let fact = pair.get(1)?;
                Some((
                    pair.get(0)?.as_str()?.to_owned(),
                    resolve::decide::EntryFact {
                        latest_mtime_ms: fact["latestMtimeMs"].as_f64()?,
                        total_size_bytes: fact["totalSizeBytes"].as_f64()?,
                        value: fact.clone(),
                    },
                ))
            })
            .collect::<Option<_>>()?,
    })
}

/// A loader over the profiles a case holds, each as `{ profile, entryOrder?, filepath? }` under its name.
fn profile_loader(held: &Value) -> impl Fn(&str) -> Option<resolve::extends::ProfileSource> + '_ {
    move |name| {
        let entry = held.get(name)?;
        Some(resolve::extends::ProfileSource {
            profile: entry.get("profile")?.clone(),
            entry_order: entry
                .get("entryOrder")
                .and_then(Value::as_array)
                .map(|order| {
                    order
                        .iter()
                        .filter_map(|key| key.as_str().map(str::to_owned))
                        .collect()
                }),
            filepath: entry
                .get("filepath")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// A rule as a case gives it for ranking: its pattern, layer and ordinal.
fn ranked(value: &Value) -> Option<resolve::matching::RankedRule<'_>> {
    Some(resolve::matching::RankedRule::of(
        value["canonicalPattern"].as_str()?,
        value["layer"].as_i64()?,
        value["ordinal"].as_i64()?,
    ))
}

/// The part of a result a step's `select` follows into: each key is a field of an object or an index of an array, and a result that stands for a raised error is compared whole. None when a key leads nowhere.
fn selected(result: &Value, select: &Value) -> Option<Value> {
    let Some(keys) = select.as_array() else {
        return Some(result.clone());
    };
    if result.get("$throws").is_some() {
        return Some(result.clone());
    }
    let mut at = result.clone();
    for key in keys {
        at = match key {
            Value::String(name) if name == "length" && at.is_array() => json!(at.as_array()?.len()),
            Value::String(name) if name == "length" && at.is_string() => {
                json!(at.as_str()?.encode_utf16().count())
            }
            Value::String(name) if at.is_array() => at.get(name.parse::<usize>().ok()?)?.clone(),
            Value::String(name) => at
                .get(name)
                .cloned()
                .unwrap_or_else(|| json!({ "$undefined": true })),
            Value::Number(index) => at.get(usize::try_from(index.as_u64()?).ok()?)?.clone(),
            _ => return None,
        };
    }
    Some(at)
}

/// What a settings function gives: the value, or an object that stands for the error it raised.
fn settings_result(result: Result<Value, SettingsError>) -> Value {
    match result {
        Ok(value) => value,
        Err(error) => json!({ "$throws": { "name": error.name(), "message": error.message() } }),
    }
}

/// Whether the actual result `actual` satisfies the case's expectation `expect`: a `value` equal to it, or a `throws` naming the error and, when it gives one, the start of the message.
fn satisfies(expect: &Value, actual: &Value) -> bool {
    if let Some(throws) = expect.get("throws") {
        let Some(raised) = actual.get("$throws") else {
            return false;
        };
        let name_matches = throws.get("name") == raised.get("name");
        let message_matches = throws
            .get("message")
            .and_then(|message| message.get("startsWith"))
            .and_then(Value::as_str)
            .is_none_or(|start| {
                raised
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.starts_with(start))
            });
        return name_matches && message_matches;
    }
    actual.get("$throws").is_none()
        && numbers_as_floats(expect["value"].clone()) == numbers_as_floats(actual.clone())
}

/// `value` with every number held as a float, so that `4` read from the corpus and `4.0` computed here are the same value.
fn numbers_as_floats(value: Value) -> Value {
    match value {
        Value::Number(number) => number
            .as_f64()
            .map_or(Value::Number(number), |float| json!(float)),
        Value::Array(items) => Value::Array(items.into_iter().map(numbers_as_floats).collect()),
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, member)| (name, numbers_as_floats(member)))
                .collect(),
        ),
        other => other,
    }
}

fn main() -> ExitCode {
    let root = corpus_root();
    let mut failures: Vec<String> = Vec::new();
    let mut ran = 0usize;
    let mut not_run = 0usize;
    let mut skipped = 0usize;
    let manifest: Value = fs::read_to_string(root.join("manifest.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let mut files: Vec<PathBuf> = match fs::read_dir(root.join("function")) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect(),
        Err(error) => {
            eprintln!("cannot read the corpus: {error}");
            return ExitCode::FAILURE;
        }
    };
    files.sort();
    for file in files {
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(text) = fs::read_to_string(&file) else {
            failures.push(format!("{name}: unreadable"));
            continue;
        };
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            failures.push(format!("{name}: not JSON"));
            continue;
        };
        let mut skipped_here: Vec<String> = Vec::new();
        for case in document["cases"].as_array().cloned().unwrap_or_default() {
            let id = case["id"].as_str().unwrap_or("?").to_owned();
            if case["skip"].as_str() == Some("rust") {
                skipped_here.push(id);
                skipped += 1;
                continue;
            }
            let steps = case["steps"].as_array().cloned().unwrap_or_default();
            if !steps
                .iter()
                .all(|step| registered(step["fn"].as_str().unwrap_or("")))
            {
                not_run += 1;
                continue;
            }
            ran += 1;
            let tree = case.get("files").map(|files| materialise(files, &id));
            let tmp = tree.as_deref();
            for step in steps {
                let function = step["fn"].as_str().unwrap_or("");
                let args: Vec<Value> = step["args"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|arg| decode(arg, tmp))
                    .collect();
                let actual =
                    call(function, &args).and_then(|result| selected(&result, &step["select"]));
                if !actual
                    .as_ref()
                    .is_some_and(|result| satisfies(&step["expect"], result))
                {
                    let shown =
                        actual.map_or_else(|| "nothing".to_owned(), |value| value.to_string());
                    let expected = step["expect"].to_string();
                    failures.push(format!(
                        "{id}: {function}({args:?})\n  expected {expected}\n  actual   {shown}"
                    ));
                }
            }
            if let Some(directory) = tmp {
                let _ = fs::remove_dir_all(directory);
            }
        }
        skipped_here.sort();
        let listed: Vec<String> = manifest["files"][format!("function/{name}")]["skip"]["rust"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if skipped_here != listed {
            failures.push(format!(
                "{name}: the manifest lists {listed:?} as skipped by Rust, and the cases skip {skipped_here:?}"
            ));
        }
    }
    println!(
        "{ran} corpus cases run, {skipped} skipped for reasons the corpus gives, {not_run} not run because their functions are not ported yet"
    );
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        for failure in &failures {
            eprintln!("FAIL {failure}");
        }
        ExitCode::FAILURE
    }
}

/// The records of the transcript lines a case gives, in order, skipping the lines that are not JSON objects.
fn transcript_records(lines: &Value) -> Vec<Value> {
    lines
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect()
}

/// The machine as a case describes it: the programs it answers (by file, arguments and directory), the entries that exist and when files were modified.
struct FakePorts {
    commands: Vec<(String, Vec<String>, String, String, bool)>,
    entries: Vec<(String, EntryKind)>,
    modified: Vec<(String, f64)>,
    files: Vec<(String, Vec<u8>)>,
    links: Vec<(String, String)>,
    time_zone: String,
}

impl FakePorts {
    fn of(spec: &Value) -> Self {
        let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
        Self {
            commands: spec["commands"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|command| {
                    let args = command["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(&text)
                        .collect();
                    (
                        text(&command["file"]),
                        args,
                        text(&command["cwd"]),
                        text(&command["output"]),
                        command["leading"].as_bool() == Some(true),
                    )
                })
                .collect(),
            entries: spec["entries"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(path, kind)| {
                    let kind = match kind.as_str()? {
                        "directory" => EntryKind::Directory,
                        "file" => EntryKind::File,
                        _ => EntryKind::Other,
                    };
                    Some((path.clone(), kind))
                })
                .collect(),
            modified: spec["modified"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(path, at)| Some((path.clone(), at.as_f64()?)))
                .collect(),
            files: spec["files"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(path, contents)| {
                    (
                        path.clone(),
                        contents.as_str().unwrap_or("").as_bytes().to_vec(),
                    )
                })
                .collect(),
            links: spec["links"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(from, to)| (from.clone(), to.as_str().unwrap_or("").to_owned()))
                .collect(),
            time_zone: spec["clock"]["timeZone"]
                .as_str()
                .unwrap_or("UTC")
                .to_owned(),
        }
    }

    /// A path with the first link that is it or an ancestor of it replaced by its target, as the TypeScript in-memory file system resolves one.
    fn resolve(&self, target: &str) -> String {
        match self
            .links
            .iter()
            .find(|(from, _)| target == from || target.starts_with(&format!("{from}/")))
        {
            Some((from, to)) => format!("{to}{}", &target[from.len()..]),
            None => target.to_owned(),
        }
    }

    fn file(&self, path: &str) -> Option<&Vec<u8>> {
        let resolved = self.resolve(path);
        self.files
            .iter()
            .find(|(known, _)| *known == resolved)
            .map(|(_, contents)| contents)
    }

    fn beneath(&self, directory: &str) -> Vec<&str> {
        self.files
            .iter()
            .map(|(file, _)| file.as_str())
            .filter(|file| file.starts_with(&format!("{directory}/")))
            .collect()
    }
}

impl Ports for FakePorts {
    fn run(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        self.commands
            .iter()
            .find(|(known_file, known_args, known_cwd, _, leading)| {
                known_file == file
                    && known_cwd == cwd
                    && (if *leading {
                        args.len() >= known_args.len()
                    } else {
                        args.len() == known_args.len()
                    })
                    && known_args
                        .iter()
                        .map(String::as_str)
                        .zip(args.iter().copied())
                        .all(|(known, given)| known == given)
            })
            .map(|(_, _, _, output, _)| output.clone())
    }

    fn run_in_file(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        self.run(file, args, cwd)
    }

    fn home_directory(&self) -> String {
        "/srv/home".to_owned()
    }

    fn read_range(&self, path: &str, start: u64, length: u64) -> Option<FileRange> {
        let all = self.file(path)?;
        let from = usize::try_from(start).unwrap_or(usize::MAX).min(all.len());
        let to = usize::try_from(start.saturating_add(length))
            .unwrap_or(usize::MAX)
            .min(all.len());
        Some(FileRange {
            size: all.len() as u64,
            bytes: all[from..to].to_vec(),
        })
    }

    fn read_text(&self, path: &str) -> Option<String> {
        self.file(path)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }

    fn file_size(&self, path: &str) -> Option<u64> {
        self.file(path).map(|bytes| bytes.len() as u64)
    }

    fn list_directory(&self, path: &str) -> Option<Vec<String>> {
        let resolved = self.resolve(path);
        let below = self.beneath(&resolved);
        let linked: Vec<&str> = self
            .links
            .iter()
            .filter(|(from, _)| agent_shim_core::path_join::dirname(from) == path)
            .map(|(from, _)| from.rsplit('/').next().unwrap_or(""))
            .collect();
        if below.is_empty() && linked.is_empty() {
            return None;
        }
        let mut names: Vec<String> = Vec::new();
        for name in below
            .iter()
            .map(|file| file[resolved.len() + 1..].split('/').next().unwrap_or(""))
            .chain(linked)
        {
            if !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
        Some(names)
    }

    fn write_text(&self, _path: &str, _text: &str) {}

    fn remove_path(&self, _path: &str) {}

    fn state_directory(&self) -> String {
        "/srv/state".to_owned()
    }

    fn local_day(&self, now_ms: f64) -> String {
        local_day(now_ms, &self.time_zone).expect("a zone that exists")
    }

    fn absolute_path(&self, path: &str) -> String {
        resolve_path("/work/test", path)
    }

    fn entry_kind(&self, path: &str) -> Option<EntryKind> {
        // Like lstat: a path that is itself a link is `other`, whatever it points at.
        if self.links.iter().any(|(from, _)| from == path) {
            return Some(EntryKind::Other);
        }
        let resolved = self.resolve(path);
        if self.files.iter().any(|(known, _)| *known == resolved) {
            return Some(EntryKind::File);
        }
        if !self.beneath(&resolved).is_empty() {
            return Some(EntryKind::Directory);
        }
        self.entries
            .iter()
            .find(|(known, _)| known == path)
            .map(|(_, kind)| *kind)
    }

    fn real_path(&self, path: &str) -> Option<String> {
        let resolved = self.resolve(path);
        if self.files.iter().any(|(known, _)| *known == resolved)
            || !self.beneath(&resolved).is_empty()
        {
            return Some(resolved);
        }
        self.entries
            .iter()
            .any(|(known, _)| known == path)
            .then(|| path.to_owned())
    }

    fn modified_at_ms(&self, path: &str) -> Option<f64> {
        self.modified
            .iter()
            .find(|(known, _)| known == path)
            .map(|(_, at)| *at)
    }
}

/// An instant as `Date.prototype.toISOString` writes it (UTC, with milliseconds).
fn iso_of(ms: f64) -> String {
    let total = ms as i64;
    let days = total.div_euclid(86_400_000);
    let in_day = total.rem_euclid(86_400_000);
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    )
}

/// The records of the lines a case gives for the activity facts, in order: a line of text is read as a record, and a run of generated lines is made as the TypeScript adapter makes it.
fn activity_records(items: &Value) -> Vec<Value> {
    let mut records = Vec::new();
    for item in items.as_array().into_iter().flatten() {
        if let Some(line) = item.as_str() {
            records.extend(
                serde_json::from_str::<Value>(line)
                    .ok()
                    .filter(Value::is_object),
            );
            continue;
        }
        let count = item["repeat"].as_u64().unwrap_or(0);
        let prefix = item["idPrefix"].as_str().unwrap_or("");
        let from = item["from"].as_i64().unwrap_or(0);
        let start = item["startMs"].as_f64().unwrap_or(0.0);
        let step = item["stepMs"].as_f64().unwrap_or(1000.0);
        let timed = item["timed"].as_bool().unwrap_or(true);
        for at in 0..count {
            let id = format!("{prefix}{}", from + at as i64);
            let call = match item["tool"].as_str() {
                Some("read") => {
                    json!({ "type": "tool_use", "id": id, "name": "Read", "input": { "file_path": format!("/srv/{id}") } })
                }
                Some("skill") => {
                    json!({ "type": "tool_use", "id": id, "name": "Skill", "input": { "skill": id } })
                }
                _ => json!({ "type": "tool_use", "id": id, "name": format!("mcp__{id}__tool") }),
            };
            let mut content = vec![call];
            if let Some(pad) = item["padBytes"].as_u64().filter(|pad| *pad > 0) {
                content.push(json!({ "type": "text", "text": "x".repeat(usize::try_from(pad).unwrap_or(0)) }));
            }
            let mut record = json!({ "type": "assistant", "message": { "id": format!("m-{id}"), "content": content } });
            if timed {
                record["timestamp"] = json!(iso_of(start + at as f64 * step));
            }
            records.push(record);
        }
    }
    records
}

/// An in-memory file tree for the reader's cases, with a log of the ranges read.
struct MemoryPorts {
    files: std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>,
    modified: std::cell::RefCell<std::collections::BTreeMap<String, f64>>,
    clock: std::cell::Cell<f64>,
    reads: std::cell::RefCell<Vec<(u64, u64)>>,
}

impl MemoryPorts {
    fn beneath(&self, directory: &str) -> Vec<String> {
        self.files
            .borrow()
            .keys()
            .filter(|file| file.starts_with(&format!("{directory}/")))
            .cloned()
            .collect()
    }
}

impl Ports for MemoryPorts {
    fn run(&self, _file: &str, _args: &[&str], _cwd: &str) -> Option<String> {
        None
    }

    fn run_in_file(&self, _file: &str, _args: &[&str], _cwd: &str) -> Option<String> {
        None
    }

    fn home_directory(&self) -> String {
        "/home/test".to_owned()
    }

    fn read_range(&self, path: &str, start: u64, length: u64) -> Option<FileRange> {
        self.reads.borrow_mut().push((start, length));
        let files = self.files.borrow();
        let all = files.get(path)?;
        let from = usize::try_from(start).unwrap_or(usize::MAX).min(all.len());
        let to = usize::try_from(start.saturating_add(length))
            .unwrap_or(usize::MAX)
            .min(all.len());
        Some(FileRange {
            size: all.len() as u64,
            bytes: all[from..to].to_vec(),
        })
    }

    fn read_text(&self, path: &str) -> Option<String> {
        self.files
            .borrow()
            .get(path)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }

    fn file_size(&self, path: &str) -> Option<u64> {
        self.files
            .borrow()
            .get(path)
            .map(|bytes| bytes.len() as u64)
    }

    fn list_directory(&self, path: &str) -> Option<Vec<String>> {
        let below = self.beneath(path);
        if below.is_empty() {
            return None;
        }
        let mut names: Vec<String> = below
            .iter()
            .map(|file| {
                file[path.len() + 1..]
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .collect();
        names.dedup();
        Some(names)
    }

    fn write_text(&self, path: &str, text: &str) {
        self.files
            .borrow_mut()
            .insert(path.to_owned(), text.as_bytes().to_vec());
        self.modified
            .borrow_mut()
            .insert(path.to_owned(), self.clock.get());
    }

    fn remove_path(&self, path: &str) {
        self.files
            .borrow_mut()
            .retain(|file, _| file != path && !file.starts_with(&format!("{path}/")));
        self.modified
            .borrow_mut()
            .retain(|file, _| file != path && !file.starts_with(&format!("{path}/")));
    }

    fn state_directory(&self) -> String {
        "/state/test".to_owned()
    }

    fn local_day(&self, now_ms: f64) -> String {
        local_day(now_ms, "UTC").expect("a zone that exists")
    }

    fn absolute_path(&self, path: &str) -> String {
        resolve_path("/work/test", path)
    }

    fn entry_kind(&self, path: &str) -> Option<EntryKind> {
        if self.files.borrow().contains_key(path) {
            Some(EntryKind::File)
        } else if self.beneath(path).is_empty() {
            None
        } else {
            Some(EntryKind::Directory)
        }
    }

    fn real_path(&self, path: &str) -> Option<String> {
        (self.files.borrow().contains_key(path) || !self.beneath(path).is_empty())
            .then(|| path.to_owned())
    }

    fn modified_at_ms(&self, path: &str) -> Option<f64> {
        self.modified.borrow().get(path).copied()
    }
}

const TRANSCRIPT_PATH: &str = "/work/test/transcript.jsonl";

/// The text a case's part writes into a transcript: a line (the newline is added), `raw` text with none, a run of generated lines or a line of `filler` bytes.
fn transcript_text(parts: &Value) -> String {
    let mut text = String::new();
    for part in parts.as_array().into_iter().flatten() {
        if let Some(line) = part.as_str() {
            text.push_str(line);
            text.push('\n');
        } else if let Some(raw) = part["raw"].as_str() {
            text.push_str(raw);
        } else if let Some(filler) = part["filler"].as_u64() {
            text.push_str(&json!({ "type": "user", "message": { "content": "x".repeat(usize::try_from(filler).unwrap_or(0)) } }).to_string());
            text.push('\n');
        } else {
            for record in activity_records(&json!([part])) {
                text.push_str(&record.to_string());
                text.push('\n');
            }
        }
    }
    text
}

/// Reads a transcript through the steps a case describes, as the reader is run at successive refreshes: each step changes the file and reads it, and gives the facts with the ranges the read asked for.
fn read_transcript_script(script: &Value) -> Value {
    let env: std::collections::BTreeMap<String, String> = script["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect();
    let ports = MemoryPorts {
        files: Default::default(),
        modified: Default::default(),
        clock: Default::default(),
        reads: Default::default(),
    };
    let mut text = String::new();
    let mut results = Vec::new();
    for step in script["steps"].as_array().into_iter().flatten() {
        if step.get("replace").is_some() {
            text = transcript_text(&step["replace"]);
        } else if step.get("append").is_some() {
            text.push_str(&transcript_text(&step["append"]));
        }
        if step["missing"].as_bool() == Some(true) {
            ports.files.borrow_mut().remove(TRANSCRIPT_PATH);
        } else {
            ports
                .files
                .borrow_mut()
                .insert(TRANSCRIPT_PATH.to_owned(), text.as_bytes().to_vec());
        }
        ports.reads.borrow_mut().clear();
        ports.clock.set(step["nowMs"].as_f64().unwrap_or(0.0));
        let facts = read_transcript(
            &ports,
            &env,
            TRANSCRIPT_PATH,
            step["nowMs"].as_f64().unwrap_or(0.0),
        );
        let reads: Vec<Value> = ports
            .reads
            .borrow()
            .iter()
            .map(|(start, length)| json!([start, length]))
            .collect();
        results.push(
            json!({ "reads": reads, "facts": facts.map_or(Value::Null, |facts| facts.to_json()) }),
        );
    }
    Value::Array(results)
}

/// `path` resolved against `base` as `path.resolve` resolves it: an absolute path is only normalised, `.` and empty segments are dropped and `..` takes the segment before it.
fn resolve_path(base: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{base}/{path}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Runs the steps a case describes against an in-memory file tree whose files are stamped with the time of the step that wrote them, and gives for each the frame drawn and the files kept.
fn context_frame_script(script: &Value) -> Value {
    let ports = MemoryPorts {
        files: Default::default(),
        modified: Default::default(),
        clock: Default::default(),
        reads: Default::default(),
    };
    for seed in script["seeds"].as_array().into_iter().flatten() {
        let start = seed["startMs"].as_f64().unwrap_or(0.0);
        for at in 0..seed["count"].as_u64().unwrap_or(0) {
            let file = format!("/state/test/session/context-seed{at:04}.json");
            ports
                .files
                .borrow_mut()
                .insert(file.clone(), b"{}".to_vec());
            ports.modified.borrow_mut().insert(file, start + at as f64);
        }
    }
    let mut results = Vec::new();
    for step in script["steps"].as_array().into_iter().flatten() {
        let now = step["nowMs"].as_f64().unwrap_or(0.0);
        ports.clock.set(now);
        let payload = parse_client_payload(&json!({ "context_window": step["frame"] }));
        let compaction = || {
            let found = step.get("compaction")?;
            Some(agent_shim_core::session::Compaction {
                at_ms: found.get("atMs")?.as_f64()?,
                post_tokens: found.get("postTokens").and_then(Value::as_f64),
            })
        };
        let drawn = context_frame_of(
            &ports,
            step["transcriptPath"].as_str(),
            payload.get("context_window"),
            step["drawsPercent"].as_bool() == Some(true),
            now,
            compaction,
        );
        let files: Vec<Value> = ports
            .files
            .borrow()
            .iter()
            .filter(|(file, _)| !file.contains("context-seed"))
            .map(|(file, bytes)| {
                json!([
                    short_digest_name(file),
                    serde_json::from_slice::<Value>(bytes).unwrap_or(Value::Null)
                ])
            })
            .collect();
        let seeded = ports
            .files
            .borrow()
            .keys()
            .filter(|file| file.contains("context-seed"))
            .count();
        results.push(
            json!({ "drawn": drawn.unwrap_or(Value::Null), "files": files, "seeded": seeded }),
        );
    }
    Value::Array(results)
}

/// A cache file's path with the 64 hexadecimal digits of the digest in its name cut to the first eight, so that a case names a file without holding something that looks like an identifier.
fn short_digest_name(file: &str) -> String {
    match file
        .strip_suffix(".json")
        .and_then(|stem| stem.rsplit_once('-'))
    {
        Some((head, digest))
            if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            format!("{head}-{}.json", &digest[..8])
        }
        _ => file.to_owned(),
    }
}

/// Runs the ledger's steps against an in-memory state directory in the zone the case names, and gives the day's spend and the files left after each.
fn daily_ledger_script(script: &Value) -> Value {
    let zone = script["timeZone"].as_str().unwrap_or("UTC").to_owned();
    let ports = ZonedPorts {
        memory: MemoryPorts {
            files: Default::default(),
            modified: Default::default(),
            clock: Default::default(),
            reads: Default::default(),
        },
        zone,
    };
    for (file, contents) in script["files"].as_object().into_iter().flatten() {
        ports.memory.files.borrow_mut().insert(
            file.clone(),
            contents.as_str().unwrap_or("").as_bytes().to_vec(),
        );
    }
    let mut results = Vec::new();
    for step in script["steps"].as_array().into_iter().flatten() {
        let now = step["nowMs"].as_f64().unwrap_or(0.0);
        ports.memory.clock.set(now);
        let cost = step.get("cost").and_then(|cost| {
            Some(agent_shim_core::daily_ledger::DailyCost {
                usd: cost["usd"].as_f64()?,
                source: if cost["source"].as_str() == Some("native") {
                    agent_shim_core::daily_ledger::CostSource::Native
                } else {
                    agent_shim_core::daily_ledger::CostSource::Estimate
                },
            })
        });
        let spend = agent_shim_core::daily_ledger::record_daily_spend(
            &ports,
            now,
            &ports.local_day(now),
            step["sessionId"].as_str(),
            cost,
        );
        let files: Vec<Value> = ports
            .memory
            .files
            .borrow()
            .iter()
            .map(|(file, bytes)| json!([file, String::from_utf8_lossy(bytes)]))
            .collect();
        results.push(
            json!({ "spend": spend.map_or(Value::Null, |spend| json!(spend)), "files": files }),
        );
    }
    Value::Array(results)
}

/// The in-memory ports with the state directory the ledger's cases use and a zone to tell the day in.
struct ZonedPorts {
    memory: MemoryPorts,
    zone: String,
}

impl Ports for ZonedPorts {
    fn run(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        self.memory.run(file, args, cwd)
    }

    fn run_in_file(&self, file: &str, args: &[&str], cwd: &str) -> Option<String> {
        self.memory.run_in_file(file, args, cwd)
    }

    fn home_directory(&self) -> String {
        self.memory.home_directory()
    }

    fn read_range(&self, path: &str, start: u64, length: u64) -> Option<FileRange> {
        self.memory.read_range(path, start, length)
    }

    fn read_text(&self, path: &str) -> Option<String> {
        self.memory.read_text(path)
    }

    fn file_size(&self, path: &str) -> Option<u64> {
        self.memory.file_size(path)
    }

    fn list_directory(&self, path: &str) -> Option<Vec<String>> {
        self.memory.list_directory(path)
    }

    fn write_text(&self, path: &str, text: &str) {
        self.memory.write_text(path, text);
    }

    fn remove_path(&self, path: &str) {
        self.memory.remove_path(path);
    }

    fn state_directory(&self) -> String {
        "/srv/state".to_owned()
    }

    fn absolute_path(&self, path: &str) -> String {
        self.memory.absolute_path(path)
    }

    fn local_day(&self, now_ms: f64) -> String {
        local_day(now_ms, &self.zone).expect("a zone that exists")
    }

    fn entry_kind(&self, path: &str) -> Option<EntryKind> {
        self.memory.entry_kind(path)
    }

    fn real_path(&self, path: &str) -> Option<String> {
        self.memory.real_path(path)
    }

    fn modified_at_ms(&self, path: &str) -> Option<f64> {
        self.memory.modified_at_ms(path)
    }
}

/// Runs the steps a case describes against an in-memory state directory: each step may rewrite the transcript, and gives the speed drawn and the files kept.
fn speed_script(script: &Value) -> Value {
    let ports = MemoryPorts {
        files: Default::default(),
        modified: Default::default(),
        clock: Default::default(),
        reads: Default::default(),
    };
    for (file, contents) in script["transcripts"].as_object().into_iter().flatten() {
        ports.files.borrow_mut().insert(
            file.clone(),
            contents.as_str().unwrap_or("").as_bytes().to_vec(),
        );
    }
    let settings = resolve_statusline(None).expect("the defaults resolve");
    let env = std::collections::BTreeMap::new();
    let no_clock = |_: f64, _: f64, _: bool, _: &str| String::new();
    let mut results = Vec::new();
    for step in script["steps"].as_array().into_iter().flatten() {
        let now = step["nowMs"].as_f64().unwrap_or(0.0);
        ports.clock.set(now);
        if let (Some(path), Some(contents)) =
            (step["transcriptPath"].as_str(), step["transcript"].as_str())
        {
            ports
                .files
                .borrow_mut()
                .insert(path.to_owned(), contents.as_bytes().to_vec());
        }
        let mut raw = serde_json::Map::new();
        if let Some(path) = step["transcriptPath"].as_str() {
            raw.insert("transcript_path".to_owned(), json!(path));
        }
        raw.insert("context_window".to_owned(), step["frame"].clone());
        let payload = parse_client_payload(&Value::Object(raw));
        let summary = Value::Null;
        let context = Context {
            summary: &summary,
            payload: &payload,
            settings: &settings,
            colour_enabled: false,
            env: &env,
            served_model: None,
            advisor_model: None,
            now_ms: now,
            wall_clock: &no_clock,
            terminal_width: 120,
            ports: &ports,
            vcs: Default::default(),
            frame: Default::default(),
            width: 120,
            transcript: None,
            memory_use: None,
        };
        let segment = speed_segment(&context);
        let files: Vec<Value> = ports
            .files
            .borrow()
            .iter()
            .filter(|(file, _)| file.starts_with("/state/test/"))
            .map(|(file, bytes)| {
                json!([
                    short_digest_name(file),
                    serde_json::from_slice::<Value>(bytes).unwrap_or(Value::Null)
                ])
            })
            .collect();
        results
            .push(json!({ "segment": segment.map_or(Value::Null, Value::String), "files": files }));
    }
    Value::Array(results)
}
