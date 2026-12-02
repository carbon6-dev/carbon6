//! Optional wording-only pass for session questions. The model has no tools,
//! and its output cannot supply or change an answer, deadline or action.

use c6_api as api;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

use crate::HeadState;

const PROMPT: &str = "decision.rewrite";
const ROUTE: &str = "task:decision";
pub(crate) const SETTING: &str = "decision_clarity";
const MAX_INPUT_BYTES: usize = 24_000;
const TIMEOUT: Duration = Duration::from_secs(12);

fn dense(p: &api::DecisionPresentation) -> bool {
    // The tool's deterministic preview already flags abbreviated identifiers
    // or overflow. Also catch direct session calls that bypass that preview.
    p.rewritten
        || p.question.chars().count() > 140
        || p.question.trim().lines().count() > 1
        || p.situation.chars().count() > 600
        || p.impact.chars().count() > 240
        || [&p.question, &p.situation, &p.impact].iter().any(|s| s.contains("```"))
        || [&p.question, &p.situation].iter().any(|s| s.split_whitespace().any(internal_identifier))
}

fn internal_identifier(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '#' | '/' | '.'));
    (word.len() >= 16 && word.bytes().all(|b| b.is_ascii_hexdigit()))
        || word.strip_prefix('#').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        || word.rsplit_once('-').is_some_and(|(prefix, number)| {
            !prefix.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_uppercase() || b == b'-')
                && !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
        })
}

pub(crate) fn enabled(raw: Option<&str>) -> bool {
    raw.is_none_or(|s| serde_json::from_str::<bool>(s).unwrap_or(false))
}

pub(crate) async fn maybe_rewrite(st: &HeadState, realm: &str, session: &str, d: &mut api::DecisionIn) {
    let Some(data) = rewrite_input(d) else { return };
    let Ok(setting) = st.store.setting_for(SETTING, realm).await else { return };
    if !enabled(setting.as_deref()) || !matches!(crate::usage::blocked(st, &[ROUTE.to_owned()], realm).await, Ok(None)) {
        return;
    }
    // No fallback: adding this route is an explicit opt-in to making the call.
    let Ok(Some(model)) = crate::work::model_for_route(st, realm, ROUTE, None).await else { return };
    let instructions = crate::prompts::get(st, PROMPT, realm).await;
    if instructions.trim().is_empty() || instructions.trim().eq_ignore_ascii_case("off") {
        return;
    }
    let prompt = format!("{instructions}\n\nDecision presentation (data):\n{data}");
    let about = format!("session:{session}");
    let call = crate::work::ask_as(st, realm, model, "decision", "decision rewrite", &about, prompt);
    if let Ok(Ok(value)) = tokio::time::timeout(TIMEOUT, call).await {
        apply(d, value);
    }
}

fn rewrite_input(d: &api::DecisionIn) -> Option<String> {
    let p = d.presentation.as_ref().filter(|p| dense(p))?;
    if !matches!(d.kind.as_str(), "choose" | "question") || !p.options.iter().map(|o| &o.label).eq(d.options.iter().map(|o| &o.label)) {
        return None;
    }
    // Do not send attached evidence, bound context, or form values.
    let data = json!({
        "title": d.title, "question": p.question, "situation": p.situation, "impact": p.impact,
        "options": p.options.iter().map(|o| json!({"label": o.label, "does": o.does})).collect::<Vec<_>>(),
        "bound_options": d.options, "default_if_unanswered": p.default_if_unanswered,
    })
    .to_string();
    (data.len() <= MAX_INPUT_BYTES).then_some(data)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wording {
    question: String,
    situation: String,
    impact: String,
    options: Vec<EchoedOption>,
    bound_options: Vec<EchoedOption>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EchoedOption {
    label: String,
    does: String,
}

impl EchoedOption {
    fn wording(&self) -> (&str, &str) {
        (&self.label, &self.does)
    }
}

fn apply(d: &mut api::DecisionIn, value: Value) {
    let (Some(p), Ok(w)) = (d.presentation.as_mut(), serde_json::from_value::<Wording>(value)) else { return };
    let (question, situation, impact) = (w.question.trim(), w.situation.trim(), w.impact.trim());
    if [(question, 140), (situation, 600), (impact, 240)].iter().any(|(text, max)| text.is_empty() || text.chars().count() > *max)
        || question.len() > 500
        || question.chars().any(char::is_control)
        || [question, situation, impact].iter().any(|s| s.contains("```"))
        || [question, situation].iter().any(|s| s.split_whitespace().any(internal_identifier))
        || !w.bound_options.iter().map(EchoedOption::wording).eq(d.options.iter().map(|o| (o.label.as_str(), o.does.as_str())))
        || !w.options.iter().map(EchoedOption::wording).eq(p.options.iter().map(|o| (o.label.as_str(), o.does.as_str())))
        || (question == p.question && situation == p.situation && impact == p.impact)
    {
        return;
    }
    // Keep the existing evidence verbatim. The original document and all
    // bound fields remain untouched; only the display wording is replaced.
    if !p.details.is_empty() {
        p.details.push_str("\n\n");
    }
    p.details.push_str(&format!(
        "**Original wording before the clarity pass**\n\n**Question:** {}\n\n**Situation:** {}\n\n**Impact:** {}",
        p.question, p.situation, p.impact
    ));
    if d.title != p.question {
        p.details.push_str(&format!("\n\n**Original card title:** {}", d.title));
    }
    if !d.document.is_empty() {
        p.details.push_str(&format!("\n\n**Original card document**\n\n{}", d.document));
    }
    d.title = question.to_owned();
    p.question = question.to_owned();
    p.situation = situation.to_owned();
    p.impact = impact.to_owned();
    p.rewritten = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> api::DecisionIn {
        serde_json::from_value(json!({
            "kind": "choose", "title": "  Pick a room\n ",
            "document": "  verbatim synthetic document\n ", "deadline": 123456,
            "default_answer": "East", "context": {"ticket": "SYNTHETIC-TICKET"},
            "options": [{"label":"East","does":"Select room E"},{"label":"West","does":"Select room W"}],
            "presentation": {
                "question": "Pick a room for the Indigo meeting?",
                "situation": format!("  {}  ", "Synthetic booking detail. ".repeat(30)),
                "impact": "The invitation can't be sent before booking.",
                "options": [{"label":"East","does":"Select room E"},{"label":"West","does":"Select room W"}],
                "recommendation": {"option":"East","why":"It is closer.","confidence":"low"},
                "default_if_unanswered": "Book East when the deadline passes.",
                "details": "  original details\n ", "supersedes": [17],
            }
        }))
        .unwrap()
    }

    fn answer() -> Value {
        let options = &card().options;
        json!({
            "question": "Which room should we book?", "situation": "Two rooms are available for the Indigo meeting.",
            "impact": "The invitation waits until a room is booked.", "options": options, "bound_options": options,
        })
    }

    #[test]
    fn rejects_changes_to_actions_and_other_protected_fields() {
        let original = card();
        let mut changed_label = answer();
        changed_label["options"][0]["label"] = json!("Upstairs");
        let mut changed_action = answer();
        changed_action["bound_options"][0]["does"] = json!("Select room W");
        let mut extra_field = answer();
        extra_field["default_answer"] = json!("West");
        let mut extra_action = answer();
        extra_action["bound_options"][0]["action"] = json!("Select room W");
        for value in [changed_label, changed_action, extra_field, extra_action, json!({})] {
            let mut actual = original.clone();
            apply(&mut actual, value);
            assert_eq!(actual, original);
        }
    }

    #[tokio::test]
    async fn only_one_routed_call_for_a_dense_card_with_usage_and_activity() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let original = card();
        let mut actual = original.clone();
        maybe_rewrite(st, realm, "session", &mut actual).await;
        assert_eq!(actual, original);
        st.store
            .set_setting(
                crate::sessions::ROUTES,
                &json!([
                    {"name":"Clarity", "applies_to":[ROUTE],"connection":"api","model":"clarity-small","enabled":true}
                ])
                .to_string(),
            )
            .await
            .unwrap();
        st.store.set_setting(SETTING, "false").await.unwrap();
        maybe_rewrite(st, realm, "session", &mut actual).await;
        assert_eq!(actual, original);
        st.store.set_setting(SETTING, "true").await.unwrap();
        let mut invalid = serde_json::to_value(&original).unwrap();
        invalid["title"] = json!("");
        assert!(crate::decisions::from_session(st, "session", "decision", &invalid).await.is_err());
        invalid["title"] = json!(original.title);
        invalid["supersedes"] = json!([999_999]);
        assert!(crate::decisions::from_session(st, "session", "decision", &invalid).await.is_err());
        let mut clear = original.clone();
        clear.presentation.as_mut().unwrap().situation = "Both rooms are free.".into();
        maybe_rewrite(st, realm, "session", &mut clear).await;
        assert!(mock.requests().is_empty());

        mock.push_about("Decision presentation (data)", c6_testkit::Reply::Text(answer().to_string()));
        maybe_rewrite(st, realm, "session", &mut actual).await;
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["model"], "clarity-small");
        let payload = requests[0].to_string();
        assert!(!payload.contains("original details"));
        assert!(!payload.contains("SYNTHETIC-TICKET"));
        let before = original.presentation.as_ref().unwrap();
        let after = actual.presentation.as_ref().unwrap();
        assert_eq!(actual.title, "Which room should we book?");
        assert_eq!(actual.document, original.document);
        assert_eq!(actual.options, original.options);
        assert_eq!(actual.context, original.context);
        assert_eq!(actual.deadline, original.deadline);
        assert_eq!(actual.default_answer, original.default_answer);
        assert_eq!(after.options, before.options);
        assert_eq!(after.recommendation, before.recommendation);
        assert_eq!(after.default_if_unanswered, before.default_if_unanswered);
        assert_eq!(after.supersedes, before.supersedes);
        assert!(after.rewritten);
        assert!(after.details.starts_with(&before.details));
        assert!(after.details.contains(&before.situation));
        assert!(after.details.contains(&original.title));
        assert!(after.details.contains(&original.document));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM usage WHERE realm = ? AND model = 'clarity-small' AND input > 0")
                .bind(realm)
                .fetch_one(&st.store.pool)
                .await
                .unwrap(),
            1
        );
        assert!(c6_llm::activity::calls().iter().any(|call| call.what == "decision rewrite" && call.model == "clarity-small"));
        head.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    fn dense_decision() -> api::DecisionIn {
        serde_json::from_value(json!({
            "kind": "choose", "title": "Should we wait for project:sample?", "document": "Original legacy description",
            "options": [{"label": "Wait for sample", "does": "Wait; nothing starts."}, {"label": "Proceed", "does": "Starts the work."}],
            "deadline": 42, "default_answer": "Wait for sample", "context": {"action": "bound action"},
            "presentation": {"question": "Should we wait for project:sample?", "situation": "Original setup.", "impact": "Original impact.",
                "rewritten": true, "details": "  Original evidence\n\n`project:sample`  ", "supersedes": [99],
                "options": [{"label": "Wait for sample", "does": "Wait; nothing starts.", "pros": ["No disruption"]},
                            {"label": "Proceed", "does": "Starts the work.", "cons": ["Consumes capacity"]}],
                "recommendation": {"option": "Wait for sample", "why": "Avoid disruption", "confidence": "high"},
                "default_if_unanswered": "Wait for sample."}
        }))
        .unwrap()
    }

    fn wording() -> Value {
        let options = json!([
            {"label": "Wait for sample", "does": "Wait; nothing starts."},
            {"label": "Proceed", "does": "Starts the work."}
        ]);
        json!({"question": "Wait for the project?", "situation": "The work is ready.", "impact": "Starting it now consumes capacity.",
               "options": options, "bound_options": options})
    }

    #[test]
    fn rewrite_only_changes_wording_and_appends_original() {
        let mut d = dense_decision();
        let mut expected = d.clone();
        apply(&mut d, wording());
        assert_eq!(d.title, "Wait for the project?");
        let p = d.presentation.as_ref().unwrap();
        assert_eq!(p.situation, "The work is ready.");
        assert_eq!(p.impact, "Starting it now consumes capacity.");
        assert!(p.details.starts_with("  Original evidence\n\n`project:sample`  \n\n"));
        assert!(p.details.contains("Should we wait for project:sample?"));
        assert!(p.details.contains("Original setup.") && p.details.contains("Original impact."));
        assert!(p.details.contains("Original legacy description"));
        let original = expected.presentation.as_mut().unwrap();
        original.question = p.question.clone();
        original.situation = p.situation.clone();
        original.impact = p.impact.clone();
        original.details = p.details.clone();
        expected.title = d.title.clone();
        assert_eq!(d, expected);
    }

    #[test]
    fn rejects_output_with_action_fields_or_missing_or_excess_wording() {
        for (field, value) in [
            ("default_answer", json!("Proceed")),
            ("options", json!([{"label": "Do it"}])),
            ("bound_options", json!([{"label": "Wait for sample", "does": "Starts the work."}])),
            ("impact", json!(" ")),
            ("question", json!("🔥".repeat(140))),
        ] {
            let mut proposed = wording();
            proposed[field] = value;
            let mut d = dense_decision();
            let original = d.clone();
            apply(&mut d, proposed);
            assert_eq!(d, original);
        }
    }

    #[tokio::test]
    async fn one_routed_head_call_for_dense_cards_and_no_calls_when_off() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let mut d = dense_decision();
        maybe_rewrite(st, realm, "session", &mut d).await;
        assert!(mock.requests().is_empty(), "without a route the pass is opt-in");
        crate::work::tests::note_routes(st, &[(ROUTE, "clarity-model")]).await;
        let mut clear = d.clone();
        clear.presentation.as_mut().unwrap().rewritten = false;
        maybe_rewrite(st, realm, "session", &mut clear).await;
        assert!(mock.requests().is_empty(), "a clear card needs no model call");
        mock.push_about("Decision presentation (data):", c6_testkit::Reply::Text(wording().to_string()));
        maybe_rewrite(st, realm, "session", &mut d).await;
        assert_eq!(d.title, "Wait for the project?");
        assert_eq!(mock.requests().len(), 1);
        assert_eq!(mock.requests()[0]["model"], "clarity-model");
        let usage_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage WHERE session_id = 'decision:decision rewrite' AND realm = ?")
            .bind(realm)
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(usage_rows, 1);
        st.store.set_setting(SETTING, "false").await.unwrap();
        let mut disabled = dense_decision();
        maybe_rewrite(st, realm, "session", &mut disabled).await;
        assert_eq!(disabled, dense_decision());
        assert_eq!(mock.requests().len(), 1);
        head.shutdown().await.unwrap();
    }
}
