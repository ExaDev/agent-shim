//! Remote Control `AskUserQuestion` parsing, choice validation, and answer resolution
//! matching `src/frontdoor/rcQuestions.ts`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Tool name carried by `can_use_tool` when asking structured questions.
pub const RC_QUESTION_TOOL_NAME: &str = "AskUserQuestion";
/// Maximum number of questions accepted in a single `AskUserQuestion` request.
pub const RC_QUESTIONS_MAX: usize = 16;
/// Maximum number of options accepted per question.
pub const RC_QUESTION_OPTIONS_MAX: usize = 16;
/// Maximum UTF-16 code units allowed in any displayed question/header/option/answer field.
pub const RC_QUESTION_FIELD_MAX_CHARS: usize = 1024;

/// One selectable option attached to an [`RcPendingQuestion`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcQuestionOption {
    pub label: String,
    pub description: Option<String>,
}

impl RcQuestionOption {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("label".to_owned(), Value::String(self.label.clone()));
        if let Some(ref desc) = self.description {
            obj.insert("description".to_owned(), Value::String(desc.clone()));
        }
        Value::Object(obj)
    }
}

/// One structured question surfaced by an `AskUserQuestion` `control_request`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcPendingQuestion {
    pub question: String,
    pub header: Option<String>,
    pub options: Vec<RcQuestionOption>,
    pub multi_select: bool,
}

impl RcPendingQuestion {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("question".to_owned(), Value::String(self.question.clone()));
        if let Some(ref h) = self.header {
            obj.insert("header".to_owned(), Value::String(h.clone()));
        }
        obj.insert(
            "options".to_owned(),
            Value::Array(self.options.iter().map(RcQuestionOption::to_json).collect()),
        );
        obj.insert("multiSelect".to_owned(), Value::Bool(self.multi_select));
        Value::Object(obj)
    }
}

/// One choice supplied by an operator answering an `AskUserQuestion` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcQuestionSelection {
    /// Label matching one of the offered options (exact or unique case-insensitive match).
    Label(String),
    /// One-based index into the question's `options` array.
    Index(usize),
    /// Free-text custom answer (`{"text": "..."}`).
    Text(String),
}

/// Result of extracting structured questions from a tool permission request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcQuestionParse {
    /// Not an `AskUserQuestion` request.
    NotAskUserQuestion,
    /// Validated questions extracted from `AskUserQuestion` input.
    Questions(Vec<RcPendingQuestion>),
    /// Malformed or over-limit `AskUserQuestion` input (`unanswerable` reason).
    Invalid(String),
}

#[must_use]
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn json_quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}"))
}

fn parse_option(val: &Value) -> Result<RcQuestionOption, String> {
    let Some(obj) = val.as_object() else {
        return Err("an option names no label".to_owned());
    };
    let Some(label) = obj
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err("an option names no label".to_owned());
    };
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if utf16_len(label) > RC_QUESTION_FIELD_MAX_CHARS
        || description
            .as_deref()
            .is_some_and(|d| utf16_len(d) > RC_QUESTION_FIELD_MAX_CHARS)
    {
        return Err(format!(
            "an option is past {RC_QUESTION_FIELD_MAX_CHARS} characters"
        ));
    }
    Ok(RcQuestionOption {
        label: label.to_owned(),
        description,
    })
}

fn parse_question(val: &Value) -> Result<RcPendingQuestion, String> {
    let Some(obj) = val.as_object() else {
        return Err("a question has no text or no options".to_owned());
    };
    let Some(question) = obj
        .get("question")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err("a question has no text or no options".to_owned());
    };
    let Some(raw_opts) = obj
        .get("options")
        .and_then(Value::as_array)
        .filter(|opts| !opts.is_empty())
    else {
        return Err("a question has no text or no options".to_owned());
    };
    if raw_opts.len() > RC_QUESTION_OPTIONS_MAX {
        return Err(format!(
            "a question has more than {RC_QUESTION_OPTIONS_MAX} options"
        ));
    }
    let mut options = Vec::with_capacity(raw_opts.len());
    for candidate in raw_opts {
        let option = parse_option(candidate)?;
        if options
            .iter()
            .any(|existing: &RcQuestionOption| existing.label == option.label)
        {
            return Err(format!(
                "a question lists the option {} twice",
                json_quoted(&option.label)
            ));
        }
        options.push(option);
    }
    let header = obj
        .get("header")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if utf16_len(question) > RC_QUESTION_FIELD_MAX_CHARS
        || header
            .as_deref()
            .is_some_and(|h| utf16_len(h) > RC_QUESTION_FIELD_MAX_CHARS)
    {
        return Err(format!(
            "a question is past {RC_QUESTION_FIELD_MAX_CHARS} characters"
        ));
    }
    Ok(RcPendingQuestion {
        question: question.to_owned(),
        header,
        options,
        multi_select: obj.get("multiSelect") == Some(&Value::Bool(true)),
    })
}

/// Extracts and validates structured questions when `tool_name == "AskUserQuestion"`.
#[must_use]
pub fn rc_questions_of_tool_request(tool_name: &str, input: Option<&Value>) -> RcQuestionParse {
    if tool_name != RC_QUESTION_TOOL_NAME {
        return RcQuestionParse::NotAskUserQuestion;
    }
    let Some(obj) = input.and_then(Value::as_object) else {
        return RcQuestionParse::Invalid("the request names no questions".to_owned());
    };
    let Some(raw_questions) = obj
        .get("questions")
        .and_then(Value::as_array)
        .filter(|qs| !qs.is_empty())
    else {
        return RcQuestionParse::Invalid("the request names no questions".to_owned());
    };
    if raw_questions.len() > RC_QUESTIONS_MAX {
        return RcQuestionParse::Invalid(format!(
            "the request asks more than {RC_QUESTIONS_MAX} questions"
        ));
    }

    let mut questions: Vec<RcPendingQuestion> = Vec::with_capacity(raw_questions.len());
    for candidate in raw_questions {
        let parsed = match parse_question(candidate) {
            Ok(q) => q,
            Err(reason) => return RcQuestionParse::Invalid(reason),
        };
        if questions
            .iter()
            .any(|existing| existing.question == parsed.question)
        {
            return RcQuestionParse::Invalid(format!(
                "the request asks {} twice",
                json_quoted(&parsed.question)
            ));
        }
        questions.push(parsed);
    }
    RcQuestionParse::Questions(questions)
}

/// Parses raw operator `choices` (`string | number>=1 | {"text": string}` lists, one list per question).
///
/// # Errors
///
/// Returns a descriptive error matching `parseRcQuestionChoices` when the structure or elements are invalid.
pub fn parse_rc_question_choices(val: &Value) -> Result<Vec<Vec<RcQuestionSelection>>, String> {
    let err_msg = "choices must be one non-empty list per question of selections, each an option label, a one-based option number or {\"text\": ...}";
    let Some(outer) = val.as_array() else {
        return Err(err_msg.to_owned());
    };
    if outer.is_empty() {
        return Err(err_msg.to_owned());
    }
    let mut parsed_questions = Vec::with_capacity(outer.len());
    for question_sel in outer {
        let Some(inner) = question_sel.as_array() else {
            return Err(err_msg.to_owned());
        };
        if inner.is_empty() {
            return Err(err_msg.to_owned());
        }
        let mut parsed_selections = Vec::with_capacity(inner.len());
        for sel in inner {
            match sel {
                Value::String(s) if !s.trim().is_empty() => {
                    if utf16_len(s) > RC_QUESTION_FIELD_MAX_CHARS {
                        return Err(format!(
                            "choice label exceeds {RC_QUESTION_FIELD_MAX_CHARS} characters"
                        ));
                    }
                    parsed_selections.push(RcQuestionSelection::Label(s.clone()));
                }
                Value::Number(n) => {
                    let Some(idx_u64) = n.as_u64().filter(|&v| v >= 1) else {
                        return Err(err_msg.to_owned());
                    };
                    let Ok(idx) = usize::try_from(idx_u64) else {
                        return Err(err_msg.to_owned());
                    };
                    parsed_selections.push(RcQuestionSelection::Index(idx));
                }
                Value::Object(obj) if obj.len() == 1 => {
                    let Some(text) = obj.get("text").and_then(Value::as_str) else {
                        return Err(err_msg.to_owned());
                    };
                    if text.trim().is_empty() {
                        return Err(err_msg.to_owned());
                    }
                    if utf16_len(text) > RC_QUESTION_FIELD_MAX_CHARS {
                        return Err(format!(
                            "custom answer text exceeds {RC_QUESTION_FIELD_MAX_CHARS} characters"
                        ));
                    }
                    parsed_selections.push(RcQuestionSelection::Text(text.to_owned()));
                }
                _ => return Err(err_msg.to_owned()),
            }
        }
        parsed_questions.push(parsed_selections);
    }
    Ok(parsed_questions)
}

fn resolve_selection(
    question: &RcPendingQuestion,
    question_number: usize,
    selection: &RcQuestionSelection,
) -> Result<String, String> {
    match selection {
        RcQuestionSelection::Index(one_based) => one_based
            .checked_sub(1)
            .and_then(|zero_based| question.options.get(zero_based))
            .map(|opt| opt.label.clone())
            .ok_or_else(|| {
                format!(
                    "question {question_number} has no option {one_based}: its options are numbered 1 to {}",
                    question.options.len()
                )
            }),
        RcQuestionSelection::Text(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(format!(
                    "question {question_number}'s free-text answer is empty"
                ))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        RcQuestionSelection::Label(label) => {
            if let Some(exact) = question.options.iter().find(|opt| opt.label == *label) {
                return Ok(exact.label.clone());
            }
            let lower = label.to_lowercase();
            let folded: Vec<&RcQuestionOption> = question
                .options
                .iter()
                .filter(|opt| opt.label.to_lowercase() == lower)
                .collect();
            if let [only] = folded.as_slice() {
                return Ok(only.label.clone());
            }
            let offered: Vec<String> = question
                .options
                .iter()
                .map(|o| json_quoted(&o.label))
                .collect();
            Err(format!(
                "question {question_number} has no option labelled {}: its options are {}",
                json_quoted(label),
                offered.join(", ")
            ))
        }
    }
}

/// Validates and maps operator `choices` onto the `AskUserQuestion` `answers` map
/// (`question -> selected labels / custom text joined by ", "`).
///
/// # Errors
///
/// Returns an error if choice count mismatches `questions`, a single-select question has multiple
/// selections, a selection appears twice, an index is out of range, or a label does not uniquely
/// match any option.
pub fn resolve_rc_question_answers(
    questions: &[RcPendingQuestion],
    choices: &[Vec<RcQuestionSelection>],
) -> Result<BTreeMap<String, String>, String> {
    if choices.len() != questions.len() {
        return Err(format!(
            "the request asks {} question(s), so the answer must choose for each of them in order, but it chose for {}",
            questions.len(),
            choices.len()
        ));
    }

    let mut answers = BTreeMap::new();
    for (index, question) in questions.iter().enumerate() {
        let question_number = index + 1;
        let selections = &choices[index];
        if selections.is_empty() {
            return Err(format!("question {question_number} has no selection"));
        }
        if !question.multi_select && selections.len() > 1 {
            return Err(format!(
                "question {question_number} takes one option, but {} were chosen",
                selections.len()
            ));
        }
        let mut texts: Vec<String> = Vec::with_capacity(selections.len());
        for selection in selections {
            let resolved = resolve_selection(question, question_number, selection)?;
            if texts.iter().any(|existing| existing == &resolved) {
                return Err(format!(
                    "question {question_number} chose {} twice",
                    json_quoted(&resolved)
                ));
            }
            texts.push(resolved);
        }
        answers.insert(question.question.clone(), texts.join(", "));
    }
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_valid_ask_user_question_and_rejects_duplicates_and_bounds() {
        assert_eq!(
            rc_questions_of_tool_request("Bash", Some(&json!({"command": "ls"}))),
            RcQuestionParse::NotAskUserQuestion
        );

        let valid = json!({
            "questions": [
                {
                    "question": "Pick style",
                    "header": "Style",
                    "multiSelect": false,
                    "options": [
                        {"label": "A", "description": "Option A"},
                        {"label": "B"}
                    ]
                },
                {
                    "question": "Features",
                    "multiSelect": true,
                    "options": [
                        {"label": "Fast"},
                        {"label": "Safe"}
                    ]
                }
            ]
        });
        let RcQuestionParse::Questions(qs) =
            rc_questions_of_tool_request("AskUserQuestion", Some(&valid))
        else {
            panic!("expected questions");
        };
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].header.as_deref(), Some("Style"));
        assert!(!qs[0].multi_select);
        assert!(qs[1].multi_select);

        let too_long = "x".repeat(RC_QUESTION_FIELD_MAX_CHARS + 1);
        let invalid_len = json!({
            "questions": [{
                "question": too_long,
                "options": [{"label": "A"}]
            }]
        });
        assert!(matches!(
            rc_questions_of_tool_request("AskUserQuestion", Some(&invalid_len)),
            RcQuestionParse::Invalid(msg) if msg.contains("1024")
        ));

        let dup_q = json!({
            "questions": [
                {"question": "Same", "options": [{"label": "A"}]},
                {"question": "Same", "options": [{"label": "B"}]}
            ]
        });
        assert!(matches!(
            rc_questions_of_tool_request("AskUserQuestion", Some(&dup_q)),
            RcQuestionParse::Invalid(msg) if msg.contains("twice")
        ));

        let dup_opt = json!({
            "questions": [
                {"question": "Q1", "options": [{"label": "A"}, {"label": "A"}]}
            ]
        });
        assert!(matches!(
            rc_questions_of_tool_request("AskUserQuestion", Some(&dup_opt)),
            RcQuestionParse::Invalid(msg) if msg.contains("lists the option") && msg.contains("twice")
        ));

        let over_16: Vec<Value> = (0..=RC_QUESTIONS_MAX)
            .map(|i| json!({"question": format!("Q{i}"), "options": [{"label": "A"}]}))
            .collect();
        assert!(matches!(
            rc_questions_of_tool_request("AskUserQuestion", Some(&json!({"questions": over_16}))),
            RcQuestionParse::Invalid(msg) if msg.contains("more than 16")
        ));
    }

    #[test]
    fn resolves_case_insensitive_trims_free_text_and_rejects_duplicate_choices() {
        let RcQuestionParse::Questions(qs) = rc_questions_of_tool_request(
            "AskUserQuestion",
            Some(&json!({
                "questions": [
                    {
                        "question": "Runtime?",
                        "multiSelect": false,
                        "options": [{"label": "Rust"}, {"label": "Go"}]
                    },
                    {
                        "question": "Targets?",
                        "multiSelect": true,
                        "options": [{"label": "Linux"}, {"label": "macOS"}, {"label": "linux-arm"}]
                    },
                    {
                        "question": "Ambiguous?",
                        "multiSelect": false,
                        "options": [{"label": "Foo"}, {"label": "foo"}]
                    }
                ]
            })),
        ) else {
            panic!("expected questions");
        };

        // Case-insensitive match ("rust" -> "Rust"), custom text trimmed, exact ambiguous match.
        let choices = parse_rc_question_choices(&json!([
            ["rust"],
            ["macOS", {"text": "  FreeBSD  "}],
            ["Foo"]
        ]))
        .expect("valid choices");
        let answers = resolve_rc_question_answers(&qs, &choices).expect("resolved");
        assert_eq!(answers.get("Runtime?").map(String::as_str), Some("Rust"));
        assert_eq!(
            answers.get("Targets?").map(String::as_str),
            Some("macOS, FreeBSD")
        );
        assert_eq!(answers.get("Ambiguous?").map(String::as_str), Some("Foo"));

        // Duplicate selection in multi-select is rejected rather than deduplicated.
        let dup_choice = parse_rc_question_choices(&json!([[1], [2, "macOS"], [1]])).unwrap();
        let dup_err = resolve_rc_question_answers(&qs, &dup_choice).unwrap_err();
        assert!(dup_err.contains("chose \"macOS\" twice"));

        // Ambiguous case-insensitive label ("FOO" when both "Foo" and "foo" exist) is rejected.
        let ambig = parse_rc_question_choices(&json!([[1], [1], ["FOO"]])).unwrap();
        let ambig_err = resolve_rc_question_answers(&qs, &ambig).unwrap_err();
        assert!(ambig_err.contains("no option labelled"));

        // Multiple choices for single-select rejected with "takes one option".
        let bad_multi = parse_rc_question_choices(&json!([[1, 2], [1], [1]])).unwrap();
        assert!(
            resolve_rc_question_answers(&qs, &bad_multi)
                .unwrap_err()
                .contains("takes one option")
        );
    }
}
