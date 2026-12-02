use super::*;
use vox_protocol::social::{PrivacyAction, PrivacyResult};

pub(super) struct PrivacyView {
    username: Entity<InputState>,
    blocked: Vec<String>,
    confirmation: Option<String>,
    error: Option<&'static str>,
    busy: bool,
}

impl PrivacyView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        Self {
            username: cx.new(|cx| InputState::new(window, cx).placeholder("@username")),
            blocked: Vec::new(),
            confirmation: None,
            error: None,
            busy: false,
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.blocked.clear();
        self.confirmation = None;
        self.error = None;
        self.busy = false;
        self.username
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}

impl AuthView {
    pub(super) fn confirm_block(
        &mut self,
        username: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.social.privacy.confirmation = Some(username.into());
        self.select_social(Section::Privacy, window, cx);
        cx.notify();
    }

    pub(super) fn load_privacy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.privacy_command(PrivacyAction::ListBlocks, window, cx);
    }

    fn privacy_command(
        &mut self,
        action: PrivacyAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let privacy = &mut self.social.privacy;
        if privacy.busy {
            return;
        }
        privacy.busy = true;
        privacy.error = None;
        let token = session.token.clone();
        let client = self.client.clone();
        let generation = self.social.generation;
        let task = self.runtime.spawn(async move {
            let result = client.contact_privacy(&token, action).await?;
            if result == PrivacyResult::Updated {
                return Ok((
                    client
                        .contact_privacy(&token, PrivacyAction::ListBlocks)
                        .await?,
                    true,
                ));
            }
            Ok::<_, anyhow::Error>((result, false))
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let privacy = &mut view.social.privacy;
                privacy.busy = false;
                match result {
                    Ok(Ok((PrivacyResult::BlockedContacts(names), changed))) => {
                        privacy.blocked = names;
                        if changed {
                            privacy.confirmation = None;
                            privacy
                                .username
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            view.refresh_friends(window, cx);
                        }
                    }
                    Ok(Ok((PrivacyResult::Rejected(error), _))) => {
                        privacy.error = Some(social_error(error))
                    }
                    _ => privacy.error = Some("Couldn't update Privacy. Try again."),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn privacy_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let privacy = &self.social.privacy;
        let request = div()
            .flex()
            .gap(px(5.))
            .child(social_input(&privacy.username, "Username to block"))
            .child(
                button("privacy-block", "Block", privacy.busy).on_click(cx.listener(
                    |view, _, window, cx| {
                        let username = view
                            .social
                            .privacy
                            .username
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        view.confirm_block(&username, window, cx);
                    },
                )),
            );
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(9.))
            .child(request)
            .children(privacy.confirmation.clone().map(|name| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().text_sm().child(format!("Block {}?", name)))
                    .child(
                        div()
                            .flex()
                            .gap(px(5.))
                            .child(
                                button("confirm-block", "Confirm block", privacy.busy).on_click(
                                    cx.listener(move |view, _, window, cx| {
                                        view.privacy_command(
                                            PrivacyAction::Block {
                                                username: name.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }),
                                ),
                            )
                            .child(button("cancel-block", "Cancel", privacy.busy).on_click(
                                cx.listener(|view, _, _, cx| {
                                    view.social.privacy.confirmation = None;
                                    cx.notify();
                                }),
                            )),
                    )
            }))
            .children(
                privacy
                    .error
                    .map(|error| div().text_sm().text_color(rgb(ERROR)).child(error)),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Blocked contacts"),
            )
            .when(privacy.blocked.is_empty(), |pane| {
                pane.child(div().text_sm().child("No blocked contacts."))
            })
            .child(
                div()
                    .id("blocked-contacts")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(privacy.blocked.iter().map(|username| {
                        let target = username.clone();
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(format!("@{username}"))
                            .child(
                                button(format!("unblock-{username}"), "Unblock", privacy.busy)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.privacy_command(
                                            PrivacyAction::Unblock {
                                                username: target.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                    })),
            )
            .into_any_element()
    }
}
