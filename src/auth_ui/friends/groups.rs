use super::*;
use crate::auth_net::GroupChat;
use gpui_kit::component::input::{Textarea, TextareaState};
use vox_protocol::direct::{GroupAction, GroupListing, GroupResult, GroupView};

type Id = [u8; 16];

pub(super) struct GroupPanel {
    title: Entity<InputState>,
    person: Entity<InputState>,
    fingerprint: Entity<InputState>,
    draft: Entity<TextareaState>,
    list: Vec<GroupListing>,
    selected: Option<GroupView>,
    history: Option<GroupChat>,
    operation: Option<(String, Id)>,
    busy: bool,
    queued: bool,
    notice: Option<&'static str>,
    _enter: Subscription,
}

enum Job {
    Control(GroupAction),
    Sync(Id, Option<String>),
    Upload(Id, u64, std::path::PathBuf),
    Verify(Id, String),
}

enum JobResult {
    Control(GroupResult),
    Synced(GroupChat),
    Verified,
}

impl GroupPanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        let draft = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a message")
                .rows(2)
                .submit_on_enter(true)
        });
        let enter = cx.subscribe_in(&draft, window, |view, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { shift: false, .. })
                && view.social.section == Section::Groups
            {
                view.send_group_text(window, cx);
            }
            cx.notify();
        });
        Self {
            title: cx.new(|cx| InputState::new(window, cx).placeholder("Group name")),
            person: cx.new(|cx| InputState::new(window, cx).placeholder("@username")),
            fingerprint: cx
                .new(|cx| InputState::new(window, cx).placeholder("Fingerprint from the other PC")),
            draft,
            list: Vec::new(),
            selected: None,
            history: None,
            operation: None,
            busy: false,
            queued: false,
            notice: None,
            _enter: enter,
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.list.clear();
        self.selected = None;
        self.history = None;
        self.operation = None;
        self.busy = false;
        self.queued = false;
        self.notice = None;
        for field in [&self.title, &self.person, &self.fingerprint] {
            field.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.draft
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}

impl AuthView {
    pub(in crate::auth_ui) fn refresh_groups(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.social.section != Section::Groups {
            return;
        }
        let groups = &mut self.social.groups;
        if groups.busy {
            groups.queued = true;
            return;
        }
        let job = groups
            .selected
            .as_ref()
            .map_or(Job::Control(GroupAction::List), |group| {
                Job::Control(GroupAction::Open {
                    id: group.listing.id,
                })
            });
        self.group_job(job, window, cx);
    }

    fn create_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = &mut self.social.groups;
        let title = panel.title.read(cx).value().trim().to_owned();
        if title.is_empty() || title.len() > 80 {
            return;
        }
        let operation = match &panel.operation {
            Some((prior, operation)) if prior == &title => *operation,
            _ => {
                let mut id = [0; 16];
                if SysRng.try_fill_bytes(&mut id).is_err() {
                    return;
                }
                panel.operation = Some((title.clone(), id));
                id
            }
        };
        self.group_job(
            Job::Control(GroupAction::Create { title, operation }),
            window,
            cx,
        );
    }

    fn send_group_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = &self.social.groups;
        let Some(chat) = panel.history.as_ref().filter(|chat| chat.ready) else {
            return;
        };
        let message = panel.draft.read(cx).value().trim().to_owned();
        if message.is_empty() || message.len() > 1800 {
            return;
        }
        self.group_job(Job::Sync(chat.view.listing.id, Some(message)), window, cx);
    }

    pub(super) fn send_group_file(
        &mut self,
        id: Id,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = &mut self.social.groups;
        if self.social.section != Section::Groups
            || panel
                .selected
                .as_ref()
                .is_none_or(|group| group.listing.id != id)
        {
            return;
        }
        if !panel.busy
            && let Some(epoch) = panel
                .history
                .as_ref()
                .filter(|chat| chat.ready)
                .map(|chat| chat.view.epoch)
        {
            self.group_job(Job::Upload(id, epoch, path), window, cx);
        } else {
            panel.notice = Some("The group is updating. Choose the file again when ready.");
            cx.notify();
        }
    }

    pub(super) fn group_file_notice(&mut self, id: Id, notice: &'static str) {
        let panel = &mut self.social.groups;
        if panel
            .selected
            .as_ref()
            .is_some_and(|group| group.listing.id == id)
        {
            panel.notice = Some(notice);
        }
    }

    fn group_job(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let panel = &mut self.social.groups;
        if panel.busy {
            return;
        }
        panel.busy = true;
        panel.notice = None;
        let sending = matches!(job, Job::Sync(_, Some(_)));
        let syncing = matches!(job, Job::Sync(..));
        let uploading = matches!(job, Job::Upload(..));
        let client = self.client.clone();
        let owner = session.username.clone();
        let token = session.token.clone();
        let generation = self.social.generation;
        let task = self.runtime.spawn(async move {
            Ok::<_, anyhow::Error>(match job {
                Job::Control(action) => {
                    JobResult::Control(client.group_request(&token, action).await?)
                }
                Job::Sync(id, text) => {
                    JobResult::Synced(client.sync_group_chat(&owner, &token, id, text).await?)
                }
                Job::Upload(id, epoch, path) => {
                    let file = client
                        .upload_attachment(&token, AttachmentScope::Group(id), epoch, &path)
                        .await?;
                    JobResult::Synced(
                        client
                            .sync_group_chat(&owner, &token, id, Some(file.message()?))
                            .await?,
                    )
                }
                Job::Verify(id, fingerprint) => {
                    client
                        .verify_group_device(&owner, &token, id, &fingerprint)
                        .await?;
                    JobResult::Verified
                }
            })
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let panel = &mut view.social.groups;
                panel.busy = false;
                let next = match result {
                    Ok(Ok(JobResult::Control(GroupResult::List(list)))) => {
                        panel.list = list;
                        None
                    }
                    Ok(Ok(JobResult::Control(GroupResult::Opened(group)))) => {
                        let id = group.listing.id;
                        if panel
                            .selected
                            .as_ref()
                            .is_none_or(|old| old.listing.id != id)
                        {
                            panel.history = None;
                            panel
                                .draft
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        panel.selected = Some(group);
                        panel.operation = None;
                        Some(Job::Sync(id, None))
                    }
                    Ok(Ok(JobResult::Control(GroupResult::Updated))) => {
                        Some(panel.selected.as_ref().map_or(
                            Job::Control(GroupAction::List),
                            |group| {
                                Job::Control(GroupAction::Open {
                                    id: group.listing.id,
                                })
                            },
                        ))
                    }
                    Ok(Ok(JobResult::Verified)) => {
                        panel
                            .fingerprint
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        panel
                            .selected
                            .as_ref()
                            .map(|group| Job::Sync(group.listing.id, None))
                    }
                    Ok(Ok(JobResult::Synced(chat))) => {
                        panel.selected = Some(chat.view.clone());
                        panel.history = Some(chat);
                        if sending {
                            panel
                                .draft
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        None
                    }
                    Ok(Ok(JobResult::Control(GroupResult::Rejected(error)))) => {
                        panel.history = None;
                        panel.notice = Some(social_error(error));
                        None
                    }
                    Ok(Ok(JobResult::Control(GroupResult::RekeyRequired))) => {
                        panel.notice =
                            Some("Wait for the owner to refresh the group, then accept again.");
                        None
                    }
                    _ => {
                        if syncing {
                            panel.history = None;
                        }
                        panel.notice = Some(if uploading {
                            "Couldn't send the file. Check access and the 8 MiB file limit."
                        } else if syncing {
                            "Couldn't sync the group. Verify the required devices and refresh."
                        } else {
                            "The group operation could not be completed."
                        });
                        None
                    }
                };
                cx.notify();
                if let Some(next) = next {
                    if view.social.section == Section::Groups {
                        view.group_job(next, window, cx);
                    }
                } else if std::mem::take(&mut view.social.groups.queued) {
                    view.refresh_groups(window, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn groups_panel(&self, owner: &str, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.social.groups;
        if let Some(group) = &panel.selected {
            return self.opened_group_panel(owner, group, cx);
        }
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .children(panel.notice)
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(social_input(&panel.title, "Group name")),
                    )
                    .child(button("group-create", "Create group", panel.busy).on_click(
                        cx.listener(|view, _, window, cx| view.create_group(window, cx)),
                    )),
            )
            .child(
                div()
                    .id("groups-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(panel.list.is_empty(), |list| {
                        list.child(if panel.busy {
                            "Loading groups…"
                        } else {
                            "No group chats yet."
                        })
                    })
                    .children(panel.list.iter().map(|listing| {
                        let id = listing.id;
                        div()
                            .p(px(8.))
                            .rounded(px(8.))
                            .bg(rgb(PANEL))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div().flex_1().child(listing.title.clone()).child(
                                    div()
                                        .text_color(rgb(MUTED))
                                        .child(format!("@{}", listing.owner)),
                                ),
                            )
                            .when(listing.invited, |row| {
                                row.children([("Accept", true), ("Decline", false)].map(
                                    |(label, accept)| {
                                        button(
                                            format!("{label}-group-{}", hex::encode(id)),
                                            label,
                                            panel.busy,
                                        )
                                        .on_click(
                                            cx.listener(move |view, _, window, cx| {
                                                view.group_job(
                                                    Job::Control(GroupAction::Answer {
                                                        id,
                                                        accept,
                                                    }),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                    },
                                ))
                            })
                            .when(!listing.invited, |row| {
                                row.child(
                                    button(
                                        format!("open-group-{}", hex::encode(id)),
                                        "Open",
                                        panel.busy,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.group_job(
                                                Job::Control(GroupAction::Open { id }),
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            })
                    })),
            )
            .into_any_element()
    }

    fn opened_group_panel(
        &self,
        owner: &str,
        group: &GroupView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel = &self.social.groups;
        let id = group.listing.id;
        let ready = panel.history.as_ref().is_some_and(|chat| chat.ready);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(button("group-back", "Back to groups", panel.busy).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.social.groups.selected = None;
                            view.social.groups.history = None;
                            view.refresh_groups(window, cx);
                        }),
                    ))
                    .child(div().flex_1().child(group.listing.title.clone()))
                    .child(button("group-refresh", "Refresh", panel.busy).on_click(
                        cx.listener(|view, _, window, cx| view.refresh_groups(window, cx)),
                    )),
            )
            .children(panel.notice)
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(div().min_w_0().flex_1().child(social_input(
                        &panel.fingerprint,
                        "Independently received fingerprint",
                    )))
                    .child(
                        button("group-verify", "Verify device", panel.busy).on_click(cx.listener(
                            move |view, _, window, cx| {
                                let fingerprint = view
                                    .social
                                    .groups
                                    .fingerprint
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_owned();
                                if !fingerprint.is_empty() {
                                    view.group_job(Job::Verify(id, fingerprint), window, cx);
                                }
                            },
                        )),
                    ),
            )
            .when(owner == group.listing.owner, |body| {
                body.child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .child(social_input(&panel.person, "Member username")),
                        )
                        .children(
                            [("Invite", true), ("Remove", false)].map(|(label, invite)| {
                                button(label, label, panel.busy).on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        let username = view
                                            .social
                                            .groups
                                            .person
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_owned();
                                        if username.is_empty() {
                                            return;
                                        }
                                        let action = if invite {
                                            GroupAction::Invite { id, username }
                                        } else {
                                            GroupAction::Remove { id, username }
                                        };
                                        view.group_job(Job::Control(action), window, cx);
                                    },
                                ))
                            }),
                        ),
                )
            })
            .child(
                div()
                    .text_color(rgb(MUTED))
                    .truncate()
                    .child(group.members.join(", ")),
            )
            .child(
                div()
                    .id("group-history")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .rounded(px(8.))
                    .bg(rgb(PANEL))
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(!ready, |body| {
                        body.child("Waiting for the current secure epoch.")
                    })
                    .children(
                        panel
                            .history
                            .iter()
                            .flat_map(|chat| &chat.messages)
                            .enumerate()
                            .map(|(index, message)| {
                                div()
                                    .child(div().text_color(rgb(MUTED)).child(if message.mine {
                                        "You"
                                    } else {
                                        "Group member"
                                    }))
                                    .child(self.chat_message(
                                        index,
                                        &message.text,
                                        AttachmentScope::Group(group.listing.id),
                                        cx,
                                    ))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div().min_w_0().flex_1().child(
                            Textarea::new(&panel.draft)
                                .aria_label("Group message")
                                .appearance(false)
                                .bg(rgb(FIELD))
                                .rounded(px(8.))
                                .w_full()
                                .disabled(!ready || panel.busy),
                        ),
                    )
                    .child(
                        button("group-attach", "Attach file", panel.busy || !ready).on_click(
                            cx.listener({
                                let id = group.listing.id;
                                move |view, _, window, cx| {
                                    view.pick_chat_file(AttachmentScope::Group(id), window, cx)
                                }
                            }),
                        ),
                    )
                    .child(button("group-send", "Send", panel.busy || !ready).on_click(
                        cx.listener(|view, _, window, cx| view.send_group_text(window, cx)),
                    )),
            )
            .into_any_element()
    }
}
