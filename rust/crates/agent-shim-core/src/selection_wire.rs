//! The selection engine's functions as JSON in and JSON out: the one place the arguments a caller passes (a mode name, the candidates and their capabilities, a quota and an observation) are read into the engine's types and its answer written back, so a host binding and the conformance harness read them the same way.

use serde_json::{Value, json};

/// A function of the selection engine called by name with JSON arguments, or `None` when the name is not one of its functions or an argument is malformed.
#[must_use]
pub fn call(name: &str, args: &[Value]) -> Option<Value> {
    match name {
        "selectMember" => {
            let mode = crate::selection::Mode::named(args.first()?.as_str()?)?;
            let candidates: Vec<crate::selection::Evaluated> = args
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
                    Some(crate::selection::RequestNeeds {
                        has_image: needs.get("hasImage")?.as_bool()?,
                        has_tools: needs.get("hasTools")?.as_bool()?,
                        thinking: needs.get("thinking")?.as_bool()?,
                        context_tokens: needs.get("contextTokens")?.as_f64()?,
                    })
                })
                .transpose_option()?;
            Some(crate::selection::select_member(mode, &candidates, rotation, needs).to_json())
        }
        "candidateOf" => {
            let facts = args.get(2)?;
            let quota: Vec<(String, crate::selection::WindowFacts)> = facts
                .get("quota")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, window)| {
                    Some((
                        name.clone(),
                        crate::selection::WindowFacts {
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
            let facts = crate::selection::CandidateFacts {
                quota,
                observation: observation.transpose_option()?,
                price: price.transpose_option()?,
            };
            Some(
                crate::selection::candidate_of(
                    args.first()?.as_str()?,
                    args.get(1)?.as_f64()?,
                    &facts,
                    args.get(3)?.as_bool()?,
                )
                .to_json(),
            )
        }
        "observationOf" => {
            let records: Vec<crate::selection::ObservedRecord> = args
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
                    Some(crate::selection::ObservedRecord {
                        completed: record.get("outcome")?.as_str()? == "completed",
                        latency_ms: record.get("latencyMs")?.as_f64()?,
                        tokens,
                    })
                })
                .collect::<Option<_>>()?;
            Some(crate::selection::observation_of(&records).to_json())
        }
        "blendedPricePerMTok" => {
            let prices = args.first()?;
            let mix = args.get(1)?;
            let blended = crate::selection::blended_price_per_m_tok(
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
        _ => None,
    }
}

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
fn observation_of_value(value: &Value) -> Option<crate::selection::Observation> {
    let mix = value.get("tokenMix").map(|mix| {
        Some((
            mix.get("input")?.as_f64()?,
            mix.get("output")?.as_f64()?,
            mix.get("cacheRead")?.as_f64()?,
        ))
    });
    Some(crate::selection::Observation {
        latency_ms: value.get("latencyMs").and_then(Value::as_f64),
        success_rate: value.get("successRate").and_then(Value::as_f64),
        token_mix: mix.transpose_option()?,
    })
}

/// A candidate and its capabilities as a case gives them.
fn evaluated_candidate(value: &Value) -> Option<crate::selection::Evaluated> {
    let candidate = value.get("candidate")?;
    let capabilities = value.get("capabilities")?;
    let number = |name: &str| candidate.get(name).and_then(Value::as_f64);
    Some(crate::selection::Evaluated {
        candidate: crate::selection::Candidate {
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
        capabilities: crate::selection::Capabilities {
            vision: capabilities.get("vision")?.as_bool()?,
            tools: capabilities.get("tools")?.as_bool()?,
            thinking: capabilities.get("thinking")?.as_bool()?,
        },
    })
}
