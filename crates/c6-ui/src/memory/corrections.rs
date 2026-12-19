use crate::{api, util::ErrorBox};
use leptos::{prelude::*, task::spawn_local};
use serde_json::Value;
use std::collections::BTreeMap;

fn correction_opt_in(mut settings: Value, id: &str, on: bool) -> Result<Value, String> {
    let entries =
        settings.get_mut("enabled_projects").and_then(Value::as_array_mut).ok_or("Correction settings changed; reload before saving.")?;
    entries.retain(|p| p.as_str() != Some(id));
    if on {
        entries.push(serde_json::json!(id));
    }
    Ok(settings)
}

#[component]
pub(crate) fn CorrectionSettings() -> impl IntoView {
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let tick = RwSignal::new(0u32);
    let rows = crate::resources::local(move || {
        tick.track();
        async move {
            let mut settings = BTreeMap::<String, Value>::new();
            let mut rows = Vec::new();
            for p in api::projects_list(false).await? {
                if !settings.contains_key(&p.realm) {
                    settings.insert(p.realm.clone(), api::get_setting_in("corrections", p.realm.clone()).await?);
                }
                let enabled = settings[&p.realm]["enabled_projects"].as_array().is_some_and(|ids| ids.iter().any(|id| id == &p.id));
                rows.push((p.id, p.realm, p.fields.title, enabled));
            }
            Ok::<_, String>(rows)
        }
    });
    view! {
        <section class="space-y-2 text-sm" data-memory-corrections>
            <h3 class="font-medium">"Correction drafts"</h3>
            <p class="text-muted">"For checked projects, a matching exchange can go to a model to draft a memory rule for your review. Unchecked projects count matches only."</p>
            {move || error.get().map(|message| view! { <ErrorBox message /> })}
            {move || rows.get().map(|result| match result {
                Err(message) => view! { <ErrorBox message /> }.into_any(),
                Ok(rows) if rows.is_empty() => view! { <p>"No open projects."</p> }.into_any(),
                Ok(rows) => rows.into_iter().map(|(id, realm, title, enabled)| {
                    let label = format!("{title} ({realm})");
                    let toggle = move |_| {
                        let (realm, id) = (realm.clone(), id.clone());
                        busy.set(true);
                        error.set(None);
                        spawn_local(async move {
                            let result = async {
                                let s = api::get_setting_in("corrections", realm.clone()).await?;
                                api::put_setting_in("corrections", realm, correction_opt_in(s, &id, !enabled)?).await
                            }.await;
                            error.set(result.err());
                            tick.update(|n| *n += 1);
                            busy.set(false);
                        });
                    };
                    view! {
                        <label class="flex items-center gap-2">
                            <input type="checkbox" class=crate::components::CHECKBOX prop:checked=enabled disabled=move || busy.get() on:change=toggle />
                            {label}
                        </label>
                    }
                }).collect_view().into_any(),
            })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::correction_opt_in;
    use serde_json::json;

    #[test]
    fn opt_in_preserves_other_projects_and_matchers() {
        let settings = json!({"enabled_projects":["other"],"phrases":{"concession":["agreed"]}});
        let on = correction_opt_in(settings.clone(), "this", true).unwrap();
        assert_eq!(on["enabled_projects"], json!(["other", "this"]));
        assert_eq!(on["phrases"], settings["phrases"]);
        assert_eq!(correction_opt_in(on, "this", false).unwrap(), settings);
        assert!(correction_opt_in(json!({}), "this", true).is_err());
    }
}
