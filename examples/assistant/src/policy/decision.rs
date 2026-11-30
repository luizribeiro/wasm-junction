use regorus::Value;

use std::collections::{BTreeMap, BTreeSet};

use super::{Decision, Event, Grant, Label, Question, State};

pub(super) fn evaluate(
    state: &mut State,
    event: &Event,
    approved_once: &[Question],
) -> Result<Decision, String> {
    let input = serde_json::json!({
        "event": event.json(),
        "label": state.label().json(),
        "grants": state.grants.iter().map(Grant::json).collect::<Vec<_>>(),
        "approved_once": approved_once.iter().map(Question::json).collect::<Vec<_>>(),
        "refused": state.refused.iter().map(Question::json).collect::<Vec<_>>(),
        "user_messages": state.user_messages,
    });
    let value = evaluate_rule(state, &input, "decision")?;
    let text = |name: &str| {
        value
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("policy decision has no {name}"))
    };
    Ok(Decision {
        verdict: text("verdict")?,
        reasons: texts(&value, "reasons")?,
        effect: text("effect")?,
        questions: items(&value, "questions")?
            .iter()
            .map(question)
            .collect::<Result<_, _>>()?,
    })
}

fn question(value: &serde_json::Value) -> Result<Question, String> {
    let text = |name: &str| {
        value
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("policy question has no {name}"))
    };
    match text("kind")?.as_str() {
        "release" => Ok(Question::Release {
            tag: text("tag")?,
            host: text("host")?,
            remember: value
                .get("remember")
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(|| "policy question has no remember flag".to_owned())?,
        }),
        "act" => Ok(Question::Act {
            tool: text("tool")?,
            arguments: texts(value, "arguments")?,
            sources: texts(value, "sources")?,
        }),
        kind => Err(format!("policy asked an unknown kind of question: {kind}")),
    }
}

pub(super) fn recorded(
    state: &mut State,
    event: &Event,
) -> Result<(Label, BTreeMap<String, Label>), String> {
    let input = serde_json::json!({
        "event": event.json(),
        "label": state.label().json(),
        "drafts": state
            .drafts
            .iter()
            .map(|(path, label)| (path.clone(), label.json()))
            .collect::<serde_json::Map<_, _>>(),
    });
    let recorded = evaluate_rule(state, &input, "recorded")?;
    let incoming = label(
        recorded
            .get("incoming")
            .ok_or_else(|| "policy recorded nothing incoming".to_owned())?,
    )?;
    let drafts = recorded
        .get("drafts")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "policy recorded no drafts".to_owned())?
        .iter()
        .map(|(path, written)| Ok((path.clone(), label(written)?)))
        .collect::<Result<_, String>>()?;
    Ok((incoming, drafts))
}

fn label(value: &serde_json::Value) -> Result<Label, String> {
    Ok(Label {
        private: strings(value, "private")?,
        untrusted: strings(value, "untrusted")?,
    })
}

fn evaluate_rule(
    state: &mut State,
    input: &serde_json::Value,
    rule: &str,
) -> Result<serde_json::Value, String> {
    state
        .engine
        .set_input(Value::from_json_str(&input.to_string()).map_err(|error| error.to_string())?);
    let value = state
        .engine
        .eval_rule(format!("data.assistant.{rule}"))
        .map_err(|error| error.to_string())?;
    serde_json::from_str(&value.to_json_str().map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())
}

fn strings(value: &serde_json::Value, name: &str) -> Result<BTreeSet<String>, String> {
    Ok(texts(value, name)?.into_iter().collect())
}

fn texts(value: &serde_json::Value, name: &str) -> Result<Vec<String>, String> {
    items(value, name)?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("policy {name} are not text"))
        })
        .collect()
}

fn items<'a>(
    value: &'a serde_json::Value,
    name: &str,
) -> Result<&'a Vec<serde_json::Value>, String> {
    value
        .get(name)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("policy result has no {name}"))
}
