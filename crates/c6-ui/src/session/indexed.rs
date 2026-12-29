//! Indexed paging replaces the drawn range, never the socket or the composer.
use super::*;
use c6_api::TranscriptWindow;
use wasm_bindgen::JsCast;

#[derive(Clone, Copy)]
pub(super) struct Index {
    pub(super) first: RwSignal<Option<u64>>,
    last: StoredValue<u64>,
    pub(super) end: StoredValue<u64>,
    pub(super) root: NodeRef<leptos::html::Div>,
    pub(super) above: RwSignal<i32>,
    pub(super) below: RwSignal<i32>,
}

impl Index {
    pub(super) fn new() -> Self {
        Self {
            first: RwSignal::new(None),
            last: StoredValue::new(0),
            end: StoredValue::new(0),
            root: NodeRef::new(),
            above: RwSignal::new(0),
            below: RwSignal::new(0),
        }
    }

    pub(super) fn active(self) -> bool {
        self.first.get_untracked().is_some()
    }

    // Measure only on eviction, never on scroll. Keep a single spacer per
    // edge, not a growing cache of offscreen nodes or height samples.
    fn measure(self, from: u64, through: u64) {
        let Some(root) = self.root.get_untracked() else { return };
        let Ok(nodes) = root.query_selector_all(".c6-transcript-row[id]") else { return };
        let mut top = 0.;
        let mut bottom = 0.;
        let mut previous = None;
        for i in 0..nodes.length() {
            let Some(el) = nodes.item(i).and_then(|n| n.dyn_into::<web_sys::Element>().ok()) else { continue };
            let Some(seq) = el.id().rsplit_once("-e").and_then(|(_, n)| n.parse::<u64>().ok()) else { continue };
            let rect = el.get_bounding_client_rect();
            if rect.height() <= 0. {
                continue;
            }
            let height = rect.bottom() - previous.unwrap_or(rect.top());
            previous = Some(rect.bottom());
            if seq < from {
                top += height;
            } else if seq > through {
                bottom += height;
            }
        }
        self.above.set(top.round() as i32);
        self.below.set(bottom.round() as i32);
    }
}

impl Feed {
    pub(super) async fn bootstrap(self, window: Window) -> bool {
        let anchor = match window {
            Window::Tail => "tail".into(),
            Window::At(seq) => format!("seq:{seq}"),
            Window::All => return false,
        };
        let Ok(page) = api::transcript_window(self.id.get_value(), &anchor).await else { return false };
        self.install_rows(page, false);
        true
    }

    fn install_rows(self, mut page: TranscriptWindow, scrolling: bool) {
        let index = self.index;
        let first = page.rows.first().map_or(1, |r| r.row);
        let last = page.rows.last().map_or(0, |r| r.row);
        let start = page.rows.first().map_or(1, |r| r.seq_first);
        let tail = last >= page.total;
        if scrolling {
            index.measure(start, page.last_seq);
        } else {
            index.above.set(0);
            index.below.set(0);
        }
        let [calls, input, cache_read, cache_write, output, reasoning] = page.folded;
        let mut events = page.summaries;
        events.append(&mut page.events);
        // Durable messages can race the HTTP snapshot. Never move the
        // reconnect cursor backwards or lose those messages at the tail.
        if tail {
            self.events.with_untracked(|old| events.extend(old.iter().filter(|e| e.seq > page.last_seq).cloned()));
        }
        if !index.active() {
            self.newest.set_value(page.head_seq.max(page.last_seq));
        }
        index.first.set(Some(first));
        index.last.set_value(last);
        index.end.set_value(page.last_seq);
        self.folded.set(Tokens { calls, input, cache_read, cache_write, output, reasoning });
        self.from.set(start);
        self.to.set((!tail).then_some(page.last_seq.saturating_add(1)));
        self.events.set(events);
    }

    pub(super) fn page_rows(self, earlier: bool) {
        let row = if earlier { self.index.first.get_untracked().unwrap_or(1).saturating_sub(1) } else { self.index.last.get_value() + 1 };
        if row > 0 {
            self.fetch_rows(format!("row:{row}"), true);
        }
    }

    pub(super) fn fetch_rows(self, anchor: String, scrolling: bool) {
        if self.loading.get_untracked() {
            return;
        }
        self.loading.set(true);
        let nav = self.navigation.get_untracked();
        let id = self.id.get_value();
        spawn_local(async move {
            let result = api::transcript_window(id, &anchor).await;
            if self.navigation.try_get_untracked() != Some(nav) {
                return;
            }
            self.loading.set(false);
            let Ok(page) = result else {
                if anchor == "tail" {
                    self.to.set(Some(self.index.end.get_value() + 1));
                }
                return;
            };
            if scrolling && selected() {
                return;
            }
            let sc = self.index.root.get_untracked().and_then(|el| scroll_parent(&el));
            let reading = sc.as_ref().filter(|_| scrolling).and_then(first_visible_row);
            self.install_rows(page, scrolling);
            request_animation_frame(move || {
                if self.navigation.try_get_untracked() != Some(nav) {
                    return;
                }
                if let Some(sc) = sc {
                    if let Some((row, top)) = reading
                        && row.is_connected()
                    {
                        sc.set_scroll_top(sc.scroll_top() + (row.get_bounding_client_rect().top() - top).round() as i32);
                    } else if !scrolling && anchor == "tail" {
                        sc.set_scroll_top(sc.scroll_height());
                    }
                }
            });
        });
    }

    // Live records have no row ordinal on the wire. Rebase on an indexed
    // boundary in batches rather than guessing which tool events share a row.
    pub(super) fn trim_rows(self) {
        if self.to.get_untracked().is_some() || self.loading.get_untracked() {
            return;
        }
        let end = self.index.end.get_value();
        if self.events.with_untracked(|evs| evs.len() - evs.partition_point(|e| e.seq <= end)) >= 64 && !selected() {
            self.fetch_rows("tail".into(), true);
        }
    }
}

fn selected() -> bool {
    window().get_selection().ok().flatten().is_some_and(|s| !s.is_collapsed())
}
