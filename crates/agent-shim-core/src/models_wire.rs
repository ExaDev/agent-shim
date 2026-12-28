//! The model-name functions (identity and relation, tiers, families) as JSON in and JSON out: the one place the arguments a caller passes are read into the engine's types and its answer written back, so a host binding and the conformance harness read them the same way.

use serde_json::{Value, json};

/// A model-name function called by name with JSON arguments, or `None` when the name is not one of them or an argument is malformed.
#[must_use]
pub fn call(name: &str, args: &[Value]) -> Option<Value> {
    match name {
        "familyKeyOf" => Some(json!(crate::families::family_key_of(
            args.first()?.as_str()?
        ))),
        "buildFamilies" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            Some(Value::Array(
                crate::families::build_families(&refs, &assertions, &settings)
                    .iter()
                    .map(crate::families::Family::to_json)
                    .collect(),
            ))
        }
        "familyRefsNamed" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = crate::families::build_families(&refs, &assertions, &settings);
            Some(
                crate::families::family_named(&families, args.get(2)?.as_str()?)
                    .map_or(Value::Null, |family| json!(family.refs)),
            )
        }
        "sharedFamilyKeys" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = crate::families::build_families(&refs, &assertions, &settings);
            Some(json!(
                crate::families::shared_families(&families)
                    .iter()
                    .map(|family| family.key.clone())
                    .collect::<Vec<_>>()
            ))
        }
        "expandFamilyMembers" => {
            let (refs, assertions, settings) = family_inputs(args.get(1)?, args.get(2)?)?;
            let families = crate::families::build_families(&refs, &assertions, &settings);
            let members: Vec<String> = string_list(args.first()?)?;
            Some(json!(crate::families::expand_family_members(
                &members, &families
            )))
        }
        "familyKeyOfRef" => {
            let (refs, assertions, settings) = family_inputs(args.first()?, args.get(1)?)?;
            let families = crate::families::build_families(&refs, &assertions, &settings);
            Some(
                crate::families::family_of_ref(&families, args.get(2)?.as_str()?)
                    .map_or(Value::Null, |family| json!(family.key)),
            )
        }
        "familyCapabilities" => {
            let (vision, tools, thinking) = crate::families::family_capabilities(args.first()?);
            Some(json!({ "vision": vision, "tools": tools, "thinking": thinking }))
        }
        "familyMode" => Some(json!(crate::families::family_mode(args.first()?))),
        "accountRefsOf" => {
            let (_, assertions, settings) = family_inputs(&json!([]), args.first()?)?;
            Some(json!(crate::families::account_refs_of(
                &assertions.same,
                &settings
            )))
        }
        "modelIdentity" => {
            let identity = crate::models::model_identity(args.first()?.as_str()?);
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
            crate::models::relate_models(args.first()?.as_str()?, args.get(1)?.as_str()?).word()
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
                crate::models::relate_with_assertions(
                    args.first()?.as_str()?,
                    args.get(1)?.as_str()?,
                    &crate::models::IdentityAssertions { same, distinct },
                )
                .word()
            ))
        }
        "withoutContextMarker" => Some(json!(crate::models::without_context_marker(
            args.first()?.as_str()?
        ))),
        "namesAModel" => Some(json!(crate::models::names_a_model(args.first()?.as_str()?))),
        "claudeTierOf" => Some(
            crate::models::claude_tier_of(args.first()?.as_str()?)
                .map_or(Value::Null, |tier| json!(tier)),
        ),
        "claudeNameTier" => Some(
            crate::models::claude_name_tier(args.first()?.as_str()?)
                .map_or(Value::Null, |tier| json!(tier)),
        ),
        "isBareClaudeName" => Some(json!(crate::models::is_bare_claude_name(
            args.first()?.as_str()?
        ))),
        "tierEnvVariable" => Some(
            crate::models::tier_env_variable(args.first()?.as_str()?)
                .map_or(Value::Null, |name| json!(name)),
        ),
        _ => None,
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
    crate::models::IdentityAssertions,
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
        crate::models::IdentityAssertions { same, distinct },
        settings,
    ))
}
