use super::*;
use tokio::sync::watch;
use vox_protocol::{
    PresenceSnapshot,
    presence::{PresenceMode, PublicPresence},
};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Filter {
    #[default]
    All,
    Online,
    Offline,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Online => "Online",
            Self::Offline => "Offline",
        }
    }

    fn includes(self, status: Option<PublicPresence>) -> bool {
        match self {
            Self::All => true,
            Self::Online => matches!(
                status,
                Some(PublicPresence::Online | PublicPresence::Away | PublicPresence::DoNotDisturb)
            ),
            Self::Offline => status == Some(PublicPresence::Offline),
        }
    }
}

#[derive(Default)]
pub(super) struct PresenceView {
    snapshot: Option<PresenceSnapshot>,
    listener: Option<gpui_kit::Task<()>>,
    filter: Filter,
    menu_open: bool,
    updating: bool,
    error: bool,
}

impl PresenceView {
    fn status(&self, username: &str) -> Option<PublicPresence> {
        self.snapshot
            .as_ref()?
            .friends
            .iter()
            .find(|friend| friend.username == username)
            .map(|friend| friend.status)
    }

    pub(super) fn includes(&self, username: &str) -> bool {
        self.filter.includes(self.status(username))
    }

    pub(super) fn filter_needs_snapshot(&self) -> bool {
        self.filter != Filter::All && self.snapshot.is_none()
    }

    pub(super) fn filter_label(&self) -> &'static str {
        self.filter.label()
    }

    pub(super) fn available(&self) -> bool {
        self.snapshot.is_some()
    }

    pub(super) fn is_active(&self, username: &str) -> bool {
        Filter::Online.includes(self.status(username))
    }

    pub(super) fn status_color(&self, username: &str) -> Option<u32> {
        Some(match self.status(username)? {
            PublicPresence::Online => 0x22c55e,
            PublicPresence::Away => 0xf59e0b,
            PublicPresence::DoNotDisturb => 0xdc2626,
            PublicPresence::Offline => 0x888888,
        })
    }

    pub(super) fn status_label(&self, username: &str) -> impl IntoElement {
        let label = match self.status(username) {
            Some(PublicPresence::Online) => "Online",
            Some(PublicPresence::Away) => "Away",
            Some(PublicPresence::DoNotDisturb) => "Do not disturb",
            Some(PublicPresence::Offline) => "Offline",
            None => "Status unavailable",
        };
        div()
            .flex()
            .items_center()
            .gap(px(5.))
            .text_size(px(11.))
            .text_color(rgb(MUTED))
            .child(label)
    }
}

impl AuthView {
    pub(in crate::auth_ui) fn listen_presence(
        &mut self,
        mut updates: watch::Receiver<Option<PresenceSnapshot>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.social.presence.listener = Some(cx.spawn_in(window, async move |view, cx| {
            while updates.changed().await.is_ok() {
                let snapshot = updates.borrow_and_update().clone();
                if view
                    .update_in(cx, |view, window, cx| {
                        let presence = &mut view.social.presence;
                        let connection_changed = presence.snapshot.is_some() != snapshot.is_some();
                        presence.snapshot = snapshot;
                        if presence.snapshot.is_none() {
                            presence.menu_open = false;
                        }
                        if connection_changed {
                            if presence.snapshot.is_none() {
                                view.hide_direct_history();
                                view.hide_group_history();
                                view.social.clear_previews();
                            } else {
                                view.refresh_direct(window, cx);
                                view.refresh_groups(window, cx);
                            }
                            view.refresh_friends(window, cx);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(super) fn presence_filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.social.presence.filter;
        div().flex().gap(px(4.)).children(
            [Filter::All, Filter::Online, Filter::Offline]
                .into_iter()
                .map(|filter| {
                    button(filter.label(), filter.label(), false)
                        .h(px(32.))
                        .w(px(if filter == Filter::All { 48. } else { 66. }))
                        .when(filter == selected, |button| {
                            button
                                .bg(rgb(0x12141a))
                                .border_1()
                                .border_color(rgb(0x2b313a))
                        })
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.social.presence.filter = filter;
                            cx.notify();
                        }))
                }),
        )
    }

    pub(super) fn presence_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let presence = &self.social.presence;
        let mode = presence.snapshot.as_ref().map(|snapshot| snapshot.mode);
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .pb(px(5.))
            .child(
                button(
                    "presence-menu",
                    mode.map_or("Status unavailable", mode_label),
                    mode.is_none() || presence.updating,
                )
                .on_click(cx.listener(|view, _, _, cx| {
                    let presence = &mut view.social.presence;
                    presence.menu_open = !presence.menu_open;
                    presence.error = false;
                    cx.notify();
                })),
            )
            .when(presence.menu_open, |menu| {
                menu.children(
                    [
                        PresenceMode::Online,
                        PresenceMode::Away,
                        PresenceMode::DoNotDisturb,
                        PresenceMode::Invisible,
                    ]
                    .into_iter()
                    .map(|choice| {
                        let label = mode_label(choice);
                        button(
                            ("presence-mode", choice as u32),
                            label,
                            Some(choice) == mode || presence.updating,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| view.set_my_presence(choice, window, cx),
                        ))
                    }),
                )
            })
            .when(presence.error, |menu| {
                menu.child(
                    div()
                        .px(px(5.))
                        .text_sm()
                        .text_color(rgb(ERROR))
                        .child("Status update failed."),
                )
            })
    }

    fn set_my_presence(&mut self, mode: PresenceMode, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        if self.social.presence.updating || self.social.presence.snapshot.is_none() {
            return;
        }
        self.social.presence.updating = true;
        self.social.presence.error = false;
        let generation = self.social.generation;
        let client = self.client.clone();
        let token = session.token.clone();
        let task = self
            .runtime
            .spawn(async move { client.set_presence_mode(&token, mode).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, _, cx| {
                if generation != view.social.generation {
                    return;
                }
                let presence = &mut view.social.presence;
                presence.updating = false;
                presence.error = !matches!(result, Ok(Ok(())));
                if !presence.error {
                    presence.menu_open = false;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn mode_label(mode: PresenceMode) -> &'static str {
    match mode {
        PresenceMode::Online => "Online",
        PresenceMode::Away => "Away",
        PresenceMode::DoNotDisturb => "Do not disturb",
        PresenceMode::Invisible => "Invisible",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_includes_active_modes_and_offline_requires_a_server_status() {
        for mode in [
            PublicPresence::Online,
            PublicPresence::Away,
            PublicPresence::DoNotDisturb,
        ] {
            assert!(Filter::Online.includes(Some(mode)));
            assert!(!Filter::Offline.includes(Some(mode)));
        }
        assert!(Filter::Offline.includes(Some(PublicPresence::Offline)));
        assert!(!Filter::Online.includes(Some(PublicPresence::Offline)));
        assert!(Filter::All.includes(None));
        assert!(!Filter::Offline.includes(None));
        assert!(!Filter::Online.includes(None));
    }
}
