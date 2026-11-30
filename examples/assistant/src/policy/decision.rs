use regorus::Value;

use std::collections::{BTreeMap, BTreeSet};

use super::{Decision, Event, Label, State};

pub(super) fn evaluate(state: &mut State, event: &Event) -> Result<Decision, String> {
    let input = serde_json::json!({
        "event": event.json(),
        "label": state.label().json(),
        "approved": state.approved,
        "refused": state.refused,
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
    let reasons = value
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "policy decision has no reasons".to_owned())?
        .iter()
        .map(|reason| {
            reason
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "policy reason is not text".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Decision {
        verdict: text("verdict")?,
        reasons,
        effect: text("effect")?,
        consent: strings(&value, "consent")?,
        remember: value
            .get("remember")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| "policy decision has no remember flag".to_owned())?,
    })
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
    value
        .get(name)
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("policy label has no {name}"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("policy label {name} is not text"))
        })
        .collect()
}
