//! Small shared view helpers.

use c6_api::SessionStatus;
use leptos::prelude::*;

mod drafts;
pub use drafts::attachments as draft_attachments;
pub use drafts::attachments_until as draft_attachments_until;

/// API links copied by browser views need their origin. Native rendering keeps
/// the relative address, without calling browser-only window bindings.
pub fn absolute_api_link(url: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    let origin = window().location().origin().unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    let origin = "";
    format!("{origin}{url}")
}

#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = c6Motion, js_name = reduced)]
    pub fn reduced_motion() -> bool;
    #[wasm_bindgen(js_namespace = c6Motion, js_name = off)]
    fn motion_off() -> bool;
    #[wasm_bindgen(js_name = c6FlipResize)]
    fn watch_flip_resize(element: &web_sys::Element) -> js_sys::Function;
    #[wasm_bindgen(js_name = c6FlipList)]
    fn prepare_flip_list(element: &web_sys::Element, keys: &str);
    #[wasm_bindgen(js_name = c6ToolReveal)]
    fn tool_reveal(element: &web_sys::Element);
}

/// Retain an exiting body, not its interactivity. Callers set data-open and
/// inert from the original state. Reopening cancels disposal, so CSS reverses
/// from the displayed position instead of remounting or waiting on a timer.
pub fn presence(open: impl Fn() -> bool + Send + Sync + 'static) -> Memo<bool> {
    presence_signal(Signal::derive(open))
}

// Share the timer and effect machinery rather than specializing it for each caller.
fn presence_signal(open: Signal<bool>) -> Memo<bool> {
    let open = Memo::new(move |_| open.get());
    let kept = RwSignal::new(false);
    let timer = StoredValue::new(None::<TimeoutHandle>);
    Effect::new(move || {
        if let Some(timer) = timer.get_value() {
            timer.clear();
        }
        if open.get() {
            kept.set(true);
        } else {
            #[cfg(target_arch = "wasm32")]
            let duration = if motion_off() {
                0
            } else if reduced_motion() {
                80
            } else {
                300
            };
            #[cfg(not(target_arch = "wasm32"))]
            let duration = 300;
            timer.set_value(
                set_timeout_with_handle(
                    move || {
                        kept.try_set(false);
                    },
                    std::time::Duration::from_millis(duration),
                )
                .ok(),
            );
        }
    });
    on_cleanup(move || {
        if let Some(timer) = timer.get_value() {
            timer.clear();
        }
    });
    Memo::new(move |_| open.get() || kept.get())
}

/// A bounded card may opt into resize FLIP. Never attach this to streamed text
/// or transcript rows: those must not measure or animate as tokens arrive.
pub fn flip_resize(node: NodeRef<leptos::html::Div>) {
    Effect::new(move || {
        if let Some(el) = node.get() {
            let dispose = send_wrapper::SendWrapper::new(watch_flip_resize(&el));
            on_cleanup(move || {
                let _ = dispose.call0(&wasm_bindgen::JsValue::NULL);
            });
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub fn flip_list(node: NodeRef<leptos::html::Div>, next: &[String]) {
    if let Some(el) = node.get_untracked() {
        prepare_flip_list(&el, &serde_json::to_string(next).unwrap_or_default());
    }
}

pub fn reveal_tool(ev: web_sys::Event) {
    use wasm_bindgen::JsCast;
    if let Some(el) = ev.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) {
        // Let the open signal mount its lazy body before measuring the reveal.
        request_animation_frame(move || {
            if el.is_connected() {
                tool_reveal(&el);
            }
        });
    }
}

/// A count's old and new values share a slot. The old one is decoration, not
/// another announcement. Interruptions replace it, never queue more ticks.
#[component]
pub fn MotionCount(#[prop(into)] value: Signal<usize>) -> impl IntoView {
    let old = RwSignal::new(None::<usize>);
    #[cfg(target_arch = "wasm32")]
    {
        let current = RwSignal::new(value.get_untracked());
        let timer = StoredValue::new(None::<TimeoutHandle>);
        Effect::new(move || {
            let next = value.get();
            if next != current.get_untracked() {
                old.set(Some(current.get_untracked()));
                current.set(next);
                if let Some(timer) = timer.get_value() {
                    timer.clear();
                }
                timer.set_value(
                    set_timeout_with_handle(
                        move || {
                            old.try_set(None);
                        },
                        std::time::Duration::from_millis(160),
                    )
                    .ok(),
                );
            }
        });
        on_cleanup(move || {
            if let Some(timer) = timer.get_value() {
                timer.clear();
            }
        });
    }
    view! {
        <span class="c6-count">
            {move || old.get().map(|n| view! { <span class="c6-count-out" aria-hidden="true">{n}</span> })}
            <For each=move || vec![value.get()] key=|n| *n children=move |n| view! { <span class=move || if old.get().is_some() { "c6-count-in" } else { "" }>{n}</span> } />
        </span>
    }
}

/// Keep the app and its phone sheets in the *visible* viewport. Safari can
/// overlay its keyboard without resizing 100dvh; Chromium may resize both.
/// CSS applies these measurements only to phone layouts, not desktop tiles.
pub fn watch_visible_viewport() {
    use wasm_bindgen::{JsCast, closure::Closure};
    let measure = || {
        let w = window();
        let height = w.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
        let (top, visible) = w.visual_viewport().map_or((0.0, height), |v| (v.offset_top(), v.height()));
        if let Some(root) = document().document_element().and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok()) {
            let style = root.style();
            let _ = style.set_property("--c6-visible-top", &format!("{top}px"));
            let _ = style.set_property("--c6-visible-height", &format!("{visible}px"));
            let _ = style.set_property("--c6-keyboard-inset", &format!("{}px", (height - top - visible).max(0.0)));
        }
    };
    measure();
    let on = Closure::<dyn Fn()>::new(measure);
    let callback = on.as_ref().unchecked_ref();
    let _ = window().add_event_listener_with_callback("resize", callback);
    let viewport = window().visual_viewport();
    if let Some(v) = &viewport {
        let _ = v.add_event_listener_with_callback("resize", callback);
        let _ = v.add_event_listener_with_callback("scroll", callback);
    }
    let hooks = send_wrapper::SendWrapper::new((viewport, on));
    on_cleanup(move || {
        let (viewport, on) = &*hooks;
        let callback = on.as_ref().unchecked_ref();
        let _ = window().remove_event_listener_with_callback("resize", callback);
        if let Some(v) = viewport {
            let _ = v.remove_event_listener_with_callback("resize", callback);
            let _ = v.remove_event_listener_with_callback("scroll", callback);
        }
    });
}

pub fn now_ms() -> i64 {
    js_sys::Date::now() as i64
}

/// How long ago (crate::when, where every page's dates come from).
pub use crate::when::ago;

/// Today in this browser's time zone, as YYYY-MM-DD.
pub fn today() -> String {
    let d = js_sys::Date::new_0();
    format!("{:04}-{:02}-{:02}", d.get_full_year(), d.get_month() + 1, d.get_date())
}

/// A signal that ticks every few seconds, for relative times, while its
/// view lives (each hover card has one: never cleared, they piled up).
pub fn clock() -> RwSignal<i64> {
    let now = RwSignal::new(now_ms());
    let tick = set_interval_with_handle(move || now.set(now_ms()), std::time::Duration::from_secs(5)).ok();
    on_cleanup(move || {
        if let Some(t) = tick {
            t.clear();
        }
    });
    now
}

/// A session state's pill colours and word.
pub fn status_look(status: SessionStatus) -> (&'static str, &'static str) {
    match status {
        SessionStatus::Running => ("bg-blue-100 text-blue-800 dark:bg-blue-950 dark:text-blue-300", "running"),
        SessionStatus::Idle => ("bg-zinc-100 text-zinc-700 dark:bg-zinc-800 dark:text-zinc-300", "idle"),
        SessionStatus::Starting => ("bg-amber-100 text-amber-800 dark:bg-amber-950 dark:text-amber-300", "starting"),
        SessionStatus::Failed => ("bg-red-100 text-red-800 dark:bg-red-950 dark:text-red-300", "failed"),
    }
}

#[component]
pub fn StatusPill(status: SessionStatus) -> impl IntoView {
    let (cls, label) = status_look(status);
    view! { <span class=format!("inline-flex items-center rounded-full px-2 py-0.5 text-xs font-medium {cls}")>{label}</span> }
}

/// Sizes a message box to what is in it; its CSS `max-height` caps it, and
/// past that it scrolls.
/// As `fit`, but an empty box with a long `hint` (a suggested message in
/// its placeholder) is sized to show all of it: measured as if typed, then
/// emptied again. Without one, as `fit`.
pub fn fit_hint(el: &web_sys::HtmlTextAreaElement, hint: Option<&str>) {
    if content_sizing() {
        return;
    }
    if el.client_width() == 0 {
        return;
    }
    match hint.filter(|h| !h.is_empty()) {
        Some(h) if el.value().is_empty() => {
            el.set_value(h);
            fit(el);
            let style = el.get_attribute("style").unwrap_or_default();
            el.set_value("");
            let _ = el.set_attribute("style", &style);
        }
        _ => fit(el),
    }
}

pub fn fit(el: &web_sys::HtmlTextAreaElement) {
    if content_sizing() && el.class_name().split_whitespace().any(|c| c == "grows") {
        return;
    }
    // Hidden tiles have no layout: scrollHeight would turn a restored draft
    // into a zero-height box. Leave even its existing inline style alone.
    if el.client_width() == 0 {
        return;
    }
    // Empty, it keeps its own rows: a long hint doesn't size it.
    if el.value().is_empty() {
        let _ = el.set_attribute("style", "overflow-y:hidden");
        return;
    }
    let _ = el.set_attribute("style", "height:auto;overflow-y:hidden");
    let border = el.offset_height() - el.client_height();
    let height = el.scroll_height() + border;
    let _ = el.set_attribute("style", &format!("height:{height}px;overflow-y:hidden"));
    // Capped by its max-height: only then does it scroll (and show a bar).
    if el.scroll_height() > el.client_height() + 1 {
        let _ = el.set_attribute("style", &format!("height:{height}px;overflow-y:auto"));
    }
}

/// Keeps a message box sized to its text as `track` changes it (typed, sent,
/// put back to edit).
pub fn autosize(node: NodeRef<leptos::html::Textarea>, track: impl Fn() + 'static) {
    autosize_hint(node, track, || None);
}

/// Like `autosize`, preserving the placeholder's size on reveal and resize.
pub fn autosize_hint(node: NodeRef<leptos::html::Textarea>, track: impl Fn() + 'static, hint: impl Fn() -> Option<String> + 'static) {
    use wasm_bindgen::JsCast;
    if content_sizing() {
        // Native sizing includes the placeholder and reacts to width/visibility
        // changes without a measurement, observer, or per-keystroke frame.
        Effect::new(move || {
            if let Some(el) = node.get() {
                let _ = el.set_attribute("data-c6-autosize", "");
            }
        });
        return;
    }
    let hint = StoredValue::new_local(hint);
    let frame = StoredValue::new(None::<leptos::leptos_dom::helpers::AnimationFrameRequestHandle>);
    let refit = move || {
        // Text, resize and width notifications share one fit per frame.
        // A duplicate height:auto can clamp a sibling transcript in WebKit
        // without another net resize for its observer to notice.
        let Some(None) = frame.try_get_value() else { return };
        frame.set_value(
            request_animation_frame_with_handle(move || {
                if frame.try_update_value(|frame| *frame = None).is_none() {
                    return;
                }
                if let Some(el) = node.try_get_untracked().flatten() {
                    let hint = hint.try_with_value(|h| untrack(h)).flatten();
                    fit_hint(&el, hint.as_deref());
                }
            })
            .ok(),
        );
    };
    Effect::new(move || {
        track();
        refit();
    });
    // Narrower (a phone turned, a tile resized), its text takes more lines.
    let resized = window_event_listener(leptos::ev::resize, move |_| refit());
    let visible = window_event_listener_untyped("visibilitychange", move |_| refit());
    on_cleanup(move || {
        if let Some(f) = frame.try_update_value(Option::take).flatten() {
            f.cancel();
        }
        resized.remove();
        visible.remove();
    });
    // Observe width and hidden -> visible transitions, not our own height
    // writes. Queue writes outside the observer's layout delivery loop.
    type ResizeWatch = (web_sys::ResizeObserver, wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array)>);
    let observer = StoredValue::new_local(None::<ResizeWatch>);
    Effect::new(move || {
        let Some(el) = node.get() else { return };
        observer.update_value(|o| {
            if let Some((ro, _)) = o.take() {
                ro.disconnect();
            }
        });
        let mut width = -1;
        let callback = wasm_bindgen::closure::Closure::<dyn FnMut(js_sys::Array)>::new(move |_| {
            if let Some(el) = node.try_get_untracked().flatten() {
                let next = el.client_width();
                if next != width {
                    width = next;
                    refit();
                }
            }
        });
        if let Ok(ro) = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            ro.observe(&el);
            observer.set_value(Some((ro, callback)));
        }
    });
    on_cleanup(move || {
        observer.update_value(|o| {
            if let Some((ro, _)) = o.take() {
                ro.disconnect();
            }
        });
    });
}

fn content_sizing() -> bool {
    web_sys::css::supports_with_value("field-sizing", "content").unwrap_or(false)
}

/// The class of a message box that grows with its text up to 40% of the
/// window, then scrolls.
pub const GROWS: &str = "grows max-h-[40dvh] resize-none overflow-y-auto";

/// A touch screen is the main way in (a phone or tablet): there, Return
/// in a message box is a new line, as on a phone's keyboard.
pub fn touch_first() -> bool {
    window().match_media("(pointer: coarse)").ok().flatten().is_some_and(|m| m.matches())
}

/// The phone's layout: one tile and one pane at a time. The desktop one
/// needs 48rem of width and 32rem of height (`md` in the style).
pub fn phone() -> bool {
    !window().match_media("(min-width: 48rem) and (min-height: 32rem)").ok().flatten().is_some_and(|m| m.matches())
}

fn mac_platform(platform: &str) -> bool {
    platform.starts_with("Mac")
}

fn shortcut_modifiers(mac: bool, meta: bool, ctrl: bool, alt: bool, shift: bool) -> bool {
    !alt && !shift && if mac { meta && !ctrl } else { ctrl && !meta }
}

/// Global app commands use this browser's command modifier, never terminal
/// keystrokes. Check focus too: a window-dispatched event may have no element
/// target, and a child may already have handled it before it bubbles here.
pub fn app_shortcut(ev: &web_sys::KeyboardEvent) -> bool {
    use wasm_bindgen::JsCast;

    if ev.default_prevented() || ev.is_composing() {
        return false;
    }
    let mac = mac_platform(&window().navigator().platform().unwrap_or_default());
    if !shortcut_modifiers(mac, ev.meta_key(), ev.ctrl_key(), ev.alt_key(), ev.shift_key()) {
        return false;
    }
    let in_terminal = |el: web_sys::Element| el.closest(".xterm").ok().flatten().is_some();
    !ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).is_some_and(in_terminal)
        && !document().active_element().is_some_and(in_terminal)
}

/// The key that sends a message box: Enter (Shift+Enter for a new line);
/// on a touch screen only ⌘/Ctrl+Enter, Return being a new line. ⌘/Ctrl+Enter
/// sends everywhere.
pub fn sends(ev: &web_sys::KeyboardEvent) -> bool {
    ev.key() == "Enter" && !ev.is_composing() && (ev.meta_key() || ev.ctrl_key() || (!ev.shift_key() && !touch_first()))
}

/// The key for Send now while the agent works (the agent gets it at once,
/// not at its next step): ⌘/Ctrl+Shift+Enter, on every device (on a touch screen ⌘/Ctrl+Enter
/// is the only plain Send).
pub fn sends_now(ev: &web_sys::KeyboardEvent) -> bool {
    ev.key() == "Enter" && !ev.is_composing() && (ev.meta_key() || ev.ctrl_key()) && ev.shift_key()
}

/// This browser's saved state, kept per place (docs/realms-ux.md §4):
/// `c6.x` is `c6.<realm>.x` (or `c6.admin.x`). Home falls back to what was
/// saved before realms had their own pages.
pub fn storage_get(key: &str) -> Option<String> {
    let placed = placed_key(key);
    storage_get_global(&placed).or_else(|| (crate::place::realm().as_deref() == Some("home")).then(|| storage_get_global(key)).flatten())
}

pub fn storage_set(key: &str, value: &str) {
    storage_set_global(&placed_key(key), value);
}

/// A message box's text, kept in this browser until it's sent
/// (`c6.draft.<key>`): a panel that shows something else for a moment, or a
/// popup closed by mistake, gives it back as it was.
pub fn draft(key: &str) -> RwSignal<String> {
    drafts::text(key)
}

/// Drops a draft that was sent, from code that may outlive its box.
pub fn forget_draft(key: &str) {
    drafts::forget(key);
}

fn placed_key(key: &str) -> String {
    placed_key_in(crate::place::header().as_deref(), key)
}

fn placed_key_in(place: Option<&str>, key: &str) -> String {
    match (place, key.strip_prefix("c6.")) {
        (Some(p), Some(rest)) => format!("c6.{p}.{rest}"),
        _ => key.to_owned(),
    }
}

/// Saved state shared by every place in this browser.
pub fn storage_get_global(key: &str) -> Option<String> {
    window().local_storage().ok()??.get_item(key).ok()?
}

pub fn storage_set_global(key: &str, value: &str) {
    if let Ok(Some(s)) = window().local_storage() {
        let _ = s.set_item(key, value);
    }
}

fn storage_remove_global(key: &str) {
    if let Ok(Some(s)) = window().local_storage() {
        let _ = s.remove_item(key);
    }
}

pub use crate::components::INPUT;
pub use crate::components::{BTN_PRIMARY as BUTTON, BTN_QUIET as BUTTON_QUIET};

/// A short notice at the bottom of the screen, with Undo for what can be
/// undone (archiving), instead of asking first.
#[derive(Clone, Copy)]
pub struct Notice {
    shown: RwSignal<Option<Shown>>,
    next: StoredValue<u32>,
}

/// A notice shown: its number, its text, and its Undo.
type Shown = (u32, String, Option<Callback<()>>);

impl Notice {
    pub fn provide() {
        provide_context(Notice { shown: RwSignal::new(None), next: StoredValue::new(0) });
    }

    pub fn get() -> Self {
        expect_context()
    }

    /// Shows `text` (with Undo, if given) for 6 seconds.
    pub fn show(self, text: impl Into<String>, undo: Option<Callback<()>>) {
        let n = self.next.get_value();
        self.next.set_value(n + 1);
        self.shown.set(Some((n, text.into(), undo)));
        set_timeout(
            move || {
                if self.shown.with_untracked(|s| s.as_ref().is_some_and(|(m, ..)| *m == n)) {
                    self.shown.set(None);
                }
            },
            std::time::Duration::from_secs(6),
        );
    }
}

#[component]
pub fn NoticeHost() -> impl IntoView {
    let notice = Notice::get();
    let last = RwSignal::new(None::<Shown>);
    let previous = RwSignal::new(None::<String>);
    let timer = StoredValue::new(None::<TimeoutHandle>);
    Effect::new(move || {
        if let Some(next) = notice.shown.get() {
            previous.set(last.get_untracked().filter(|(n, ..)| *n != next.0).map(|(_, text, _)| text));
            last.set(Some(next));
            if let Some(timer) = timer.get_value() {
                timer.clear();
            }
            timer.set_value(
                set_timeout_with_handle(
                    move || {
                        previous.try_set(None);
                    },
                    std::time::Duration::from_millis(160),
                )
                .ok(),
            );
        }
    });
    on_cleanup(move || {
        if let Some(timer) = timer.get_value() {
            timer.clear();
        }
    });
    view! {
        <div class="c6-presence notice-safe pointer-events-none fixed inset-x-0 bottom-0 z-50 flex justify-center px-4"
            data-open=move || notice.shown.with(Option::is_some).to_string() inert=move || notice.shown.with(Option::is_none)>
            <div class="c6-rise pointer-events-auto flex min-h-11 items-center gap-1 rounded-full bg-zinc-900 pl-4 pr-1 text-sm text-white shadow-lg dark:bg-zinc-100 dark:text-zinc-900" role="status">
                <span class="inline-grid">
                    {move || previous.get().map(|text| view! { <span aria-hidden="true" class="c6-crossfade-out col-start-1 row-start-1">{text}</span> })}
                    <For each=move || last.get().map(|s| vec![s]).unwrap_or_default() key=|(n, ..)| *n children=move |(_, text, undo)| view! {
                        <span class=if undo.is_some() { "c6-crossfade col-start-1 row-start-1" } else { "c6-crossfade col-start-1 row-start-1 pr-3" }>{text}</span>
                    } />
                </span>
                {move || last.get().and_then(|(_, _, undo)| undo).map(|u| view! {
                            " · "
                            <button class="min-h-11 rounded-full px-3 font-medium underline" on:click=move |_| {
                                notice.shown.set(None);
                                u.run(());
                            }>"Undo"</button>
                })}
            </div>
        </div>
    }
}

/// How something that pops up goes away.
type PutAway = std::rc::Rc<dyn Fn()>;
type Hook = wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>;

/// Something popped up: which one, the component that popped it up (one
/// that a component within that one pops up is within it), and how it goes
/// away.
struct Up {
    id: u64,
    owner: Option<leptos::reactive::owner::WeakOwner>,
    put_away: PutAway,
    pinned: Option<RwSignal<bool>>,
}

thread_local! {
    static POPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// What pops up now, outermost first: one at a time, or one within
    /// another (a drop-down in a menu).
    static SHOWN: std::cell::RefCell<Vec<Up>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Passive previews may replace one another, but must not displace an
/// explicitly opened panel (including one just exposed by a closing list).
pub fn hover_allowed() -> bool {
    SHOWN.with(|s| s.borrow().iter().all(|up| up.pinned.is_some_and(|p| p.try_get_untracked() == Some(false))))
}

/// Of what's up (outermost first) when another pops up: what stays (what
/// it pops up within, `holds`) and what goes.
fn opening<T>(shown: Vec<T>, holds: impl Fn(&T) -> bool) -> (Vec<T>, Vec<T>) {
    shown.into_iter().partition(holds)
}

/// Whether an Escape is this one's: only the innermost goes.
fn innermost(shown: &[u64], id: u64) -> bool {
    shown.last() == Some(&id)
}

/// What opens a pop-up: what carries its `data-pop` and takes focus, or a
/// `<details>`' summary.
fn opener_selector(key: &str) -> String {
    format!(":is(button, summary, input, [role=button])[data-pop=\"{key}\"], [data-pop=\"{key}\"] > summary")
}

/// Whether `owner` is a component within `of` (not `of` itself: two that
/// one component pops up are side by side).
fn within(owner: &Owner, of: &Owner) -> bool {
    let mut at = owner.parent();
    while let Some(o) = at {
        if &o == of {
            return true;
        }
        at = o.parent();
    }
    false
}

/// Whether what carries `data-pop` `key` sits inside the pop-up `outer`'s
/// element on the page.
fn inside(key: &str, outer: u64) -> bool {
    document()
        .query_selector(&format!("[data-pop=\"{key}\"]"))
        .ok()
        .flatten()
        .and_then(|el| el.parent_element())
        .and_then(|p| p.closest(&format!("[data-pop=\"pop{outer}\"]")).ok().flatten())
        .is_some()
}

/// Where Escape puts focus back: what opened it (focused as it opened, else
/// the first of its openers on screen); for a pop-up whose opener isn't
/// marked, what had focus outside it.
fn opener_of(mine: &str, key: &str) -> Option<web_sys::HtmlElement> {
    use wasm_bindgen::JsCast;
    let doc = document();
    let openers = opener_selector(key);
    let body: Option<web_sys::Element> = doc.body().map(Into::into);
    let active = doc.active_element().filter(|a| body.as_ref() != Some(a));
    if let Some(a) = active.as_ref().filter(|a| a.matches(&openers).unwrap_or(false)) {
        return a.clone().dyn_into().ok();
    }
    let all = doc.query_selector_all(&openers).ok()?;
    let on_screen = (0..all.length())
        .filter_map(|i| all.item(i)?.dyn_into::<web_sys::HtmlElement>().ok())
        .find(|e| e.offset_width() > 0 || e.offset_height() > 0);
    on_screen.or_else(|| active.filter(|a| a.closest(mine).ok().flatten().is_none()).and_then(|a| a.dyn_into().ok()))
}

/// The document's listeners while something pops up; dropped, they go.
struct Dismiss {
    id: u64,
    hooks: Vec<(&'static str, Hook)>,
}

impl Drop for Dismiss {
    fn drop(&mut self) {
        for (kind, f) in &self.hooks {
            let _ = document().remove_event_listener_with_callback_and_bool(kind, wasm_bindgen::JsCast::unchecked_ref(f.as_ref()), true);
        }
        SHOWN.with(|s| s.borrow_mut().retain(|x| x.id != self.id));
    }
}

/// Puts away what `shown` says is open (`close`) as phones and desktops
/// expect: a press anywhere else (`pointerdown`, a tap and a click alike;
/// a touch scroll starts with one), a wheel scrolling anywhere else, focus
/// moving elsewhere, Escape (which goes no further, so it doesn't also stop
/// a running turn, and puts focus back on what opened it), and another one
/// opening (but not one opening within it, which goes first on Escape).
/// Scrolling the page by itself (a transcript following its turn) leaves
/// it open. Nothing covers the page, so scrolling stays the page's. What
/// belongs to it (its button and what it shows) carries `data-pop`, the
/// value returned: a press on its button is no press outside, so the button
/// alone toggles it. `close` may run once its component is gone: `try_set`.
pub fn dismissable(shown: impl Fn() -> bool + 'static, close: impl Fn() + Clone + 'static) -> String {
    pop_up(Box::new(shown), std::rc::Rc::new(close), true, None)
}

/// As `dismissable`, for what covers the page to catch a press outside it
/// (`Popover`): Escape, one at a time and focus going back, but presses,
/// wheels and focus left to what covers the page. What it shows carries
/// `data-pop` (and its button, if one opens it, for focus to go back to).
pub fn escapable(shown: impl Fn() -> bool + 'static, close: impl Fn() + Clone + 'static) -> String {
    pop_up(Box::new(shown), std::rc::Rc::new(close), false, None)
}

/// An Escape-dismissed hover preview. Until explicitly pinned, another
/// passive preview may replace it; a pinned preview blocks passive hover.
pub fn previewable(shown: impl Fn() -> bool + 'static, close: impl Fn() + Clone + 'static, pinned: RwSignal<bool>) -> String {
    pop_up(Box::new(shown), std::rc::Rc::new(close), false, Some(pinned))
}

/// A retained phone dialog: contain keyboard focus and make the background
/// inert only while open. The dialog needs `tabindex="-1"`; Search is never
/// automatically focused (which would summon the phone keyboard).
pub fn modal(open: RwSignal<bool>, element: NodeRef<leptos::html::Div>) {
    #[cfg(target_arch = "wasm32")]
    {
        #[wasm_bindgen::prelude::wasm_bindgen]
        extern "C" {
            #[wasm_bindgen(js_name = c6Modal)]
            fn modal(element: &web_sys::Element, close: &js_sys::Function) -> js_sys::Function;
        }
        Effect::new(move || {
            if open.get()
                && let Some(element) = element.get()
            {
                use wasm_bindgen::JsCast;
                let close = wasm_bindgen::closure::Closure::<dyn Fn()>::new(move || {
                    open.try_set(false);
                });
                let dispose = send_wrapper::SendWrapper::new(modal(&element, close.as_ref().unchecked_ref()));
                let close = send_wrapper::SendWrapper::new(close);
                on_cleanup(move || {
                    let _ = dispose.call0(&wasm_bindgen::JsValue::NULL);
                    drop(close);
                });
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (open, element);
}

/// Both edge drawers share gesture arbitration and the motion preference.
/// `data-drawer-side="right"` mirrors the app menu's outward close gesture.
pub fn drawer_gesture(open: RwSignal<bool>, element: NodeRef<leptos::html::Div>, close: Callback<()>) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        #[wasm_bindgen::prelude::wasm_bindgen]
        extern "C" {
            #[wasm_bindgen(js_name = c6DrawerSwipe)]
            fn swipe(element: &web_sys::Element, close: &js_sys::Function) -> js_sys::Function;
        }
        Effect::new(move || {
            if let Some(element) = element.get() {
                let close = wasm_bindgen::closure::Closure::<dyn Fn()>::new(move || {
                    if open.get_untracked() {
                        close.run(());
                    }
                });
                let dispose = send_wrapper::SendWrapper::new(swipe(&element, close.as_ref().unchecked_ref()));
                let close = send_wrapper::SendWrapper::new(close);
                on_cleanup(move || {
                    let _ = dispose.call0(&wasm_bindgen::JsValue::NULL);
                    drop(close);
                });
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (open, element, close);
}

// Share the effect and DOM listener factories across caller closure types.
// Rc preserves the callbacks' existing lifetime beyond an individual render;
// an arena callback would instead depend on its reactive owner staying alive.
#[inline(never)]
fn pop_up(shown: Box<dyn Fn() -> bool>, close: std::rc::Rc<dyn Fn()>, outside_closes: bool, pinned: Option<RwSignal<bool>>) -> String {
    use wasm_bindgen::JsCast;
    let id = POPS.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    let key = format!("pop{id}");
    let mine = format!("[data-pop=\"{key}\"]");
    let marked = key.clone();
    // The dismiss effect and SHOWN registry outlive individual renders.
    // A strong owner here creates a cycle that prevents pane cleanup,
    // leaving its old transcript stream and draft listeners alive.
    let owner = Owner::current().map(|o| o.downgrade());
    let hooks = StoredValue::new_local(None::<Dismiss>);
    Effect::new(move || {
        if !shown() {
            hooks.set_value(None);
            return;
        }
        if hooks.with_value(Option::is_some) {
            return;
        }
        // What it doesn't pop up within goes (put away once the list is
        // let go of).
        let gone = SHOWN.with(|s| {
            let mut s = s.borrow_mut();
            // Within it as components go, or on the page (a drop-down in a
            // panel the same component pops up).
            let holds = |x: &Up| {
                // Rail and list previews can share an ancestor owner, but
                // are alternatives, not popups nested within one another.
                if pinned.is_some() && x.pinned.is_some() {
                    return false;
                }
                owner
                    .as_ref()
                    .and_then(|o| o.upgrade())
                    .zip(x.owner.as_ref().and_then(|o| o.upgrade()))
                    .is_some_and(|(o, of)| within(&o, &of))
                    || inside(&marked, x.id)
            };
            let (stay, gone) = opening(std::mem::take(&mut *s), holds);
            *s = stay;
            s.push(Up { id, owner: owner.clone(), put_away: close.clone(), pinned });
            gone
        });
        for x in gone {
            (x.put_away)();
        }
        let outside = {
            let mine = mine.clone();
            move |ev: &web_sys::Event| {
                !ev.target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .is_some_and(|el| el.closest(&mine).ok().flatten().is_some())
            }
        };
        let mut d = Dismiss { id, hooks: Vec::new() };
        if outside_closes {
            for kind in ["pointerdown", "wheel", "focusin"] {
                let (outside, close) = (outside.clone(), close.clone());
                d.hooks.push((
                    kind,
                    wasm_bindgen::closure::Closure::new(move |ev: web_sys::Event| {
                        if outside(&ev) {
                            close();
                        }
                    }),
                ));
            }
        }
        let opener = opener_of(&mine, &marked);
        let close = close.clone();
        d.hooks.push((
            "keydown",
            wasm_bindgen::closure::Closure::new(move |ev: web_sys::Event| {
                let escape = ev.dyn_ref::<web_sys::KeyboardEvent>().is_some_and(|k| k.key() == "Escape" && !k.is_composing());
                if !escape || !SHOWN.with(|s| innermost(&s.borrow().iter().map(|x| x.id).collect::<Vec<_>>(), id)) {
                    return;
                }
                // This key closed the innermost popup. Do not also deliver
                // its default platform close request to a parent modal.
                ev.prevent_default();
                ev.stop_propagation();
                close();
                if let Some(el) = &opener {
                    let _ = el.focus();
                }
            }),
        ));
        let opts = web_sys::AddEventListenerOptions::new();
        opts.set_capture(true);
        for (kind, f) in &d.hooks {
            opts.set_passive(*kind != "keydown");
            let _ = document().add_event_listener_with_callback_and_add_event_listener_options(kind, f.as_ref().unchecked_ref(), &opts);
        }
        hooks.set_value(Some(d));
    });
    key
}

/// A `<details>` drop-down that goes away as `dismissable` says: give the
/// `<details>` the `data-pop` returned and the handler for its `toggle`.
pub fn details_pop(menu: NodeRef<leptos::html::Details>) -> (String, impl Fn(web_sys::Event) + Copy + 'static) {
    let open = RwSignal::new(false);
    let pop = dismissable(
        move || open.get(),
        move || {
            if let Some(d) = menu.try_get_untracked().flatten() {
                d.set_open(false);
            }
            // Its `toggle` says so too, but not if it was drawn again.
            open.try_set(false);
        },
    );
    let toggled = move |_: web_sys::Event| {
        open.try_set(menu.try_get_untracked().flatten().is_some_and(|d| d.open()));
    };
    (pop, toggled)
}

/// Menu keyboard navigation is live as soon as its buttons mount, independent
/// of the visual enter. Escape/focus restoration belongs to dismissable.
pub fn menu_keys(ev: web_sys::KeyboardEvent) {
    use wasm_bindgen::JsCast;
    if !matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp" | "Home" | "End") {
        return;
    }
    let Some(menu) = ev.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else { return };
    let Ok(items) = menu.query_selector_all("[role=menuitem]:not(:disabled)") else { return };
    let items = (0..items.length()).filter_map(|i| items.item(i)?.dyn_into::<web_sys::HtmlElement>().ok()).collect::<Vec<_>>();
    if items.is_empty() {
        return;
    }
    ev.prevent_default();
    let current =
        document().active_element().and_then(|active| items.iter().position(|el| el.unchecked_ref::<web_sys::Element>() == &active));
    let next = match ev.key().as_str() {
        "Home" => 0,
        "End" => items.len() - 1,
        "ArrowUp" => current.unwrap_or(0).checked_sub(1).unwrap_or(items.len() - 1),
        _ => current.map_or(0, |i| (i + 1) % items.len()),
    };
    let _ = items[next].focus();
}

/// An ellipsis button and its menu. With `row`, it's a row's: on touch screens
/// always there, elsewhere on hover or keyboard focus (style/input.css).
/// The menu is fixed to the screen, so a scrolling list doesn't clip it,
/// and goes away as `dismissable` says.
#[component]
pub fn Menu(items: Vec<(&'static str, Callback<()>)>, #[prop(optional)] row: bool, #[prop(optional, into)] label: String) -> impl IntoView {
    let open = RwSignal::new(None::<(f64, f64)>);
    let menu = NodeRef::<leptos::html::Div>::new();
    Effect::new(move || {
        use wasm_bindgen::JsCast;
        if open.get().is_some()
            && let Some(menu) = menu.get()
            && let Ok(Some(first)) = menu.query_selector("[role=menuitem]")
            && let Ok(first) = first.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = first.focus();
        }
    });
    let pop = StoredValue::new(dismissable(
        move || open.get().is_some(),
        move || {
            open.try_set(None);
        },
    ));
    let items = StoredValue::new(items);
    let trigger = if row {
        "row-action flex h-8 w-8 shrink-0 items-center justify-center rounded-md text-muted hover:bg-zinc-200 dark:hover:bg-zinc-800"
    } else {
        "flex h-11 w-11 shrink-0 items-center justify-center rounded-md text-muted hover:bg-zinc-100 dark:hover:bg-zinc-800"
    };
    let label = if label.is_empty() { "More".to_owned() } else { label };
    view! {
        <button class=trigger title=label.clone() aria-label=label aria-haspopup="menu" aria-expanded=move || open.get().is_some().to_string()
            data-pop=pop.get_value() on:click=move |ev| {
                ev.prevent_default();
                ev.stop_propagation();
                if open.get_untracked().is_some() {
                    open.set(None);
                    return;
                }
                // Under the button, its right edge on the button's.
                let at = ev.current_target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok()).map(|el| {
                    let r = el.get_bounding_client_rect();
                    (r.bottom(), window().inner_width().ok().and_then(|w| w.as_f64()).unwrap_or(0.0) - r.right())
                });
                open.set(at.or(Some((0.0, 0.0))));
            }>{crate::icons::ellipsis()}</button>
        {move || open.get().map(|(top, right)| view! {
            <leptos::portal::Portal>
            <div node_ref=menu role="menu" data-pop=pop.get_value() on:keydown=menu_keys class="c6-pop fixed z-50 min-w-40 rounded-md border border-zinc-200 bg-white py-1 text-sm shadow-lg dark:border-zinc-700 dark:bg-zinc-900"
                style=format!("top: {}px; right: {}px", top + 4.0, right.max(8.0))>
                {items.get_value().into_iter().map(|(name, run)| view! {
                    <button role="menuitem" class="flex min-h-11 w-full items-center px-4 text-left hover:bg-zinc-100 dark:hover:bg-zinc-800"
                        on:click=move |ev| {
                            ev.prevent_default();
                            ev.stop_propagation();
                            open.set(None);
                            run.run(());
                        }>{name}</button>
                }).collect_view()}
            </div>
            </leptos::portal::Portal>
        })}
    }
}

/// "Open in Gmail": a conversation on its service's own web, in a new tab.
#[component]
pub fn OpenIn(link: c6_api::Link) -> impl IntoView {
    view! {
        <a class="inline-flex items-center rounded-md px-3 py-1.5 text-sm text-zinc-600 hover:bg-zinc-100 dark:text-zinc-400 dark:hover:bg-zinc-800"
            href=link.url target="_blank" rel="noopener noreferrer">{format!("Open in {}", link.service)}" "{crate::icons::icon(crate::icons::Icon::ExternalLink, crate::icons::Size::S14)}</a>
    }
}

#[component]
pub fn ErrorBox(message: String) -> impl IntoView {
    view! {
        <div class="rounded-md border border-red-300 bg-red-50 px-3 py-2 text-sm text-red-800 dark:border-red-900 dark:bg-red-950 dark:text-red-200">
            <crate::components::CopyButton text=message.clone() label="Copy error" />
            {message}
        </div>
    }
}

/// One of a few answers, each shown whole as a row to tap: a drop-down
/// shows only the chosen one and cuts long ones off. More than 8 fall back
/// to a drop-down. `optional`: tapping the chosen row again clears it.
/// Rows aren't buttons, so a `<label>` around them doesn't pick the first.
#[component]
pub fn Choices(choices: Vec<(String, String)>, value: RwSignal<String>, #[prop(optional)] optional: bool) -> impl IntoView {
    if choices.len() > 8 {
        return view! {
            <select class=format!("{INPUT} py-1 text-sm") prop:value=move || value.get() on:change=move |ev| value.set(event_target_value(&ev))>
                {optional.then(|| view! { <option value="">"—"</option> })}
                {choices.into_iter().map(|(v, l)| view! { <option value=v>{l}</option> }).collect_view()}
            </select>
        }
        .into_any();
    }
    view! {
        <div role="radiogroup" class="space-y-1">
            {choices.into_iter().map(|(v, l)| {
                let v = StoredValue::new(v);
                let on = Memo::new(move |_| value.with(|x| v.with_value(|v| x == v)));
                let pick = move || value.update(|x| *x = if optional && v.with_value(|v| x == v) { String::new() } else { v.get_value() });
                view! {
                    <div role="radio" tabindex="0" aria-checked=move || on.get().to_string()
                        class=move || format!(
                            "flex w-full cursor-pointer items-start gap-2 rounded-md border px-2.5 py-1.5 text-sm outline-none focus-visible:ring-2 focus-visible:ring-sky-500 {}",
                            if on.get() { "border-sky-500 bg-sky-100 dark:bg-sky-900/40" } else { "border-zinc-300 bg-white hover:border-zinc-400 dark:border-zinc-700 dark:bg-zinc-900 dark:hover:border-zinc-500" },
                        )
                        on:click=move |ev| { ev.prevent_default(); pick() }
                        on:keydown=move |ev| if ev.key() == "Enter" || ev.key() == " " { ev.prevent_default(); pick() }>
                        <span class=move || format!("mt-1 h-3 w-3 shrink-0 rounded-full border {}", if on.get() { "border-sky-600 bg-sky-600" } else { "border-zinc-400 dark:border-zinc-500" })></span>
                        <span class="min-w-0 flex-1">{l}</span>
                    </div>
                }
            }).collect_view()}
        </div>
    }
    .into_any()
}

thread_local! {
    /// What [`kept`] resources last loaded, by key.
    static KEPT: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<dyn std::any::Any>>> = Default::default();
}

/// A resource whose last value outlives its component: one rebuilt by a
/// reload starts with what it showed last, not empty, and the signal
/// changes only when a fetch brings something different. `key` names the
/// query; components asking the same thing share it.
pub fn kept<T, Fut>(key: impl Into<String>, fetch: impl Fn() -> Fut + 'static) -> Signal<Option<T>>
where
    T: Clone + PartialEq + Send + Sync + 'static,
    Fut: Future<Output = T> + 'static,
{
    let key = StoredValue::new(key.into());
    let value = RwSignal::new(KEPT.with(|c| c.borrow().get(&key.get_value()).and_then(|v| v.downcast_ref::<T>().cloned())));
    let fetched = LocalResource::new(fetch);
    Effect::new(move || {
        if let Some(v) = fetched.get() {
            KEPT.with(|c| c.borrow_mut().insert(key.get_value(), std::rc::Rc::new(v.clone())));
            if value.try_get_untracked().is_some_and(|cur| cur.as_ref() != Some(&v)) {
                let _ = value.try_set(Some(v));
            }
        }
    });
    value.into()
}

/// A resource's value that holds while it reloads and changes only when
/// the reload brings something different, so a list drawn from it isn't
/// redrawn by every reload.
pub fn steady<T: Clone + PartialEq + Send + Sync + 'static>(r: LocalResource<T>) -> Memo<Option<T>> {
    Memo::new(move |prev: Option<&Option<T>>| r.get().or_else(|| prev.cloned().flatten()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_shortcuts_use_the_browser_platform() {
        for platform in ["MacIntel", "MacPPC", "Mac68K"] {
            assert!(mac_platform(platform), "{platform}");
        }
        for platform in ["Win32", "Win64", "Linux x86_64", "Linux aarch64", "iPhone", "iPad", ""] {
            assert!(!mac_platform(platform), "{platform}");
        }
    }

    #[test]
    fn app_shortcuts_require_only_the_platform_command_modifier() {
        // Exhaust all modifier combinations on both platforms: neither, the
        // other platform's modifier, both, Alt and Shift must not act.
        for mac in [false, true] {
            for bits in 0..16 {
                let (meta, ctrl, alt, shift) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
                assert_eq!(
                    shortcut_modifiers(mac, meta, ctrl, alt, shift),
                    bits == if mac { 1 } else { 2 },
                    "mac={mac}, meta={meta}, ctrl={ctrl}, alt={alt}, shift={shift}"
                );
            }
        }
    }

    #[test]
    fn attachment_drafts_use_the_text_drafts_place_and_key() {
        for key in ["new", "ask", "session-123"] {
            let key = format!("c6.draft.{key}");
            assert_eq!(placed_key_in(None, &key), key);
            assert_eq!(placed_key_in(Some("home"), &key), key.replacen("c6.", "c6.home.", 1));
            assert_ne!(placed_key_in(Some("admin"), &key), placed_key_in(Some("work"), &key));
        }
    }

    #[test]
    fn what_pops_up_within_another_keeps_it_open() {
        // A menu (1) holding a drop-down (2), and another opening within
        // the drop-down: both stay.
        assert_eq!(opening(vec![1, 2], |_| true), (vec![1, 2], vec![]));
        // One opening elsewhere puts both away.
        assert_eq!(opening(vec![1, 2], |_| false), (vec![], vec![1, 2]));
        // One opening in the menu but not in its drop-down: the drop-down goes.
        assert_eq!(opening(vec![1, 2], |x| *x == 1), (vec![1], vec![2]));
    }

    #[test]
    fn passive_hover_cannot_displace_another_popup() {
        assert!(hover_allowed());
        let pinned = RwSignal::new(false);
        SHOWN.with(|s| s.borrow_mut().push(Up { id: 1, owner: None, put_away: std::rc::Rc::new(|| {}), pinned: Some(pinned) }));
        let _cleanup = Dismiss { id: 1, hooks: Vec::new() };
        assert!(hover_allowed(), "moving between rail and list rows can replace a passive preview");
        pinned.set(true);
        assert!(!hover_allowed(), "an explicitly pinned preview blocks passive hover");
        SHOWN.with(|s| s.borrow_mut()[0].pinned = None);
        assert!(!hover_allowed(), "hover must not close an explicit panel");
    }

    #[test]
    fn escape_puts_away_the_innermost_only() {
        assert!(innermost(&[1, 2], 2));
        assert!(!innermost(&[1, 2], 1));
        assert!(!innermost(&[], 1));
    }

    #[test]
    fn its_opener_carries_its_mark_or_is_its_summary() {
        assert_eq!(opener_selector("pop3"), ":is(button, summary, input, [role=button])[data-pop=\"pop3\"], [data-pop=\"pop3\"] > summary");
    }

    #[test]
    fn popup_registry_does_not_keep_a_departed_component_alive() {
        let owner = Owner::new();
        let cleaned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        owner.with({
            let cleaned = cleaned.clone();
            move || on_cleanup(move || cleaned.store(true, std::sync::atomic::Ordering::SeqCst))
        });
        let shown = Up { id: 1, owner: Some(owner.downgrade()), put_away: std::rc::Rc::new(|| {}), pinned: None };
        drop(owner);
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst), "popup bookkeeping must not block component cleanup");
        assert!(shown.owner.unwrap().upgrade().is_none());
    }

    #[test]
    fn a_component_is_within_its_parents() {
        let root = Owner::new();
        let (child, grandchild) = root.with(|| {
            let child = Owner::new();
            let grandchild = child.with(Owner::new);
            (child, grandchild)
        });
        assert!(within(&grandchild, &root));
        assert!(within(&grandchild, &child));
        assert!(!within(&child, &child));
        assert!(!within(&root, &child));
        assert!(!within(&grandchild, &Owner::new()));
    }
}
