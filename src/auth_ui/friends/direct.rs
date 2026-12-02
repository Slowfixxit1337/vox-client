use super::*;
use vox_protocol::direct::{
    Decision, DirectAction, DirectRequest, DirectResult, DmPolicy, RequestState,
};

pub(super) struct DirectView {
    input: Entity<InputState>,
    requests: Vec<DirectRequest>,
    policy: Option<DmPolicy>,
    notice: Option<&'static str>,
    pending: Option<(String, [u8; 16])>,
    busy: bool,
    queued: bool,
}

impl DirectView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        Self {
            input: cx.new(|cx| InputState::new(window, cx).placeholder("@username")),
            requests: Vec::new(),
            policy: None,
            notice: None,
            pending: None,
            busy: false,
            queued: false,
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.requests.clear();
        self.policy = None;
        self.notice = None;
        self.pending = None;
        self.busy = false;
        self.queued = false;
        self.input
            .update(cx, |field, cx| field.set_value("", window, cx));
    }
}

impl AuthView {
    pub(in crate::auth_ui) fn refresh_direct(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.social.section != Section::ChatRequests {
            return;
        }
        if self.social.direct.busy {
            self.social.direct.queued = true;
        } else {
            self.direct_command(DirectAction::List, window, cx);
        }
    }

    fn request_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let direct = &mut self.social.direct;
        let username = direct.input.read(cx).value().trim().to_owned();
        let op = match &direct.pending {
            Some((previous, id)) if previous.eq_ignore_ascii_case(&username) => *id,
            _ => {
                let mut id = [0; 16];
                if SysRng.try_fill_bytes(&mut id).is_err() {
                    return;
                }
                direct.pending = Some((username.clone(), id));
                id
            }
        };
        self.direct_command(
            DirectAction::Request {
                username,
                client_op_id: op,
            },
            window,
            cx,
        );
    }

    fn direct_command(
        &mut self,
        action: DirectAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let direct = &mut self.social.direct;
        if direct.busy {
            return;
        }
        direct.busy = true;
        let mutation = action != DirectAction::List;
        if mutation {
            direct.notice = None;
        }
        let generation = self.social.generation;
        let client = self.client.clone();
        let token = session.token.clone();
        let task = self
            .runtime
            .spawn(async move { client.direct_request(&token, action).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if generation != view.social.generation {
                    return;
                }
                let direct = &mut view.social.direct;
                direct.busy = false;
                let changed = match result {
                    Ok(Ok(DirectResult::Directory { policy, requests })) => {
                        direct.policy = Some(policy);
                        direct.requests = requests;
                        false
                    }
                    Ok(Ok(DirectResult::Updated(request))) => {
                        direct.pending = None;
                        direct.notice = Some(match request.state {
                            RequestState::Accepted => "Chat request accepted.",
                            RequestState::Declined => "Chat request declined.",
                            RequestState::Canceled => "Chat request canceled.",
                            RequestState::Incoming => "This person already sent you a request.",
                            RequestState::Outgoing => "Chat request sent.",
                        });
                        true
                    }
                    Ok(Ok(DirectResult::PolicySet)) => true,
                    Ok(Ok(DirectResult::Rejected(error))) => {
                        direct.notice = Some(social_error(error));
                        false
                    }
                    _ => {
                        direct.notice = Some("Couldn't reach chat requests. Try again.");
                        false
                    }
                };
                if changed | std::mem::take(&mut direct.queued) {
                    view.refresh_direct(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn direct_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let direct = &self.social.direct;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(7.))
            .child(div().text_sm().child("Who can request a chat"))
            .child(
                div().flex().gap(px(4.)).children(
                    [
                        ("Friends", DmPolicy::FriendsOnly),
                        ("Allow requests", DmPolicy::AllowRequests),
                        ("Nobody", DmPolicy::Nobody),
                    ]
                    .into_iter()
                    .map(|(label, policy)| {
                        button(label, label, direct.busy || direct.policy == Some(policy)).on_click(
                            cx.listener(move |view, _, window, cx| {
                                view.direct_command(DirectAction::SetPolicy(policy), window, cx);
                            }),
                        )
                    }),
                ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(social_input(
                        &direct.input,
                        "Username to request a chat with",
                    ))
                    .child(
                        button("request-chat", "Send request", direct.busy).on_click(
                            cx.listener(|view, _, window, cx| view.request_chat(window, cx)),
                        ),
                    ),
            )
            .children(direct.notice.map(|notice| div().text_sm().child(notice)))
            .when(direct.requests.is_empty(), |pane| {
                pane.child(div().text_sm().child("No chat requests."))
            })
            .child(
                div()
                    .id("chat-request-list")
                    .overflow_y_scroll()
                    .min_h_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .children(direct.requests.iter().map(|request| {
                        let id = request.id;
                        let actions: &[(&str, Decision)] = match request.state {
                            RequestState::Incoming => {
                                &[("Accept", Decision::Accept), ("Decline", Decision::Decline)]
                            }
                            RequestState::Outgoing => &[("Cancel", Decision::Cancel)],
                            _ => &[],
                        };
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap(px(4.))
                            .text_sm()
                            .child(format!("@{}", request.username))
                            .when(request.state == RequestState::Accepted, |row| {
                                row.child("Accepted · secure setup required")
                            })
                            .children(actions.iter().map(|(label, decision)| {
                                let decision = *decision;
                                button(format!("{label}-{}", hex::encode(id)), label, direct.busy)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.direct_command(
                                            DirectAction::Resolve { id, decision },
                                            window,
                                            cx,
                                        )
                                    }))
                            }))
                    })),
            )
            .into_any_element()
    }
}
