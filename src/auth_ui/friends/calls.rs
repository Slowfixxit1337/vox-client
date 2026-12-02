use super::*;
use vox_protocol::calls::{CallAction, CallPhase, CallResult, CallView};

#[derive(Default)]
pub(super) struct Calls {
    entries: Vec<CallView>,
    pub(super) busy: bool,
    last_poll: Option<Instant>,
    problem: Option<&'static str>,
    pub(super) active: Option<[u8; 16]>,
    intent: Option<[u8; 16]>,
}

impl AuthView {
    pub(in crate::auth_ui) fn refresh_calls(
        &mut self,
        changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if changed
            || self
                .social
                .calls
                .last_poll
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(5))
        {
            self.call_action(CallAction::List, window, cx);
        }
    }

    pub(super) fn call_action(
        &mut self,
        action: CallAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let calls = &mut self.social.calls;
        if calls.busy {
            return;
        }
        calls.busy = true;
        let mutation = action != CallAction::List;
        if mutation {
            calls.problem = None;
        }
        match &action {
            CallAction::Ring { operation, .. } => calls.intent = Some(*operation),
            CallAction::Answer { id, accept: true } => calls.intent = Some(*id),
            CallAction::End { id } if calls.intent == Some(*id) => calls.intent = None,
            _ => {}
        }
        calls.last_poll = Some(Instant::now());
        let client = self.client.clone();
        let generation = self.social.generation;
        let operation = Operation::Call {
            session: session.token.clone(),
            action,
        };
        let request = self
            .runtime
            .spawn(async move { client.call(operation).await });
        cx.spawn_in(window, async move |view, cx| {
            let reply = request.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation { return; }
                view.social.calls.busy = false;
                let calls = &mut view.social.calls;
                match reply {
                    Ok(Ok(Outcome::Call(CallResult::Calls(entries)))) => {
                        let accepted = entries.iter().find(|call| call.phase == CallPhase::Accepted && call.on_this_device && calls.intent == Some(call.id))
                            .map(|call| (call.id, call.peer.clone()));
                        let next = accepted.as_ref().map(|(id, _)| *id);
                        let previous = std::mem::replace(&mut calls.active, next);
                        calls.entries = entries;
                        if previous != next {
                            if let Some(previous) = previous { view.stop_voice_room(previous, cx); }
                            if let Some((id, peer)) = accepted { view.join_community_voice(id, format!("@{peer}"), window, cx); }
                        }
                    }
                    Ok(Ok(Outcome::Call(CallResult::Updated))) => view.refresh_calls(true, window, cx),
                    _ if mutation => calls.problem = Some("Call unavailable. Check whether both accounts are still friends and verify the devices."),
                    _ => {}
                }
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn ring_peer(&mut self, peer: String, window: &mut Window, cx: &mut Context<Self>) {
        let mut operation = [0; 16];
        if SysRng.try_fill_bytes(&mut operation).is_ok() {
            self.call_action(CallAction::Ring { peer, operation }, window, cx);
        }
    }
}

impl AuthView {
    pub(super) fn call_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let calls = &self.social.calls;
        if calls.entries.is_empty() && calls.problem.is_none() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(calls.problem)
                .children(calls.entries.iter().map(|call| {
                    let id = call.id;
                    let label = match (call.phase, call.incoming, call.on_this_device) {
                        (CallPhase::Ringing, true, _) => {
                            format!("Incoming call from @{}", call.peer)
                        }
                        (CallPhase::Ringing, false, _) => format!("Calling @{}", call.peer),
                        (CallPhase::Accepted, _, true) => format!("Call with @{}", call.peer),
                        (CallPhase::Accepted, _, false) => {
                            format!("Call with @{} on another device", call.peer)
                        }
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(label)
                        .when(call.phase == CallPhase::Ringing && call.incoming, |row| {
                            row.child(
                                button(
                                    format!("accept-call-{}", hex::encode(id)),
                                    "Accept",
                                    calls.busy,
                                )
                                .on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        view.call_action(
                                            CallAction::Answer { id, accept: true },
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                            .child(
                                button(
                                    format!("decline-call-{}", hex::encode(id)),
                                    "Decline",
                                    calls.busy,
                                )
                                .on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        view.call_action(
                                            CallAction::Answer { id, accept: false },
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                        })
                        .when(
                            call.on_this_device
                                && !(call.phase == CallPhase::Ringing && call.incoming),
                            |row| {
                                row.child(
                                    button(
                                        format!("end-call-{}", hex::encode(id)),
                                        "End call",
                                        calls.busy,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.stop_voice_room(id, cx);
                                            view.call_action(CallAction::End { id }, window, cx);
                                        },
                                    )),
                                )
                            },
                        )
                        .when(
                            call.phase == CallPhase::Accepted
                                && call.on_this_device
                                && calls.active != Some(id),
                            |row| {
                                row.child(
                                    button(
                                        format!("join-accepted-call-{}", hex::encode(id)),
                                        "Join call",
                                        calls.busy,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.social.calls.intent = Some(id);
                                            view.refresh_calls(true, window, cx);
                                        },
                                    )),
                                )
                            },
                        )
                }))
                .into_any_element(),
        )
    }
}
