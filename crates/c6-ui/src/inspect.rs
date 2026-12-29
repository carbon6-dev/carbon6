use c6_api::inspect::{conversation, diff, sections};
use leptos::{prelude::*, task::spawn_local};
use serde_json::Value;

fn label(row: &Value) -> String {
    let n = |key: &str| row[key].as_u64().unwrap_or_default();
    let total = n("input") + n("cache_read") + n("cache_write");
    let time = js_sys::Date::new(&(n("time") as f64).into()).to_locale_string("default", &js_sys::Object::new());
    format!(
        "{} · {} · {} in / {} out · {}% hit ({} read, {} written)",
        String::from(time),
        row["model"].as_str().unwrap_or_default(),
        total,
        n("output"),
        100 * n("cache_read") / total.max(1),
        n("cache_read"),
        n("cache_write")
    )
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn display(body: &Value, raw: bool) -> String {
    if raw {
        return pretty(body);
    }
    let mut text = String::new();
    for (title, content) in sections(body) {
        if title == "System prompt" {
            text.push_str("System prompt\n");
        }
        text.push_str(&content);
    }
    for (i, message) in conversation(body).iter().enumerate() {
        let kind = if message.to_string().contains("<c6-") { "carbon6 additions · " } else { "" };
        text.push_str(&format!("\n\n{kind}Message {}\n{}", i + 1, pretty(message)));
    }
    text.push_str(&format!("\n\nTools\n{}", pretty(&body["tools"])));
    text
}

#[component]
pub fn Inspect(session: String, #[prop(into)] on_close: Callback<()>) -> impl IntoView {
    let panel = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if let Some(el) = panel.get() {
            let _ = el.focus();
        }
    });
    let url = StoredValue::new(format!("/api/v1/sessions/{session}/requests"));
    let rows = LocalResource::new(move || crate::api::get_json::<Vec<Value>>(url.get_value()));
    let selected = RwSignal::new(None::<Value>);
    let raw = RwSignal::new(false);
    let status = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let load = move |id: String, compare: bool| {
        busy.set(true);
        status.set("Loading…".into());
        let path = format!("{}/{id}", url.get_value());
        spawn_local(async move {
            let result = crate::api::get_json::<Value>(path).await;
            if busy.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(item) if compare => status.set(selected.with(|s| {
                    s.as_ref().map(|a| format!("Compared with {}: {}", label(&item), diff(&a["body"], &item["body"]))).unwrap_or_default()
                })),
                Ok(item) => {
                    selected.set(Some(item));
                    status.set(String::new());
                }
                Err(e) => status.set(e),
            }
        });
    };
    view! {
        <leptos::portal::Portal>
            <div class="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4 text-sm text-zinc-900 dark:text-zinc-100" on:click=move |_|on_close.run(()) on:keydown=move |ev|if ev.key()=="Escape"{ev.stop_propagation();on_close.run(())}>
                <div node_ref=panel role="dialog" aria-modal="true" aria-label="Inspect context" tabindex="-1" class="flex h-full w-full max-w-6xl flex-col gap-3 rounded-lg bg-white p-4 shadow-xl outline-none dark:bg-zinc-900" on:click=|ev|ev.stop_propagation()>
                    <div class="flex items-center gap-3"><h2 class="flex-1 font-medium">"Inspect context"</h2>
                        <label><input type="checkbox" class=crate::components::CHECKBOX on:change=move |ev|raw.set(event_target_checked(&ev))/>" Raw"</label>
                        <button class=crate::icons::BAR_BUTTON aria-label="Close" on:click=move |_|on_close.run(())>{crate::icons::x()}</button>
                    </div>
                    <p class="text-xs text-muted">"For Claude Code only what carbon6 sent is recorded, not the CLI’s provider calls. Pictures and signed thinking appear as hashes."</p>
                    <div class="max-h-48 overflow-auto text-xs">
                        {move || match rows.get(){
                            None=>"Loading…".into_any(),
                            Some(Err(e))=>e.into_any(),
                            Some(Ok(items)) if items.is_empty()=>"No requests recorded.".into_any(),
                            Some(Ok(items))=>items.into_iter().map(|row|{
                                let id=row["id"].as_str().unwrap_or_default().to_owned();
                                let other=id.clone();
                                view!{<div class="flex items-center gap-2 border-b border-zinc-200 py-2 dark:border-zinc-700">
                                    <button class="flex-1 text-left hover:underline" disabled=move ||busy.get() on:click=move |_|load(id.clone(),false)>{label(&row)}</button>
                                    <button class="text-blue-500 disabled:opacity-40" disabled=move ||busy.get()||selected.with(Option::is_none) on:click=move |_|load(other.clone(),true)>"Compare"</button>
                                </div>}
                            }).collect_view().into_any()
                        }}
                    </div>
                    <strong>{move ||selected.with(|s|s.as_ref().map(label))}</strong>
                    <p role="status" class="font-medium text-amber-600">{move ||status.get()}</p>
                    <pre class="min-h-0 flex-1 overflow-auto whitespace-pre-wrap break-words text-xs">{move ||selected.with(|s|s.as_ref().map(|v|display(&v["body"],raw.get())))}</pre>
                </div>
            </div>
        </leptos::portal::Portal>
    }
}
