//! Prompt-first topology definitions and the session's topology choice.
use c6_api::project_contract::{ContractSet, ProjectContract};
use c6_api::topology::{Batch, BatchState, Role, Topology};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api;
use crate::util::{BUTTON, BUTTON_QUIET, ErrorBox, INPUT};

const PANEL: &str = "min-w-0 space-y-3 rounded-lg border p-3 text-sm";
const PLAIN: &str = "plain";

#[component]
pub fn TopologySettings(realm: String) -> impl IntoView {
    let realm = StoredValue::new(realm);
    let refresh = RwSignal::new(0u32);
    let selected = RwSignal::new(None::<String>);
    let list = LocalResource::new(move || {
        refresh.track();
        async move { api::topologies(&realm.get_value()).await }
    });
    let loaded = LocalResource::new(move || {
        let id = selected.get();
        async move {
            let id = id?;
            let result = if id.is_empty() {
                Ok(Topology {
                    id: String::new(),
                    revision: 0,
                    name: String::new(),
                    kind: String::new(),
                    autonomous: true,
                    playbook: String::new(),
                    roles: Vec::new(),
                })
            } else {
                api::topology(&realm.get_value(), &id).await
            };
            Some((id, result))
        }
    });
    view! {
        <section class="min-w-0 space-y-3" data-topology-settings>
            <p class="text-sm text-muted">{format!("Realm: {}", realm.get_value())}</p>
            <p class="text-sm text-muted">"A topology gives the lead a playbook and describes the roles it can start. Edits reach running sessions at their next quiet boundary."</p>
            <button class=BUTTON on:click=move |_| selected.set(Some(String::new()))>"New topology"</button>
            {move || match list.get() {
                None => view! { <p class="text-sm text-muted">"Loading topologies…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(items)) if items.is_empty() => view! { <p class="text-sm text-muted">"No topologies in this realm."</p> }.into_any(),
                Some(Ok(items)) => view! {
                    <ul aria-label="Topologies" class="space-y-1">
                        {items.into_iter().map(|t| {
                            let id = StoredValue::new(t.id);
                            view! { <li class="min-w-0">
                                <button class=format!("{BUTTON_QUIET} max-w-full wrap-anywhere text-left")
                                    on:click=move |_| selected.set(Some(id.get_value()))>{t.name}</button>
                                <span class="ml-2 text-xs text-muted">{t.kind}</span>
                            </li> }
                        }).collect_view()}
                    </ul>
                }.into_any(),
            }}
            {move || match loaded.get().flatten().filter(|(id, _)| selected.get().as_ref() == Some(id)) {
                Some((_, Ok(topology))) => {
                    let topology_id = topology.id.clone();
                    view! {
                        <TopologyEditor topology realm selected refresh />
                        <TopologyProposals topology_id realm />
                    }.into_any()
                },
                Some((_, Err(e))) => view! { <ErrorBox message=e /> }.into_any(),
                _ => ().into_any(),
            }}
            <p class="text-sm text-muted">"The shared lead and role rendering prompts are separate from this definition."</p>
            <crate::workspace::Go to=crate::workspace::View::Settings { note: None, section: "prompts".into() } class=BUTTON_QUIET>"Edit shared prompts"</crate::workspace::Go>
        </section>
    }
}

#[component]
fn TopologyProposals(topology_id: String, realm: StoredValue<String>) -> impl IntoView {
    let id = StoredValue::new(topology_id);
    let revision = RwSignal::new(0u32);
    let discussions = RwSignal::new(std::collections::BTreeSet::<i64>::new());
    let discussion_errors = RwSignal::new(std::collections::BTreeMap::<i64, String>::new());
    let refresh = Callback::new(move |()| revision.update(|r| *r += 1));
    let cards = LocalResource::new(move || {
        revision.track();
        async move {
            if id.get_value().is_empty() {
                return Ok(Vec::new());
            }
            api::topology_proposals(&realm.get_value(), &id.get_value()).await
        }
    });
    view! {
        <section class=PANEL aria-label="Topology throughput proposals">
            <h3 class="font-medium">"Throughput proposals and outcomes"</h3>
            <p class="text-muted">"Proposals never apply edits until you accept. Lessons appear after enough completed batches for a measured outcome."</p>
            <button class=BUTTON_QUIET on:click=move |_| refresh.run(())>"Refresh proposals"</button>
            {move || match cards.get() {
                None => view! { <p class="text-muted">"Loading proposals…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(items)) => {
                    let no_proposals = items.is_empty();
                    let mut lessons = items.iter().filter(|d| throughput_measurement(d).is_object()).collect::<Vec<_>>();
                    lessons.sort_by_key(|d| std::cmp::Reverse((
                        throughput_measurement(d)["measured_at"].as_i64().unwrap_or(d.updated_at), d.id,
                    )));
                    let lessons = if lessons.is_empty() {
                        view! { <p class="text-muted">"No measured lessons yet."</p> }.into_any()
                    } else {
                        view! { <ul class="space-y-2">{lessons.into_iter().map(throughput_lesson).collect_view()}</ul> }.into_any()
                    };
                    view! {
                        <section class="space-y-2" aria-label="Throughput lessons">
                            <h4 class="font-medium">"Lessons"</h4>
                            {lessons}
                        </section>
                        {no_proposals.then(|| view! { <p class="text-muted">"No proposals yet."</p> })}
                        {items.into_iter().map(|d| view! {
                            <crate::decisions::DecisionCard d refresh discussions discussion_errors />
                        }).collect_view()}
                    }.into_any()
                },
            }}
        </section>
    }
}

fn throughput_measurement(d: &c6_api::Decision) -> &serde_json::Value {
    &d.context["topology_proposal"]["measurement"]
}

fn throughput_lesson(d: &c6_api::Decision) -> impl IntoView + use<> {
    let proposal = &d.context["topology_proposal"];
    let measurement = throughput_measurement(d);
    let result = measurement["result"].as_str().unwrap_or("Outcome recorded").to_owned();
    let scope = match proposal["scope"].as_str() {
        Some("project") => proposal["project"].as_str().map_or_else(|| "Project".into(), |p| format!("Project · {p}")),
        Some("topology") | None => "Topology".to_owned(), // Older decisions were topology-wide.
        Some(scope) => scope.to_owned(),
    };
    let sample_counts = measurement["before_batches"].as_u64().zip(measurement["after_batches"].as_u64());
    let metrics = measurement["metrics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let name = m["metric"].as_str()?;
            let before = evidence_text(&m["before"]);
            let after = evidence_text(&m["after"]);
            Some(format!("{name}: {before} → {after}"))
        })
        .collect::<Vec<_>>();
    let checks = match &proposal["checks"] {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::Array(checks) => checks.iter().map(evidence_text).collect(),
        check => vec![evidence_text(check)],
    };
    view! {
        <li class="space-y-1 rounded border p-2 wrap-anywhere">
            <p><strong>{result}</strong>{format!(" · {} (decision #{})", d.title, d.id)}</p>
            <p class="text-muted">{format!("Scope: {scope}")}</p>
            {sample_counts.map(|(before, after)| view! { <p class="text-muted">{format!("Completed batches: {before} before, {after} after")}</p> })}
            <details>
                <summary class="cursor-pointer">"Measurement and check evidence"</summary>
                {(!metrics.is_empty()).then(|| view! {
                    <ul class="list-disc pl-5">{metrics.into_iter().map(|m| view! { <li>{m}</li> }).collect_view()}</ul>
                })}
                {if checks.is_empty() {
                    view! { <p class="text-muted">"No checks recorded."</p> }.into_any()
                } else {
                    view! {
                        <p class="font-medium">"Checks"</p>
                        <ul class="list-disc pl-5">{checks.into_iter().map(|check| view! { <li>{check}</li> }).collect_view()}</ul>
                    }.into_any()
                }}
            </details>
        </li>
    }
}

fn evidence_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "—".to_owned(),
        serde_json::Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

#[component]
fn TopologyEditor(
    topology: Topology,
    realm: StoredValue<String>,
    selected: RwSignal<Option<String>>,
    refresh: RwSignal<u32>,
) -> impl IntoView {
    let creating = topology.id.is_empty();
    let revision = RwSignal::new(topology.revision);
    let id = StoredValue::new(topology.id);
    let name = RwSignal::new(topology.name);
    let kind = RwSignal::new(topology.kind);
    let autonomous = RwSignal::new(topology.autonomous);
    let playbook = RwSignal::new(topology.playbook);
    let roles = RwSignal::new(serde_json::to_string_pretty(&topology.roles).unwrap_or_default());
    let pending = RwSignal::new(false);
    let result = RwSignal::new(None::<Result<String, String>>);
    let save = move |_| {
        let parsed = serde_json::from_str::<Vec<Role>>(&roles.get_untracked());
        let roles = match parsed {
            Ok(roles) => roles,
            Err(e) => {
                result.set(Some(Err(format!("Invalid roles JSON: {e}"))));
                return;
            }
        };
        let draft = Topology {
            id: id.get_value(),
            revision: revision.get_untracked(),
            name: name.get_untracked().trim().to_owned(),
            kind: kind.get_untracked().trim().to_owned(),
            autonomous: autonomous.get_untracked(),
            playbook: playbook.get_untracked(),
            roles,
        };
        if let Err(e) = draft.validate() {
            result.set(Some(Err(e)));
            return;
        }
        let realm = realm.get_value();
        pending.set(true);
        result.set(None);
        spawn_local(async move {
            match api::topology_save(&realm, &draft).await {
                Ok(saved) => {
                    revision.try_set(saved.revision);
                    if creating && selected.try_get_untracked().is_some_and(|s| s.as_deref() == Some("")) {
                        selected.try_set(Some(saved.id));
                    }
                    refresh.try_update(|n| *n += 1);
                    result.try_set(Some(Ok("Topology saved.".into())));
                }
                Err(e) => {
                    result.try_set(Some(Err(e)));
                }
            }
            pending.try_set(false);
        });
    };
    view! {
        <fieldset class=PANEL disabled=move || pending.get()>
            <legend class="font-medium">{if creating { "New definition" } else { "Edit definition" }}</legend>
            <label class="block">"Topology name"
                <input class=INPUT prop:value=move || name.get() on:input=move |ev| name.set(event_target_value(&ev)) />
            </label>
            <label class="block">"Task kind"
                <input class=INPUT prop:value=move || kind.get() on:input=move |ev| kind.set(event_target_value(&ev)) />
            </label>
            <label class="flex items-center gap-2">
                <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || autonomous.get()
                    on:change=move |ev| autonomous.set(event_target_checked(&ev)) />
                "Enable Keep going by default for the lead"
            </label>
            <label class="block">"Lead playbook"
                <textarea class=INPUT rows="6" prop:value=move || playbook.get() on:input=move |ev| playbook.set(event_target_value(&ev))></textarea>
            </label>
            <label class="block">"Roles JSON"
                <textarea class=format!("{INPUT} font-mono") rows="8" spellcheck="false" prop:value=move || roles.get() on:input=move |ev| roles.set(event_target_value(&ev))></textarea>
            </label>
            <p class="text-muted">"Each role has a name, count, prompt text, and capabilities. Count 0 means optional, on demand; the lead has count 1. Roles are never started automatically. Role prompts are instructions, not registry keys."</p>
            <button class=BUTTON on:click=save>{if creating { "Create topology" } else { "Save topology" }}</button>
            {move || result.get().map(|r| match r {
                Ok(s) => view! { <p role="status">{s}</p> }.into_any(),
                Err(e) => view! { <ErrorBox message=e /> }.into_any(),
            })}
        </fieldset>
    }
}

#[component]
pub fn ProjectDefaultTopology(
    id: String,
    realm: String,
    current: Signal<ProjectContract>,
    changed: Callback<ProjectContract>,
) -> impl IntoView {
    let id = StoredValue::new(id);
    let open = RwSignal::new(false);
    let list = LocalResource::new(move || {
        let load = open.get();
        let realm = realm.clone();
        async move { if load { api::topologies(&realm).await } else { Ok(Vec::new()) } }
    });
    let draft = RwSignal::new(current.with_untracked(|c| c.content.default_topology.clone()));
    let base = RwSignal::new(current.get_untracked());
    let pending = RwSignal::new(false);
    let feedback = RwSignal::new(None::<Result<String, String>>);
    Effect::new(move |_| {
        let next = current.get();
        let old = base.with_untracked(|c| c.content.default_topology.clone());
        let pristine = draft.get_untracked() == old;
        if pristine || next.content.default_topology == old {
            if pristine {
                draft.set(next.content.default_topology.clone());
            }
            base.set(next);
        }
    });
    let save = move |_| {
        let mut contract = base.get_untracked();
        contract.content.default_topology = draft.get_untracked();
        let change = ContractSet { expected_version: contract.version, contract: contract.content };
        let project = id.get_value();
        pending.set(true);
        feedback.set(None);
        spawn_local(async move {
            match api::project_contract_set(project, &change).await {
                Ok(contract) => {
                    draft.try_set(contract.content.default_topology.clone());
                    base.try_set(contract.clone());
                    if !pending.is_disposed() {
                        changed.run(contract);
                    }
                    feedback.try_set(Some(Ok("Project default saved.".into())));
                }
                Err(e) => {
                    feedback.try_set(Some(Err(e)));
                }
            }
            pending.try_set(false);
        });
    };
    view! {
        <details class=PANEL data-project-topology on:toggle=move |_| open.set(true)>
            <summary class="cursor-pointer font-medium">"Default topology"</summary>
            <p class="text-muted">"Preselected when starting a session in this project. You can pick another or start plain."</p>
            {move || match list.get() {
                Some(Ok(items)) => {
                    let current_id = current.with(|c| c.content.default_topology.clone());
                    let missing = current_id.filter(|id| !items.iter().any(|t| &t.id == id));
                    view! { <label class="block max-w-sm">"Project default topology"
                        <select class=INPUT aria-label="Project default topology" prop:value=move || draft.get().unwrap_or_default() disabled=move || pending.get()
                            on:change=move |ev| { let id = event_target_value(&ev); draft.set((!id.is_empty()).then_some(id)); }>
                            <option value="">"Plain session"</option>
                            {missing.map(|id| view! { <option value=id>"Current default (unavailable)"</option> })}
                            {items.into_iter().map(|t| view! { <option value=t.id>{t.name}</option> }).collect_view()}
                        </select>
                    </label> }.into_any()
                }
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                None => ().into_any(),
            }}
            <button class=BUTTON disabled=move || pending.get() || base.with(|c| c.content.default_topology == draft.get()) on:click=save>"Save project default"</button>
            {move || feedback.get().map(|r| match r {
                Ok(s) => view! { <p role="status">{s}</p> }.into_any(),
                Err(e) => view! { <ErrorBox message=e /> }.into_any(),
            })}
        </details>
    }
}

type Context = (String, Option<String>);
type DefaultLoad = Option<(String, Result<Option<String>, String>)>;
type TopologyLoad = Option<(String, Result<Vec<Topology>, String>)>;

#[derive(Clone, Copy)]
pub struct SessionTopologySetup {
    open: RwSignal<bool>,
    realm: Signal<String>,
    project: Signal<Option<String>>,
    selected: RwSignal<Option<(Context, String)>>,
    default: Memo<Result<Option<String>, String>>,
    list: LocalResource<TopologyLoad>,
}

impl SessionTopologySetup {
    pub fn new(realm: Signal<String>, project: Signal<Option<String>>) -> Self {
        let open = RwSignal::new(false);
        let load: LocalResource<DefaultLoad> = LocalResource::new(move || {
            let id = project.get().filter(|id| !id.is_empty());
            async move {
                let id = id?;
                let value = api::project_get(id.clone())
                    .await
                    .map(|p| p.fields.contract_history.last().and_then(|c| c.content.default_topology.clone()));
                Some((id, value))
            }
        });
        let default = Memo::new(move |_| {
            let id = project.get().ok_or_else(|| "Finding the project for this work…".to_owned())?;
            if id.is_empty() {
                return Ok(None);
            }
            load.get().flatten().filter(|(key, _)| key == &id).ok_or_else(|| "Loading the project default…".to_owned())?.1
        });
        let should_list = Memo::new(move |_| open.get() || matches!(default.get(), Ok(Some(_))));
        let list = LocalResource::new(move || {
            let realm = realm.get();
            let load = should_list.get();
            async move { if load { Some((realm.clone(), api::topologies(&realm).await)) } else { None } }
        });
        Self { open, realm, project, default, list, selected: RwSignal::new(None) }
    }

    fn context(self) -> Context {
        (self.realm.get(), self.project.get())
    }

    pub fn seed(self, id: String) -> bool {
        if self.project.get().is_none() {
            return false;
        }
        self.open.set(true);
        self.selected.set(Some((self.context(), format!("topology:{id}"))));
        true
    }

    pub fn session(self) -> Result<Option<String>, String> {
        if let Some((context, selected)) = self.selected.get() {
            if context == self.context() && selected == PLAIN {
                return Ok(Some(String::new()));
            }
            if context == self.context()
                && let Some(id) = selected.strip_prefix("topology:")
            {
                return Ok(Some(id.into()));
            }
        }
        self.default.get()
    }

    fn catalog(self) -> Option<Result<Vec<Topology>, String>> {
        self.list.get().flatten().filter(|(realm, _)| *realm == self.realm.get()).map(|(_, result)| result)
    }

    /// Lead uses the session's main model, not a subagent override.
    pub fn subagent_roles(self) -> Vec<Role> {
        let id = self.session().ok().flatten();
        self.catalog()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .find(|t| Some(&t.id) == id.as_ref())
            .map(|t| t.roles.into_iter().filter(|r| r.name != "lead").collect())
            .unwrap_or_default()
    }
}

#[component]
pub fn SessionTopologyChooser(setup: SessionTopologySetup) -> impl IntoView {
    let auto_open = Memo::new(move |_| matches!(setup.default.get(), Ok(Some(_))));
    view! {
        <details class="min-w-0 space-y-2 rounded-md px-2 py-1 text-xs" data-session-topology
            prop:open=move || auto_open.get() on:toggle=move |_| setup.open.set(true)>
            <summary class="cursor-pointer text-muted">{move || match setup.session() {
                Ok(Some(id)) if !id.is_empty() => {
                    let name = setup.catalog().and_then(Result::ok).and_then(|items| items.into_iter().find(|t| t.id == id)).map_or(id, |t| t.name);
                    format!("Topology: {name}")
                }
                Ok(_) => "Topology: plain session".into(),
                Err(_) => "Topology: checking project default".into(),
            }}</summary>
            <label class="block min-w-0">"Session topology"
                <select class=INPUT aria-label="Session topology" prop:value=move || {
                    setup.list.track();
                    setup.session().map(|id| id.filter(|id| !id.is_empty()).map_or_else(|| PLAIN.into(), |id| format!("topology:{id}"))).unwrap_or_default()
                } on:change=move |ev| {
                    let choice = event_target_value(&ev);
                    if !choice.is_empty() { setup.selected.set(Some((setup.context(), choice))); }
                }>
                    <option value="" disabled=true>"Project default not yet available"</option>
                    <option value=PLAIN>"Plain session"</option>
                    {move || {
                        let items = setup.catalog().and_then(Result::ok).unwrap_or_default();
                        let default = setup.default.get().ok().flatten();
                        let missing = default.clone().filter(|id| !items.iter().any(|t| &t.id == id));
                        view! {
                            {missing.map(|id| view! { <TopologyOption setup label="Project default".to_owned() id /> })}
                            {items.into_iter().map(|t| {
                                let label = if default.as_ref() == Some(&t.id) { format!("Project default: {}", t.name) } else { t.name };
                                view! { <TopologyOption setup label id=t.id /> }
                            }).collect_view()}
                        }
                    }}
                </select>
            </label>
            {move || setup.catalog().and_then(Result::err).or_else(|| setup.session().err()).map(|e| view! { <p role="status" class="wrap-anywhere text-muted">{e}</p> })}
        </details>
    }
}

#[component]
fn TopologyOption(setup: SessionTopologySetup, label: String, id: String) -> impl IntoView {
    let id = StoredValue::new(id);
    view! { <option value=format!("topology:{}", id.get_value())
    prop:selected=move || setup.session().ok().flatten().as_ref() == Some(&id.get_value())>{label}</option> }
}

#[component]
pub fn BatchBoard(session: String) -> impl IntoView {
    let open = RwSignal::new(false);
    let tick = RwSignal::new(0u32);
    let list = LocalResource::new(move || {
        tick.track();
        let fetch = open.get();
        let session = session.clone();
        async move { if fetch { api::session_batches(&session).await } else { Ok(Some(Vec::new())) } }
    });
    view! {
        <details class=format!("{PANEL} mb-3") data-batch-board on:toggle=move |_| open.set(true)>
            <summary class="cursor-pointer font-medium">"Batches"</summary>
            <button class=BUTTON_QUIET on:click=move |_| tick.update(|n| *n += 1)>"Refresh batches"</button>
            {move || match list.get() {
                None => view! { <p class="text-muted">"Loading batches…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(None)) => view! { <p class="text-muted">"No batch board is available for this session."</p> }.into_any(),
                Some(Ok(Some(items))) if items.is_empty() => view! { <p class="text-muted">"No batches yet."</p> }.into_any(),
                Some(Ok(Some(items))) => view! { <ul class="space-y-2">{items.into_iter().map(|batch| view! { <BatchRow batch /> }).collect_view()}</ul> }.into_any(),
            }}
        </details>
    }
}

fn batch_state(state: BatchState) -> &'static str {
    match state {
        BatchState::Writing => "Writing",
        BatchState::Submitted => "Submitted",
        BatchState::ChangesRequested => "Changes requested",
        BatchState::Accepted => "Accepted",
        BatchState::Integrating => "Integrating",
        BatchState::Green => "Green",
        BatchState::Red => "Red",
    }
}

#[component]
fn BatchRow(batch: Batch) -> impl IntoView {
    view! {
        <li class="min-w-0 space-y-1 rounded-md border p-2 wrap-anywhere">
            <div class="flex flex-wrap items-center gap-2">
                <span class="font-medium">{batch.title}</span>
                <span class="rounded border px-1.5 text-xs text-muted">{batch_state(batch.state)}</span>
            </div>
            <p class="text-xs text-muted">{format!("Owner: {}", batch.owner)}{batch.branch.map(|b| format!(" · {b}"))}</p>
            {batch.cycle.map(|cycle| view! { <p class="text-xs text-muted">{format!("Cycle: {cycle}")}</p> })}
            {(!batch.note.is_empty()).then(|| view! { <p class="whitespace-pre-wrap">{batch.note}</p> })}
            {(!batch.commits.is_empty() || !batch.evidence.is_empty() || !batch.history.is_empty() || !batch.findings.is_empty()).then(|| view! {
                <details>
                    <summary class="cursor-pointer text-muted">"Evidence, findings and history"</summary>
                    <ul class="space-y-1 py-1">
                        {batch.commits.into_iter().map(|s| view! { <li class="font-mono text-xs">{format!("Commit: {s}")}</li> }).collect_view()}
                        {batch.evidence.into_iter().map(|s| view! { <li>{format!("Evidence: {s}")}</li> }).collect_view()}
                        {batch.findings.into_iter().map(|f| view! { <li>{format!("Finding: {}", f.note)} <span class="text-muted">{f.evidence.join(" · ")}</span></li> }).collect_view()}
                        {batch.history.into_iter().map(|h| view! { <li>{batch_state(h.state)} " · " {h.note} <span class="text-muted">{h.evidence.join(" · ")}</span></li> }).collect_view()}
                    </ul>
                </details>
            })}
        </li>
    }
}
