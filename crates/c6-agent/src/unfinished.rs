use c6_proto::{SessionEvent, ToolEffect, session_event::Kind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Rerun,
    Adopt,
    UseRecorded,
    InDoubt,
}

/// Evidence supplied by the worker, never inferred from a task id or PID alone.
pub enum Observation<'a> {
    Event(&'a SessionEvent),
    HeldRunning(&'a str),
    ExitRecorded(&'a str),
}

impl<'a> From<&'a SessionEvent> for Observation<'a> {
    fn from(event: &'a SessionEvent) -> Self {
        Self::Event(event)
    }
}

/// Pass the effective journal slice or supplement it with verified held-shell
/// observations after the events. No filesystem access or restart policy here.
pub fn classify_unfinished<'a>(events: impl IntoIterator<Item = impl Into<Observation<'a>>>) -> Vec<(String, Disposition)> {
    use Disposition::*;
    let mut open: Vec<(String, Disposition)> = Vec::new();
    for event in events {
        let (id, state) = match event.into() {
            Observation::Event(e) => {
                match &e.kind {
                    Some(Kind::ToolDispatched(d)) => {
                        let state = match d.effect() {
                            ToolEffect::Pure | ToolEffect::Idempotent => Rerun,
                            ToolEffect::Effectful => InDoubt,
                        };
                        open.push((d.call_id.clone(), state));
                        continue;
                    }
                    Some(Kind::ToolResult(r)) => open.retain(|(id, _)| id != &r.call_id),
                    _ => (),
                }
                continue;
            }
            Observation::HeldRunning(id) => (id, Adopt),
            Observation::ExitRecorded(id) => (id, UseRecorded),
        };
        if let Some((_, d)) = open.iter_mut().find(|(key, _)| key == id)
            && matches!(*d, InDoubt | Adopt)
        {
            *d = state;
        }
    }
    open
}

#[test]
fn decisions_require_positive_evidence() {
    use Disposition::*;
    let dispatch = |id: &str, e: ToolEffect| SessionEvent {
        kind: Some(Kind::ToolDispatched(c6_proto::ToolDispatched { call_id: id.into(), tool: "tool".into(), effect: e as i32 })),
        ..Default::default()
    };
    let events = [
        dispatch("read", ToolEffect::Pure),
        dispatch("edit", ToolEffect::Idempotent),
        dispatch("done", ToolEffect::Effectful),
        dispatch("live", ToolEffect::Effectful),
        dispatch("exit", ToolEffect::Effectful),
        dispatch("send", ToolEffect::Effectful),
        SessionEvent {
            kind: Some(Kind::ToolResult(c6_proto::ToolResult { call_id: "done".into(), ..Default::default() })),
            ..Default::default()
        },
    ];
    assert_eq!(classify_unfinished(&events)[2].1, InDoubt);
    let evidence = [Observation::HeldRunning("live"), Observation::ExitRecorded("exit")];
    assert_eq!(
        classify_unfinished(events.iter().map(Observation::Event).chain(evidence)),
        vec![
            ("read".into(), Rerun),
            ("edit".into(), Rerun),
            ("live".into(), Adopt),
            ("exit".into(), UseRecorded),
            ("send".into(), InDoubt)
        ]
    );
}
