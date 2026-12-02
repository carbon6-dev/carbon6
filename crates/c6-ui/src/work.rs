//! Work (docs/work.md): what you've left open. A panel of its own lists
//! your work by state, what needs you first; a piece of work opens beside
//! the list with where it stands, what belongs to it, and the way back in
//! (Resume, Pick up). Each session's header shows the work it serves.

use c6_api::Session;
use c6_api::work::{LiveAttached, WorkItem, WorkPatch, WorkProposal, state_label};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api;
use crate::icons::{Icon, Size, icon};
use crate::util::{BUTTON, BUTTON_QUIET, ErrorBox, INPUT, ago, now_ms};
use crate::workspace::{Go, How, View, use_column, use_workspace};

/// How long ago a time was.
fn since(at: i64) -> String {
    ago(now_ms() - at)
}

/// What needs a look: work that needs you or went quiet.
fn waiting(items: &[WorkItem]) -> usize {
    items.iter().filter(|w| matches!(w.state.as_str(), "needs_you" | "quiet")).count()
}

/// Whether a session's finished turn (or failure) you haven't seen makes
/// it need you: what Mark seen clears (an open decision, a reply you owe
/// or "looks done" asks until answered).
fn unseen(w: &WorkItem) -> bool {
    w.state == "needs_you"
        && w.live.iter().any(|l| l.reference.starts_with("session:") && matches!(l.state.as_str(), "idle" | "failed") && !l.seen)
}

/// You've seen how a piece of work's sessions stand, then `after`.
fn mark_seen(id: String, after: impl Fn(Result<WorkItem, String>) + 'static) {
    spawn_local(async move { after(api::work_seen(id).await) });
}

/// Open work as last loaded (none until it first is).
type OpenWork = Memo<Option<Result<Vec<WorkItem>, String>>>;

/// Loads open work again when sessions change (at most every 10 s, not
/// while you type) and every half minute.
fn open_work() -> (OpenWork, RwSignal<u32>) {
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let due = StoredValue::new(false);
    let handle = set_interval_with_handle(move || crate::decisions::tick_quietly(tick, due), std::time::Duration::from_secs(30)).ok();
    on_cleanup(move || {
        if let Some(h) = handle {
            h.clear();
        }
    });
    let list = crate::resources::local(move || {
        tick.track();
        api::realm().track();
        api::work_list(false)
    });
    (crate::util::steady(list), tick)
}

/// The header link, with how much needs a look.
#[component]
pub fn WorkLink(class: &'static str) -> impl IntoView {
    let (list, _) = open_work();
    view! {
        <Go to=View::Work { id: String::new() } class=class title="What you've left open: what needs you, what went quiet">
            "Work"
            {move || list.get().and_then(Result::ok).map(|l| waiting(&l)).filter(|n| *n > 0).map(|n| view! {
                <span data-header-count class="ml-1 rounded-full bg-violet-600 px-1.5 text-[10px] font-semibold text-white">{n}</span>
            })}
        </Go>
    }
}

fn state_class(state: &str) -> &'static str {
    match state {
        "needs_you" => "bg-amber-100 text-amber-800 dark:bg-amber-900/40 dark:text-amber-300",
        "quiet" => "bg-rose-100 text-rose-800 dark:bg-rose-900/40 dark:text-rose-300",
        "moving" => "bg-emerald-100 text-emerald-800 dark:bg-emerald-900/40 dark:text-emerald-300",
        "waiting" => "bg-sky-100 text-sky-800 dark:bg-sky-900/40 dark:text-sky-300",
        _ => "bg-zinc-100 text-zinc-600 dark:bg-zinc-800 dark:text-zinc-400",
    }
}

#[component]
fn StatePill(state: String) -> impl IntoView {
    view! { <span class=format!("shrink-0 rounded px-1.5 py-0.5 text-[11px] font-medium {}", state_class(&state))>{state_label(&state)}</span> }
}

/// When it last moved: the latest of what's attached, else its own.
fn moved(w: &WorkItem) -> i64 {
    w.live.iter().map(|l| l.at).max().unwrap_or(0).max(w.fields.moved_at)
}

/// The kind of thing a ref points at, as a drawn icon.
fn kind_mark(reference: &str) -> AnyView {
    match reference.split(':').next().unwrap_or("") {
        "session" => icon(Icon::Bot, Size::S14),
        "request" | "thread" => crate::icons::mail(),
        "chat" => crate::icons::message(),
        "decision" => crate::icons::help(),
        "doc" => icon(Icon::FileText, Size::S14),
        _ => icon(Icon::ArrowUpRight, Size::S14),
    }
}

/// Snooze until tomorrow at 9.
fn tomorrow() -> i64 {
    crate::brief::at_nine(1)
}

/// Sets a piece of work's status or snooze, then `after`.
fn settle(id: String, p: WorkPatch, after: impl Fn(Result<WorkItem, String>) + 'static) {
    spawn_local(async move { after(api::work_patch(id, p).await) });
}

/// The latest session attached, to resume.
fn last_session(w: &WorkItem) -> Option<String> {
    w.live
        .iter()
        .filter(|l| l.reference.starts_with("session:") && !matches!(l.state.as_str(), "gone" | "archived"))
        .max_by_key(|l| l.at)
        .and_then(|l| l.reference.strip_prefix("session:"))
        .map(str::to_owned)
}

/// Opens the work's latest session: where it's shown, else a tile of its own.
fn resume(w: &WorkItem) -> bool {
    match last_session(w) {
        Some(id) => {
            use_workspace().open(None, View::session(id), How::OwnTile);
            true
        }
        None => false,
    }
}

#[component]
pub fn WorkPage() -> impl IntoView {
    let (list, tick) = open_work();
    let show_closed = RwSignal::new(false);
    let closed = crate::util::steady(crate::resources::local(move || {
        let on = show_closed.get();
        tick.track();
        async move { if on { api::work_list(true).await } else { Ok(Vec::new()) } }
    }));
    let picked = RwSignal::new(0usize);
    let error = RwSignal::new(None::<String>);
    let adding = RwSignal::new(false);
    let (title, done_when) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let proposals = RwSignal::new(None::<Vec<WorkProposal>>);
    // Projects found in your work (docs/projects.md §5).
    let project_proposals = RwSignal::new(Vec::<c6_api::projects::ProjectProposal>::new());
    let finding = RwSignal::new(false);
    let col = use_column();
    let active = Signal::derive(move || col.as_ref().is_none_or(|c| c.active.get()));
    // "" every project, "none" work in none, else a project's id.
    let in_project = RwSignal::new(String::new());
    let projects = Memo::new(move |_| {
        let mut p: Vec<(String, String)> = list
            .get()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .filter(|w| !w.fields.project.is_empty())
            .map(|w| (w.fields.project, w.project_title))
            .collect();
        p.sort_by(|a, b| a.1.cmp(&b.1));
        p.dedup();
        p
    });
    let items = Memo::new(move |_| {
        let want = in_project.get();
        list.get()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .filter(|w| match want.as_str() {
                "" => true,
                "none" => w.fields.project.is_empty(),
                p => w.fields.project == p,
            })
            .collect::<Vec<_>>()
    });
    let open_item = move |id: String, how: How| match use_column() {
        Some(c) => c.open(View::Work { id }, how),
        None => use_workspace().open(None, View::Work { id }, how),
    };
    let open_item = StoredValue::new(open_item);
    let reload = move || tick.update(|t| *t += 1);
    let done = move |r: Result<WorkItem, String>| match r {
        Ok(_) => reload(),
        Err(e) => error.set(Some(e)),
    };
    let add = move || {
        let t = title.get_untracked();
        if t.trim().is_empty() {
            return;
        }
        let d = done_when.get_untracked();
        spawn_local(async move {
            match api::work_add(t, d, Vec::new()).await {
                Ok(_) => {
                    title.set(String::new());
                    done_when.set(String::new());
                    adding.set(false);
                    reload();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let find = move |_| {
        finding.set(true);
        error.set(None);
        spawn_local(async move {
            let (work, found) = futures::join!(api::work_proposals(), api::project_proposals());
            match work {
                Ok(p) => proposals.set(Some(p)),
                Err(e) => error.set(Some(e)),
            }
            match found {
                Ok(p) => project_proposals.set(p),
                Err(e) => error.set(Some(e)),
            }
            finding.set(false);
        });
    };
    // The keys: J/K move, Enter opens, E done, H tomorrow, # drop, R resume,
    // S seen.
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        let in_field = ev
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .is_some_and(|el| matches!(el.tag_name().as_str(), "TEXTAREA" | "INPUT" | "SELECT") || el.has_attribute("contenteditable"));
        if !active.get_untracked() || in_field || ev.meta_key() || ev.ctrl_key() || ev.alt_key() {
            return;
        }
        let all = items.get_untracked();
        let Some(w) = all.get(picked.get_untracked()).cloned() else { return };
        match ev.key().as_str() {
            "j" | "ArrowDown" => picked.update(|p| *p = (*p + 1).min(all.len().saturating_sub(1))),
            "k" | "ArrowUp" => picked.update(|p| *p = p.saturating_sub(1)),
            "Enter" => open_item.with_value(|f| f(w.id.clone(), How::Beside)),
            "e" => settle(w.id, WorkPatch { status: Some("done".into()), ..Default::default() }, done),
            "h" => settle(w.id, WorkPatch { snooze_until: Some(tomorrow()), ..Default::default() }, done),
            "#" => settle(w.id, WorkPatch { status: Some("dropped".into()), ..Default::default() }, done),
            "s" => mark_seen(w.id, done),
            "r" => {
                if !resume(&w) {
                    error.set(Some("Nothing to resume: no session belongs to it yet. Pick it up instead.".into()));
                }
            }
            _ => return,
        }
        ev.prevent_default();
    });
    on_cleanup(move || keys.remove());
    view! {
        <main class="mx-auto max-w-4xl space-y-4 px-4 py-5" data-hold-reloads="">
            <header class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                <h1 class="text-xl font-semibold">"Work"</h1>
                <span class="text-sm text-muted">{move || {
                    let all = items.get();
                    match (all.len(), waiting(&all)) {
                        (0, _) => "Nothing left open.".to_owned(),
                        (n, 0) => format!("{n} open"),
                        (n, w) => format!("{n} open · {w} need a look"),
                    }
                }}</span>
                {move || {
                    let these: Vec<String> = items.get().into_iter().filter(unseen).map(|w| w.id).collect();
                    (!these.is_empty()).then(|| view! {
                        <button class="text-xs text-muted underline"
                            title="You've seen how their sessions stand: finished turns stop asking for you until they finish another (open decisions and replies you owe still ask)"
                            on:click=move |_| { for id in these.clone() { mark_seen(id, done) } }>"Mark all seen"</button>
                    })
                }}
                <span class="flex-1"></span>
                <span class="hidden text-xs text-muted @sm/view:inline">"J/K move · Enter open · E done · H tomorrow · # drop · R resume · S seen"</span>
            </header>
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
            <div class="flex flex-wrap gap-2">
                <button class=BUTTON on:click=move |_| adding.update(|a| *a = !*a)>{crate::icons::icon(crate::icons::Icon::Plus, crate::icons::Size::S14)}" Add"</button>
                {move || (!projects.get().is_empty()).then(|| view! {
                    <select class=format!("{INPUT} min-w-0 max-w-full w-auto!") title="Only the work of a project"
                        on:change=move |ev| in_project.set(event_target_value(&ev))>
                        <option value="">"Every project"</option>
                        <option value="none">"In no project"</option>
                        {projects.get().into_iter().map(|(id, t)| view! { <option value=id.clone() selected=move || in_project.get() == id>{t}</option> }).collect_view()}
                    </select>
                })}
                <button class=BUTTON_QUIET disabled=move || finding.get() on:click=find
                    title="An agent groups your open sessions and requests that belong to no work yet; you accept or skip each">
                    {move || if finding.get() { "Looking…" } else { "Find work in what's open" }}
                </button>
            </div>
            {move || adding.get().then(|| view! {
                <div class="space-y-2 rounded-lg border border-zinc-200 p-3 dark:border-zinc-800">
                    <input class=INPUT placeholder="What you mean to get done" prop:value=move || title.get()
                        on:input=move |ev| title.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add() } />
                    <input class=INPUT placeholder="Done when… (optional)" prop:value=move || done_when.get()
                        on:input=move |ev| done_when.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { add() } />
                    <div class="flex justify-end gap-2">
                        <button class=BUTTON_QUIET on:click=move |_| adding.set(false)>"Cancel"</button>
                        <button class=BUTTON on:click=move |_| add()>"Add"</button>
                    </div>
                </div>
            })}
            {move || proposals.get().map(|ps| view! { <Proposals ps proposals reload=Callback::new(move |()| reload()) /> })}
            <ProjectProposals left=project_proposals reload=Callback::new(move |()| reload()) />
            {move || match list.get() {
                None => view! { <p class="text-sm text-muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(_)) if items.get().is_empty() => view! {
                    <p class="text-sm text-muted">
                        "Nothing left open. Sessions you start join work an agent picks (or you pick in the form); "
                        "add a to-do above, or let an agent find work in what's open."
                    </p>
                }.into_any(),
                Some(Ok(_)) => view! {
                    <div class="space-y-4">
                        {c6_api::work::STATES.iter().filter(|s| !matches!(**s, "done" | "dropped")).map(|state| {
                            let state = (*state).to_owned();
                            let s2 = state.clone();
                            let these = move || items.get().into_iter().enumerate().filter(|(_, w)| w.state == s2).collect::<Vec<_>>();
                            let these = Memo::new(move |_| these());
                            view! {
                                <section class="space-y-1" class:hidden=move || these.get().is_empty()>
                                    <h2 class="text-xs font-medium uppercase tracking-wide text-muted">
                                        {move || format!("{} ({})", state_label(&state), these.get().len())}
                                    </h2>
                                    <For each=move || these.get() key=|(i, w)| (*i, w.id.clone(), w.version, w.state.clone(), w.why.clone()) let:row>
                                        <Row w=row.1.clone() index=row.0 picked open_item=Callback::new(move |(id, how): (String, How)| open_item.with_value(|f| f(id, how))) />
                                    </For>
                                </section>
                            }
                        }).collect_view()}
                    </div>
                }.into_any(),
            }}
            <div class="pt-2">
                <crate::components::Switch on=move || show_closed.get() on_change=move |v| show_closed.set(v) label="Show closed work" />
                {move || show_closed.get().then(|| view! {
                    <div class="mt-2 space-y-1">
                        {move || closed.get().and_then(Result::ok).unwrap_or_default().into_iter().map(|w| {
                            let id = w.id.clone();
                            view! {
                                <button class="flex w-full items-center gap-2 rounded px-2 py-1 text-left text-sm hover:bg-zinc-100 dark:hover:bg-zinc-800"
                                    on:click=move |ev| open_item.with_value(|f| f(id.clone(), How::from_mouse(&ev)))>
                                    <StatePill state=w.state.clone() />
                                    <span class="min-w-0 flex-1 truncate">{w.fields.title.clone()}</span>
                                    <span class="text-xs text-muted">{w.fields.closed_at.map(since).unwrap_or_default()}</span>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                })}
            </div>
        </main>
    }
}

/// One piece of work in the list.
#[component]
fn Row(w: WorkItem, index: usize, picked: RwSignal<usize>, open_item: Callback<(String, How)>) -> impl IntoView {
    let id = StoredValue::new(w.id.clone());
    let next = w.fields.note.as_ref().map(|n| n.next.clone()).filter(|n| !n.is_empty());
    let when = moved(&w);
    let todos = w.fields.todos.len();
    let left = w.fields.todos.iter().filter(|t| t.done_at.is_none()).count();
    view! {
        <button class="block w-full rounded-md border px-3 py-2 text-left hover:bg-zinc-50 dark:hover:bg-zinc-900"
            class=("border-violet-400", move || picked.get() == index)
            class=("border-zinc-200", move || picked.get() != index)
            class=("dark:border-zinc-800", move || picked.get() != index)
            on:click=move |ev| { picked.set(index); open_item.run((id.get_value(), How::from_mouse(&ev))); }>
            <div class="flex items-center gap-2">
                <WorkGlyph id=w.id.clone() />
                <span class="min-w-0 flex-1 truncate font-medium">{w.fields.title.clone()}</span>
                <span class="shrink-0 text-xs text-muted">{(when > 0).then(|| since(when))}</span>
            </div>
            {(!w.why.is_empty()).then(|| view! { <p class="truncate text-xs text-zinc-600 dark:text-zinc-400">{w.why.clone()}</p> })}
            {next.map(|n| view! { <p class="truncate text-xs text-muted">{format!("Next: {n}")}</p> })}
            <div class="mt-1 flex flex-wrap gap-1">
                {(!w.project_title.is_empty()).then(|| view! {
                    <span class="inline-flex max-w-48 items-center gap-1 truncate rounded bg-indigo-100 px-1.5 text-[11px] text-indigo-800 dark:bg-indigo-950 dark:text-indigo-300" title="Its project">
                        <crate::marks::ValueGlyph key=format!("project:{}", w.fields.project) size=9 />
                        {w.project_title.clone()}
                    </span>
                })}
                {(todos > 0).then(|| view! {
                    <span class="inline-flex items-center gap-1 rounded bg-violet-100 px-1.5 text-[11px] text-violet-800 dark:bg-violet-950 dark:text-violet-300" title="To-dos done of all">
                        {crate::icons::check_box(false)}" "{format!("{}/{todos}", todos - left)}
                    </span>
                })}
                {w.live.iter().take(6).map(|l| view! {
                    <span class="max-w-48 truncate rounded bg-zinc-100 px-1.5 text-[11px] text-zinc-600 dark:bg-zinc-800 dark:text-zinc-400" title=l.title.clone()>
                        {kind_mark(&l.reference)}" "{l.title.clone()}
                    </span>
                }).collect_view()}
                {(w.live.len() > 6).then(|| view! { <span class="text-[11px] text-muted">{format!("+{}", w.live.len() - 6)}</span> })}
            </div>
        </button>
    }
}

/// What an agent found in what's open: accept or skip each.
/// Projects an agent found in your work: accept one (it is made with its
/// work) or skip it.
#[component]
fn ProjectProposals(left: RwSignal<Vec<c6_api::projects::ProjectProposal>>, reload: Callback<()>) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let ws = use_workspace();
    let drop_at = move |i: usize| {
        left.update(|l| {
            if i < l.len() {
                l.remove(i);
            }
        })
    };
    let accept = move |i: usize| {
        let Some(p) = left.get_untracked().get(i).cloned() else { return };
        spawn_local(async move {
            let n = c6_api::projects::ProjectNew {
                title: p.title,
                purpose: p.purpose,
                work: p.work.into_iter().map(|(id, _)| id).collect(),
                plan: true,
                ..Default::default()
            };
            match api::project_add(&n).await {
                Ok(made) => {
                    drop_at(i);
                    reload.run(());
                    ws.open(None, View::Projects { id: made.id }, How::Beside);
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    view! {
        {move || (!left.get().is_empty()).then(|| view! {
            <section class="space-y-2 rounded-lg border border-violet-200 bg-violet-50/50 p-3 dark:border-violet-900 dark:bg-violet-950/20">
                <div class="flex items-center gap-2">
                    <h2 class="flex-1 text-sm font-medium">"Projects found in your work"</h2>
                    <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| left.set(Vec::new())>"Close"</button>
                </div>
                {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
                {move || left.get().into_iter().enumerate().map(|(i, p)| view! {
                    <div class="space-y-1 rounded border border-violet-200 bg-white p-2 text-sm dark:border-violet-900 dark:bg-zinc-950">
                        <div class="flex flex-wrap items-center gap-2">
                            <span class="min-w-0 flex-1 break-words font-medium">{p.title.clone()}</span>
                            <button class=format!("{BUTTON} text-xs") on:click=move |_| accept(i)>"Make the project"</button>
                            <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| drop_at(i)>"Skip"</button>
                        </div>
                        {(!p.purpose.is_empty()).then(|| view! { <p class="text-xs text-zinc-600 dark:text-zinc-400">{p.purpose.clone()}</p> })}
                        <ul class="list-disc pl-5 text-xs text-muted">
                            {p.work.iter().map(|(_, t)| view! { <li>{t.clone()}</li> }).collect_view()}
                        </ul>
                    </div>
                }).collect_view()}
            </section>
        })}
    }
}

#[component]
fn Proposals(ps: Vec<WorkProposal>, proposals: RwSignal<Option<Vec<WorkProposal>>>, reload: Callback<()>) -> impl IntoView {
    let left = RwSignal::new(ps);
    let error = RwSignal::new(None::<String>);
    let drop_at = move |i: usize| {
        left.update(|l| {
            l.remove(i);
        });
        if left.get_untracked().is_empty() {
            proposals.set(None);
        }
    };
    view! {
        <section class="space-y-2 rounded-lg border border-violet-200 bg-violet-50/50 p-3 dark:border-violet-900 dark:bg-violet-950/20">
            <div class="flex items-center gap-2">
                <h2 class="flex-1 text-sm font-medium">"Work found in what's open"</h2>
                <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| proposals.set(None)>"Close"</button>
            </div>
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
            {move || {
                let l = left.get();
                if l.is_empty() {
                    return view! { <p class="text-sm text-muted">"Nothing open belongs to no work: all filed."</p> }.into_any();
                }
                l.into_iter().enumerate().map(|(i, p)| {
                    let p2 = p.clone();
                    let accept = move |_| {
                        let p = p2.clone();
                        spawn_local(async move {
                            match api::work_add(p.title, p.done_when, p.attach).await {
                                Ok(_) => {
                                    drop_at(i);
                                    reload.run(());
                                }
                                Err(e) => error.set(Some(e)),
                            }
                        });
                    };
                    view! {
                        <div class="rounded-md border border-zinc-200 bg-white p-2 dark:border-zinc-800 dark:bg-zinc-900">
                            <div class="flex flex-wrap items-center gap-2">
                                <span class="min-w-0 flex-1 break-words font-medium">{p.title.clone()}</span>
                                <button class=format!("{BUTTON} text-xs") on:click=accept>"Accept"</button>
                                <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| drop_at(i)>"Skip"</button>
                            </div>
                            {(!p.done_when.is_empty()).then(|| view! { <p class="text-xs text-muted">{format!("Done when: {}", p.done_when)}</p> })}
                            <ul class="mt-1 text-xs text-zinc-600 dark:text-zinc-400">
                                {p.attach.iter().map(|a| view! { <li class="truncate">{kind_mark(&a.reference)}" "{a.title.clone()}</li> }).collect_view()}
                            </ul>
                        </div>
                    }
                }).collect_view().into_any()
            }}
        </section>
    }
}

/// Requests keep their work-state identity, but their links open the original
/// messages, not the Brief's changing queue. Direct mail/chat refs do too.
fn attached_view(reference: &str) -> Option<View> {
    if let Some(id) = reference.strip_prefix("session:") {
        Some(View::session(id))
    } else if reference.strip_prefix("request:").is_some_and(|id| id.parse::<i64>().is_ok())
        || reference.starts_with("thread:")
        || reference.starts_with("chat:")
    {
        Some(View::Conversation { target: reference.to_owned() })
    } else if let Some(id) = reference.strip_prefix("decision:") {
        id.parse::<i64>().ok().filter(|id| *id > 0).map(|id| View::Decision { id })
    } else {
        reference.strip_prefix("doc:").map(|id| View::Docs { id: id.to_owned(), target: None })
    }
}

/// Where an attached thing opens.
#[component]
fn AttachedLink(l: LiveAttached) -> impl IntoView {
    let class = "min-w-0 flex-1 truncate text-sky-700 hover:underline dark:text-sky-400";
    let r = l.reference.clone();
    let text = view! { {kind_mark(&r)}" "{l.title} };
    if let Some(to) = attached_view(&r) {
        view! { <Go to class=class>{text}" "{icon(Icon::ArrowUpRight, Size::S14)}</Go> }.into_any()
    } else {
        view! { <a href=r target="_blank" rel="noopener noreferrer" class=class>{text}" "{icon(Icon::ExternalLink, Size::S14)}</a> }
            .into_any()
    }
}

/// A piece of work: where it stands, what belongs to it, and the ways back in.
#[component]
pub fn WorkItemPage(id: String) -> impl IntoView {
    let id = StoredValue::new(id);
    let tick = RwSignal::new(0u32);
    crate::decisions::reload_quietly(tick);
    let item = LocalResource::new(move || {
        tick.track();
        api::work_get(id.get_value())
    });
    // Redrawn only when the work changed (see ProjectPage).
    let shown = RwSignal::new(None::<Result<WorkItem, String>>);
    Effect::new(move || {
        if let Some(r) = item.get()
            && shown.with_untracked(|s| s.as_ref() != Some(&r))
        {
            shown.set(Some(r));
        }
    });
    let error = RwSignal::new(None::<String>);
    let reload = move || tick.update(|t| *t += 1);
    let apply = move |r: Result<WorkItem, String>| match r {
        Ok(w) => shown.set(Some(Ok(w))),
        Err(e) => error.set(Some(e)),
    };
    let patch = move |p: WorkPatch| settle(id.get_value(), p, apply);
    let editing = RwSignal::new(false);
    let (title, done_when) = (RwSignal::new(String::new()), RwSignal::new(String::new()));
    let attach_ref = RwSignal::new(String::new());
    let attach_title = RwSignal::new(String::new());
    // A session to start: its first message, the session it starts from,
    // and the to-do it does (none: Pick up).
    let pickup = RwSignal::new(None::<(String, Option<Session>, Option<String>)>);
    let new_todo = RwSignal::new(String::new());
    let live = api::live();
    let others = crate::util::kept("work:open", || api::work_list(false));
    let merging = RwSignal::new(false);
    // Sessions to attach: free ones first, then ones serving other work or
    // in a project; attaching one moves it here.
    let realm = StoredValue::new(String::new());
    let session_adoptable = Signal::derive(move || {
        let me = id.get_value();
        live.sessions.with(|ss| crate::adopt::sessions(ss, &realm.get_value(), |s| s.work.as_ref().is_some_and(|w| w.id == me)))
    });
    let adopt_session = move |session: String| {
        spawn_local(async move {
            let r = match crate::adopt::free_session(&session).await {
                Ok(()) => api::work_attach(id.get_value(), format!("session:{session}"), String::new()).await,
                Err(e) => Err(e),
            };
            apply(r);
        })
    };
    let pick_up = move |w: WorkItem| {
        let seed = last_session(&w).and_then(|s| live.sessions.with_untracked(|ss| ss.iter().find(|x| x.id == s).cloned()));
        spawn_local(async move {
            match api::work_pickup(w.id.clone()).await {
                Ok(text) => pickup.set(Some((text, seed, None))),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    // A to-do, started: its first message, from the session it came from
    // or the work's latest.
    let start_todo = move |todo: String| {
        spawn_local(async move {
            match api::work_todo_start(id.get_value(), todo.clone()).await {
                Ok(s) => {
                    let mut seed = None;
                    if let Some(sid) = s.seed {
                        seed = live.sessions.with_untracked(|ss| ss.iter().find(|x| x.id == sid).cloned());
                        if seed.is_none() {
                            seed = api::session(sid).await.ok().map(|d| d.session);
                        }
                    }
                    pickup.set(Some((s.text, seed, Some(todo))));
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    // Several to-dos in one session (docs/batch-starts.md): the form, for
    // all of them.
    let start_todos = Callback::new(move |todos: Vec<String>| {
        spawn_local(async move {
            match api::work_todos_start(id.get_value(), todos.clone()).await {
                Ok(s) => {
                    let mut seed = None;
                    if let Some(sid) = s.seed {
                        seed = live.sessions.with_untracked(|ss| ss.iter().find(|x| x.id == sid).cloned());
                        if seed.is_none() {
                            seed = api::session(sid).await.ok().map(|d| d.session);
                        }
                    }
                    pickup.set(Some((s.text, seed, Some(todos.join(",")))));
                }
                Err(e) => error.set(Some(e)),
            }
        });
    });
    let add_todo = move || {
        let text = new_todo.get_untracked().trim().to_owned();
        if text.is_empty() {
            return;
        }
        spawn_local(async move {
            match api::work_todo_add(id.get_value(), text).await {
                Ok(w) => {
                    new_todo.set(String::new());
                    shown.set(Some(Ok(w)));
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let save = move || {
        let p = WorkPatch { title: Some(title.get_untracked()), done_when: Some(done_when.get_untracked()), ..Default::default() };
        editing.set(false);
        patch(p);
    };
    let attach = move || {
        let (r, t) = (attach_ref.get_untracked().trim().to_owned(), attach_title.get_untracked());
        if r.is_empty() {
            return;
        }
        spawn_local(async move {
            match api::work_attach(id.get_value(), r, t).await {
                Ok(w) => {
                    attach_ref.set(String::new());
                    attach_title.set(String::new());
                    shown.set(Some(Ok(w)));
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    view! {
        <main class="mx-auto max-w-3xl space-y-4 px-4 py-5" data-hold-reloads="">
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
            {move || match shown.get() {
                None => view! { <p class="text-sm text-muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <ErrorBox message=e /> }.into_any(),
                Some(Ok(w)) => {
                    let open = w.fields.status == "open";
                    let w1 = w.clone();
                    let w2 = w.clone();
                    let w3 = w.clone();
                    realm.set_value(w.realm.clone());
                    view! {
                        <header class="space-y-1">
                            {move || if editing.get() {
                                view! {
                                    <div class="space-y-2">
                                        <input class=INPUT prop:value=move || title.get() on:input=move |ev| title.set(event_target_value(&ev))
                                            on:keydown=move |ev| if ev.key() == "Enter" { save() } />
                                        <input class=INPUT placeholder="Done when…" prop:value=move || done_when.get()
                                            on:input=move |ev| done_when.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { save() } />
                                        <div class="flex justify-end gap-2">
                                            <button class=BUTTON_QUIET on:click=move |_| editing.set(false)>"Cancel"</button>
                                            <button class=BUTTON on:click=move |_| save()>"Save"</button>
                                        </div>
                                    </div>
                                }.into_any()
                            } else {
                                let (t, d) = (w1.fields.title.clone(), w1.fields.done_when.clone());
                                let (t2, d2) = (t.clone(), d.clone());
                                view! {
                                    <crate::components::CopyButton text=format!("{t}\n\nDone when: {d}") label="Copy work item" />
                                    <div class="flex items-start gap-2">
                                        <span class="mt-2"><crate::marks::MarkButton key=format!("work:{}", w1.id) shape=crate::marks::Shape::Diamond size=14 /></span>
                                        <h1 class="min-w-0 flex-1 text-xl font-semibold [overflow-wrap:anywhere]">{t}</h1>
                                        <button class=format!("{BUTTON_QUIET} text-xs") title="Rename, or say what done means"
                                            on:click=move |_| { title.set(t2.clone()); done_when.set(d2.clone()); editing.set(true); }>"Edit"</button>
                                    </div>
                                    <p class="text-sm text-muted">{if d.is_empty() { "Done when: not said".to_owned() } else { format!("Done when: {d}") }}</p>
                                }.into_any()
                            }}
                            <div class="flex flex-wrap items-center gap-2 text-sm">
                                <StatePill state=w.state.clone() />
                                <span class="text-zinc-600 dark:text-zinc-400">{w.why.clone()}</span>
                                {unseen(&w).then(|| view! {
                                    <button class=format!("{BUTTON_QUIET} text-xs")
                                        title="You've seen how its sessions stand: their finished turns stop asking for you until they finish another (S in the list)"
                                        on:click=move |_| mark_seen(id.get_value(), apply)>"Mark seen"</button>
                                })}
                            </div>
                            <ProjectPick w=w.clone() apply=Callback::new(apply) />
                            <MadeBy session=w.made_by.clone() />
                        </header>
                        {w.fields.offer.clone().filter(|_| open).map(|o| view! {
                            <div class="flex flex-wrap items-center gap-2 rounded-lg border border-emerald-300 bg-emerald-50 p-3 text-sm dark:border-emerald-800 dark:bg-emerald-950/30">
                                <span class="min-w-0 flex-1">{format!("Looks done: {}", o.evidence)}</span>
                                <button class=BUTTON on:click=move |_| patch(WorkPatch { status: Some("done".into()), ..Default::default() })>"Close it"</button>
                                <button class=BUTTON_QUIET on:click=move |_| patch(WorkPatch { dismiss_offer: true, ..Default::default() })>"Not yet"</button>
                            </div>
                        })}
                        <div class="flex flex-wrap gap-2">
                            {open.then(|| {
                                let (wa, wb) = (w2.clone(), w2.clone());
                                let can_resume = last_session(&wa).is_some();
                                view! {
                                    <button class=BUTTON disabled=!can_resume title="Open its latest session (R)"
                                        on:click=move |_| { resume(&wa); }>"Resume"</button>
                                    <button class=BUTTON_QUIET title="A new session that starts from where it stood"
                                        on:click=move |_| pick_up(wb.clone())>"Pick up in a new session"</button>
                                    <button class=BUTTON_QUIET on:click=move |_| patch(WorkPatch { status: Some("done".into()), ..Default::default() })>"Done"</button>
                                    <button class=BUTTON_QUIET on:click=move |_| patch(WorkPatch { snooze_until: Some(tomorrow()), ..Default::default() })>"Tomorrow"</button>
                                    <button class=BUTTON_QUIET on:click=move |_| patch(WorkPatch { status: Some("dropped".into()), ..Default::default() })>"Drop"</button>
                                    <button class=BUTTON_QUIET on:click=move |_| merging.update(|m| *m = !*m)>"Merge…"</button>
                                }
                            })}
                            {(!open).then(|| view! {
                                <button class=BUTTON on:click=move |_| patch(WorkPatch { status: Some("open".into()), ..Default::default() })>"Reopen"</button>
                            })}
                            {w.fields.snoozed_until.filter(|_| w.state == "snoozed").map(|_| view! {
                                <button class=BUTTON_QUIET on:click=move |_| patch(WorkPatch { snooze_until: Some(0), ..Default::default() })>"Wake it"</button>
                            })}
                            <span class="flex-1"></span>
                            <crate::projects::StartWith current=w.fields.start_with.clone() realm=w.realm.clone()
                                none=if w.fields.project.is_empty() { "Start: as set in the form" } else { "Start: as its project does" }
                                on_pick=Callback::new(move |t| patch(WorkPatch { start_with: Some(t), ..Default::default() })) />
                        </div>
                        {w.fields.place.clone().map(|pl| view! {
                            <p class="text-xs text-muted [overflow-wrap:anywhere]" data-work-place="" title="Where its sessions go: later starts reuse this worktree">
                                "Its worktree: " <span class="font-mono">{format!("{} on {}", pl.path, pl.worker)}</span>
                                " · branch " <span class="font-mono">{pl.branch.clone()}</span>
                                {(!pl.cleanup.is_empty() && pl.cleanup != "off").then(|| format!(" · when the work ends: {}", if pl.cleanup == "ask" { "ask" } else { "remove it if safe" }))}
                            </p>
                        })}
                        {move || merging.get().then(|| {
                            let me = w3.id.clone();
                            view! {
                                <div class="flex flex-wrap items-center gap-2 text-sm">
                                    <span class="text-muted">"Merge into this:"</span>
                                    <select class=format!("{INPUT} min-w-0 max-w-full w-auto!") on:change=move |ev| {
                                        let from = event_target_value(&ev);
                                        if from.is_empty() { return; }
                                        merging.set(false);
                                        spawn_local(async move { apply(api::work_merge(id.get_value(), from).await) });
                                    }>
                                        <option value="">"Choose work…"</option>
                                        {others.get().and_then(Result::ok).unwrap_or_default().into_iter().filter(|o| o.id != me).map(|o| view! {
                                            <option value=o.id.clone()>{o.fields.title.clone()}</option>
                                        }).collect_view()}
                                    </select>
                                </div>
                            }
                        })}
                        <section class="space-y-1 rounded-lg border border-zinc-200 p-3 dark:border-zinc-800">
                            <div class="flex items-center gap-2">
                                <h2 class="flex-1 text-xs font-medium uppercase tracking-wide text-muted">"Where was I"</h2>
                                {w.fields.note.as_ref().map(|n| view! { <span class="text-xs text-muted">{since(n.at)}</span> })}
                                <button class="text-xs text-muted hover:underline" title="Write it again now"
                                    on:click=move |_| spawn_local(async move {
                                        match api::work_refresh(id.get_value()).await {
                                            Ok(()) => { let _ = set_timeout_with_handle(reload, std::time::Duration::from_secs(5)); }
                                            Err(e) => error.set(Some(e)),
                                        }
                                    })>{icon(Icon::RefreshCw, Size::S14)}</button>
                            </div>
                            {match w.fields.note.clone() {
                                Some(n) => view! {
                                    <dl class="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 text-sm [overflow-wrap:anywhere]">
                                        <dt class="text-muted">"Done"</dt><dd>{n.done}</dd>
                                        <dt class="text-muted">"Left"</dt><dd>{n.left}</dd>
                                        <dt class="text-muted">"Next"</dt><dd class="font-medium">{n.next}</dd>
                                    </dl>
                                }.into_any(),
                                None => view! {
                                    <p class="text-sm text-muted">{if w.fields.attached.is_empty() && !w.fields.todos.is_empty() {
                                        view! { "Nothing started yet: "{crate::icons::play()}" Start a to-do below, or Pick up the whole work." }.into_any()
                                    } else if w.fields.attached.is_empty() {
                                        view! { "Nothing belongs to it yet: start a session on it (Pick up), or attach something below." }.into_any()
                                    } else {
                                        view! { "No note yet: an agent writes one when something here moves." }.into_any()
                                    }}</p>
                                }.into_any(),
                            }}
                        </section>
                        <section class="space-y-1">
                            <div class="flex items-baseline gap-3">
                                <h2 class="text-xs font-medium uppercase tracking-wide text-muted">"To do"</h2>
                                {open.then(|| {
                                    let todos = w.fields.todos.clone();
                                    view! { <crate::capture::WorkTogether work=id.get_value() todos=Signal::derive(move || todos.clone()) start=start_todos /> }
                                })}
                            </div>
                            {w.fields.todos.iter().map(|t| {
                                let done = t.done_at.is_some();
                                let (tid, tid2, tid3) = (t.id.clone(), t.id.clone(), t.id.clone());
                                let what = if t.prompt.is_empty() { t.text.clone() } else { t.prompt.clone() };
                                let ticked_by = (done && t.done_by.starts_with("session:")).then(|| {
                                    format!("Ticked off by {}{}", t.done_by, if t.evidence.is_empty() { String::new() } else { format!(": {}", t.evidence) })
                                });
                                view! {
                                    <div class="flex min-h-8 items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-50 pointer-coarse:min-h-11 dark:hover:bg-zinc-900">
                                        <input type="checkbox" class=crate::components::CHECKBOX prop:checked=done title=if done { "Not done after all" } else { "Done" }
                                            on:change=move |_| {
                                                let todo = tid.clone();
                                                let p = c6_api::work::TodoPatch { done: Some(!done), ..Default::default() };
                                                spawn_local(async move { apply(api::work_todo_patch(id.get_value(), todo, p).await) });
                                            } />
                                        <span class="min-w-0 flex-1">
                                            <span class=if done { "block truncate text-muted line-through" } else { "block truncate" } title=what.clone()>{t.text.clone()}</span>
                                            {t.quote.clone().map(|q| view! { <crate::capture::QuoteLine quote=q /> })}
                                        </span>
                                        <crate::components::CopyButton text=what label="Copy to-do prompt" />
                                        {t.from.starts_with("decision:").then(|| view! { <span class="shrink-0 text-[11px] text-muted" title="An agent proposed it as a task card">"task card"</span> })}
                                        {t.by.strip_prefix("session:").filter(|_| !t.from.starts_with("decision:")).map(|s| view! {
                                            <Go to=View::session(s.to_owned()) class="shrink-0 text-[11px] text-muted hover:underline" title="An agent added it; this opens its session">"by an agent"</Go>
                                        })}
                                        {ticked_by.map(|why| view! { <span class="shrink-0 text-[11px] text-emerald-700 dark:text-emerald-400" title=why>{crate::icons::check()}" agent"</span> })}
                                        {(!t.session.is_empty()).then(|| view! {
                                            <Go to=View::session(t.session.clone()) class="shrink-0 text-xs text-sky-700 hover:underline dark:text-sky-400">"session "{icon(Icon::ArrowUpRight, Size::S14)}</Go>
                                        })}
                                        {(!done && open).then(|| view! {
                                            <button class=format!("{BUTTON_QUIET} shrink-0 text-xs") title="Start a session that does it"
                                                on:click=move |_| start_todo(tid2.clone())>{crate::icons::play()}" Start"</button>
                                        })}
                                        <button class="shrink-0 text-xs text-muted hover:text-red-600" title="Take it off this work"
                                            on:click=move |_| { let todo = tid3.clone(); spawn_local(async move { apply(api::work_todo_remove(id.get_value(), todo).await) }); }>{crate::icons::x()}</button>
                                    </div>
                                }
                            }).collect_view()}
                            {w.fields.todos.is_empty().then(|| view! {
                                <p class="px-2 text-sm text-muted">"Nothing to do yet: add the steps you mean to take, and start each in a session when you're ready."</p>
                            })}
                            <div class="flex gap-2 pt-1">
                                <input class=format!("{INPUT} min-w-0 flex-1") placeholder="Add a to-do…"
                                    prop:value=move || new_todo.get() on:input=move |ev| new_todo.set(event_target_value(&ev))
                                    on:keydown=move |ev| if ev.key() == "Enter" { add_todo() } />
                                <button class=BUTTON_QUIET on:click=move |_| add_todo()>"Add"</button>
                            </div>
                        </section>
                        <section class="space-y-1">
                            <h2 class="text-xs font-medium uppercase tracking-wide text-muted">"What belongs to it"</h2>
                            {w.live.iter().map(|l| {
                                let r = l.reference.clone();
                                let by = w.fields.attached.iter().find(|a| a.reference == r).map(|a| a.by.clone()).unwrap_or_default();
                                let detail = w.fields.attached.iter().find(|a| a.reference == r).map(|a| a.detail.clone()).unwrap_or_default();
                                view! {
                                    <div class="flex flex-wrap items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-900">
                                        <AttachedLink l=l.clone() />
                                        {(!l.state.is_empty()).then(|| view! {
                                            <span class="shrink-0 text-xs text-muted" title=l.seen.then_some("You've seen it since")>
                                                {format!("{}{}", l.state.replace('_', " "), if l.seen { " · seen" } else { "" })}
                                            </span>
                                        })}
                                        {(!detail.is_empty()).then(|| view! { <span class="max-w-48 shrink truncate text-xs text-muted" title=detail.clone()>{detail.clone()}</span> })}
                                        {(by == "guess").then(|| view! { <span class="shrink-0 text-[11px] text-muted" title="An agent put it here; take it off if it doesn't belong">"guessed"</span> })}
                                        {(l.at > 0).then(|| view! { <span class="shrink-0 text-xs text-muted">{since(l.at)}</span> })}
                                        <button class="shrink-0 text-xs text-muted hover:text-red-600" title="Take it off this work"
                                            on:click=move |_| { let r = r.clone(); spawn_local(async move { apply(api::work_detach(id.get_value(), r).await) }); }>{crate::icons::x()}</button>
                                    </div>
                                }
                            }).collect_view()}
                            <div class="flex flex-wrap gap-2 pt-1">
                                <input class=format!("{INPUT} min-w-0 flex-[2]") placeholder="Attach a link (a pull request, a doc…) or session:<id>"
                                    prop:value=move || attach_ref.get() on:input=move |ev| attach_ref.set(event_target_value(&ev))
                                    on:keydown=move |ev| if ev.key() == "Enter" { attach() } />
                                <input class=format!("{INPUT} min-w-0 flex-1") placeholder="Its name (optional)"
                                    prop:value=move || attach_title.get() on:input=move |ev| attach_title.set(event_target_value(&ev))
                                    on:keydown=move |ev| if ev.key() == "Enter" { attach() } />
                                <button class=BUTTON_QUIET on:click=move |_| attach()>"Attach"</button>
                            </div>
                            <crate::adopt::AdoptPick placeholder="Attach a session…" class=format!("{INPUT} w-auto! max-w-full")
                                title="A running session: free ones first, then ones serving other work or in a project (choosing it moves it here)"
                                items=session_adoptable on_pick=Callback::new(adopt_session) />
                        </section>
                    }.into_any()
                }
            }}
            {move || pickup.get().map(|(first, seed, todo)| {
                let (title, note) = match todo.as_deref() {
                    Some(t) if t.contains(',') => ("Start these to-dos in one session", "It joins this work, and each to-do links to it. The agent ticks each off as it's done; any it doesn't finish stay open."),
                    Some(_) => ("Start this to-do in a new session", "It joins this work, and the to-do links to it. Tick the to-do off when it's done, or the agent will."),
                    None => ("Pick this work up in a new session", "Starts where it stood: the note and what belongs to it. It joins this work."),
                };
                let close = move |()| { pickup.set(None); reload(); };
                // Where its latest session ran (or the to-do's), with its model and labels.
                match seed.as_ref().map(crate::sessions::SessionSeed::from_session) {
                    Some(seed) => view! {
                        <crate::sessions::SessionDialog title note first_message=first seed work=id.get_value() todo=todo.unwrap_or_default() on_close=close />
                    }.into_any(),
                    None => view! {
                        <crate::sessions::SessionDialog title note first_message=first work=id.get_value() todo=todo.unwrap_or_default() on_close=close />
                    }.into_any(),
                }
            })}
        </main>
    }
}

/// A piece of work's mark, in its shape (docs/marks.md).
#[component]
fn WorkGlyph(id: String) -> impl IntoView {
    view! { <crate::marks::ValueGlyph key=format!("work:{id}") /> }
}

/// A session's work, in its header: which work it serves, and the way to
/// change that.
#[component]
pub fn SessionWork(session_id: String, title: Signal<String>) -> impl IntoView {
    let reference = StoredValue::new(format!("session:{session_id}"));
    let tick = RwSignal::new(0u32);
    let mine = crate::resources::local(move || {
        tick.track();
        api::work_of(reference.get_value())
    });
    let all = crate::resources::local(move || {
        tick.track();
        api::work_list(false)
    });
    // A quick session's project (docs/projects.md §3.1).
    let sid = StoredValue::new(session_id.clone());
    let quick = LocalResource::new(move || {
        tick.track();
        api::project_of_session(sid.get_value())
    });
    let error = RwSignal::new(None::<String>);
    let current = move || mine.get().and_then(Result::ok).and_then(|w| w.into_iter().next());
    let quick_project = move || if current().is_some() { None } else { quick.get().and_then(Result::ok).flatten() };
    let dispose = move |keep: bool| {
        let Some(p) = quick_project() else { return };
        spawn_local(async move {
            let r = if keep {
                api::project_session_promote(p.id, sid.get_value()).await.map(|_| ())
            } else {
                api::project_session_archive(p.id, sid.get_value()).await.map(|_| ())
            };
            if let Err(e) = r {
                error.set(Some(e));
            }
            tick.update(|t| *t += 1);
        });
    };
    let change = move |to: String| {
        let from = current().map(|w| w.id);
        spawn_local(async move {
            let r = reference.get_value();
            let result = async {
                if from.as_deref() == Some(to.as_str()) {
                    return Ok(());
                }
                if let Some(old) = &from {
                    api::work_detach(old.clone(), r.clone()).await?;
                }
                match to.as_str() {
                    "none" => {}
                    "new" => {
                        let t = title.get_untracked();
                        let t = if t.trim().is_empty() { "New work".to_owned() } else { t };
                        api::work_add(t, String::new(), vec![c6_api::work::WorkRef { reference: r, title: String::new() }]).await?;
                    }
                    id => {
                        api::work_attach(id.to_owned(), r, String::new()).await?;
                    }
                }
                Ok::<(), String>(())
            }
            .await;
            if let Err(e) = result {
                error.set(Some(e));
            }
            tick.update(|t| *t += 1);
        });
    };
    view! {
        <span class="inline-flex min-w-0 items-center gap-1 text-xs text-zinc-600 dark:text-zinc-400">
            {move || quick_project().map(|p| view! {
                <span>"Project:"</span>
                <crate::marks::ValueGlyph key=format!("project:{}", p.id) />
                <Go to=View::Projects { id: p.id.clone() } class="max-w-48 truncate text-violet-700 hover:underline dark:text-violet-400"
                    title="A quick session in this project, with no work item">
                    {p.fields.title.clone()}
                </Go>
                <button class="rounded px-1 text-violet-700 hover:bg-zinc-200/60 dark:text-violet-400 dark:hover:bg-zinc-800"
                    title="A work item in the project, with this session attached" on:click=move |_| dispose(true)>"Keep as work"</button>
                <button class="rounded px-1 hover:bg-zinc-200/60 dark:hover:bg-zinc-800"
                    title="Done with it: archive the session and take it off the project" on:click=move |_| dispose(false)>"Archive"</button>
                <span class="text-muted">"·"</span>
            })}
            <span>"Work:"</span>
            {move || current().map(|w| view! {
                {(!w.fields.project.is_empty()).then(|| view! {
                    <crate::marks::ValueGlyph key=format!("project:{}", w.fields.project) />
                    <Go to=View::Projects { id: w.fields.project.clone() } class="max-w-40 truncate text-violet-700 hover:underline dark:text-violet-400" title="Its project">
                        {w.project_title.clone()}
                    </Go>
                    <span class="text-muted">{icon(Icon::ChevronRight, Size::S14)}</span>
                })}
                <WorkGlyph id=w.id.clone() />
                <Go to=View::Work { id: w.id.clone() } class="max-w-56 truncate text-violet-700 hover:underline dark:text-violet-400" title=w.why.clone()>
                    {w.fields.title.clone()}
                </Go>
                <StatePill state=w.state.clone() />
            })}
            <select class="max-w-40 cursor-pointer rounded bg-transparent px-1 text-zinc-600 hover:bg-zinc-200/60 dark:text-zinc-400 dark:hover:bg-zinc-800"
                title="The work this session serves (docs/work.md)"
                prop:value=move || { all.track(); mine.track(); String::new() }
                on:change=move |ev| { let to = event_target_value(&ev); if !to.is_empty() { change(to) } }>
                <option value="">{move || if current().is_some() { "change…" } else { "none · add to work…" }}</option>
                {move || current().is_some().then(|| view! { <option value="none">"Not part of any work"</option> })}
                <option value="new">"New work from this session"</option>
                {move || {
                    let me = current().map(|w| w.id).unwrap_or_default();
                    all.get().and_then(Result::ok).unwrap_or_default().into_iter().filter(|w| w.id != me).map(|w| view! {
                        <option value=w.id.clone()>{w.fields.title.clone()}</option>
                    }).collect_view()
                }}
            </select>
            {move || error.get().map(|e| view! { <span class="text-red-600">{e}</span> })}
        </span>
    }
}

/// Which session's agent made something (nothing when you did).
#[component]
pub(crate) fn MadeBy(session: String) -> impl IntoView {
    (!session.is_empty()).then(|| {
        view! {
            <p class="text-xs text-muted">
                "Made by an agent: "
                <Go to=View::Session { id: session.clone(), target: None } class="hover:underline">"its session"</Go>
            </p>
        }
    })
}

/// The project a piece of work is in: a link, and a menu to move it.
#[component]
fn ProjectPick(w: WorkItem, apply: Callback<Result<WorkItem, String>>) -> impl IntoView {
    let id = StoredValue::new(w.id.clone());
    let projects = crate::util::kept("projects:open", || api::projects_list(false));
    let current = w.fields.project.clone();
    let cur = current.clone();
    view! {
        <div class="flex min-w-0 flex-wrap items-center gap-2 text-sm">
            <span class="text-muted">"Project:"</span>
            {(!current.is_empty()).then(|| view! {
                <crate::marks::ValueGlyph key=format!("project:{current}") />
                <Go to=View::Projects { id: current.clone() } class="min-w-0 max-w-full text-violet-700 [overflow-wrap:anywhere] hover:underline dark:text-violet-400">{w.project_title.clone()}</Go>
            })}
            {w.fields.project_guess.then(|| {
                let keep = current.clone();
                view! {
                    <span class="text-xs text-muted" title="An agent's guess (project.attach)">"guessed"</span>
                    <button class="text-xs text-muted hover:underline" title="It belongs there"
                        on:click=move |_| {
                            let p = WorkPatch { project: Some(keep.clone()), ..Default::default() };
                            spawn_local(async move { apply.run(api::work_patch(id.get_value(), p).await) });
                        }>"keep"</button>
                }
            })}
            <select class="min-w-0 max-w-full cursor-pointer rounded bg-transparent px-1 text-xs text-muted hover:bg-zinc-200/60 @sm/view:max-w-48 dark:hover:bg-zinc-800"
                title="Move it into a project, or out (docs/projects.md)"
                on:change=move |ev| {
                    let to = event_target_value(&ev);
                    if to == "-" { return; }
                    let p = WorkPatch { project: Some(to), ..Default::default() };
                    spawn_local(async move { apply.run(api::work_patch(id.get_value(), p).await) });
                }>
                <option value="-">{if cur.is_empty() { "none · move into a project…" } else { "move…" }}</option>
                {(!cur.is_empty()).then(|| view! { <option value="">"Out of its project"</option> })}
                {move || projects.get().and_then(Result::ok).unwrap_or_default().into_iter().filter(|p| p.id != cur).map(|p| view! {
                    <option value=p.id.clone()>{p.fields.title.clone()}</option>
                }).collect_view()}
            </select>
        </div>
    }
}

/// The Brief's "Left open": work that needs you or went quiet.
#[component]
pub fn LeftOpen() -> impl IntoView {
    let (list, tick) = open_work();
    // Projects that stalled or need you (docs/projects.md §9).
    let projects = crate::resources::local(move || {
        tick.track();
        api::projects_list(false)
    });
    move || {
        let items: Vec<WorkItem> = list
            .get()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .filter(|w| matches!(w.state.as_str(), "needs_you" | "quiet"))
            .collect();
        let stuck: Vec<c6_api::projects::ProjectItem> = projects
            .get()
            .and_then(Result::ok)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| matches!(p.state.as_str(), "needs_you" | "stalled"))
            .collect();
        (!items.is_empty() || !stuck.is_empty()).then(|| {
            let n = items.len() + stuck.len();
            view! {
                <section class="space-y-1">
                    <h2 class="flex items-baseline gap-2 text-xs font-medium uppercase tracking-wide text-muted">
                        {format!("Left open ({n})")}
                        <Go to=View::Work { id: String::new() } class="normal-case tracking-normal text-muted hover:underline">"all work"</Go>
                    </h2>
                    {stuck.into_iter().take(4).map(|p| view! {
                        <Go to=View::Projects { id: p.id.clone() } class="flex items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-100 dark:hover:bg-zinc-800">
                            <span class="shrink-0 rounded bg-rose-100 px-1.5 py-0.5 text-[11px] font-medium text-rose-800 dark:bg-rose-900/40 dark:text-rose-300">
                                {c6_api::projects::state_label(&p.state)}
                            </span>
                            <span class="min-w-0 flex-1 truncate">{crate::icons::diamond()}" "{p.fields.title}</span>
                            <span class="hidden max-w-[50%] truncate text-xs text-muted @sm/view:inline">{p.why.clone()}</span>
                        </Go>
                    }).collect_view()}
                    {items.into_iter().take(6).map(|w| view! {
                        <Go to=View::Work { id: w.id.clone() } class="flex items-center gap-2 rounded px-2 py-1 text-sm hover:bg-zinc-100 dark:hover:bg-zinc-800">
                            <WorkGlyph id=w.id.clone() />
                            <StatePill state=w.state.clone() />
                            <span class="min-w-0 flex-1 truncate">{w.fields.title.clone()}</span>
                            <span class="hidden max-w-[50%] truncate text-xs text-muted @sm/view:inline">{w.why.clone()}</span>
                        </Go>
                    }).collect_view()}
                </section>
            }
        })
    }
}

/// A request in the Brief: the work it belongs to, or "Keep as work".
#[component]
pub fn RequestWork(id: i64, #[prop(into)] title: String) -> impl IntoView {
    let reference = StoredValue::new(format!("request:{id}"));
    let title = StoredValue::new(title);
    let tick = RwSignal::new(0u32);
    let mine = crate::resources::local(move || {
        tick.track();
        api::work_of(reference.get_value())
    });
    let error = RwSignal::new(None::<String>);
    let keep = move |_| {
        spawn_local(async move {
            let r = c6_api::work::WorkRef { reference: reference.get_value(), title: title.get_value() };
            match api::work_add(title.get_value(), String::new(), vec![r]).await {
                Ok(_) => tick.update(|t| *t += 1),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    view! {
        <span class="inline-flex items-center gap-1 text-xs">
            {move || match mine.get().and_then(Result::ok).and_then(|w| w.into_iter().next()) {
                Some(w) => view! {
                    <span class="text-muted">"Work:"</span>
                    <Go to=View::Work { id: w.id.clone() } class="max-w-56 truncate text-violet-700 hover:underline dark:text-violet-400">{w.fields.title.clone()}</Go>
                }.into_any(),
                None => view! {
                    <button type="button" class=format!("{BUTTON_QUIET} text-xs") on:click=keep
                        title="Keep it in your work, so it isn't lost when you've answered and are waiting">"Keep as work"</button>
                }.into_any(),
            }}
            {move || error.get().map(|e| view! { <span class="text-red-600">{e}</span> })}
        </span>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn attached_kinds_still_have_drawn_marks_beside_their_titles() {
        for reference in ["session:s1", "request:42", "thread:t1", "chat:c1", "decision:1", "doc:d1", "https://example.com"] {
            let html = kind_mark(reference).to_html();
            assert!(html.contains("<svg"), "{reference} lost its icon: {html}");
            crate::icons::tests::assert_no_icon_glyphs(&html);
        }
    }

    #[test]
    fn message_attachments_open_their_contents_not_the_brief_or_an_inbox() {
        for reference in ["request:42", "thread:me@example.com:thread-123", "chat:T1:C2:1234.5678", "chat:T1:C2"] {
            assert_eq!(attached_view(reference), Some(View::Conversation { target: reference.to_owned() }));
        }
        assert_eq!(attached_view("session:abc"), Some(View::session("abc")));
        assert_eq!(attached_view("decision:7"), Some(View::Decision { id: 7 }));
        assert_eq!(attached_view("https://example.com/issue/1"), None);
    }

    #[test]
    fn mark_seen_is_offered_for_a_turn_end_you_have_not_seen() {
        let live =
            |r: &str, state: &str, seen: bool| LiveAttached { reference: r.into(), title: r.into(), state: state.into(), at: 1, seen };
        let w = |state: &str, live: Vec<LiveAttached>| WorkItem { state: state.into(), live, ..Default::default() };
        assert!(unseen(&w("needs_you", vec![live("session:a", "idle", false)])));
        assert!(unseen(&w("needs_you", vec![live("session:a", "failed", false)])));
        // Only a decision asks: seen doesn't answer it.
        assert!(!unseen(&w("needs_you", vec![live("session:a", "idle", true), live("decision:1", "open", false)])));
        assert!(!unseen(&w("quiet", vec![live("session:a", "idle", false)])));
        // The Work link counts what needs you, not what you've seen.
        assert_eq!(waiting(&[w("needs_you", vec![]), w("open", vec![live("session:a", "idle", true)]), w("quiet", vec![])]), 2);
    }
}
