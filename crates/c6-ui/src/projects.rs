//! Projects (docs/projects.md): long-running efforts made of work. A panel
//! of its own lists them; a project opens beside the list with its
//! purpose, its work (open first), its documents and links, and the ways to
//! move work in and out.

use c6_api::projects::{ProjectDetach, ProjectItem, ProjectNew, ProjectPatch, state_label};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::adopt::{AdoptPick, Adoptable};
use crate::api;
use crate::util::{BUTTON, BUTTON_QUIET, ErrorBox, INPUT, ago, now_ms};
use crate::workspace::{Go, How, View, use_column, use_workspace};

fn since(at: i64) -> String {
    ago(now_ms() - at)
}

fn state_class(state: &str) -> &'static str {
    match state {
        "needs_you" => "bg-amber-100 text-amber-800 dark:bg-amber-900/40 dark:text-amber-300",
        "stalled" | "quiet" => "bg-rose-100 text-rose-800 dark:bg-rose-900/40 dark:text-rose-300",
        "moving" => "bg-emerald-100 text-emerald-800 dark:bg-emerald-900/40 dark:text-emerald-300",
        "on_track" => "bg-sky-100 text-sky-800 dark:bg-sky-900/40 dark:text-sky-300",
        _ => "bg-zinc-100 text-zinc-600 dark:bg-zinc-800 dark:text-zinc-400",
    }
}

#[component]
fn StatePill(state: String) -> impl IntoView {
    view! { <span class=format!("shrink-0 rounded px-1.5 py-0.5 text-[11px] font-medium {}", state_class(&state))>{state_label(&state)}</span> }
}

fn open_work(p: &ProjectItem) -> usize {
    p.work.iter().filter(|w| !matches!(w.state.as_str(), "done" | "dropped")).count()
}

/// The header link, with how many projects need a look.
#[component]
pub fn ProjectsLink(class: &'static str) -> impl IntoView {
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let list = crate::resources::local(move || {
        tick.track();
        api::realm().track();
        api::projects_list(false)
    });
    view! {
        <Go to=View::Projects { id: String::new() } class=class title="Long-running efforts made of work">
            "Projects"
            {move || list.get().and_then(Result::ok).map(|l| l.iter().filter(|p| matches!(p.state.as_str(), "needs_you" | "stalled")).count()).filter(|n| *n > 0).map(|n| view! {
                <span data-header-count class="ml-1 rounded-full bg-violet-600 px-1.5 text-[10px] font-semibold text-white">{n}</span>
            })}
        </Go>
    }
}

#[component]
pub fn ProjectsPage() -> impl IntoView {
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let show_closed = RwSignal::new(false);
    // Steady: a reload that brings the same list back doesn't redraw it.
    let list = crate::util::steady(crate::resources::local(move || {
        tick.track();
        api::realm().track();
        api::projects_list(false)
    }));
    let closed = crate::util::steady(crate::resources::local(move || {
        let on = show_closed.get();
        tick.track();
        async move { if on { api::projects_list(true).await } else { Ok(Vec::new()) } }
    }));
    let error = RwSignal::new(None::<String>);
    let adding = RwSignal::new(false);
    let (title, purpose) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let (col, ws) = (use_column(), use_workspace());
    let open_project = move |id: String, how: How| match &col {
        Some(c) => c.open(View::Projects { id }, how),
        None => ws.open(None, View::Projects { id }, how),
    };
    let open_project = StoredValue::new(open_project);
    let add = move || {
        let t = title.get_untracked();
        if t.trim().is_empty() {
            return;
        }
        let n = ProjectNew { title: t, purpose: purpose.get_untracked(), plan: true, ..Default::default() };
        spawn_local(async move {
            match api::project_add(&n).await {
                Ok(p) => {
                    adding.set(false);
                    title.set(String::new());
                    purpose.set(String::new());
                    tick.update(|t| *t += 1);
                    open_project.with_value(|f| f(p.id, How::Beside));
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    view! {
        <main class="mx-auto max-w-4xl space-y-4 px-4 py-5" data-hold-reloads="">
            <header class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                <h1 class="text-xl font-semibold">"Projects"</h1>
                <span class="text-sm text-muted">"Long-running efforts: their work, documents and phases"</span>
            </header>
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
            <div class="flex flex-wrap gap-2">
                <button class=BUTTON on:click=move |_| adding.update(|a| *a = !*a)>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" New project"</button>
            </div>
            {move || adding.get().then(|| view! {
                <div class="space-y-2 rounded-lg border border-zinc-200 p-3 dark:border-zinc-800">
                    <input class=INPUT placeholder="Its name: Realms for the team" prop:value=move || title.get()
                        on:input=move |ev| title.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add() } />
                    <textarea class=format!("{INPUT} min-h-[4rem]") placeholder="What it's for, and what success means"
                        prop:value=move || purpose.get() on:input=move |ev| purpose.set(event_target_value(&ev)) />
                    <div class="flex justify-end gap-2">
                        <button class=BUTTON_QUIET on:click=move |_| adding.set(false)>"Cancel"</button>
                        <button class=BUTTON on:click=move |_| add()>"Start it"</button>
                    </div>
                </div>
            })}
            {move || match list.get() {
                None => view! { <p class="text-sm text-muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(l)) if l.is_empty() => view! {
                    <p class="text-sm text-muted">"No projects yet. A project holds the work of an effort that lasts weeks or months, with its plan and other documents."</p>
                }.into_any(),
                Some(Ok(l)) => view! {
                    <div class="space-y-1">
                        {l.into_iter().map(|p| {
                            let id = p.id.clone();
                            let first = p.fields.note.as_ref().and_then(|n| n.text.lines().next().map(str::to_owned));
                            let n = open_work(&p);
                            view! {
                                <button class="block w-full rounded-md border border-zinc-200 px-3 py-2 text-left hover:bg-zinc-50 dark:border-zinc-800 dark:hover:bg-zinc-900"
                                    on:click=move |ev| open_project.with_value(|f| f(id.clone(), How::from_mouse(&ev)))>
                                    <div class="flex items-center gap-2">
                                        <crate::marks::ValueGlyph key=format!("project:{}", p.id) />
                                        <span class="min-w-0 flex-1 truncate font-medium">{p.fields.title.clone()}</span>
                                        <StatePill state=p.state.clone() />
                                        <span class="shrink-0 text-xs text-muted">{since(p.fields.moved_at.max(p.updated_at))}</span>
                                    </div>
                                    <p class="truncate text-xs text-zinc-600 dark:text-zinc-400">{first.unwrap_or_else(|| p.why.clone())}</p>
                                    <p class="text-xs text-muted">{format!("{n} open · {} in all{}", p.work.len(), if p.docs.is_empty() { String::new() } else { format!(" · {} documents", p.docs.len()) })}</p>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                }.into_any(),
            }}
            <div class="pt-2">
                <crate::components::Switch on=move || show_closed.get() on_change=move |v| show_closed.set(v) label="Show done and dropped projects" />
                {move || show_closed.get().then(|| view! {
                    <div class="mt-2 space-y-1">
                        {move || closed.get().and_then(Result::ok).unwrap_or_default().into_iter().map(|p| {
                            let id = p.id.clone();
                            view! {
                                <button class="flex w-full items-center gap-2 rounded px-2 py-1 text-left text-sm hover:bg-zinc-100 dark:hover:bg-zinc-800"
                                    on:click=move |ev| open_project.with_value(|f| f(id.clone(), How::from_mouse(&ev)))>
                                    <StatePill state=p.state.clone() />
                                    <span class="min-w-0 flex-1 truncate">{p.fields.title.clone()}</span>
                                    <span class="text-xs text-muted">{p.fields.closed_at.map(since).unwrap_or_default()}</span>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                })}
            </div>
        </main>
    }
}

/// A project: what it's for, its work, documents and links.
#[component]
pub fn ProjectPage(id: String) -> impl IntoView {
    let id = StoredValue::new(id);
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let loaded = LocalResource::new(move || {
        tick.track();
        api::project_get(id.get_value())
    });
    // Redrawn only when the project changed: a reload after a session
    // somewhere moved mostly brings the same project back.
    let shown = RwSignal::new(None::<Result<ProjectItem, String>>);
    Effect::new(move || {
        if let Some(r) = loaded.get()
            && shown.with_untracked(|s| s.as_ref() != Some(&r))
        {
            shown.set(Some(r));
        }
    });
    let all_work = crate::util::kept("work:open", move || {
        tick.track();
        api::work_list(false)
    });
    let others = crate::util::kept("projects:open", move || {
        tick.track();
        api::projects_list(false)
    });
    let error = RwSignal::new(None::<String>);
    let apply = move |r: Result<ProjectItem, String>| match r {
        Ok(p) => shown.set(Some(Ok(p))),
        Err(e) => error.set(Some(e)),
    };
    let patch = move |p: ProjectPatch| spawn_local(async move { apply(api::project_patch(id.get_value(), &p).await) });
    let editing = RwSignal::new(false);
    let (title, purpose) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let merging = RwSignal::new(false);
    let new_work = RwSignal::new(false);
    let realm = StoredValue::new(String::new());
    // A planning session to start: its first message, the session to start
    // like, its work, and what it's for.
    let starting = RwSignal::new(None::<(String, Option<c6_api::Session>, String, String)>);
    // A phase just accepted as done: offer to bring the plan up to date.
    let advanced = RwSignal::new(None::<String>);
    let live = api::live();
    let start_plan = move |q: c6_api::projects::ProjectPlanIn| {
        let title = if q.update { "Bring the plan up to date".to_owned() } else { "Plan this phase".to_owned() };
        spawn_local(async move {
            match api::project_plan(id.get_value(), &q).await {
                Ok(s) => {
                    let mut seed = None;
                    if let Some(sid) = s.seed {
                        seed = live.sessions.with_untracked(|ss| ss.iter().find(|x| x.id == sid).cloned());
                        if seed.is_none() {
                            seed = api::session(sid).await.ok().map(|d| d.session);
                        }
                    }
                    advanced.set(None);
                    starting.set(Some((s.text, seed, s.work, title)));
                    tick.update(|t| *t += 1);
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let phase_change = move |c: c6_api::projects::PhaseIn| {
        let accepting = (c.action == "advance").then(|| c.phase.clone());
        spawn_local(async move {
            let r = api::project_phases(id.get_value(), &c).await;
            if r.is_ok()
                && let Some(ph) = accepting
            {
                advanced.set(Some(ph));
            }
            apply(r)
        });
    };
    // Made once, so a reply that lands after the page redrew still has them.
    let (apply_cb, plan_cb, phase_cb) = (Callback::new(apply), Callback::new(start_plan), Callback::new(phase_change));
    // A quick session, started like the project's latest session (its
    // worker, folder and model).
    let quick_cb = Callback::new(move |()| {
        let seed = live.sessions.with_untracked(|ss| {
            ss.iter().filter(|s| s.work.as_ref().is_some_and(|w| w.project == id.get_value())).max_by_key(|s| s.updated_at).cloned()
        });
        starting.set(Some((String::new(), seed, format!("project:{}", id.get_value()), "Quick session".to_owned())));
    });
    // Sessions to attach as quick sessions, and attaching one: out of the
    // work it serves first.
    let quick_adoptable = Signal::derive(move || {
        let me = id.get_value();
        live.sessions.with(|ss| {
            crate::adopt::sessions(ss, &realm.get_value(), |s| s.work.as_ref().is_some_and(|w| w.id.is_empty() && w.project == me))
        })
    });
    let quick_adopt = Callback::new(move |session: String| {
        spawn_local(async move {
            let r = match crate::adopt::free_session(&session).await {
                Ok(()) => api::project_session_add(id.get_value(), session).await,
                Err(e) => Err(e),
            };
            apply(r);
        })
    });
    let save = move || {
        editing.set(false);
        patch(ProjectPatch { title: Some(title.get_untracked()), purpose: Some(purpose.get_untracked()), ..Default::default() });
    };
    view! {
        <main class="mx-auto max-w-3xl space-y-4 px-4 py-5" data-hold-reloads="">
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
            {move || match shown.get() {
                None => view! { <p class="text-sm text-muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(p)) => {
                    let active = p.fields.status == "active";
                    let closed = matches!(p.fields.status.as_str(), "done" | "dropped");
                    let (t, pu) = (p.fields.title.clone(), p.fields.purpose.clone());
                    let mine = p.id.clone();
                    let made_by = p.made_by.clone();
                    let mark_key = format!("project:{}", p.id);
                    let open: Vec<_> = p.work.iter().filter(|w| !matches!(w.state.as_str(), "done" | "dropped")).cloned().collect();
                    let done: Vec<_> = p.work.iter().filter(|w| matches!(w.state.as_str(), "done" | "dropped")).cloned().collect();
                    let in_it: Vec<String> = p.work.iter().map(|w| w.id.clone()).collect();
                    realm.set_value(p.realm.clone());
                    // New work goes in the current phase unless you pick another.
                    let mut phase_list: Vec<(String, String, bool)> =
                        p.fields.phases.iter().filter(|x| x.state != "done").map(|x| (x.id.clone(), x.title.clone(), x.state == "current")).collect();
                    if !phase_list.is_empty() && !phase_list.iter().any(|x| x.2) {
                        phase_list[0].2 = true;
                    }
                    view! {
                        <header class="space-y-1">
                            {move || if editing.get() {
                                view! {
                                    <div class="space-y-2">
                                        <input class=INPUT prop:value=move || title.get() on:input=move |ev| title.set(event_target_value(&ev)) />
                                        <textarea class=format!("{INPUT} min-h-[4rem]") placeholder="What it's for, and what success means"
                                            prop:value=move || purpose.get() on:input=move |ev| purpose.set(event_target_value(&ev)) />
                                        <div class="flex justify-end gap-2">
                                            <button class=BUTTON_QUIET on:click=move |_| editing.set(false)>"Cancel"</button>
                                            <button class=BUTTON on:click=move |_| save()>"Save"</button>
                                        </div>
                                    </div>
                                }.into_any()
                            } else {
                                let (t2, p2) = (t.clone(), pu.clone());
                                view! {
                                    <div class="flex items-start gap-2">
                                        <span class="mt-2"><crate::marks::MarkButton key=mark_key.clone() shape=crate::marks::Shape::Hexagon size=14 /></span>
                                        <h1 class="min-w-0 flex-1 text-xl font-semibold [overflow-wrap:anywhere]">{t.clone()}</h1>
                                        <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| { title.set(t2.clone()); purpose.set(p2.clone()); editing.set(true); }>"Edit"</button>
                                    </div>
                                    <p class="whitespace-pre-wrap text-sm text-zinc-600 dark:text-zinc-400">{if pu.is_empty() { "Purpose: not said yet".to_owned() } else { pu.clone() }}</p>
                                    <crate::work::MadeBy session=made_by.clone() />
                                }.into_any()
                            }}
                            <div class="flex flex-wrap items-center gap-2 text-sm">
                                <StatePill state=p.state.clone() />
                                {p.late.then(|| view! { <span class="rounded bg-rose-100 px-1.5 py-0.5 text-[11px] font-medium text-rose-800 dark:bg-rose-900/40 dark:text-rose-300">"late"</span> })}
                                <span class="text-zinc-600 dark:text-zinc-400">{p.why.clone()}</span>
                            </div>
                        </header>
                        <ProjectContractPanels project=p.clone() />
                        <LinesPanel project=p.clone() />
                        {p.fields.offer.clone().filter(|_| active).map(|o| view! {
                            <div class="flex flex-wrap items-center gap-2 rounded-lg border border-emerald-300 bg-emerald-50 p-3 text-sm dark:border-emerald-800 dark:bg-emerald-950/30">
                                <span class="min-w-0 flex-1">{format!("Looks done: {}", o.evidence)}</span>
                                <button class=BUTTON on:click=move |_| patch(ProjectPatch { status: Some("done".into()), ..Default::default() })>"Close it"</button>
                                <button class=BUTTON_QUIET on:click=move |_| patch(ProjectPatch { dismiss_offer: true, ..Default::default() })>"Not yet"</button>
                            </div>
                        })}
                        {p.fields.phases.iter().filter(|_| active).find_map(|ph| ph.offer.clone().map(|o| (ph.id.clone(), ph.title.clone(), o))).map(|(ph, title, o)| {
                            let ph2 = ph.clone();
                            view! {
                                <div class="flex flex-wrap items-center gap-2 rounded-lg border border-emerald-300 bg-emerald-50 p-3 text-sm dark:border-emerald-800 dark:bg-emerald-950/30">
                                    <span class="min-w-0 flex-1">{format!("{title} looks done: {}", o.evidence)}</span>
                                    <button class=BUTTON on:click=move |_| phase_change(c6_api::projects::PhaseIn { action: "advance".into(), phase: ph.clone(), ..Default::default() })>"Next phase"</button>
                                    <button class=BUTTON_QUIET on:click=move |_| phase_change(c6_api::projects::PhaseIn { action: "dismiss".into(), phase: ph2.clone(), ..Default::default() })>"Not yet"</button>
                                </div>
                            }
                        })}
                        {move || advanced.get().map(|_| view! {
                            <div class="flex flex-wrap items-center gap-2 rounded-lg border border-sky-300 bg-sky-50 p-3 text-sm dark:border-sky-800 dark:bg-sky-950/30">
                                <span class="min-w-0 flex-1">"The phase is done. Bring the plan up to date with what it delivered?"</span>
                                <button class=BUTTON on:click=move |_| start_plan(c6_api::projects::ProjectPlanIn { update: true, ..Default::default() })>"Update the plan"</button>
                                <button class=BUTTON_QUIET on:click=move |_| advanced.set(None)>"Not now"</button>
                            </div>
                        })}
                        <PhaseStrip p=p.clone() change=phase_cb />
                        <section class="space-y-1 rounded-lg border border-zinc-200 p-3 dark:border-zinc-800">
                            <div class="flex items-center gap-2">
                                <h2 class="flex-1 text-xs font-medium uppercase tracking-wide text-muted">"Where we are"</h2>
                                {p.fields.note.as_ref().map(|n| view! { <span class="text-xs text-muted">{since(n.at)}</span> })}
                                <button class="text-xs text-muted hover:underline" title="Write it again now"
                                    on:click=move |_| spawn_local(async move {
                                        if let Err(e) = api::project_refresh(id.get_value()).await { error.set(Some(e)); }
                                    })>{crate::icons::icon(crate::icons::Icon::RefreshCw, crate::icons::Size::S14)}</button>
                            </div>
                            <p class="whitespace-pre-wrap text-sm">{match &p.fields.note {
                                Some(n) => n.text.clone(),
                                None => "No note yet: an agent writes one when work in the project opens, closes or moves in, or its documents change.".to_owned(),
                            }}</p>
                        </section>
                        <div class="flex flex-wrap gap-2">
                            {active.then(|| view! {
                                <button class=BUTTON_QUIET on:click=move |_| patch(ProjectPatch { status: Some("paused".into()), ..Default::default() })>"Pause"</button>
                                <button class=BUTTON_QUIET on:click=move |_| patch(ProjectPatch { status: Some("done".into()), ..Default::default() })>"Done"</button>
                                <button class=BUTTON_QUIET on:click=move |_| patch(ProjectPatch { status: Some("dropped".into()), ..Default::default() })>"Drop"</button>
                                <button class=BUTTON_QUIET on:click=move |_| merging.update(|m| *m = !*m)>"Merge…"</button>
                            })}
                            {(!active).then(|| view! {
                                <button class=BUTTON on:click=move |_| patch(ProjectPatch { status: Some("active".into()), ..Default::default() })>
                                    {if closed { "Reopen" } else { "Resume" }}
                                </button>
                            })}
                            <span class="flex-1"></span>
                            <StartWith current=p.fields.start_with.clone() realm=p.realm.clone() none="Start work: as set in the form"
                                on_pick=Callback::new(move |t| patch(ProjectPatch { start_with: Some(t), ..Default::default() })) />
                        </div>
                        {move || merging.get().then(|| {
                            let me = mine.clone();
                            view! {
                                <div class="flex flex-wrap items-center gap-2 text-sm">
                                    <span class="text-muted">"Merge into this:"</span>
                                    <select class=format!("{INPUT} min-w-0 max-w-full w-auto!") on:change=move |ev| {
                                        let from = event_target_value(&ev);
                                        if from.is_empty() { return; }
                                        merging.set(false);
                                        spawn_local(async move { apply(api::project_merge(id.get_value(), from).await) });
                                    }>
                                        <option value="">"Choose a project…"</option>
                                        {others.get().and_then(Result::ok).unwrap_or_default().into_iter().filter(|o| o.id != me).map(|o| view! {
                                            <option value=o.id.clone()>{o.fields.title.clone()}</option>
                                        }).collect_view()}
                                    </select>
                                </div>
                            }
                        })}
                        <Proposed p=p.clone() apply=apply_cb />
                        <QuickSessions p=p.clone() apply=apply_cb start=quick_cb adoptable=quick_adoptable adopt=quick_adopt />
                        <section class="space-y-1">
                            <div class="flex flex-wrap items-center gap-2">
                                <h2 class="flex-1 text-xs font-medium uppercase tracking-wide text-muted">{format!("Work ({} open)", open.len())}</h2>
                                {(active && p.fields.phases.iter().any(|x| x.state != "done")).then(|| view! {
                                    <button class=format!("{BUTTON_QUIET} text-xs") title="A work item to plan the next phase: its session proposes the phase's work and updates the plan"
                                        on:click=move |_| start_plan(c6_api::projects::ProjectPlanIn::default())>"Plan the next phase"</button>
                                })}
                            </div>
                            {if p.fields.phases.is_empty() {
                                open.into_iter().map(|w| view! { <WorkRow w project=id.get_value() phases=Vec::new() apply=apply_cb /> }).collect_view().into_any()
                            } else {
                                let mut groups: Vec<(String, String, String)> = p.fields.phases.iter().map(|x| (x.id.clone(), x.title.clone(), x.state.clone())).collect();
                                groups.push((String::new(), "In no phase".into(), String::new()));
                                let phases: Vec<(String, String)> = p.fields.phases.iter().map(|x| (x.id.clone(), x.title.clone())).collect();
                                groups.into_iter().filter_map(|(ph, title, state)| {
                                    let mine: Vec<_> = open.iter().filter(|w| w.phase == ph).cloned().collect();
                                    let all = p.work.iter().filter(|w| w.phase == ph).count();
                                    let closed_n = all - mine.len();
                                    if ph.is_empty() && mine.is_empty() { return None; }
                                    if state == "done" && mine.is_empty() { return None; }
                                    let phases = phases.clone();
                                    Some(view! {
                                        <PhaseGroup project=id.get_value() phase=ph title state count=format!("{closed_n} of {all} closed") active
                                            apply=apply_cb plan=plan_cb />
                                        {mine.into_iter().map(|w| view! { <WorkRow w project=id.get_value() phases=phases.clone() apply=apply_cb /> }).collect_view()}
                                    })
                                }).collect_view().into_any()
                            }}
                            <div class="flex min-w-0 flex-wrap items-center gap-2 pt-1 text-sm">
                                {active.then(|| view! {
                                    <button class=format!("{BUTTON_QUIET} text-xs") title="A new work item in this project; its sessions start as the project says"
                                        on:click=move |_| new_work.update(|n| *n = !*n)>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" New work"</button>
                                })}
                                <AdoptPick placeholder="+ Bring in open work…" class=format!("{INPUT} min-w-0 w-auto! max-w-full")
                                    title="Open work: what's in no project first, then work in other projects (choosing it moves it here)"
                                    items=Signal::derive(move || {
                                        all_work.get().and_then(Result::ok).unwrap_or_default().into_iter()
                                            .filter(|w| !in_it.contains(&w.id) && w.realm == realm.get_value())
                                            .map(|w| Adoptable::new(w.id, w.fields.title, w.project_title))
                                            .collect::<Vec<_>>()
                                    })
                                    on_pick=Callback::new(move |work: String| spawn_local(async move {
                                        apply(api::project_work(id.get_value(), work, String::new()).await)
                                    })) />
                            </div>
                            {move || new_work.get().then(|| view! { <NewWork project=id.get_value() phases=phase_list.clone() apply=apply_cb close=Callback::new(move |()| new_work.set(false)) /> })}
                        </section>
                        <Documents p=p.clone() apply=apply_cb />
                        {(!done.is_empty()).then(|| view! {
                            <section class="space-y-1">
                                <h2 class="text-xs font-medium uppercase tracking-wide text-muted">"Closed work"</h2>
                                {done.into_iter().map(|w| view! {
                                    <div class="flex items-center gap-2 px-2 py-0.5 text-sm text-muted">
                                        <StatePill state=w.state.clone() />
                                        <Go to=View::Work { id: w.id.clone() } class="min-w-0 flex-1 truncate hover:underline">{w.title.clone()}</Go>
                                        <span class="text-xs text-muted">{w.closed_at.map(since).unwrap_or_default()}</span>
                                    </div>
                                }).collect_view()}
                            </section>
                        })}
                    }.into_any()
                }
            }}
            {move || starting.get().map(|(first, seed, work, title)| {
                // The session opens in this column, so the page may be gone by now.
                let close = move |()| { starting.try_set(None); tick.try_update(|t| *t += 1); };
                let note = if title.starts_with("Plan") {
                    "It joins the planning work in this project. Its session proposes the phase's work for you to accept here, and brings the plan up to date."
                } else if title.starts_with("Quick") {
                    "A quick task in this project, with no work item: it gets the project's context and its documents. When it ends, archive it or keep it as work."
                } else {
                    "It joins work in this project that brings the plan up to date with what the phase delivered."
                };
                match seed.as_ref().map(crate::sessions::SessionSeed::from_session) {
                    Some(seed) => view! { <crate::sessions::SessionDialog title note first_message=first seed work on_close=close /> }.into_any(),
                    None => view! { <crate::sessions::SessionDialog title note first_message=first work on_close=close /> }.into_any(),
                }
            })}
        </main>
    }
}

fn contract_edit(text: &str, expected_version: u64) -> Result<c6_api::project_contract::ContractSet, String> {
    let contract = serde_json::from_str(text).map_err(|e| format!("Invalid contract: {e}"))?;
    Ok(c6_api::project_contract::ContractSet { expected_version, contract })
}

#[component]
fn ProjectContractPanels(project: ProjectItem) -> impl IntoView {
    use c6_api::project_contract::ProjectContract;
    let history = RwSignal::new(project.fields.contract_history);
    let current = Signal::derive(move || history.with(|h| h.last().cloned().unwrap_or_default()));
    let changed = Callback::new(move |contract: ProjectContract| {
        history.try_update(|h| h.push(contract));
    });
    view! {
        <ContractEditor id=project.id.clone() history current changed />
        <ProjectPrinciples id=project.id.clone() realm=project.realm.clone() current />
        <ProjectPrincipleReviews id=project.id.clone() />
        <crate::topologies::ProjectDefaultTopology id=project.id realm=project.realm current changed />
    }
}

fn correction_opt_in(mut settings: serde_json::Value, id: &str, on: bool) -> Result<serde_json::Value, String> {
    let entries = settings
        .get_mut("enabled_projects")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("Correction settings changed; reload before saving.")?;
    entries.retain(|p| p.as_str() != Some(id));
    if on {
        entries.push(serde_json::json!(id));
    }
    Ok(settings)
}

#[component]
fn ProjectPrinciples(id: String, realm: String, current: Signal<c6_api::project_contract::ProjectContract>) -> impl IntoView {
    let id = StoredValue::new(id);
    let realm = StoredValue::new(realm);
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let rules = crate::resources::local(move || {
        tick.track();
        api::project_principles(id.get_value())
    });
    let settings = crate::resources::local(move || {
        tick.track();
        api::get_setting_in("principles", realm.get_value())
    });
    let enabled = move || {
        settings
            .get()
            .and_then(Result::ok)
            .is_some_and(|s| s["enabled_projects"].as_array().is_some_and(|ids| ids.iter().any(|p| p.as_str() == Some(&id.get_value()))))
    };
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let statement = RwSignal::new(String::new());
    let card = RwSignal::new(None::<i64>);
    let scan_place = RwSignal::new(None::<String>);
    let place_text = move || {
        scan_place.get().unwrap_or_else(|| {
            let value = settings
                .get()
                .and_then(Result::ok)
                .and_then(|s| s["scan_places"].as_array()?.iter().find(|p| p["project"] == id.get_value()).cloned())
                .unwrap_or_else(|| serde_json::json!({"project":id.get_value(),"worker":"","cwd":"","connection":"","model":""}));
            serde_json::to_string_pretty(&value).unwrap_or_default()
        })
    };
    let save_place = move |_| {
        let text = place_text();
        let parsed = serde_json::from_str::<c6_api::principles::ScanPlace>(&text);
        let place = match parsed {
            Ok(p) if p.project == id.get_value() => p,
            _ => {
                error.set(Some("Scan placement must be valid JSON for this project.".into()));
                return;
            }
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let result = async {
                let mut s = api::get_setting_in("principles", realm.get_value()).await?;
                let mut places = s["scan_places"].as_array().cloned().unwrap_or_default();
                places.retain(|p| p["project"] != id.get_value());
                places.push(serde_json::to_value(place).map_err(|e| e.to_string())?);
                s["scan_places"] = serde_json::Value::Array(places);
                api::put_setting_in("principles", realm.get_value(), s).await
            }
            .await;
            match result {
                Ok(_) => scan_place.set(None),
                Err(e) => error.set(Some(e)),
            };
            busy.set(false);
            tick.update(|t| *t += 1);
        });
    };
    let toggle = move |_| {
        let on = !enabled();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            // Merge into a fresh settings read so other projects and matchers survive.
            let result = async {
                let s = api::get_setting_in("principles", realm.get_value()).await?;
                let s = correction_opt_in(s, &id.get_value(), on)?;
                api::put_setting_in("principles", realm.get_value(), s).await
            }
            .await;
            if let Err(e) = result {
                error.set(Some(e));
            }
            busy.set(false);
            tick.update(|t| *t += 1);
        });
    };
    let propose = move |_| {
        let text = statement.get_untracked().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let proposal = c6_api::principles::Proposal {
            scope: "project".into(),
            scope_ref: id.get_value(),
            statement: text,
            expected_contract_version: current.get_untracked().version,
            severity: "advisory".into(),
            action: "create".into(),
            ..Default::default()
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::propose_principle(&proposal).await {
                Ok(d) => {
                    card.set(Some(d.id));
                    statement.set(String::new());
                    tick.update(|t| *t += 1);
                }
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };
    view! {
        <details class="rounded-lg border border-zinc-200 p-3 text-sm dark:border-zinc-800" data-project-principles>
            <summary class="cursor-pointer font-medium">"Principles and correction drafts"</summary>
            <div class="mt-3 space-y-3">
                <p class="text-muted">"Accepted rules reach supported agents at a quiet boundary, separately from memory and roles. Injection is not acknowledgment. Existing-work scans use pinned inputs and a dedicated read-only session; missing placement or grants means incomplete coverage, not a pass. Author self-checks and frozen review inputs are shown separately below. No integration gate is enabled."</p>
                {move || error.get().map(|message| view! { <ErrorBox message /> })}
                <p>{move || if enabled() { "Correction drafts: on for this project." } else { "Correction drafts: off (shadow counts only; no cards or notifications)." }}</p>
                <button class=BUTTON_QUIET disabled=move || busy.get() || !matches!(settings.get(), Some(Ok(_))) on:click=toggle>
                    {move || if enabled() { "Turn correction drafts off" } else { "Enable correction drafts for this project" }}
                </button>
                {move || settings.get().and_then(Result::err).map(|e| view! { <p role="alert">{e}</p> })}
                <details data-principle-scan-place>
                    <summary class="cursor-pointer">"Dedicated scan placement"</summary>
                    <p class="text-muted">"Configure an explicit worker ID, separate folder, managed-model connection and model. Never use an active owner's checkout. Saving does not retry a past scan or change any artifact."</p>
                    <textarea class=INPUT aria-label="Principle scan placement JSON" prop:value=place_text
                        on:input=move |ev|scan_place.set(Some(event_target_value(&ev))) />
                    <button class=BUTTON_QUIET disabled=move || busy.get() || !matches!(settings.get(),Some(Ok(_))) on:click=save_place>"Save dedicated scan placement"</button>
                </details>
                <textarea class=INPUT aria-label="Proposed project principle" placeholder="A rule you want to review and accept"
                    prop:value=move || statement.get() on:input=move |ev| statement.set(event_target_value(&ev)) />
                <button class=BUTTON disabled=move || busy.get() || statement.get().trim().is_empty() on:click=propose>"Propose principle"</button>
                {move || card.get().map(|id| view! { <Go to=View::Decision { id } class="text-violet-600 underline">"Review proposed principle"</Go> })}
                {move || rules.get().and_then(Result::err).map(|e| view! { <p role="alert">{e}</p> })}
                <For each=move || rules.get().and_then(Result::ok).unwrap_or_default()
                    key=|r| r.to_string() children=move |r| {
                        let title = r["rule"]["statement"].as_str().unwrap_or_default().to_owned();
                        let status = format!("{} · v{}", r["state"].as_str().unwrap_or("unknown"), r["version"]);
                        let count=|key:&str|r["recalls"][key].as_u64().unwrap_or(0);
                        let recalls=format!("Recall: {} pending · {} acknowledged · {} unsupported · {} offline · {} obsolete · {} conflicts",
                            count("pending"),count("acknowledged"),count("unsupported"),count("offline"),count("obsolete"),count("conflicts"));
                        let scans=r["scans"].as_array().cloned().unwrap_or_default();
                        view! { <div class="rounded border border-zinc-200 p-2 dark:border-zinc-800">
                            <p class="whitespace-pre-wrap">{title}</p><p class="text-muted">{status}</p>
                            <p class="text-muted" data-principle-recalls>{recalls}</p>
                            <For each=move || scans.clone()
                                key=|s|s.to_string()
                                children=move |s|view!{<PrincipleScan scan=s tick busy error />} />
                            {r["card"].as_i64().map(|id| view! { <Go to=View::Decision { id } class="text-violet-600 underline">"Acceptance card"</Go> })}
                        </div> }
                    } />
            </div>
        </details>
    }
}

fn self_check_label(status: &str) -> &'static str {
    match status {
        "current_no_bends" => "Current author check — no bends declared (not independent review)",
        "current_with_bends" => "Current author check — bends need review; no exceptions granted",
        "stale" => "Stale author check — artifact, policy or scope changed; check again",
        "unavailable" => "Artifact unavailable — not checked",
        "omitted" => "Check omitted by evidence limit — incomplete coverage",
        _ => "Missing author check — not checked",
    }
}

#[component]
fn ProjectPrincipleReviews(id: String) -> impl IntoView {
    let id = StoredValue::new(id);
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let data = crate::resources::local(move || {
        tick.track();
        api::project_principle_reviews(id.get_value())
    });
    let rows = move |key: &str| data.get().and_then(Result::ok).and_then(|v| v[key].as_array().cloned()).unwrap_or_default();
    view! {
        <details class="rounded-lg border border-zinc-200 p-3 text-sm dark:border-zinc-800" data-principle-reviews>
            <summary class="cursor-pointer font-medium">"Author checks and frozen review inputs"</summary>
            <div class="mt-3 space-y-3">
                <p class="text-muted">"Self-check is the author's evidence, not independent review or a waiver. Plan/spec documents show missing or stale checks. Frozen baselines retain full rule versions, check forms, scope and contract. No merge gate, automatic reviewer or obligation settlement is enabled."</p>
                <p class="text-muted">"A candidate without its matching frozen baseline has incomplete review inputs. Capture them explicitly; do not infer historical policy from a commit or a current prompt."</p>
                <button class=BUTTON_QUIET on:click=move |_|tick.update(|t|*t+=1)>"Refresh review evidence"</button>
                {move || data.get().and_then(Result::err).map(|message|view!{<ErrorBox message />})}
                {move || data.get().is_none().then(||view!{<p>"Loading review evidence…"</p>})}
                {move || data.get().and_then(Result::ok).is_some_and(|v|v["truncated"]==true).then(||view!{<p role="status">"Bounded view: more evidence or documents exist. This is not complete coverage."</p>})}
                <For each=move || rows("presentations") key=|v|v["artifact_ref"].to_string() children=move |v| {
                    let reference=v["artifact_ref"].as_str().unwrap_or_default().to_owned();
                    let doc=reference.strip_prefix("doc:").unwrap_or_default().to_owned();
                    let label=self_check_label(v["status"].as_str().unwrap_or_default());
                    let bends=v["self_check"]["bends"].as_array().cloned().unwrap_or_default();
                    view!{<div class="rounded border border-zinc-200 p-2 dark:border-zinc-800" data-self-check>
                        <Go to=View::Docs{id:doc,target:None} class="break-words text-violet-600 underline">{reference}</Go>
                        <p>{label}</p>
                        <For each=move || bends.clone() key=|b|b.to_string() children=|b| {
                            let text=format!("{} v{}: {} · mitigation: {} · exception needed: {}",b["principle_id"].as_str().unwrap_or_default(),b["version"],b["reason"].as_str().unwrap_or_default(),b["alternative_or_mitigation"].as_str().unwrap_or_default(),b["exception_needed"]);
                            let evidence=serde_json::to_string(&b["evidence_refs"]).unwrap_or_default();
                            view!{<p class="break-words whitespace-pre-wrap">{text}</p><p class="break-words text-muted">{evidence}</p>}
                        } />
                    </div>}
                } />
                <For each=move || rows("baselines") key=|v|v["id"].to_string() children=|b| {
                    let id=b["id"].as_str().unwrap_or_default();
                    let href=format!("/api/v1/principles/reviews/{}",api::enc(id));
                    let text=format!("Frozen baseline {} · policy r{} · contract v{} · {} rules",id,b["request"]["policy_revision"],b["contract_version"],b["rule_count"]);
                    let binding=format!("Candidate {} · base {} · author {} · obligation {}",b["request"]["candidate_ref"].as_str().unwrap_or_default(),b["request"]["base_commit"].as_str().unwrap_or_default(),b["request"]["author_session"].as_str().unwrap_or_default(),b["request"]["review_obligation"].as_str().unwrap_or_default());
                    view!{<div class="rounded border border-zinc-200 p-2 dark:border-zinc-800" data-review-baseline>
                        <p class="break-words">{text}</p><p class="break-words text-muted">{binding}</p>
                        <a href=href target="_blank" rel="noopener" class="text-violet-600 underline">"Inspect immutable full snapshot (JSON)"</a>
                    </div>}
                } />
                <details><summary class="cursor-pointer">"Recent author receipts (not independent verdicts)"</summary>
                    <For each=move || rows("checks") key=|v|v["id"].to_string() children=|v| {
                        let text=serde_json::to_string_pretty(&v).unwrap_or_default();
                        view!{<pre class="max-h-64 overflow-auto whitespace-pre-wrap break-words text-xs">{text}</pre>}
                    } />
                </details>
            </div>
        </details>
    }
}

#[component]
fn PrincipleScan(scan: serde_json::Value, tick: RwSignal<u32>, busy: RwSignal<bool>, error: RwSignal<Option<String>>) -> impl IntoView {
    let id = scan["id"].as_str().unwrap_or_default().to_owned();
    let state = scan["state"].as_str().unwrap_or("unknown").to_owned();
    let retryable = matches!(state.as_str(), "skipped" | "incomplete") && scan["attempt"].as_u64().unwrap_or(0) < 2;
    let summary = format!(
        "Existing-work scan: {state} · {} findings · attempt {}",
        scan["findings"].as_u64().unwrap_or(0),
        scan["attempt"].as_u64().unwrap_or(0) + 1
    );
    let coverage = scan["coverage"].as_array().cloned().unwrap_or_default();
    let retry = move |_| {
        let id = id.clone();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(e) = api::retry_principle_scan(&id).await {
                error.set(Some(e));
            }
            busy.set(false);
            tick.update(|t| *t += 1);
        });
    };
    view! {
        <div data-principle-scan class="mt-2 rounded border border-zinc-200 p-2 dark:border-zinc-800">
            <p>{summary}</p>
            {scan["session"].as_str().map(|id|view!{<Go to=View::Session{id:id.to_owned(),target:None} class="text-violet-600 underline">"Read-only scan session"</Go>})}
            {scan["card"].as_i64().map(|id|view!{<Go to=View::Decision{id} class="text-violet-600 underline">"Review grouped remedies"</Go>})}
            <details><summary class="cursor-pointer">"Pinned coverage and skipped reasons"</summary>
                <For each=move || coverage.clone() key=|a|a["ref"].as_str().unwrap_or_default().to_owned() children=|a| {
                    let text=format!("{} @ {}: {} — {}",a["ref"].as_str().unwrap_or_default(),a["revision"].as_str().unwrap_or("unpinned"),a["status"].as_str().unwrap_or("unknown"),a["reason"].as_str().unwrap_or_default());
                    view!{<p class="break-words text-muted">{text}</p>}
                } />
            </details>
            {retryable.then(||view!{<button class=BUTTON_QUIET disabled=move || busy.get() on:click=retry>"Retry failed or skipped pins"</button>})}
        </div>
    }
}

/// Structured JSON keeps the full schema editable without hiding fields.
#[component]
fn ContractEditor(
    id: String,
    history: RwSignal<Vec<c6_api::project_contract::ProjectContract>>,
    current: Signal<c6_api::project_contract::ProjectContract>,
    changed: Callback<c6_api::project_contract::ProjectContract>,
) -> impl IntoView {
    use c6_api::project_contract::ContractContent;
    let id = StoredValue::new(id);
    let first = current.get_untracked();
    let version = RwSignal::new(first.version);
    let baseline = RwSignal::new(serde_json::to_string_pretty(&first.content).unwrap_or_default());
    let text = RwSignal::new(baseline.get_untracked());
    Effect::new(move |_| {
        let newer = current.get();
        if text.get_untracked() == baseline.get_untracked() {
            let json = serde_json::to_string_pretty(&newer.content).unwrap_or_default();
            version.set(newer.version);
            text.set(json.clone());
            baseline.set(json);
        }
    });
    let error = RwSignal::new(None::<String>);
    let saving = RwSignal::new(false);
    let save = move |_| {
        let change = match contract_edit(&text.get_untracked(), version.get_untracked()) {
            Ok(change) => change,
            Err(e) => {
                error.set(Some(e));
                return;
            }
        };
        saving.set(true);
        error.set(None);
        spawn_local(async move {
            match api::project_contract_set(id.get_value(), &change).await {
                Ok(contract) => {
                    version.set(contract.version);
                    let json = serde_json::to_string_pretty(&contract.content).unwrap_or_default();
                    text.set(json.clone());
                    baseline.set(json);
                    changed.run(contract);
                }
                Err(e) => error.set(Some(e)),
            }
            saving.set(false);
        });
    };
    view! {
        <details class="rounded-lg border p-3 text-sm">
            <summary class="cursor-pointer font-medium">{move || format!("Project contract (v{})", version.get())}</summary>
            <p class="my-2 text-muted">"Accepted operating instructions for every session in this project. Save creates a revision; agents may only propose changes. Item provenance is assigned when you save. Do not put secret values here; use references."</p>
            {move || error.get().map(|message| view! { <ErrorBox message /> })}
            <textarea class=format!("{INPUT} min-h-[20rem] font-mono text-xs") aria-label="Project contract JSON"
                prop:value=move || text.get() on:input=move |ev| text.set(event_target_value(&ev)) />
            <button class=BUTTON disabled=move || saving.get() on:click=save>"Save contract"</button>
            <button class=BUTTON_QUIET on:click=move |_| {
                match serde_json::from_str::<ContractContent>(&text.get_untracked()) {
                    Ok(mut content) => {
                        let starter = c6_api::lines::starter();
                        if !content.lines.iter().any(|l| l.value.name == starter.name) {
                            content.lines.push(c6_api::project_contract::ContractItem { value: starter, ..Default::default() });
                            text.set(serde_json::to_string_pretty(&content).unwrap_or_default());
                        }
                    }
                    Err(e) => error.set(Some(format!("Invalid contract: {e}"))),
                }
            }>"Copy starter line into draft"</button>
            <details class="mt-3">
                <summary class="cursor-pointer">"Change history"</summary>
                {move || history.get().into_iter().rev().map(|c| view! {
                    <details class="my-2">
                        <summary>{format!("v{} · {} · {}", c.version, c.provenance.by, c.provenance.at)}</summary>
                        <pre class="overflow-auto whitespace-pre-wrap text-xs">{serde_json::to_string_pretty(&c).unwrap_or_default()}</pre>
                    </details>
                }).collect_view()}
            </details>
        </details>
    }
}

#[component]
fn LinesPanel(project: ProjectItem) -> impl IntoView {
    let id = StoredValue::new(project.id);
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let loaded = crate::resources::local(move || {
        tick.track();
        api::project_lines(id.get_value())
    });
    let work = RwSignal::new(String::new());
    let line = RwSignal::new(String::new());
    let owner = RwSignal::new(String::new());
    let priority = RwSignal::new(0i32);
    let error = RwSignal::new(None::<String>);
    let saving = RwSignal::new(false);
    let enroll = move |_| {
        let input = c6_api::lines::Enroll {
            work: work.get_untracked(),
            line: line.get_untracked(),
            owner_session: owner.get_untracked(),
            priority: priority.get_untracked(),
        };
        saving.set(true);
        spawn_local(async move {
            match api::project_line_enroll(id.get_value(), &input).await {
                Ok(_) => {
                    error.set(None);
                    tick.update(|t| *t += 1);
                }
                Err(e) => error.set(Some(e)),
            }
            saving.set(false);
        });
    };
    let assign = move |_| {
        let input = c6_api::lines::AssignOwner { work: work.get_untracked(), owner_session: owner.get_untracked() };
        saving.set(true);
        spawn_local(async move {
            match api::project_line_assign(id.get_value(), &input).await {
                Ok(_) => {
                    error.set(None);
                    tick.update(|t| *t += 1);
                }
                Err(e) => error.set(Some(e)),
            }
            saving.set(false);
        });
    };
    view! {
        <section class="space-y-3 rounded-lg border p-3 text-sm" aria-label="Project lines">
            <h2 class="font-medium">"Lines"</h2>
            <p class="text-muted">"Adopt a line in the project contract first. Gates advance from recorded evidence, not agent reports. Stage owners are attached work sessions; assigning another owner starts a fresh run."</p>
            {move || error.get().map(|message| view! { <ErrorBox message /> })}
            {move || loaded.get().map(|result| match result {
                Err(message) => view! { <ErrorBox message /> }.into_any(),
                Ok(data) if data.columns.is_empty() => view! { <p class="text-muted">"No adopted lines. Copy the starter in the contract editor, edit it and save to adopt it."</p> }.into_any(),
                Ok(data) => view! {
                    <div class="flex gap-3 overflow-x-auto" data-line-columns="">
                        {data.columns.into_iter().map(|column| view! {
                            <section class="min-w-48 flex-1 space-y-2 rounded bg-zinc-100 p-2 dark:bg-zinc-900">
                                <h3 class="font-medium">{format!("{} · {}", column.line, column.stage)}</h3>
                                {column.cards.into_iter().map(|card| view! {
                                    <article class="space-y-1 rounded border bg-white p-2 dark:bg-zinc-950" data-line-card="">
                                        <Go to=View::Work { id: card.work.clone() } class="font-medium underline">{card.title}</Go>
                                        <p class="text-xs text-muted">{format!("{} · {}s in stage", card.last_outcome, card.stage_ms / 1000)}</p>
                                        <p class="break-all text-xs text-muted">{format!("Owner: {}", card.owner_session)}</p>
                                    </article>
                                }).collect_view()}
                            </section>
                        }).collect_view()}
                    </div>
                }.into_any(),
            })}
            <details>
                <summary class="cursor-pointer">"Put work on a line / assign owner"</summary>
                <div class="mt-2 grid gap-2">
                    <input class=INPUT aria-label="Work item ID" placeholder="Work item ID" prop:value=move || work.get() on:input=move |ev| work.set(event_target_value(&ev)) />
                    <input class=INPUT aria-label="Adopted line name" placeholder="Adopted line name" prop:value=move || line.get() on:input=move |ev| line.set(event_target_value(&ev)) />
                    <input class=INPUT aria-label="Owner session ID" placeholder="Attached owner session ID" prop:value=move || owner.get() on:input=move |ev| owner.set(event_target_value(&ev)) />
                    <input class=INPUT type="number" aria-label="Queue priority" prop:value=move || priority.get().to_string() on:input=move |ev| priority.set(event_target_value(&ev).parse().unwrap_or(0)) />
                    <div class="flex gap-2">
                        <button class=BUTTON disabled=move || saving.get() on:click=enroll>"Put on line"</button>
                        <button class=BUTTON_QUIET disabled=move || saving.get() on:click=assign>"Assign owner"</button>
                    </div>
                </div>
            </details>
        </section>
    }
}

#[cfg(test)]
mod contract_editor_tests {
    use super::contract_edit;

    #[test]
    fn self_check_states_never_claim_independent_review_or_an_exception() {
        assert!(super::self_check_label("current_no_bends").contains("not independent"));
        assert!(super::self_check_label("current_with_bends").contains("no exceptions"));
        assert!(super::self_check_label("stale").contains("check again"));
        assert!(super::self_check_label("unknown").contains("not checked"));
    }

    #[test]
    fn correction_opt_in_preserves_other_projects_and_matchers() {
        let settings = serde_json::json!({"enabled_projects":["other"],"fallback":false,"phrases":{"concession":["agreed"]}});
        let on = super::correction_opt_in(settings.clone(), "this", true).unwrap();
        assert_eq!(on["enabled_projects"], serde_json::json!(["other", "this"]));
        assert_eq!(on["phrases"], settings["phrases"]);
        assert_eq!(super::correction_opt_in(on, "this", false).unwrap(), settings);
        assert!(super::correction_opt_in(serde_json::json!({}), "this", true).is_err());
    }

    #[test]
    fn contract_editor_validates_json_and_keeps_the_base_version() {
        let edit = contract_edit(r#"{"architecture_rules":[{"value":"Keep interfaces small"}]}"#, 7).unwrap();
        assert_eq!(edit.expected_version, 7);
        assert_eq!(edit.contract.architecture_rules[0].value, "Keep interfaces small");
        assert!(contract_edit("not json", 7).is_err());
        assert!(contract_edit(r#"{"unrecognized_policy":true}"#, 7).is_err());
    }
}

/// Quick sessions (docs/projects.md §3.1): in the project with no work
/// item. Running ones first; an ended one waits for you to archive it or
/// keep it as work.
#[component]
fn QuickSessions(
    p: ProjectItem,
    apply: Callback<Result<ProjectItem, String>>,
    start: Callback<()>,
    adoptable: Signal<Vec<Adoptable>>,
    adopt: Callback<String>,
) -> impl IntoView {
    let active = p.fields.status == "active";
    if p.live_sessions.is_empty() && !active {
        return ().into_any();
    }
    let project = StoredValue::new(p.id.clone());
    let pill = |state: &str| match state {
        "running" => ("running", "bg-sky-100 text-sky-800 dark:bg-sky-900/40 dark:text-sky-300"),
        "needs_you" => ("needs you", "bg-amber-100 text-amber-800 dark:bg-amber-900/40 dark:text-amber-300"),
        "failed" => ("failed", "bg-rose-100 text-rose-800 dark:bg-rose-900/40 dark:text-rose-300"),
        _ => ("ended", "bg-amber-100 text-amber-800 dark:bg-amber-900/40 dark:text-amber-300"),
    };
    let n = p.live_sessions.len();
    let rows = p
        .live_sessions
        .into_iter()
        .map(|q| {
            let (label, class) = pill(&q.state);
            let sid = StoredValue::new(q.id.clone());
            let ended = q.state != "running";
            view! {
                <div class="flex items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-900">
                    <span class=format!("rounded px-1.5 py-0.5 text-[11px] font-medium {class}")>{label}</span>
                    <Go to=View::session(q.id.clone()) class="min-w-0 flex-1 truncate hover:underline">{q.title}</Go>
                    <span class="text-xs text-muted">{since(q.at)}</span>
                    {ended.then(|| view! {
                        <button class=format!("{BUTTON_QUIET} text-xs") title="A work item in this project, with this session attached: for something you mean to finish"
                            on:click=move |_| spawn_local(async move {
                                let r = api::project_session_promote(project.get_value(), sid.get_value()).await;
                                match r {
                                    Ok(_) => apply.run(api::project_get(project.get_value()).await),
                                    Err(e) => apply.run(Err(e)),
                                }
                            })>"Keep as work"</button>
                        <button class=format!("{BUTTON_QUIET} text-xs") title="Done with it: the session is archived and leaves the project"
                            on:click=move |_| spawn_local(async move {
                                apply.run(api::project_session_archive(project.get_value(), sid.get_value()).await)
                            })>"Archive"</button>
                    })}
                </div>
            }
        })
        .collect_view();
    view! {
        <section class="space-y-1">
            <div class="flex min-w-0 flex-wrap items-center gap-2">
                <h2 class="min-w-0 flex-1 text-xs font-medium uppercase tracking-wide text-muted">{format!("Sessions ({n})")}</h2>
                {active.then(|| view! {
                    <button class=format!("{BUTTON_QUIET} text-xs") title="A quick task in this project with no work item, such as drafting a doc"
                        on:click=move |_| start.run(())>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" Session"</button>
                    <AdoptPick placeholder="Attach a session…" class="min-w-0 max-w-full cursor-pointer rounded bg-transparent px-1 text-xs text-muted hover:bg-zinc-200/60 @sm/view:max-w-56 dark:hover:bg-zinc-800"
                        title="A running session as a quick session here: free ones first, then ones serving work or in another project (choosing it moves it here)"
                        items=adoptable on_pick=adopt />
                })}
            </div>
            {if n == 0 {
                view! { <p class="px-2 text-xs text-muted">"No quick sessions. Start one for a task that won't outlive it."</p> }.into_any()
            } else {
                rows.into_any()
            }}
        </section>
    }
    .into_any()
}

/// The phases in order: done ✓, the current one marked (with its target,
/// and late), upcoming ones; click one to change it, or add one.
#[component]
fn PhaseStrip(p: ProjectItem, change: Callback<c6_api::projects::PhaseIn>) -> impl IntoView {
    use c6_api::projects::PhaseIn;
    let editing = RwSignal::new(None::<String>);
    let (title, done_when, target) = (RwSignal::new(String::new()), RwSignal::new(String::new()), RwSignal::new(String::new()));
    let today = crate::util::today();
    let phases = p.fields.phases.clone();
    let n = phases.len();
    let save = move || {
        let which = editing.get_untracked().unwrap_or_default();
        let c = PhaseIn {
            action: if which.is_empty() { "add" } else { "edit" }.into(),
            phase: which,
            title: Some(title.get_untracked()),
            done_when: Some(done_when.get_untracked()),
            target: Some(target.get_untracked()),
            ..Default::default()
        };
        editing.set(None);
        change.run(c);
    };
    let open_editor = move |ph: Option<c6_api::projects::Phase>| {
        let ph = ph.unwrap_or_default();
        title.set(ph.title);
        done_when.set(ph.done_when);
        target.set(ph.target);
        editing.set(Some(ph.id));
    };
    let counts: Vec<(String, usize, usize)> = phases
        .iter()
        .map(|x| {
            let all = p.work.iter().filter(|w| w.phase == x.id).count();
            let closed = p.work.iter().filter(|w| w.phase == x.id && matches!(w.state.as_str(), "done" | "dropped")).count();
            (x.id.clone(), closed, all)
        })
        .collect();
    view! {
        <section class="space-y-2">
            <div class="flex flex-wrap items-stretch gap-1">
                {phases.iter().enumerate().map(|(i, ph)| {
                    let late = ph.state == "current" && !ph.target.is_empty() && ph.target < today;
                    let class = match ph.state.as_str() {
                        "done" => "border-emerald-300 bg-emerald-50 text-emerald-900 dark:border-emerald-800 dark:bg-emerald-950/30 dark:text-emerald-200",
                        "current" => "border-violet-400 bg-violet-50 text-violet-900 ring-1 ring-violet-400 dark:border-violet-600 dark:bg-violet-950/40 dark:text-violet-200",
                        _ => "border-zinc-200 text-zinc-600 dark:border-zinc-800 dark:text-zinc-400",
                    };
                    let (_, closed, all) = counts[i].clone();
                    let one = ph.clone();
                    view! {
                        <button class=format!("min-w-[7rem] flex-1 rounded-md border px-2 py-1 text-left text-xs {class}") title=ph.done_when.clone()
                            on:click=move |_| open_editor(Some(one.clone()))>
                            <div class="flex items-center gap-1 font-medium">
                                {(ph.state == "done").then(crate::icons::check)}
                                <span class="truncate">{ph.title.clone()}</span>
                            </div>
                            <div class="flex gap-1 text-[11px] opacity-80">
                                <span>{if all == 0 { "no work yet".to_owned() } else { format!("{closed} of {all} closed") }}</span>
                                {(!ph.target.is_empty()).then(|| view! { <span>{format!("· {}", ph.target)}</span> })}
                                {late.then(|| view! { <span class="font-semibold text-rose-700 dark:text-rose-400">"late"</span> })}
                            </div>
                        </button>
                    }
                }).collect_view()}
                <button class="rounded-md border border-dashed border-zinc-300 px-2 py-1 text-xs text-muted hover:bg-zinc-50 dark:border-zinc-700 dark:hover:bg-zinc-900"
                    title="Phases are optional: an ordered list, each with what done means" on:click=move |_| open_editor(None)>
                    {crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}{if n == 0 { " Phases" } else { " Phase" }}
                </button>
            </div>
            {move || editing.get().map(|which| {
                let existing = phases.iter().position(|x| x.id == which);
                let state = existing.map(|i| phases[i].state.clone()).unwrap_or_default();
                let (w1, w2, w3, w4) = (which.clone(), which.clone(), which.clone(), which.clone());
                view! {
                    <div class="space-y-2 rounded-lg border border-zinc-200 p-3 text-sm dark:border-zinc-800">
                        <input class=INPUT placeholder="The phase: Pilot with one team" prop:value=move || title.get() on:input=move |ev| title.set(event_target_value(&ev)) />
                        <input class=INPUT placeholder="Done when: the team uses it daily for a week" prop:value=move || done_when.get() on:input=move |ev| done_when.set(event_target_value(&ev)) />
                        <label class="flex items-center gap-2 text-xs text-muted">"Target date"
                            <input type="date" class=format!("{INPUT} w-auto!") prop:value=move || target.get() on:input=move |ev| target.set(event_target_value(&ev)) />
                        </label>
                        <div class="flex flex-wrap items-center gap-2">
                            {existing.map(|i| view! {
                                {(state != "current").then(|| view! {
                                    <button class=BUTTON_QUIET title="Make it the current phase" on:click=move |_| { editing.set(None); change.run(PhaseIn { action: "start".into(), phase: w1.clone(), ..Default::default() }); }>"Make current"</button>
                                })}
                                {(i > 0).then(|| view! {
                                    <button class=BUTTON_QUIET title="Earlier" on:click=move |_| { editing.set(None); change.run(PhaseIn { action: "move".into(), phase: w2.clone(), to: Some(i - 1), ..Default::default() }); }>{crate::icons::chevron_left()}</button>
                                })}
                                {(i + 1 < n).then(|| view! {
                                    <button class=BUTTON_QUIET title="Later" on:click=move |_| { editing.set(None); change.run(PhaseIn { action: "move".into(), phase: w3.clone(), to: Some(i + 1), ..Default::default() }); }>{crate::icons::chevron_right()}</button>
                                })}
                                <button class=format!("{BUTTON_QUIET} text-red-600") title="Its work stays in the project, in no phase"
                                    on:click=move |_| { editing.set(None); change.run(PhaseIn { action: "remove".into(), phase: w4.clone(), ..Default::default() }); }>"Remove"</button>
                            })}
                            <span class="flex-1"></span>
                            <button class=BUTTON_QUIET on:click=move |_| editing.set(None)>"Cancel"</button>
                            <button class=BUTTON on:click=move |_| save()>{if existing.is_some() { "Save" } else { "Add" }}</button>
                        </div>
                    </div>
                }
            })}
        </section>
    }
}

/// A phase's heading over its open work: how much is closed, new work in
/// it, and planning it.
#[component]
fn PhaseGroup(
    project: String,
    phase: String,
    title: String,
    state: String,
    count: String,
    active: bool,
    apply: Callback<Result<ProjectItem, String>>,
    plan: Callback<c6_api::projects::ProjectPlanIn>,
) -> impl IntoView {
    let adding = RwSignal::new(false);
    let new_title = RwSignal::new(String::new());
    let (project, phase) = (StoredValue::new(project), StoredValue::new(phase));
    let add = move || {
        let t = new_title.get_untracked();
        if t.trim().is_empty() {
            return;
        }
        adding.set(false);
        new_title.set(String::new());
        spawn_local(async move {
            apply.run(api::project_new_work(project.get_value(), t, String::new(), phase.get_value()).await);
        });
    };
    let real = !phase.get_value().is_empty();
    view! {
        <div class="flex flex-wrap items-center gap-2 pt-2 text-xs text-muted">
            <span class=format!("font-medium {}", if state == "current" { "text-violet-700 dark:text-violet-400" } else { "" })>{title}</span>
            {real.then(|| view! { <span>{count}</span> })}
            <span class="flex-1"></span>
            {(active && real).then(|| view! {
                <button class="hover:underline" on:click=move |_| adding.update(|a| *a = !*a)>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" Work"</button>
                {(state != "done").then(|| view! {
                    <button class="hover:underline" title="A session that proposes this phase's work and updates the plan"
                        on:click=move |_| plan.run(c6_api::projects::ProjectPlanIn { phase: phase.get_value(), ..Default::default() })>"Plan it"</button>
                })}
            })}
        </div>
        {move || adding.get().then(|| view! {
            <div class="flex gap-2">
                <input class=INPUT placeholder="New work in this phase" prop:value=move || new_title.get()
                    on:input=move |ev| new_title.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add() } />
                <button class=BUTTON on:click=move |_| add()>"Add"</button>
            </div>
        })}
    }
}

/// A new work item in the project: its title, what done means, and its
/// phase when the project has phases (the current one unless you pick
/// another). Its sessions start as the project's "Start with" says.
#[component]
fn NewWork(
    project: String,
    phases: Vec<(String, String, bool)>,
    apply: Callback<Result<ProjectItem, String>>,
    close: Callback<()>,
) -> impl IntoView {
    let project = StoredValue::new(project);
    let title = RwSignal::new(String::new());
    let done_when = RwSignal::new(String::new());
    let phase = RwSignal::new(phases.iter().find(|x| x.2).map(|x| x.0.clone()).unwrap_or_default());
    let add = move || {
        let t = title.get_untracked();
        if t.trim().is_empty() {
            return;
        }
        // Closing disposes the form: read it all first.
        let (p, d, ph) = (project.get_value(), done_when.get_untracked(), phase.get_untracked());
        close.run(());
        spawn_local(async move { apply.run(api::project_new_work(p, t, d, ph).await) });
    };
    let enter = move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Enter" {
            add()
        }
    };
    view! {
        <div class="space-y-2 rounded-lg border border-zinc-200 p-3 text-sm dark:border-zinc-800" data-new-work="">
            <input class=INPUT placeholder="New work: what you mean to finish" prop:value=move || title.get()
                on:input=move |ev| title.set(event_target_value(&ev)) on:keydown=enter />
            <input class=INPUT placeholder="Done when (optional): how you'll know it's finished" prop:value=move || done_when.get()
                on:input=move |ev| done_when.set(event_target_value(&ev)) on:keydown=enter />
            <div class="flex flex-wrap items-center gap-2">
                {(!phases.is_empty()).then(|| view! {
                    <label class="flex items-center gap-1 text-xs text-muted">"Phase"
                        <select class=format!("{INPUT} w-auto! py-0.5 text-xs") on:change=move |ev| phase.set(event_target_value(&ev))>
                            {phases.iter().map(|(id, t, current)| view! { <option value=id.clone() selected=*current>{t.clone()}</option> }).collect_view()}
                            <option value="">"No phase"</option>
                        </select>
                    </label>
                })}
                <span class="flex-1"></span>
                <button class=BUTTON_QUIET on:click=move |_| close.run(())>"Cancel"</button>
                <button class=BUTTON on:click=move |_| add()>"Add"</button>
            </div>
        </div>
    }
}

/// Work a planning session proposed, for you to accept or dismiss.
#[component]
fn Proposed(p: ProjectItem, apply: Callback<Result<ProjectItem, String>>) -> impl IntoView {
    let id = StoredValue::new(p.id.clone());
    let phase_title = |ph: &str| p.fields.phases.iter().find(|x| x.id == ph).map(|x| x.title.clone());
    let decide = move |proposal: String, accept: bool| {
        spawn_local(async move { apply.run(api::project_proposed(id.get_value(), proposal, accept).await) });
    };
    (!p.fields.proposed.is_empty()).then(|| view! {
        <section class="space-y-1 rounded-lg border border-violet-200 p-3 dark:border-violet-900">
            <h2 class="text-xs font-medium uppercase tracking-wide text-muted">"Proposed work"</h2>
            {p.fields.proposed.iter().map(|x| {
                let (a, b) = (x.id.clone(), x.id.clone());
                view! {
                    <div class="flex flex-wrap items-center gap-2 text-sm">
                        <span class="min-w-0 flex-1 basis-full break-words @sm/view:basis-0">
                            <span class="font-medium">{x.title.clone()}</span>
                            {(!x.done_when.is_empty()).then(|| view! { <span class="ml-2 text-xs text-muted">{format!("done when {}", x.done_when)}</span> })}
                            {phase_title(&x.phase).map(|t| view! { <span class="ml-2 text-xs text-violet-700 dark:text-violet-400">{t}</span> })}
                        </span>
                        <button class=format!("{BUTTON} text-xs") on:click=move |_| decide(a.clone(), true)>"Accept"</button>
                        <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| decide(b.clone(), false)>"Dismiss"</button>
                    </div>
                }
            }).collect_view()}
        </section>
    })
}

/// A piece of open work in the project, with a way out.
#[component]
fn WorkRow(
    w: c6_api::projects::ProjectWork,
    project: String,
    phases: Vec<(String, String)>,
    apply: Callback<Result<ProjectItem, String>>,
) -> impl IntoView {
    let wid = w.id.clone();
    let (moving, moving_project) = (w.id.clone(), project.clone());
    let current = w.phase.clone();
    view! {
        <div class="flex flex-wrap items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-900">
            <span class=format!("shrink-0 rounded px-1.5 py-0.5 text-[11px] font-medium {}", state_class(if w.state == "needs_you" { "needs_you" } else if w.state == "moving" { "moving" } else { "" }))>
                {c6_api::work::state_label(&w.state)}
            </span>
            <crate::marks::ValueGlyph key=format!("work:{}", w.id) />
            <span class="min-w-0 flex-1 truncate">
                <Go to=View::Work { id: w.id.clone() } class="text-violet-700 hover:underline dark:text-violet-400" title=w.why.clone()>{w.title.clone()}</Go>
                {(!w.why.is_empty()).then(|| view! { <span class="ml-2 text-xs text-muted">{w.why.clone()}</span> })}
            </span>
            <span class="shrink-0 text-xs text-muted">{(w.moved_at > 0).then(|| since(w.moved_at))}</span>
            {(!phases.is_empty()).then(|| view! {
                <select class="max-w-full rounded border-none bg-transparent text-xs text-muted" title="Its phase"
                    on:change=move |ev| {
                        let (p, w) = (moving_project.clone(), moving.clone());
                        let phase = event_target_value(&ev);
                        spawn_local(async move { apply.run(api::project_work(p, w, phase).await) });
                    }>
                    <option value="" selected=current.is_empty()>"No phase"</option>
                    {phases.iter().map(|(id, t)| view! { <option value=id.clone() selected=*id == current>{t.clone()}</option> }).collect_view()}
                </select>
            })}
            <button class="shrink-0 text-xs text-muted hover:text-red-600" title="Take it out of the project (it stays in your work)"
                on:click=move |_| {
                    let (p, d) = (project.clone(), ProjectDetach { work: Some(wid.clone()), ..Default::default() });
                    spawn_local(async move { apply.run(api::project_detach(p, &d).await) });
                }>{crate::icons::x()}</button>
        </div>
    }
}

/// A project's documents with their roles (the plan first), a way to add
/// one or start a new one, and its links.
#[component]
fn Documents(p: ProjectItem, apply: Callback<Result<ProjectItem, String>>) -> impl IntoView {
    let id = StoredValue::new(p.id.clone());
    let all_docs = crate::util::kept("docs:all", || async { api::docs_list(&c6_api::docs::DocQuery::default()).await });
    let mine: Vec<String> = p.docs.iter().map(|d| d.doc.clone()).collect();
    let role = RwSignal::new(String::new());
    let (link, link_title) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let set_role = move |doc: String, r: String| spawn_local(async move { apply.run(api::project_doc(id.get_value(), doc, r).await) });
    let ws = use_workspace();
    let col = use_column();
    let title = StoredValue::new(p.fields.title.clone());
    let new_doc = move |kind: &'static str| {
        let n = c6_api::docs::DocNew {
            kind: if kind == "markdown" { "doc" } else { kind }.into(),
            title: format!("{}: new {kind}", title.get_value()),
            ..Default::default()
        };
        spawn_local(async move {
            match api::doc_create(&n).await {
                Ok(d) => {
                    let did = d.summary.id.clone();
                    if kind == "markdown" {
                        crate::docs::open_new_markdown(&did);
                    }
                    apply.run(api::project_doc(id.get_value(), did.clone(), String::new()).await);
                    match col {
                        Some(c) => c.open(View::Docs { id: did, target: None }, How::Beside),
                        None => ws.open(None, View::Docs { id: did, target: None }, How::Beside),
                    }
                }
                Err(e) => apply.run(Err(e)),
            }
        });
    };
    let add_link = move || {
        let (r, t) = (link.get_untracked(), link_title.get_untracked());
        if r.trim().is_empty() {
            return;
        }
        link.set(String::new());
        link_title.set(String::new());
        spawn_local(async move { apply.run(api::project_link(id.get_value(), r, t).await) });
    };
    view! {
        <section class="space-y-1">
            <h2 class="text-xs font-medium uppercase tracking-wide text-muted">"Documents"</h2>
            {p.docs.iter().map(|d| {
                let doc = d.doc.clone();
                let doc2 = d.doc.clone();
                let current = d.role.clone();
                let mark = if d.kind == "deck" { crate::icons::chart() } else { crate::icons::file() };
                let title = d.title.clone();
                view! {
                    <div class="flex items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-900">
                        <Go to=View::Docs { id: d.doc.clone(), target: None } class="min-w-0 flex-1 truncate text-sky-700 hover:underline dark:text-sky-400">
                            {mark}" "{title}
                        </Go>
                        {d.archived_at.is_some().then(|| view! {
                            <span class="shrink-0 rounded-full bg-zinc-100 px-2 py-0.5 text-xs text-muted dark:bg-zinc-800">"Archived"</span>
                        })}
                        <span class="shrink-0 text-xs text-muted">{(d.updated_at > 0).then(|| since(d.updated_at))}</span>
                        <select class="shrink-0 cursor-pointer rounded bg-transparent px-1 text-xs text-muted hover:bg-zinc-200/60 dark:hover:bg-zinc-800"
                            title="Its role in the project" on:change=move |ev| set_role(doc.clone(), event_target_value(&ev))>
                            {["", "plan", "spec", "notes", "review"].into_iter().map(|r| view! {
                                <option value=r selected=current == r>{if r.is_empty() { "no role" } else { r }}</option>
                            }).collect_view()}
                        </select>
                        <button class="shrink-0 text-xs text-muted hover:text-red-600" title="Take it off the project (the document stays)"
                            on:click=move |_| {
                                let d = ProjectDetach { doc: Some(doc2.clone()), ..Default::default() };
                                spawn_local(async move { apply.run(api::project_detach(id.get_value(), &d).await) });
                            }>{crate::icons::x()}</button>
                    </div>
                }
            }).collect_view()}
            <div class="flex flex-wrap items-center gap-2 pt-1 text-sm">
                <select class=format!("{INPUT} min-w-0 w-auto! max-w-full @sm/view:max-w-64") on:change=move |ev| {
                    let doc = event_target_value(&ev);
                    if doc.is_empty() { return; }
                    set_role(doc, role.get_untracked());
                }>
                    <option value="">"+ Add a document…"</option>
                    {move || all_docs.get().and_then(Result::ok).unwrap_or_default().into_iter().filter(|d| !mine.contains(&d.id)).map(|d| view! {
                        <option value=d.id.clone()>{d.title.clone()}</option>
                    }).collect_view()}
                </select>
                <select class=format!("{INPUT} w-auto!") title="Its role" on:change=move |ev| role.set(event_target_value(&ev))>
                    <option value="">"no role"</option>
                    <option value="plan">"plan"</option>
                    <option value="spec">"spec"</option>
                    <option value="notes">"notes"</option>
                    <option value="review">"review"</option>
                </select>
                <button class=BUTTON_QUIET on:click=move |_| new_doc("doc")>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" New doc"</button>
                <button class=BUTTON_QUIET on:click=move |_| new_doc("markdown")>"New doc from Markdown"</button>
                <button class=BUTTON_QUIET on:click=move |_| new_doc("deck")>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" New deck"</button>
            </div>
            <h2 class="pt-2 text-xs font-medium uppercase tracking-wide text-muted">"Links"</h2>
            {p.fields.links.iter().map(|l| {
                let r = l.reference.clone();
                let href = if r.starts_with("http") { r.clone() } else { String::new() };
                let text = if l.title.is_empty() { l.reference.clone() } else { l.title.clone() };
                view! {
                    <div class="flex items-center gap-2 px-2 py-0.5 text-sm">
                        {if href.is_empty() {
                            view! { <span class="min-w-0 flex-1 truncate">{text}</span> }.into_any()
                        } else {
                            view! { <a href=href target="_blank" rel="noopener noreferrer" class="min-w-0 flex-1 truncate text-sky-700 hover:underline dark:text-sky-400">{text}" "{crate::icons::icon(crate::icons::Icon::ExternalLink, crate::icons::Size::S14)}</a> }.into_any()
                        }}
                        <button class="shrink-0 text-xs text-muted hover:text-red-600" title="Remove link" on:click=move |_| {
                            let d = ProjectDetach { link: Some(r.clone()), ..Default::default() };
                            spawn_local(async move { apply.run(api::project_detach(id.get_value(), &d).await) });
                        }>{crate::icons::x()}</button>
                    </div>
                }
            }).collect_view()}
            <div class="flex flex-col gap-2 @sm/view:flex-row">
                <input class=format!("{INPUT} min-w-0 flex-1") placeholder="A link: URL, record:<collection>:<id>, decision:<id>" prop:value=move || link.get()
                    on:input=move |ev| link.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add_link() } />
                <input class=format!("{INPUT} min-w-0 @sm/view:w-40!") placeholder="Its name" prop:value=move || link_title.get()
                    on:input=move |ev| link_title.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add_link() } />
                <button class=BUTTON_QUIET on:click=move |_| add_link()>"Link"</button>
            </div>
        </section>
    }
}

/// A project's or work item's "start with" template (docs/dev-starts.md
/// §4): its sessions start from it, wherever they are started.
#[component]
pub fn StartWith(current: String, realm: String, none: &'static str, #[prop(into)] on_pick: Callback<String>) -> impl IntoView {
    let templates = crate::util::kept("templates", api::all_templates);
    let realm = StoredValue::new(realm);
    let current = StoredValue::new(current);
    view! {
        <label class="inline-flex min-w-0 max-w-full flex-wrap items-center gap-1 text-xs text-muted" title="The template its work's sessions start with: worker, folder, worktree and branch, model">
            "Start with"
            <select class=format!("{INPUT} min-w-0 max-w-full w-auto! py-0.5 text-xs") data-start-with="" prop:value=move || current.get_value()
                on:change=move |ev| on_pick.run(event_target_value(&ev))>
                <option value="">{none}</option>
                {move || {
                    let mut names: Vec<String> = templates
                        .get()
                        .and_then(Result::ok)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| t.template.enabled && (t.realm == realm.get_value() || realm.get_value().is_empty()))
                        .map(|t| t.template.name)
                        .collect();
                    let c = current.get_value();
                    if !c.is_empty() && !names.contains(&c) {
                        names.push(c);
                    }
                    names.into_iter().map(|n| view! { <option value=n.clone() selected=n == current.get_value()>{n.clone()}</option> }).collect_view()
                }}
            </select>
        </label>
    }
}
