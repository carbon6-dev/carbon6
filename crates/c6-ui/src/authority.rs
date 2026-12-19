//! User controls and audit trail for delegated session authority.
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::{Deserialize, Serialize};

use crate::api;
use crate::util::{BUTTON, BUTTON_QUIET, ErrorBox, INPUT, now_ms};
use crate::when::quote;
use crate::workspace::{Go, View};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Settings {
    enabled: bool,
    realm_enabled: bool,
    timeout_minutes: i64,
}

#[derive(Clone, Deserialize)]
pub struct Grants {
    backfill: Option<String>,
    grants: Vec<Grant>,
    effective_grant_id: Option<i64>,
    #[serde(default)]
    browser_access: bool,
}

#[derive(Clone, Deserialize)]
struct Grant {
    id: i64,
    session_id: String,
    scopes: String,
    includes_descendants: bool,
    origin: String,
    granted_at: i64,
    expires_at: Option<i64>,
    revoked_at: Option<i64>,
}

#[derive(Clone, Deserialize)]
pub struct Audit {
    actions: Vec<ActionEntry>,
}

#[derive(Clone, Deserialize)]
struct ActionEntry {
    grant_id: i64,
    session_id: String,
    op: String,
    target: String,
    at: i64,
}

pub enum Change {
    Save(Settings),
    SaveBrowser(c6_api::BrowserPolicy),
    GrantBrowser(String),
    RevokeBrowser(String),
    Grant(String),
    Revoke(String),
    Reopen(i64),
}

/// Loaded each time the session menu mounts; inherited authority can change
/// independently of the session's own grants. Never infer it from its labels.
#[component]
pub fn SessionAuthority(id: String, realm: String) -> impl IntoView {
    let id = StoredValue::new(id);
    let realm = StoredValue::new(realm);
    let active = RwSignal::new(None::<bool>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let read = api::session_authority(&id.get_value(), &realm.get_value());
    spawn_local(async move {
        match read.await {
            Ok(grants) => {
                active.try_set(Some(grants.effective_grant_id.is_some()));
            }
            Err(message) => {
                error.try_set(Some(message));
            }
        }
    });
    view! {
        <label class="flex min-h-8 items-center justify-between gap-3 rounded px-1 text-sm pointer-coarse:min-h-11">
            <span>"Acts with your authority"</span>
            <input type="checkbox" class=crate::components::CHECKBOX
                prop:checked=move || active.get().unwrap_or(false)
                prop:disabled=move || busy.get() || active.get().is_none()
                on:change=move |ev| {
                    let Some(previous) = active.get_untracked() else { return };
                    let enabled = event_target_checked(&ev);
                    busy.set(true);
                    error.set(None);
                    let request = api::set_session_authority(&id.get_value(), &realm.get_value(), enabled);
                    spawn_local(async move {
                        match request.await {
                            Ok(()) => {
                                match api::session_authority(&id.get_value(), &realm.get_value()).await {
                                    Ok(grants) => { active.try_set(Some(grants.effective_grant_id.is_some())); }
                                    Err(message) => { active.try_set(None); error.try_set(Some(message)); }
                                }
                            }
                            Err(message) => { active.try_set(Some(previous)); error.try_set(Some(message)); }
                        }
                        busy.try_set(false);
                    });
                } />
        </label>
        {move || error.get().map(|message| view! { <ErrorBox message /> })}
    }
}

#[component]
pub fn AuthorityPage() -> impl IntoView {
    let realm = api::realm();
    let tick = RwSignal::new(0u32);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let session = RwSignal::new(String::new());
    let draft = RwSignal::new(None::<(bool, bool, String)>);
    Effect::new(move || {
        realm.track();
        session.set(String::new());
        draft.set(None);
        error.set(None);
    });
    let settings = LocalResource::new(move || {
        realm.track();
        tick.track();
        api::authority_settings()
    });
    let browser = LocalResource::new(move || {
        realm.track();
        tick.track();
        api::browser_policy()
    });
    let grants = LocalResource::new(move || {
        realm.track();
        tick.track();
        api::authority_grants(&session.get())
    });
    let audit = LocalResource::new(move || {
        realm.track();
        tick.track();
        api::authority_audit()
    });
    let change = Callback::new(move |action: Change| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let saved_settings = matches!(&action, Change::Save(_));
        let request = api::change_authority(action);
        spawn_local(async move {
            match request.await {
                Ok(()) => {
                    if saved_settings {
                        draft.try_set(None);
                    }
                    tick.try_update(|n| *n += 1);
                }
                Err(message) => {
                    error.try_set(Some(message));
                }
            }
            busy.try_set(false);
        });
    });
    let live = api::live();
    view! {
        <div class="mx-auto max-w-3xl space-y-6 p-4 text-sm">
            <div class="flex items-center justify-between gap-2">
                <h1 class="text-xl font-semibold">"Delegated authority"</h1>
                <button class=BUTTON_QUIET disabled=move || busy.get() on:click=move |_| tick.update(|n| *n += 1)>"Refresh"</button>
            </div>
            <p>"Delegated sessions can act on your behalf without asking first. Review their actions below. Revoking access does not undo past actions."</p>
            {move || error.get().map(|message| view! { <ErrorBox message /> })}
            {move || match settings.get() {
                None => view! { <p>"Loading settings…"</p> }.into_any(),
                Some(Err(message)) => view! { <ErrorBox message /> }.into_any(),
                Some(Ok(initial)) => view! { <AuthoritySettings initial busy change draft /> }.into_any(),
            }}
            {move || match browser.get() {
                None => view! { <p>"Loading browser policy…"</p> }.into_any(),
                Some(Err(message)) => view! { <ErrorBox message /> }.into_any(),
                Some(Ok(initial)) => view! { <BrowserSettings initial busy change /> }.into_any(),
            }}
            <section class="space-y-3">
                <h2 class="font-semibold">"Session grants"</h2>
                <select class=INPUT aria-label="Session to inspect or grant authority" disabled=move || busy.get()
                    on:change=move |ev| session.set(event_target_value(&ev))>
                    <option value="">"Choose a session"</option>
                    {move || live.sessions.with(|sessions| sessions.iter().filter(|s| realm.get().is_empty() || s.realm == realm.get()).map(|s| {
                        let id = s.id.clone();
                        view! { <option value=id.clone() selected={session.get() == id}>{format!("{} ({})", s.title, s.id)}</option> }
                    }).collect_view())}
                </select>
                {move || match grants.get() {
                    None => view! { <p>"Loading grants…"</p> }.into_any(),
                    Some(Err(message)) => view! { <ErrorBox message /> }.into_any(),
                    Some(Ok(list)) => {
                        let effective = list.effective_grant_id;
                        let browser = list.browser_access;
                        view! {
                            {list.backfill.map(|summary| view! { <p>{summary}</p> })}
                            {(!session.get().is_empty()).then(|| view! {
                                <p>{effective.map_or_else(|| "No effective grant".into(), |id| format!("Using grant #{id}"))}</p>
                                <button class=BUTTON disabled=move || busy.get() || effective.is_some() || !matches!(settings.get(), Some(Ok(s)) if s.realm_enabled)
                                    on:click=move |_| change.run(Change::Grant(session.get_untracked()))>"Grant authority"</button>
                                <p>"Browser access changes only this session, not its other permissions or descendants."</p>
                                <button class=BUTTON_QUIET disabled=move || busy.get() || browser || !matches!(settings.get(), Some(Ok(s)) if s.realm_enabled)
                                    on:click=move |_| change.run(Change::GrantBrowser(session.get_untracked()))>"Grant browser access"</button>
                                <button class=BUTTON_QUIET disabled=move || busy.get() || !browser
                                    on:click=move |_| change.run(Change::RevokeBrowser(session.get_untracked()))>"Revoke browser access"</button>
                            })}
                            {list.grants.is_empty().then(|| view! { <p class="text-muted">"No grants recorded."</p> })}
                            {list.grants.into_iter().map(|g| {
                                let status = match (g.revoked_at, g.expires_at) {
                                    (Some(t), _) => format!("Revoked {}", quote(t)),
                                    (_, Some(t)) if t <= now_ms() => format!("Expired {}", quote(t)),
                                    (_, Some(t)) => format!("Expires {}", quote(t)),
                                    _ => "No expiration".into(),
                                };
                                let can_revoke = g.revoked_at.is_none() && g.expires_at.is_none_or(|t| t > now_ms());
                                let scope = if g.includes_descendants { "session and descendants" } else { "session only" };
                                view! {
                                    <div class="space-y-1 break-words border-t py-2">
                                        <Go class="underline" to=View::session(g.session_id.clone())>{format!("#{} · {}", g.id, g.session_id)}</Go>
                                        <p>{format!("{} · {scope} · {}", g.scopes, g.origin)}</p>
                                        <p class="text-xs text-muted">{format!("Granted {} · {status}", quote(g.granted_at))}</p>
                                        {can_revoke.then(|| view! { <button class=BUTTON_QUIET disabled=move || busy.get()
                                            on:click=move |_| change.run(Change::Revoke(g.session_id.clone()))>"Revoke all authority"</button> })}
                                    </div>
                                }
                            }).collect_view()}
                        }.into_any()
                    }
                }}
            </section>
            <section class="space-y-2">
                <h2 class="font-semibold">"Delegated actions"</h2>
                {move || match audit.get() {
                    None => view! { <p>"Loading actions…"</p> }.into_any(),
                    Some(Err(message)) => view! { <ErrorBox message /> }.into_any(),
                    Some(Ok(a)) if a.actions.is_empty() => view! { <p class="text-muted">"No actions recorded."</p> }.into_any(),
                    Some(Ok(a)) => a.actions.into_iter().map(|entry| {
                        let decision = entry.target.parse::<i64>().ok().filter(|_| entry.op == "decisions.answer");
                        view! {
                            <div class="break-words border-t py-2">
                                <p>{format!("{} · {} ", entry.op, entry.target)}
                                    {decision.map(|id| view! { <Go class="underline" to=View::Decision { id }>"Review decision"</Go> })}
                                </p>
                                <p class="text-xs text-muted">{format!("{} · Grant #{} · ", quote(entry.at), entry.grant_id)}
                                    <Go class="underline" to=View::session(entry.session_id.clone())>{entry.session_id}</Go>
                                </p>
                            </div>
                        }
                    }).collect_view().into_any(),
                }}
            </section>
        </div>
    }
}

#[component]
fn BrowserSettings(initial: c6_api::BrowserPolicy, busy: RwSignal<bool>, change: Callback<Change>) -> impl IntoView {
    let deny = RwSignal::new(initial.deny.join("\n"));
    let read = RwSignal::new(initial.read_only.join("\n"));
    let eval = RwSignal::new(initial.eval);
    let hosts = |field: RwSignal<String>| field.get_untracked().split_whitespace().map(str::to_ascii_lowercase).collect::<Vec<_>>();
    view! {
        <fieldset class="space-y-2" disabled=move || busy.get()>
            <legend class="font-semibold">"Browser policy for this realm"</legend>
            <p>"Enter one hostname pattern per line, such as *.example.org. Defaults cannot identify every sensitive site."</p>
            <label class="block">"Blocked"<textarea class=INPUT rows="5" prop:value=move || deny.get()
                on:input=move |ev| deny.set(event_target_value(&ev)) /></label>
            <label class="block">"Read only"<textarea class=INPUT rows="3" prop:value=move || read.get()
                on:input=move |ev| read.set(event_target_value(&ev)) /></label>
            <label class="block"><input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || eval.get()
                on:change=move |ev| eval.set(event_target_checked(&ev)) />" Allow JavaScript evaluation"</label>
            <button class=BUTTON on:click=move |_| change.run(Change::SaveBrowser(c6_api::BrowserPolicy {
                deny: hosts(deny), read_only: hosts(read), eval: eval.get_untracked(),
            }))>"Save browser policy"</button>
        </fieldset>
    }
}

#[component]
fn AuthoritySettings(
    initial: Settings,
    busy: RwSignal<bool>,
    change: Callback<Change>,
    draft: RwSignal<Option<(bool, bool, String)>>,
) -> impl IntoView {
    let (enabled, realm_enabled, minutes) =
        draft.get_untracked().unwrap_or((initial.enabled, initial.realm_enabled, initial.timeout_minutes.to_string()));
    let enabled = RwSignal::new(enabled);
    let realm_enabled = RwSignal::new(realm_enabled);
    let minutes = RwSignal::new(minutes);
    let timeout = move || minutes.get().parse::<i64>().ok().filter(|m| (1..=1440).contains(m));
    let remember = move || {
        draft.set(Some((enabled.get_untracked(), realm_enabled.get_untracked(), minutes.get_untracked())));
    };
    view! {
        <fieldset class="space-y-2" disabled=move || busy.get()>
            <legend class="font-semibold">"Settings"</legend>
            <label class="block"><input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || enabled.get()
                on:change=move |ev| { enabled.set(event_target_checked(&ev)); remember(); } />" Grant authority to future signed-in starts"</label>
            <label class="block"><input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || realm_enabled.get()
                on:change=move |ev| { realm_enabled.set(event_target_checked(&ev)); remember(); } />" Allow delegation in this realm"</label>
            <label class="block">"Timeout (1–1440 minutes)"<input type="number" min="1" max="1440" class=INPUT prop:value=move || minutes.get()
                on:input=move |ev| { minutes.set(event_target_value(&ev)); remember(); } /></label>
            <button class=BUTTON disabled=move || timeout().is_none() on:click=move |_| {
                if let Some(timeout_minutes) = timeout() {
                    change.run(Change::Save(Settings { enabled: enabled.get_untracked(), realm_enabled: realm_enabled.get_untracked(), timeout_minutes }));
                }
            }>"Save settings"</button>
        </fieldset>
    }
}
