//! Keeping track of many sessions: the dock (desktop), the inbox, mission
//! control, and the phone's Sessions picker.

use c6_api::{ContentBlock, EventKind, Session, SessionStatus};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api;
use crate::util::{ErrorBox, ago, now_ms};
use crate::workspace::{Go, How, Tracked, View, use_workspace};

/// Head observations are separate from the session journal. Keep resolved
/// incidents visible here alongside current losses.
#[component]
pub(crate) fn LivenessIncidents(liveness: Signal<serde_json::Value>, now: RwSignal<i64>) -> impl IntoView {
    let incidents = Memo::new(move |_| liveness.with(|snapshot| snapshot["incidents"].as_array().cloned()));
    view! {
        {move || incidents.with(|incidents| incidents.as_ref().map(|incidents| {
            view! {
                <section class="space-y-2">
                    <h2 class="text-[11px] font-semibold uppercase tracking-wide text-muted">"Session liveness"</h2>
                    <ul class="divide-y divide-zinc-100 rounded-lg border border-zinc-200 dark:divide-zinc-800 dark:border-zinc-800">
                        {incidents.is_empty().then(|| view! { <li class="px-3 py-2 text-sm text-muted">"No liveness incidents recorded."</li> })}
                        {incidents.iter().map(|incident| {
                            let session = incident["session_id"].as_str().unwrap_or_default();
                            let realm = incident["realm"].as_str().unwrap_or_default();
                            let title = incident["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(session).to_owned();
                            let session = api::enc(session);
                            let href = if realm == "root" {
                                format!("/{}/sessions/{session}", crate::place::CONSOLE)
                            } else {
                                format!("/r/{}/sessions/{session}", api::enc(realm))
                            };
                            let resolved = incident["resolved_at"].as_i64();
                            let (kind, tone) = match (incident["kind"].as_str(), resolved.is_some()) {
                                (Some("lost"), false) => ("Work lost", "text-red-700 dark:text-red-400"),
                                (Some("lost"), true) => ("Work lost", "text-muted"),
                                (Some("silence"), _) => ("Pending work", "text-muted"),
                                _ => ("Incident", "text-muted"),
                            };
                            let cause = incident["cause"].as_str().unwrap_or_default().to_owned();
                            let observed = incident["observed_at"].as_i64();
                            view! {
                                <li class="space-y-0.5 px-3 py-2 text-sm">
                                    <div class="flex flex-wrap items-baseline gap-x-2">
                                        <span class=tone>{kind}</span>
                                        <a href=href class="font-medium underline">{title}</a>
                                        <span class="text-xs text-muted">{realm.to_owned()}</span>
                                        {observed.map(|t| view! { <span class="text-xs text-muted">{move || format!("Observed {}", ago(now.get() - t))}</span> })}
                                        {resolved.map(|t| view! { <span class="text-xs text-muted">{move || format!("Resolved {}", ago(now.get() - t))}</span> })}
                                    </div>
                                    <p class="break-words text-muted">{cause}</p>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                </section>
            }
        }))}
    }
}

fn dot(status: SessionStatus, tracked: Tracked) -> &'static str {
    match (status, tracked) {
        (_, Tracked::Approval) => "h-2 w-2 shrink-0 animate-pulse rounded-full bg-amber-500",
        (SessionStatus::Running, _) => "h-2 w-2 shrink-0 animate-pulse rounded-full bg-blue-500",
        (SessionStatus::Failed, _) => "h-2 w-2 shrink-0 rounded-full bg-red-500",
        // Amber is for what waits on you; a finished turn is just done.
        (_, Tracked::Attention) => "h-2 w-2 shrink-0 rounded-full bg-emerald-500",
        _ => "h-2 w-2 shrink-0 rounded-full bg-zinc-400",
    }
}

fn what(status: SessionStatus, tracked: Tracked) -> &'static str {
    match (status, tracked) {
        (_, Tracked::Approval) => "needs you",
        (SessionStatus::Running, _) => "running",
        (SessionStatus::Failed, _) => "failed",
        (_, Tracked::Attention) => "finished, not opened yet",
        (SessionStatus::Starting, _) => "starting",
        _ => "idle",
    }
}

/// A rail section's ▾/▸.
pub const FOLD: &str = "w-3 shrink-0 text-left text-muted hover:text-zinc-900 dark:hover:text-zinc-100";

/// A rail section folded or open, remembered in this browser.
fn section_open(key: &'static str) -> RwSignal<bool> {
    let open = RwSignal::new(crate::util::storage_get(key).as_deref() != Some("0"));
    Effect::new(move || crate::util::storage_set(key, if open.get() { "1" } else { "0" }));
    open
}

/// The rail (desktop): Activity, the running, finished-unseen and pinned
/// sessions, and below it every session, grouped; each section folds.
/// Both narrowed by the shared label filter (shown, with what it hides).
#[component]
pub fn Dock() -> impl IntoView {
    let activity = section_open("c6.dock.activity");
    let sessions = section_open("c6.dock.sessions");
    let fold = FOLD;
    // Hidden, the dock leaves a strip at the left edge: pointing at it slides
    // the dock out over the tiles, and it goes again once you move away.
    let kept = section_open("c6.dock.kept");
    let peek = RwSignal::new(false);
    let timer = StoredValue::new(None::<TimeoutHandle>);
    let after = move |ms: u64, show: bool| {
        if let Some(t) = timer.get_value() {
            t.clear();
        }
        let t = set_timeout_with_handle(move || peek.set(show), std::time::Duration::from_millis(ms)).ok();
        timer.set_value(t);
    };
    let toggle = Callback::new(move |()| {
        kept.update(|k| *k = !*k);
        peek.set(false);
    });
    // ⌘\ (Ctrl+\) hides it or keeps it open.
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "\\" && crate::util::app_shortcut(&ev) {
            ev.prevent_default();
            toggle.try_run(());
        }
    });
    on_cleanup(move || keys.remove());
    view! {
        <div class=move || if kept.get() { "hidden w-60 shrink-0 lg:flex" } else { "relative z-30 hidden w-2 shrink-0 lg:block" }
            on:mouseenter=move |_| if !kept.get_untracked() { after(80, true) }
            on:mouseleave=move |_| if !kept.get_untracked() { after(250, false) }>
            {move || (!kept.get()).then(|| view! {
                <button class="absolute inset-0 border-r border-zinc-200 bg-zinc-50 hover:bg-zinc-200 dark:border-zinc-800 dark:bg-zinc-950 dark:hover:bg-zinc-800"
                    title="Show the sidebar (⌘\\ keeps it open)" aria-label="Show the sidebar" on:click=move |_| toggle.run(())></button>
            })}
            <aside data-open=move || (kept.get() || peek.get()).to_string() inert=move || !kept.get() && !peek.get() class=move || {
                let at = if kept.get() {
                    "w-full"
                } else if peek.get() {
                    "absolute inset-y-0 left-0 w-60 translate-x-0 shadow-xl"
                } else {
                    "pointer-events-none invisible absolute inset-y-0 left-0 w-60 -translate-x-full"
                };
                format!("c6-sidebar flex flex-col border-r border-zinc-200 bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-950 {at}")
            }>
                <div class=move || if !activity.get() { "flex shrink-0 flex-col" } else if sessions.get() { "flex max-h-[45%] min-h-0 shrink-0 flex-col" } else { "flex min-h-0 flex-1 flex-col" }>
                    <DockActivity open=activity fold kept toggle />
                </div>
                <div class=move || if sessions.get() { "flex min-h-0 flex-1 flex-col border-t border-zinc-200 dark:border-zinc-800" } else { "flex shrink-0 flex-col border-t border-zinc-200 dark:border-zinc-800" }>
                    <crate::sessions::SessionsRail open=sessions />
                </div>
            </aside>
        </div>
    }
}

#[component]
fn DockActivity(open: RwSignal<bool>, fold: &'static str, kept: RwSignal<bool>, toggle: Callback<()>) -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let filter = crate::labels::use_filter().0;
    let all = Memo::new(move |_| ws.tracked(&live));
    let hidden = Memo::new(move |_| ws.minimized());
    // A parked session shows in Parked, not again below.
    let minimized_sessions = Memo::new(move |_| {
        hidden.with(|h| {
            h.iter()
                .flat_map(|(_, _, views)| views.iter())
                .filter_map(|v| match v {
                    View::Session { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect::<std::collections::HashSet<_>>()
        })
    });
    let items = Memo::new(move |_| {
        let f = filter.get();
        all.get()
            .into_iter()
            .filter(|(s, _)| crate::labels::matches(s, &f) && !minimized_sessions.with(|m| m.contains(&s.id)))
            .collect::<Vec<_>>()
    });
    view! {
            <div class="flex items-center justify-between pb-1 pl-1.5 pr-3 pt-3 text-[11px] font-semibold uppercase tracking-wide text-muted">
                <span class="flex items-center gap-1.5">
                    <button class=fold title=move || if open.get() { "Fold" } else { "Unfold" } on:click=move |_| open.update(|o| *o = !*o)>
                        {move || if open.get() { crate::icons::chevron_down() } else { crate::icons::chevron_right() }}
                    </button>
                    "Activity"
                    {move || (!open.get() && !items.with(Vec::is_empty)).then(|| view! {
                        <span class="rounded-full bg-zinc-200 px-1.5 font-normal tabular-nums dark:bg-zinc-800">{items.with(Vec::len)}</span>
                    })}
                </span>
                <span class="flex items-center gap-2">
                    <Go to=View::Mission class="inline-flex items-center gap-1 font-normal normal-case tracking-normal hover:text-zinc-900 dark:hover:text-zinc-100" title="Mission control">{crate::icons::grid_plus()}"all"</Go>
                    <button class="font-normal normal-case tracking-normal hover:text-zinc-900 dark:hover:text-zinc-100"
                        title=move || if kept.get() { "Hide the sidebar: it slides out when you point at the left edge (⌘\\)" } else { "Keep the sidebar open (⌘\\)" }
                        on:click=move |_| toggle.run(())>
                        {move || crate::icons::icon(if kept.get() { crate::icons::Icon::PanelLeftClose } else { crate::icons::Icon::PanelLeftOpen }, crate::icons::Size::S16)}
                    </button>
                </span>
            </div>
            <Show when=move || open.get()>
            {move || (!filter.with(Vec::is_empty)).then(|| {
                let hidden = all.with(Vec::len) - items.with(Vec::len);
                view! {
                    <div class="mx-1.5 mb-1 space-y-1 rounded-md bg-sky-50 px-2 py-1.5 text-[11px] text-sky-900 dark:bg-sky-950 dark:text-sky-200">
                        <div class="flex flex-wrap items-center gap-1">
                            {filter.get().into_iter().map(|l| view! { <span class="rounded bg-sky-100 px-1 font-mono dark:bg-sky-900">{l}</span> }).collect_view()}
                            <button class="ml-auto underline" title="Show all sessions again" on:click=move |_| filter.set(Vec::new())>"clear"</button>
                        </div>
                        {(hidden > 0).then(|| view! { <div class="text-sky-700 dark:text-sky-400">{format!("{hidden} hidden by the filter")}</div> })}
                    </div>
                }
            })}
            <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-3">
                {move || hidden.with(|h| (!h.is_empty()).then(|| view! {
                    <div class="px-2 pb-0.5 pt-2 text-[10px] font-semibold uppercase tracking-wide text-muted" title="Bring a parked tile back with one click">"Parked"</div>
                    {h.iter().map(|(key, n, views)| view! { <MinimizedItem key=*key n=*n views=views.clone() /> }).collect_view()}
                }))}
                {move || {
                    let items = items.get();
                    crate::aspects::track_drawn();
                    if items.is_empty() && hidden.with(Vec::is_empty) {
                        let msg = if filter.with(Vec::is_empty) {
                            view! { "Running sessions, ones that finish while you're elsewhere, and ones you pin ("<span class="inline-flex align-text-bottom">{crate::icons::star(false)}</span>") show here." }.into_any()
                        } else {
                            view! { "Nothing with these labels is running, finished or pinned." }.into_any()
                        };
                        return view! { <p class="px-2 py-2 text-xs text-muted">{msg}</p> }.into_any();
                    }
                    let group = |which: Tracked, title: &'static str| {
                        let rows: Vec<_> = items.iter().filter(|(_, t)| *t == which).cloned().collect();
                        (!rows.is_empty()).then(|| {
                            let clear = (which == Tracked::Attention).then(|| view! {
                                <button class="font-normal normal-case tracking-normal hover:text-zinc-900 dark:hover:text-zinc-100" title="Mark them all seen"
                                    on:click=move |_| ws.attention.set(Vec::new())>"clear"</button>
                            });
                            view! {
                                <div class="flex items-center justify-between px-2 pb-0.5 pt-2 text-[10px] font-semibold uppercase tracking-wide text-muted">
                                    {title} {clear}
                                </div>
                                {rows.into_iter().map(|(s, t)| view! { <DockItem s t /> }).collect_view()}
                            }
                        })
                    };
                    view! {
                        {group(Tracked::Approval, "Waiting for you")}
                        {group(Tracked::Running, "Running")}
                        {group(Tracked::Attention, "Finished")}
                        {group(Tracked::Pinned, "Pinned")}
                    }.into_any()
                }}
            </div>
            </Show>
    }
}

/// A minimized tile: what it shows (a session's colour and state), and
/// bringing it back or closing it.
#[component]
fn MinimizedItem(key: u64, n: usize, views: Vec<View>) -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let views = StoredValue::new(views);
    let label = move || {
        views.with_value(|vs| {
            if vs.is_empty() { "History".to_owned() } else { vs.iter().map(|v| v.label(&live)).collect::<Vec<_>>().join("  ›  ") }
        })
    };
    let session = Memo::new(move |_| {
        views.with_value(|vs| match vs.last() {
            Some(View::Session { id, .. }) => live.sessions.with(|ss| ss.iter().find(|s| &s.id == id).cloned()),
            _ => None,
        })
    });
    let state = move || {
        session.get().map(|s| {
            let seen = !ws.attention.with(|a| a.contains(&s.id));
            let t = if s.needs_you() {
                Tracked::Approval
            } else if seen {
                Tracked::Pinned
            } else {
                Tracked::Attention
            };
            (crate::marks::fill(&crate::marks::of(&s)), dot(s.display_status(), t), what(s.display_status(), t))
        })
    };
    view! {
        <div class="group flex items-center gap-2 rounded-md px-2 py-1.5 hover:bg-zinc-200/60 dark:hover:bg-zinc-800/60">
            <span class="relative h-6 w-1 shrink-0 rounded-sm" style=move || state().map(|(fill, _, _)| fill).unwrap_or_default()>
                {move || session.get().and_then(|s| crate::marks::card_dot(ws,&s.id))}
            </span>
            <span class=move || state().map_or("h-2 w-2 shrink-0", |(_, d, _)| d)></span>
            <button class="min-w-0 flex-1 text-left" title=tile_title(n, "Bring it back with one click") on:click=move |_| ws.show_tile(key)>
                <div class="truncate text-sm">{label}</div>
                <div class="truncate text-[11px] text-muted">{move || state().map_or("parked", |(_, _, w)| w)}</div>
            </button>
            {tile_badge(n)}
            <button class="row-action flex h-8 w-6 shrink-0 items-center justify-center text-xs text-muted hover:text-zinc-900 dark:hover:text-zinc-100"
                title="Close this tile" aria-label="Close" on:click=move |_| ws.close_tile(key)>{crate::icons::x()}</button>
        </div>
    }
}

/// What a tile number means, for its title (⌘ and the number reach the
/// first nine).
fn tile_title(n: usize, what: &str) -> String {
    if n <= 9 { format!("{what}: tile {n} (⌘{n})") } else { format!("{what}: tile {n}") }
}

/// The number of the tile a session is open in.
pub(crate) fn tile_badge(n: usize) -> impl IntoView {
    view! {
        <span class="shrink-0 rounded bg-zinc-200 px-1 font-mono text-[10px] tabular-nums text-zinc-600 dark:bg-zinc-800 dark:text-zinc-400"
            title=tile_title(n, "Open")>{n}</span>
    }
}

#[component]
fn DockItem(s: Session, t: Tracked) -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let worker = live.session_worker(&s);
    let id = s.id.clone();
    let number = {
        let id = id.clone();
        Memo::new(move |_| ws.tile_number(&id))
    };
    let dismissable = t == Tracked::Attention;
    view! {
        <div class="group flex items-center gap-2 rounded-md px-2 py-1.5 hover:bg-zinc-200/60 dark:hover:bg-zinc-800/60">
            <span class="h-6 w-1 shrink-0 rounded-sm" style=crate::marks::fill(&crate::marks::of(&s)) title="Its mark"></span>
            <span class=dot(s.display_status(), t)></span>
            <Go to=View::session(s.id.clone()) class="min-w-0 flex-1" title="Open (⌘/Ctrl-click: new tile if not already open)">
                <div class="flex items-center gap-1.5">
                    <span class="min-w-0 flex-1 truncate text-sm">{if s.incognito { "Incognito session".to_owned() } else { s.title.clone() }}</span>
                    {(!s.incognito).then(|| view! { <span class="flex shrink-0 items-center gap-0.5"><crate::aspects::AspectGlyphs s=s.clone() /></span> })}
                </div>
                {(!s.incognito).then(|| view! { <div title=s.on_head.then_some(api::HEAD_TITLE) class="truncate text-[11px] text-muted">{format!("{} · {}", what(s.display_status(), t), worker)}</div> })}
            </Go>
            {move || number.get().map(tile_badge)}
            {dismissable.then(|| {
                let id = id.clone();
                view! { <button class="row-action flex h-8 w-6 shrink-0 items-center justify-center text-xs text-muted hover:text-zinc-900 dark:hover:text-zinc-100" title="Dismiss" aria-label="Dismiss" on:click=move |_| ws.dismiss(&id)>{crate::icons::x()}</button> }
            })}
            <crate::sessions::SessionMenu id=id.clone() />
        </div>
    }
}

/// What needs attention, what's running, and what's pinned.
#[component]
pub fn InboxPage() -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let filter = crate::labels::use_filter().0;
    let items = Memo::new(move |_| {
        let f = filter.get();
        ws.tracked(&live).into_iter().filter(|(s, _)| crate::labels::matches(s, &f)).collect::<Vec<_>>()
    });
    let section = move |title: &'static str, which: Tracked, empty: fn() -> AnyView| {
        view! {
            <section class="space-y-2">
                <h2 class="text-sm font-semibold text-muted">{title}</h2>
                {move || {
                    let rows: Vec<_> = items.get().into_iter().filter(|(_, t)| *t == which).collect();
                    if rows.is_empty() {
                        view! { <p class="text-sm text-muted">{empty()}</p> }.into_any()
                    } else {
                        view! {
                            <div class="divide-y divide-zinc-200 rounded-lg border border-zinc-200 dark:divide-zinc-800 dark:border-zinc-800">
                                {rows.into_iter().map(|(s, t)| view! { <InboxRow s t /> }).collect_view()}
                            </div>
                        }.into_any()
                    }
                }}
            </section>
        }
    };
    view! {
        <main class="mx-auto max-w-3xl space-y-6 px-4 py-6">
            <crate::labels::LabelFilterBar />
            <MailNeedsReply />
            {move || {
                // Sessions the filter hides, so an empty inbox is not misread.
                let f = filter.get();
                let hidden = if f.is_empty() { 0 } else { ws.tracked(&live).into_iter().filter(|(s, _)| !crate::labels::matches(s, &f)).count() };
                (hidden > 0).then(|| view! {
                    <p class="-mt-4 text-xs text-muted">{format!("{hidden} more without these labels.")}</p>
                })
            }}
            {move || items.with(|i| i.iter().any(|(_, t)| *t == Tracked::Approval)).then(|| section("Needs you", Tracked::Approval, || ().into_any()))}
            {section("Finished, not opened yet", Tracked::Attention, || "Nothing finished while you were elsewhere.".into_any())}
            {move || items.with(|i| i.iter().any(|(_, t)| *t == Tracked::Attention)).then(|| view! {
                <button class="-mt-4 text-xs text-muted underline" on:click=move |_| ws.attention.set(Vec::new())>"Mark all seen"</button>
            })}
            {section("Running", Tracked::Running, || "No sessions are running.".into_any())}
            {section("Pinned", Tracked::Pinned, || view! { "Pin a session with "<span class="inline-flex align-text-bottom">{crate::icons::star(false)}</span>" in its header to keep it here." }.into_any())}
        </main>
    }
}

#[component]
fn InboxRow(s: Session, t: Tracked) -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let worker = live.session_worker(&s);
    let (dismiss_id, pin_id) = (s.id.clone(), s.id.clone());
    view! {
        <div class="flex items-center gap-3 px-4 py-3">
            <span class=dot(s.display_status(), t)></span>
            <Go to=View::session(s.id.clone()) class="min-w-0 flex-1">
                <div class="truncate font-medium">{if s.incognito { "Incognito session".to_owned() } else { s.title.clone() }}</div>
                {(!s.incognito).then(|| view! { <div title=s.on_head.then_some(api::HEAD_TITLE) class="truncate text-xs text-muted">{format!("{} · {} · {}", what(s.display_status(), t), worker, ago(now_ms() - s.updated_at))}</div> })}
                {(!s.incognito && (!s.labels.is_empty() || !crate::labels::shown_auto(&s.auto_labels).is_empty())).then(|| view! {
                    <div class="mt-1 flex flex-wrap gap-1 [overflow-wrap:anywhere]">
                        {crate::labels::shown_auto(&s.auto_labels).into_iter().map(|l| view! { <crate::labels::LabelChip label=l auto=true stay=true /> }).collect_view()}
                        {s.labels.iter().cloned().map(|l| view! { <crate::labels::LabelChip label=l stay=true /> }).collect_view()}
                    </div>
                })}
            </Go>
            {(t == Tracked::Attention).then(|| view! {
                <button class="rounded-md px-2 py-1 text-xs text-muted hover:bg-zinc-100 dark:hover:bg-zinc-800" on:click=move |_| ws.dismiss(&dismiss_id)>"Dismiss"</button>
            })}
            {(t == Tracked::Pinned).then(|| view! {
                <button class="rounded-md px-2 py-1 text-xs text-muted hover:bg-zinc-100 dark:hover:bg-zinc-800" on:click=move |_| ws.toggle_pin(&pin_id)>"Unpin"</button>
            })}
        </div>
    }
}

/// Live cards for every tracked session (or the most recent ones).
#[component]
pub fn MissionPage() -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let filter = crate::labels::use_filter().0;
    let ids = Memo::new(move |_| {
        let f = filter.get();
        let tracked: Vec<String> =
            ws.tracked(&live).into_iter().filter(|(s, _)| crate::labels::matches(s, &f)).map(|(s, _)| s.id).collect();
        if !tracked.is_empty() {
            return tracked;
        }
        let mut recent: Vec<Session> = live.sessions.get().into_iter().filter(|s| crate::labels::matches(s, &f)).collect();
        crate::sessions::sort_by_activity(&mut recent);
        recent.into_iter().take(6).map(|s| s.id).collect()
    });
    view! {
        <main class="space-y-3 px-4 py-4">
            <p class="text-xs text-muted">"Running, finished-unseen and pinned sessions (or your most recent), live. Reply from a card, or open it beside this view."</p>
            <crate::labels::LabelFilterBar />
            {move || ids.with(Vec::is_empty).then(|| view! { <p class="text-sm text-muted">"No sessions with these labels."</p> })}
            <div class="grid gap-3 [grid-template-columns:repeat(auto-fill,minmax(min(20rem,100%),1fr))]">
                <For each=move || ids.get() key=|id| id.clone() let:id>
                    {if live.session(&id).is_some_and(|s| s.incognito) {
                        view! { <Go to=View::session(id) class="rounded-lg border px-3 py-2 text-sm hover:underline">"Incognito session"</Go> }.into_any()
                    } else {
                        view! { <MissionCard id /> }.into_any()
                    }}
                </For>
            </div>
        </main>
    }
}

#[component]
fn MissionCard(id: String) -> impl IntoView {
    let ws = use_workspace();
    let live = api::live();
    let feed = crate::session::Feed::open(id.clone(), crate::session::Window::Tail);
    let sid = id.clone();
    let session = Memo::new(move |_| live.sessions.with(|ss| ss.iter().find(|s| s.id == sid).cloned()));
    let tracked = {
        let id = id.clone();
        move || {
            if ws.attention.with(|a| a.contains(&id)) { Tracked::Attention } else { Tracked::Pinned }
        }
    };
    // The stream replays the whole log first; show the card once it has,
    // so it doesn't scroll through it.
    let caught_up = feed.synced;
    // The latest words: streaming text, else the last reply or message.
    let tail = Memo::new(move |_| {
        if !caught_up.get() {
            return String::new();
        }
        let live_text = feed.streaming.with(|s| s.text.clone());
        if !live_text.trim().is_empty() {
            return c6_api::citations::clean(&live_text).into_owned();
        }
        feed.events.with(|evs| {
            evs.iter()
                .rev()
                .find_map(|e| match &e.kind {
                    EventKind::Assistant { blocks, .. } => blocks.iter().rev().find_map(|b| match b {
                        ContentBlock::Text { text, .. } if !text.trim().is_empty() => Some(c6_api::citations::clean(text).into_owned()),
                        _ => None,
                    }),
                    // From another session's agent, not you.
                    EventKind::User { text, from_title, from_session_id, .. } if !from_session_id.is_empty() => {
                        Some(format!("From {from_title}: {text}"))
                    }
                    EventKind::User { text, .. } => Some(format!("› {text}")),
                    EventKind::Error { message, .. } => Some(format!("Error: {message}")),
                    _ => None,
                })
                .unwrap_or_default()
        })
    });
    // A tool call still waiting for its result.
    let tool = Memo::new(move |_| {
        if !caught_up.get() {
            return None;
        }
        feed.events.with(|evs| {
            let done: std::collections::HashSet<&str> = evs
                .iter()
                .filter_map(|e| match &e.kind {
                    EventKind::ToolResult { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            evs.iter().rev().find_map(|e| match &e.kind {
                EventKind::Assistant { blocks, .. } => blocks.iter().find_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input_json } if !done.contains(id.as_str()) => {
                        let arg = serde_json::from_str::<serde_json::Value>(input_json)
                            .ok()
                            .and_then(|v| {
                                ["command", "path", "pattern", "url", "description"]
                                    .iter()
                                    .find_map(|k| v.get(*k)?.as_str().map(str::to_owned))
                            })
                            .unwrap_or_default();
                        Some(format!("{name} {arg}"))
                    }
                    _ => None,
                }),
                _ => None,
            })
        })
    });
    let text = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    let send_id = StoredValue::new(id.clone());
    let send = move || {
        let t = text.get_untracked();
        if t.trim().is_empty() {
            return;
        }
        text.set(String::new());
        // Replying is attending to it.
        ws.dismiss(&send_id.get_value());
        spawn_local(async move {
            if let Err(e) = api::send_message(send_id.get_value(), t.clone(), None, Vec::new()).await {
                error.set(Some(e));
                text.set(t);
            }
        });
    };
    let open_id = id.clone();
    view! {
        <div class="flex h-48 min-w-0 flex-col rounded-lg border @sm/view:h-64 border-zinc-200 bg-white dark:border-zinc-800 dark:bg-zinc-900">
            <div class="group flex flex-wrap items-center gap-2 border-b border-zinc-100 px-3 py-2 dark:border-zinc-800">
                {move || session.get().map(|s| view! { <span class=dot(s.display_status(), tracked())></span> })}
                <Go to=View::session(open_id.clone()) class="min-w-0 flex-1 basis-1/2 truncate text-sm font-medium hover:underline" title="Open (⌘/Ctrl-click: new tile if not already open)">
                    {move || session.get().map(|s| s.title).unwrap_or_else(|| "Session".into())}
                </Go>
                <span class="max-w-full truncate text-[11px] text-muted">
                    {move || session.get().map(|s| format!("{} · {}", live.session_worker(&s), ago(now_ms() - s.updated_at)))}
                </span>
                <crate::sessions::SessionMenu id=open_id.clone() />
            </div>
            <div class="relative min-h-0 flex-1 overflow-hidden px-3 py-2">
                {move || tool.get().map(|t| view! { <div class="mb-1 truncate font-mono text-[11px] text-blue-600 dark:text-blue-400">{crate::icons::play()}" "{t}</div> })}
                // Bottom-anchored, so the newest words show.
                <div class="absolute inset-x-3 bottom-2 top-7 flex flex-col justify-end overflow-hidden">
                    <p class="whitespace-pre-wrap break-words text-xs leading-relaxed text-zinc-600 dark:text-zinc-400">{move || {
                        let t = tail.get();
                        let n = t.chars().count();
                        if n > 700 { format!("…{}", t.chars().skip(n - 700).collect::<String>()) } else { t }
                    }}</p>
                </div>
            </div>
            {move || error.get().map(|e| view! { <div class="px-3"><ErrorBox message=e /></div> })}
            <div class="border-t border-zinc-100 p-2 dark:border-zinc-800">
                <input
                    class="w-full rounded-md border border-zinc-300 bg-white px-2 py-1 text-xs dark:border-zinc-700 dark:bg-zinc-950"
                    placeholder="Reply…"
                    prop:value=move || text.get()
                    on:input=move |ev| text.set(event_target_value(&ev))
                    on:keydown=move |ev| if ev.key() == "Enter" { send() }
                />
            </div>
        </div>
    }
}

/// The phone's frequent switcher: every open session or page, not a footer.
#[component]
pub fn SessionsPicker() -> impl IntoView {
    let ws = use_workspace();
    let open = RwSignal::new(false);
    let present = crate::util::presence(move || open.get());
    let button = NodeRef::<leptos::html::Button>::new();
    let count = move || ws.layout.with(|l| l.tiles.len());
    let close = Callback::new(move |()| {
        open.set(false);
        if let Some(el) = button.get_untracked() {
            let _ = el.focus();
        }
    });
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key().eq_ignore_ascii_case("k")
            && crate::util::app_shortcut(&ev)
            && button.get_untracked().is_some_and(|el| el.get_bounding_client_rect().width() > 0.0)
        {
            ev.prevent_default();
            open.set(true);
        }
    });
    on_cleanup(move || keys.remove());
    view! {
        <button node_ref=button class="relative flex h-11 w-11 shrink-0 items-center justify-center rounded-md text-zinc-600 hover:bg-zinc-200/60 md:hidden dark:text-zinc-300 dark:hover:bg-zinc-800"
            title="Sessions" aria-label=move || picker_label(count()) aria-haspopup="dialog" aria-expanded=move || open.get().to_string()
            on:click=move |_| {
                // Tapped buttons do not receive focus in every browser.
                // Capture the actual opener before the background goes inert.
                if let Some(el) = button.get_untracked() { let _ = el.focus(); }
                open.update(|o| *o = !*o)
            }>
            {crate::icons::icon(crate::icons::Icon::List, crate::icons::Size::S16)}
            <span data-phone-pages="true" class="absolute right-1 top-1 flex h-4 min-w-4 items-center justify-center rounded-full bg-zinc-200 px-1 text-[10px] leading-none tabular-nums dark:bg-zinc-700"><crate::util::MotionCount value=Signal::derive(count) /></span>
        </button>
        <Show when=move || present.get()>
            <leptos::portal::Portal><SessionsSheet close open /></leptos::portal::Portal>
        </Show>
    }
}

fn picker_label(open: usize) -> String {
    format!("Switch sessions and pages, {open} open")
}

/// A single-copy destination, including minimized pages.
#[derive(Clone, Debug, PartialEq)]
struct SheetTile {
    key: u64,
    /// The session it shows, if it shows one.
    session: Option<String>,
    label: String,
    focused: bool,
    minimized: bool,
    icon: crate::icons::Icon,
}

fn page_icon(view: &View) -> crate::icons::Icon {
    use crate::icons::Icon;
    match view {
        View::Inbox => Icon::Bell,
        View::Sessions => Icon::List,
        View::Docs { .. } => Icon::FileText,
        View::Settings { .. } => Icon::Settings,
        View::Search { .. } => Icon::Search,
        _ => Icon::PanelsTopLeft,
    }
}

fn title_matches(title: &str, q: &str) -> bool {
    let title = title.to_lowercase();
    let terms = crate::search::terms(q);
    if terms.is_empty() { title.contains(&q.trim().to_lowercase()) } else { terms.iter().all(|term| title.contains(&term.to_lowercase())) }
}

/// The right-edge phone switcher. Header/search stay fixed while matches
/// scroll; local titles stay available while saved-message search loads.
#[component]
fn SessionsSheet(close: Callback<()>, open: RwSignal<bool>) -> impl IntoView {
    let (ws, live) = (use_workspace(), api::live());
    let pop = crate::util::escapable(move || open.get(), move || close.run(()));
    let drawer = NodeRef::<leptos::html::Div>::new();
    crate::util::drawer_gesture(open, drawer, close);
    crate::util::modal(open, drawer);
    let query = RwSignal::new(String::new());
    let results = RwSignal::new(None::<Result<c6_api::SearchResponse, String>>);
    let retry = RwSignal::new(0_u32);
    let generation = StoredValue::new(0_u64);
    Effect::new(move || {
        let q = query.get().trim().to_owned();
        retry.track();
        api::realm().track();
        generation.update_value(|n| *n += 1);
        let request = generation.get_value();
        results.set(None);
        if !open.get() || crate::search::terms(&q).is_empty() {
            return;
        }
        let timer = set_timeout_with_handle(
            move || {
                spawn_local(async move {
                    let found = api::search(q, String::new(), String::new(), Vec::new()).await;
                    if generation.try_get_value() == Some(request) && open.try_get_untracked() == Some(true) {
                        results.try_set(Some(found));
                    }
                });
            },
            std::time::Duration::from_millis(200),
        )
        .ok();
        on_cleanup(move || {
            if let Some(timer) = timer {
                timer.clear();
            }
        });
    });
    let tiles = Memo::new(move |_| {
        ws.layout.with(|l| {
            l.reading_order()
                .into_iter()
                .map(|i| {
                    let t = &l.tiles[i];
                    let view = t.columns.get(t.cursor).map(|c| &c.view);
                    SheetTile {
                        key: t.key,
                        session: view.and_then(|v| match v {
                            View::Session { id, .. } => Some(id.clone()),
                            _ => None,
                        }),
                        label: view.map(|v| v.label(&live)).unwrap_or_else(|| "History".to_owned()),
                        focused: i == l.focus,
                        minimized: t.minimized,
                        icon: view.map(page_icon).unwrap_or(crate::icons::Icon::PanelsTopLeft),
                    }
                })
                .collect::<Vec<_>>()
        })
    });
    let recent = crate::sessions::use_recent(6, move |id| ws.tile_number(id).is_some());
    let row = move |t: SheetTile| {
        let key = t.key;
        view! {
            <div class=if t.focused { "flex items-center gap-2 rounded-md bg-zinc-100 pl-2 dark:bg-zinc-800" } else { "flex items-center gap-2 rounded-md pl-2" }>
                <span class="shrink-0 text-muted">{crate::icons::icon(t.icon, crate::icons::Size::S16)}</span>
                <button class="min-h-11 min-w-0 flex-1 truncate py-2 text-left" class:font-medium=t.focused
                    on:click=move |_| { ws.show_tile(key); close.run(()) } aria-current=t.focused.then_some("page")>{t.label}{t.minimized.then(|| view! { <span class="ml-1 text-xs text-muted">"(hidden)"</span> })}</button>
                <button class="flex h-11 w-11 shrink-0 items-center justify-center text-muted hover:text-zinc-900 dark:hover:text-zinc-100"
                    title="Close this session or page" aria-label="Close this session or page" on:click=move |_| ws.close_tile(key)>{crate::icons::x()}</button>
            </div>
        }
    };
    let link =
        "block min-h-11 w-full rounded-md px-2 py-2 text-left text-zinc-600 hover:bg-zinc-100 dark:text-zinc-400 dark:hover:bg-zinc-800";
    view! {
        <div class="c6-presence c6-scrim phone-instant-scrim fixed inset-0 z-40 bg-black/30" data-open=move || open.get().to_string() inert=move || !open.get() on:click=move |_| close.run(())></div>
        <div node_ref=drawer role="dialog" tabindex="-1" aria-modal="true" aria-label="Sessions" data-pop=pop data-drawer-side="right" data-open=move || open.get().to_string() inert=move || !open.get()
            class="c6-presence c6-sheet phone-drawer phone-picker fixed right-0 z-50 flex flex-col border-l border-zinc-200 bg-white text-sm shadow-lg dark:border-zinc-700 dark:bg-zinc-900">
                <div class="flex h-11 shrink-0 items-center gap-1 px-2">
                    <h2 class="flex-1 font-semibold">"Sessions"</h2>
                    <crate::assistant::AskButton touch=true />
                    <crate::needs::NeedsYou touch=true />
                </div>
                <div class="shrink-0 px-2 pb-1">
                    <label class="flex min-h-11 items-center gap-2 rounded-md border border-zinc-300 px-2 dark:border-zinc-700">
                        <span class="shrink-0 text-muted">{crate::icons::icon(crate::icons::Icon::Search, crate::icons::Size::S16)}</span>
                        <input type="search" enterkeyhint="search" aria-label="Search" placeholder="Search" class="min-h-11 min-w-0 flex-1 bg-transparent outline-none"
                            prop:value=move || query.get() on:input=move |ev| query.set(event_target_value(&ev))
                            on:keydown=move |ev| { if ev.key() == "Enter" {
                                let _ = event_target::<web_sys::HtmlInputElement>(&ev).blur();
                                if let Some(el) = drawer.get_untracked() { let _ = el.focus(); }
                            } } />
                    </label>
                </div>
            <div class="min-h-0 flex-1 overflow-y-auto p-1 pb-4">
                {move || {
                    let q = query.get().trim().to_owned();
                    let found = results.get().and_then(Result::ok).map(|r| r.results).unwrap_or_default();
                    let tiles = tiles.get();
                    let recent = recent.get();
                    let mut seen = std::collections::HashSet::new();
                    let mut groups: Vec<(&str, Vec<PickerSession>)> = vec![("Open sessions", Vec::new()), ("Recently viewed", Vec::new()), ("Other session matches", Vec::new())];
                    let mut add = |s: Session, group: usize, tile: Option<SheetTile>| {
                        // Directly opened children and saved-message matches
                        // belong to their root, not another session row.
                        let s = if s.is_user_session() {
                            s
                        } else {
                            let Some(root) = s.root_id.as_deref().and_then(|id| live.session(id)).filter(Session::is_user_session) else { return };
                            root
                        };
                        if !seen.insert(s.id.clone()) { return; }
                        let hit = found.iter().find(|r| r.session.id == s.id || r.open_in.as_ref().is_some_and(|o| o.session_id == s.id)).cloned();
                        if q.is_empty() || title_matches(&s.title, &q) || hit.is_some() {
                            groups[group].1.push(PickerSession { s, hit, tile });
                        }
                    };
                    for t in tiles.iter().filter(|t| t.session.is_some()) {
                        if let Some(s) = t.session.as_deref().and_then(|id| live.session(id)) { add(s, 0, Some(t.clone())); }
                    }
                    for (s, _) in recent { add(s, 1, None); }
                    if !q.is_empty() {
                        for r in &found { add(r.session.clone(), 2, None); }
                        for s in live.sessions.get() { add(s, 2, None); }
                    }
                    let pages: Vec<_> = tiles.into_iter().filter(|t| t.session.is_none() && (q.is_empty() || title_matches(&t.label, &q))).collect();
                    let empty = groups.iter().all(|(_, rows)| rows.is_empty()) && pages.is_empty();
                    // Empty: pages before recents. Searching: all matching
                    // sessions (open/recent/history) before matching pages.
                    if q.is_empty() { groups.insert(1, ("Other open pages", Vec::new())); }
                    else { groups.push(("Other open pages", Vec::new())); }
                    view! {
                        {groups.into_iter().filter(|(title, rows)| !rows.is_empty() || (*title == "Other open pages" && !pages.is_empty())).map(|(title, rows)| view! {
                            <crate::needs::Heading text=title.to_owned() />
                            {rows.into_iter().map(|entry| view! { <PickerSessionRow entry q=q.clone() close /> }).collect_view()}
                            {(title == "Other open pages").then(|| pages.iter().cloned().map(row).collect_view())}
                        }).collect_view()}
                        {(empty && !q.is_empty()).then(|| view! { <p class="px-2 py-2 text-muted">"No title matches."</p> })}
                    }
                }}
                {move || (!query.with(|q| q.trim().is_empty())).then(|| {
                    if crate::search::terms(&query.get()).is_empty() {
                        return view! { <p class="px-2 py-2 text-xs text-muted">"Title matches only. Use words of 3+ characters to search saved messages."</p> }.into_any();
                    }
                    match results.get() {
                        None => view! { <p role="status" class="px-2 py-2 text-xs text-muted">"Searching saved messages…"</p> }.into_any(),
                        Some(Err(error)) => view! { <div class="px-2 py-2"><ErrorBox message=error /><button class=link on:click=move |_| retry.update(|n| *n += 1)>"Retry search"</button></div> }.into_any(),
                        Some(Ok(r)) => view! {
                            <crate::search::Ignored words=r.ignored />
                            {r.results.is_empty().then(|| view! { <p class="px-2 py-2 text-xs text-muted">"No saved-message matches."</p> })}
                            {r.truncated.then(|| view! { <p class="px-2 py-2 text-xs text-muted">"Best matches; add words to narrow."</p> })}
                        }.into_any(),
                    }
                })}
                <div class="my-1 border-t border-zinc-200 dark:border-zinc-800"></div>
                <button class=link on:click=move |_| {
                    let q = query.get_untracked().trim().to_owned();
                    let view = if q.is_empty() { View::Sessions } else { View::Search { q, kind: String::new(), worker: String::new() } };
                    ws.open(None, view, How::OwnTile); close.run(())
                }>"All sessions "{crate::icons::arrow_up_right()}</button>
                <button class=link on:click=move |_| { ws.new_tile(); close.run(()) }>{crate::icons::plus()}" New session or page"</button>
            </div>
        </div>
    }
}

#[derive(Clone)]
struct PickerSession {
    s: Session,
    hit: Option<c6_api::SearchResult>,
    tile: Option<SheetTile>,
}

#[component]
fn PickerSessionRow(entry: PickerSession, q: String, close: Callback<()>) -> impl IntoView {
    let (ws, live) = (use_workspace(), api::live());
    let PickerSession { s, hit, tile } = entry;
    let focused = tile.as_ref().is_some_and(|t| t.focused);
    let hidden = tile.as_ref().is_some_and(|t| t.minimized);
    let worker = hit.as_ref().map(|r| r.worker_name.clone()).filter(|name| !name.is_empty()).unwrap_or_else(|| live.session_worker(&s));
    let parent = hit.as_ref().and_then(|r| r.open_in.as_ref()).map(|o| o.title.clone());
    let preview = hit.as_ref().and_then(|r| r.hits.first()).cloned();
    let (id, expanded) = hit
        .as_ref()
        .and_then(|r| r.open_in.as_ref())
        .map(|o| (o.session_id.clone(), o.side_chats.clone()))
        .unwrap_or_else(|| (s.id.clone(), Vec::new()));
    let target = preview.as_ref().map(|h| crate::workspace::Target {
        q: q.clone(),
        anchor: Some(h.anchor.clone()),
        at: expanded.is_empty().then_some(h.seq),
        open: expanded,
    });
    let to = StoredValue::new(View::Session { id, target });
    view! {
        <div class="flex items-start gap-1 rounded-md" class:bg-zinc-100=focused class:dark:bg-zinc-800=focused>
            <button class="flex min-h-14 min-w-0 flex-1 items-start gap-2 px-2 py-2 text-left" aria-current=focused.then_some("page")
                on:click=move |_| { ws.open(None, to.get_value(), How::OwnTile); close.run(()); }>
                <span class="mt-1.5 h-2.5 w-2.5 shrink-0 rounded-full" style=crate::marks::fill(&crate::marks::of(&s))></span>
                <span class="min-w-0 flex-1">
                    <span class="block truncate" class:font-medium=focused>{s.title.clone()}</span>
                    <span class="block truncate text-xs text-muted">{format!("{} · {}{}", crate::sessions::recent_state(&s).1, worker, if hidden { " · hidden" } else { "" })}</span>
                    {parent.map(|p| view! { <span class="block truncate text-xs text-muted">{format!("in “{p}”")}</span> })}
                    {preview.map(|h| view! { <span class="mt-1 block text-xs [overflow-wrap:anywhere]"><span class="mr-1 text-muted">{crate::search::kind_label(&h.kind).to_owned()}</span>{crate::search::snippet(h.snippet)}</span> })}
                    {(!q.is_empty() && hit.is_none()).then(|| view! { <span class="block text-xs text-muted">"Title match"</span> })}
                </span>
            </button>
            {tile.map(|t| view! { <button class="flex h-11 w-11 shrink-0 items-center justify-center text-muted" aria-label="Close this session or page" title="Close this session or page" on:click=move |_| ws.close_tile(t.key)>{crate::icons::x()}</button> })}
        </div>
    }
}

/// Mail that needs a reply (when a memex with Google accounts is there).
#[component]
fn MailNeedsReply() -> impl IntoView {
    let threads = LocalResource::new(|| {
        api::rpc_as::<Vec<c6_api::MailThread>>("memex.mail.threads", serde_json::json!({"view": "needs_reply", "limit": 6}))
    });
    view! {
        {move || threads.get().and_then(Result::ok).filter(|t| !t.is_empty()).map(|t| view! {
            <section class="space-y-2">
                <h2 class="text-sm font-semibold text-muted">"Mail that needs a reply"</h2>
                <div class="divide-y divide-zinc-200 rounded-lg border border-zinc-200 dark:divide-zinc-800 dark:border-zinc-800">
                    {t.into_iter().map(|x| view! {
                        <crate::workspace::Go to=crate::workspace::View::Mail class="block px-3 py-2 text-sm [overflow-wrap:anywhere] hover:bg-zinc-50 dark:hover:bg-zinc-900">
                            <span class="font-medium">{x.people.join(", ")}</span>
                            <span class="ml-2 text-zinc-600 dark:text-zinc-400">{x.subject.clone()}</span>
                        </crate::workspace::Go>
                    }).collect_view()}
                </div>
            </section>
        })}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sessions_picker_names_every_open_page() {
        assert_eq!(picker_label(3), "Switch sessions and pages, 3 open");
        assert_eq!(picker_label(30), "Switch sessions and pages, 30 open");
        assert!(title_matches("Phone picker", "ph"));
        assert!(title_matches("Phone session picker", "phone picker"));
        assert!(!title_matches("Other page", "phone"));
    }
}
