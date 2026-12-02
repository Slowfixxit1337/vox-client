use super::*;
use gpui_kit::base::Button;
mod community;
mod direct;
mod presence;
mod privacy;
use presence::PresenceView;
use rand::{TryRng, rngs::SysRng};
use vox_protocol::social::{
    Contact, Relationship, Resolution, SocialAction, SocialError, SocialResult,
};

const ROW_HEIGHT: f32 = 38.;
const ROW_GAP: f32 = 4.;
const TRANSITION: Duration = Duration::from_millis(160);
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Friends,
    Requests,
    AddFriend,
    Privacy,
    Communities,
    ChatRequests,
}

impl Section {
    fn label(self) -> &'static str {
        match self {
            Self::Friends => "Friends",
            Self::Requests => "Requests",
            Self::AddFriend => "Add Friend",
            Self::Privacy => "Privacy",
            Self::Communities => "Communities",
            Self::ChatRequests => "Chat Requests",
        }
    }

    fn top(self) -> f32 {
        self as u8 as f32 * (ROW_HEIGHT + ROW_GAP)
    }
}

#[derive(Default)]
struct Directory {
    contacts: Vec<Contact>,
    offline: bool,
    refreshing: bool,
    refresh_queued: bool,
    last_refresh: Option<Instant>,
    mutating: bool,
    pending_send: Option<(String, [u8; 16])>,
    notice: Option<&'static str>,
    request_to_show: Option<([u8; 16], Relationship)>,
    confirm_removal: Option<[u8; 16]>,
}

pub(super) struct SocialView {
    pub(super) target: Entity<InputState>,
    pub(super) search: Entity<InputState>,
    directory: Directory,
    section: Section,
    transition: Option<(Instant, f32)>,
    generation: u64,
    request_direction: Relationship,
    selected_request: Option<[u8; 16]>,
    presence: PresenceView,
    privacy: privacy::PrivacyView,
    community: community::Communities,
    direct: direct::DirectView,
}

impl SocialView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        Self {
            target: cx.new(|cx| InputState::new(window, cx).placeholder("@username")),
            search: cx.new(|cx| InputState::new(window, cx).placeholder("Search friends")),
            directory: Directory::default(),
            section: Section::default(),
            transition: None,
            generation: 0,
            request_direction: Relationship::Incoming,
            selected_request: None,
            presence: PresenceView::default(),
            privacy: privacy::PrivacyView::new(window, cx),
            community: community::Communities::new(window, cx),
            direct: direct::DirectView::new(window, cx),
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.generation += 1;
        self.directory = Directory::default();
        self.section = Section::default();
        self.transition = None;
        self.request_direction = Relationship::Incoming;
        self.selected_request = None;
        self.presence = PresenceView::default();
        self.privacy.reset(window, cx);
        self.community.reset(window, cx);
        self.direct.reset(window, cx);
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.target
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn selection_top(&self, now: Instant, reduced_motion: bool) -> (f32, bool) {
        let target = self.section.top();
        match self.transition {
            Some((start, from)) if !reduced_motion && now.duration_since(start) < TRANSITION => {
                let progress = now.duration_since(start).as_secs_f32() / TRANSITION.as_secs_f32();
                let eased = 1. - (1. - progress).powi(3);
                (from + (target - from) * eased, true)
            }
            _ => (target, false),
        }
    }
}

impl AuthView {
    fn select_social(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        if self.social.section != section {
            let now = Instant::now();
            let reduced_motion = cx.reduce_motion()
                || windows::UI::ViewManagement::UISettings::new()
                    .and_then(|settings| settings.AnimationsEnabled())
                    .is_ok_and(|enabled| !enabled);
            let (top, _) = self.social.selection_top(now, reduced_motion);
            self.social.transition = (!reduced_motion).then_some((now, top));
            self.social.section = section;
            self.social.directory.notice = None;
            self.social.directory.confirm_removal = None;
            if section == Section::AddFriend {
                self.social
                    .target
                    .read(cx)
                    .focus_handle(cx)
                    .focus(window, cx);
            }
            if section == Section::Privacy {
                self.load_privacy(window, cx);
            }
            if section == Section::Communities {
                self.refresh_community(window, cx);
            }
            if section == Section::ChatRequests {
                self.refresh_direct(window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn refresh_friends_if_due(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::Friends(_))
            && self
                .social
                .directory
                .last_refresh
                .is_some_and(|at| at.elapsed() >= REFRESH_INTERVAL)
        {
            self.refresh_friends(window, cx);
        }
    }

    pub(super) fn refresh_friends(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let directory = &mut self.social.directory;
        if directory.refreshing {
            directory.refresh_queued = true;
            return;
        }
        directory.refreshing = true;
        directory.last_refresh = Some(Instant::now());
        let client = self.client.clone();
        let session = session.clone();
        let generation = self.social.generation;
        let task = self.runtime.spawn(async move {
            match client
                .social_directory(&session.username, &session.token)
                .await
            {
                Ok(contacts) => (Some(contacts), false),
                Err(_) => (
                    client
                        .saved_social_directory(&session.username)
                        .ok()
                        .flatten(),
                    true,
                ),
            }
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let directory = &mut view.social.directory;
                directory.refreshing = false;
                if let Ok((contacts, offline)) = result {
                    if let Some(contacts) = contacts {
                        directory.contacts = contacts;
                    }
                    directory.offline = offline;
                }
                if std::mem::take(&mut directory.refresh_queued) {
                    view.refresh_friends(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn send_friend_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.social.section != Section::AddFriend
            || !matches!(self.screen, Screen::Friends(_))
            || self.social.directory.mutating
        {
            return;
        }
        let username = self.social.target.read(cx).value().trim().to_owned();
        let directory = &mut self.social.directory;
        let client_op_id = match &directory.pending_send {
            Some((previous, id)) if previous.eq_ignore_ascii_case(&username) => *id,
            _ => {
                let mut id = [0; 16];
                if SysRng.try_fill_bytes(&mut id).is_err() {
                    directory.notice = Some("Couldn't prepare the request. Try again.");
                    cx.notify();
                    return;
                }
                directory.pending_send = Some((username.clone(), id));
                id
            }
        };
        self.perform_social(
            SocialAction::Send {
                username,
                client_op_id,
            },
            window,
            cx,
        );
    }

    fn perform_social(
        &mut self,
        action: SocialAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let directory = &mut self.social.directory;
        if directory.mutating {
            return;
        }
        directory.mutating = true;
        directory.notice = None;
        directory.request_to_show = None;
        directory.confirm_removal = None;
        let is_send = matches!(action, SocialAction::Send { .. });
        let generation = self.social.generation;
        let client = self.client.clone();
        let token = session.token.clone();
        let task = self
            .runtime
            .spawn(async move { client.social(&token, action).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let directory = &mut view.social.directory;
                directory.mutating = false;
                directory.notice = Some(match result {
                    Ok(Ok(SocialResult::Updated(contact))) => {
                        if is_send {
                            directory.pending_send = None;
                            directory.request_to_show = matches!(
                                contact.relationship,
                                Relationship::Incoming | Relationship::Outgoing
                            )
                            .then_some((contact.request_id, contact.relationship));
                        }
                        relationship_notice(contact.relationship, is_send)
                    }
                    Ok(Ok(SocialResult::Rejected(error))) => social_error(error),
                    _ => "Couldn't reach Friends. Try again.",
                });
                view.refresh_friends(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn friends(
        &self,
        session: &Session,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (top, animating) = self
            .social
            .selection_top(Instant::now(), cx.reduce_motion());
        if animating {
            window.request_animation_frame();
        }
        let directory = &self.social.directory;
        let section = self.social.section;
        let sidebar = div()
            .w(px(123.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .p(px(10.))
            .bg(rgb(0x141414))
            .child(
                div()
                    .px(px(6.))
                    .pb(px(10.))
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .truncate()
                    .child(format!("@{}", session.username)),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(ROW_GAP))
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(top))
                            .h(px(ROW_HEIGHT))
                            .rounded(px(9.))
                            .bg(rgb(0x0a0a0a)),
                    )
                    .children(
                        [
                            Section::Friends,
                            Section::Requests,
                            Section::AddFriend,
                            Section::Privacy,
                            Section::Communities,
                            Section::ChatRequests,
                        ]
                        .into_iter()
                        .map(|tab| {
                            Button::new(tab.label())
                                .h(px(ROW_HEIGHT))
                                .w_full()
                                .rounded(px(9.))
                                .text_sm()
                                .text_color(rgb(TEXT))
                                .focus_visible(|button| button.border_1().border_color(rgb(AMBER)))
                                .child(
                                    if tab == Section::Communities
                                        && self.social.community.unread_channels() > 0
                                    {
                                        format!(
                                            "{} · {}",
                                            tab.label(),
                                            self.social.community.unread_channels()
                                        )
                                    } else {
                                        tab.label().to_owned()
                                    },
                                )
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.select_social(tab, window, cx)
                                }))
                        }),
                    ),
            )
            .child(div().flex_1())
            .child(self.presence_controls(cx))
            .child(
                button("social-settings", "Settings", self.busy).on_click(cx.listener(
                    |view, _, window, cx| {
                        if let Screen::Friends(session) = &view.screen {
                            view.switch(Screen::AccountSettings(session.clone()), window, cx);
                        }
                    },
                )),
            )
            .child(
                button("social-sign-out", "Sign out", self.busy)
                    .on_click(cx.listener(|view, _, window, cx| view.sign_out(window, cx))),
            );
        let body = match section {
            Section::Friends => self.friends_directory(cx),
            Section::Requests => self.friend_requests(cx),
            Section::AddFriend => self.add_friend(cx),
            Section::Privacy => self.privacy_panel(cx),
            Section::Communities => self.community_panel(&session.username, cx),
            Section::ChatRequests => self.direct_panel(cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x12141a))
            .text_color(rgb(TEXT))
            .font_family("Inter")
            .child(
                div()
                    .h(px(43.))
                    .flex_shrink_0()
                    .px(px(20.))
                    .flex()
                    .items_center()
                    .window_control_area(gpui_kit::WindowControlArea::Drag)
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Vox"),
            )
            .child(
                div().flex().flex_1().min_h_0().child(sidebar).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .p(px(16.))
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(section.label()),
                        )
                        .children(directory.offline.then(|| {
                            div()
                                .text_sm()
                                .text_color(rgb(AMBER))
                                .child("Friends unavailable · showing saved list")
                        }))
                        .children(
                            directory
                                .notice
                                .map(|notice| div().text_sm().text_color(rgb(MUTED)).child(notice)),
                        )
                        .child(body),
                ),
            )
            .into_any_element()
    }

    fn friends_directory(&self, cx: &mut Context<Self>) -> AnyElement {
        let search = self
            .social
            .search
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let mut contacts = self
            .social
            .directory
            .contacts
            .iter()
            .filter(|contact| contact.relationship == Relationship::Friend)
            .peekable();
        let empty = contacts.peek().is_none();
        let presence = &self.social.presence;
        let rows: Vec<_> = contacts
            .filter(|contact| {
                contact
                    .username
                    .to_ascii_lowercase()
                    .contains(search.trim_start_matches('@'))
            })
            .filter(|contact| presence.includes(&contact.username))
            .map(|contact| self.friend_row(contact, cx))
            .collect();
        let hint = if empty {
            "No friends yet."
        } else if presence.filter_needs_snapshot() {
            "Presence is unavailable."
        } else {
            "No matching friends."
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(social_input(&self.social.search, "Search friends"))
            .child(self.presence_filters(cx))
            .when(rows.is_empty(), |body| {
                body.child(div().text_sm().child(hint))
                    .when(empty, |body| {
                        body.child(button("social-empty-add", "Add Friend", false).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.select_social(Section::AddFriend, window, cx)
                            }),
                        ))
                    })
                    .when(!empty && !search.is_empty(), |body| {
                        body.child(
                            button("friends-clear-search", "Clear search", false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.social
                                        .search
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                    view.social
                                        .search
                                        .read(cx)
                                        .focus_handle(cx)
                                        .focus(window, cx);
                                    cx.notify();
                                }),
                            ),
                        )
                    })
            })
            .child(
                div()
                    .id("friends-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(rows),
            )
            .into_any_element()
    }

    fn friend_requests(&self, cx: &mut Context<Self>) -> AnyElement {
        let direction = self.social.request_direction;
        let mut contacts: Vec<_> = self
            .social
            .directory
            .contacts
            .iter()
            .filter(|contact| contact.relationship == direction)
            .collect();
        contacts.sort_by_key(|contact| Some(contact.request_id) != self.social.selected_request);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div().flex().gap(px(6.)).children(
                    [
                        ("Incoming", Relationship::Incoming),
                        ("Outgoing", Relationship::Outgoing),
                    ]
                    .into_iter()
                    .map(|(label, kind)| {
                        button(label, label, false)
                            .bg(rgb(if direction == kind {
                                0x202020
                            } else {
                                0x12141a
                            }))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.social.request_direction = kind;
                                view.social.selected_request = None;
                                cx.notify();
                            }))
                    }),
                ),
            )
            .when(contacts.is_empty(), |pane| {
                pane.child(div().text_sm().text_color(rgb(MUTED)).child("No requests."))
            })
            .child(
                div()
                    .id(if direction == Relationship::Incoming {
                        "incoming-list"
                    } else {
                        "outgoing-list"
                    })
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(
                        contacts
                            .into_iter()
                            .map(|contact| self.friend_row(contact, cx)),
                    ),
            )
            .into_any_element()
    }

    fn add_friend(&self, cx: &mut Context<Self>) -> AnyElement {
        let directory = &self.social.directory;
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(social_input(&self.social.target, "Friend's username"))
            .child(
                button("social-send", "Send request", directory.mutating).on_click(
                    cx.listener(|view, _, window, cx| view.send_friend_request(window, cx)),
                ),
            )
            .children(directory.request_to_show.map(|(id, direction)| {
                button("social-view-requests", "View requests", false).on_click(cx.listener(
                    move |view, _, window, cx| {
                        view.social.request_direction = direction;
                        view.social.selected_request = Some(id);
                        view.select_social(Section::Requests, window, cx);
                    },
                ))
            }))
            .into_any_element()
    }

    fn friend_row(&self, contact: &Contact, cx: &mut Context<Self>) -> AnyElement {
        let id = contact.request_id;
        let disabled = self.social.directory.mutating;
        let mut actions = div().flex().items_center().gap(px(4.));
        match contact.relationship {
            Relationship::Incoming => {
                actions = actions
                    .child(self.resolve_button(id, Resolution::Accept, "Accept", cx))
                    .child(self.resolve_button(id, Resolution::Decline, "Decline", cx));
            }
            Relationship::Outgoing => {
                actions = actions.child(self.resolve_button(id, Resolution::Cancel, "Cancel", cx))
            }
            Relationship::Friend if self.social.directory.confirm_removal == Some(id) => {
                actions = actions
                    .child(self.resolve_button(id, Resolution::Remove, "Confirm removal", cx))
                    .child(
                        button(format!("keep-{}", hex::encode(id)), "Keep", disabled).on_click(
                            cx.listener(|view, _, _, cx| {
                                view.social.directory.confirm_removal = None;
                                cx.notify();
                            }),
                        ),
                    );
            }
            Relationship::Friend => {
                let username = contact.username.clone();
                actions =
                    actions
                        .child(
                            button(format!("remove-{}", hex::encode(id)), "Remove", disabled)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.social.directory.confirm_removal = Some(id);
                                    cx.notify();
                                })),
                        )
                        .child(
                            button(format!("block-{}", hex::encode(id)), "Block", disabled)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.confirm_block(&username, window, cx);
                                })),
                        );
            }
            _ => {}
        }
        div()
            .min_h(px(40.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.))
            .px(px(8.))
            .rounded(px(8.))
            .bg(rgb(if self.social.selected_request == Some(id) {
                0x2b313a
            } else {
                0x202020
            }))
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .truncate()
                            .child(format!("@{}", contact.username)),
                    )
                    .when(contact.relationship == Relationship::Friend, |row| {
                        row.child(self.social.presence.status_label(&contact.username))
                    }),
            )
            .child(actions.flex_shrink_0())
            .into_any_element()
    }

    fn resolve_button(
        &self,
        id: [u8; 16],
        action: Resolution,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Button {
        button(
            format!("{label}-{}", hex::encode(id)),
            label,
            self.social.directory.mutating,
        )
        .on_click(cx.listener(move |view, _, window, cx| {
            view.perform_social(
                SocialAction::Resolve {
                    request_id: id,
                    action,
                },
                window,
                cx,
            )
        }))
    }
}

fn social_input(input: &Entity<InputState>, label: &'static str) -> impl IntoElement {
    Input::new(input)
        .aria_label(label)
        .appearance(false)
        .bg(rgb(0x202020))
        .rounded(px(8.))
        .w_full()
        .px(px(10.))
}

fn button(id: impl Into<gpui_kit::ElementId>, label: &'static str, disabled: bool) -> Button {
    Button::new(id)
        .accessibility_label(label)
        .disabled(disabled)
        .px(px(7.))
        .h(px(29.))
        .rounded(px(7.))
        .text_sm()
        .text_color(rgb(TEXT))
        .hover(|button| button.bg(rgb(0x2a2a2a)))
        .focus_visible(|button| button.border_1().border_color(rgb(AMBER)))
        .child(label)
}

fn relationship_notice(state: Relationship, send: bool) -> &'static str {
    match state {
        Relationship::Incoming => "This person already sent you a request.",
        Relationship::Outgoing => "Friend request sent.",
        Relationship::Friend if send => "You're already friends.",
        Relationship::Friend => "You're now friends.",
        Relationship::Declined => "Request declined.",
        Relationship::Canceled => "Request canceled.",
        Relationship::Removed => "Friend removed.",
    }
}

fn social_error(error: SocialError) -> &'static str {
    match error {
        SocialError::InvalidUsername => "Enter a valid @username.",
        SocialError::OwnUsername => "Enter someone else's @username.",
        SocialError::Unavailable => "That account or request is unavailable.",
        SocialError::DirectoryFull => "Your Friends directory is full.",
        SocialError::InvalidAction => "That action no longer applies.",
    }
}
