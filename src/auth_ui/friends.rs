use super::*;
use crate::auth_net::Attachment;
use gpui_kit::base::Button;
use gpui_kit::component::text::{MarkdownExtensions, TextView};
use std::{collections::HashMap, sync::Arc};
#[cfg(feature = "webrtc")]
mod calls;
mod community;
mod direct;
mod dm_notifications;
mod groups;
mod presence;
mod privacy;
use presence::PresenceView;
use rand::{TryRng, rngs::SysRng};
use vox_protocol::direct::AttachmentScope;
use vox_protocol::social::{
    Contact, Relationship, Resolution, SocialAction, SocialError, SocialResult,
};

const SURFACE: u32 = 0x0a0a0a;
const PANEL: u32 = 0x141414;
const LINE: u32 = 0x2a2a2a;

const HISTORY_PAGE_SIZE: usize = 100;

fn history_page(len: usize, page: usize) -> std::ops::Range<usize> {
    let end = len.saturating_sub(page.saturating_mul(HISTORY_PAGE_SIZE));
    end.saturating_sub(HISTORY_PAGE_SIZE)..end
}

fn chat_markdown(id: (&'static str, usize), text: &str) -> TextView {
    TextView::markdown(id, text.to_owned())
        .markdown_extensions(MarkdownExtensions::default().raw_html(false))
        .inline_code_style(gpui_kit::StyleRefinement::default().bg(rgb(FIELD)))
        .scrollable(false)
        .image_source(|_| gpui_kit::ImageSource::Custom(std::sync::Arc::new(|_, _| None)))
        .link(|link, _| {
            (link.url.starts_with("https://") || link.url.starts_with("http://"))
                .then(|| link.clone())
        })
}

impl AuthView {
    #[cfg(not(feature = "webrtc"))]
    fn call_panel(&self, _: &mut Context<Self>) -> Option<AnyElement> {
        None
    }

    fn chat_message(
        &self,
        index: usize,
        text: &str,
        scope: AttachmentScope,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(file) = Attachment::from_message(text) else {
            let id = match scope {
                AttachmentScope::Direct(_) => "direct-message",
                AttachmentScope::Group(_) => "group-message",
            };
            let text = if text.starts_with('\0') {
                "Unsupported message"
            } else {
                text
            };
            return chat_markdown((id, index), text).into_any_element();
        };
        let message = text.to_owned();
        let preview = (self.social.preview_scope == Some(scope))
            .then(|| {
                self.social
                    .previews
                    .get(&file.object)
                    .and_then(|preview| preview.image.as_ref())
            })
            .flatten();
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(preview.map(|preview| {
                gpui_kit::img(preview.clone())
                    .w(px(320.))
                    .max_w_full()
                    .h(px(160.))
                    .object_fit(gpui_kit::ObjectFit::Contain)
            }))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div()
                            .truncate()
                            .child(format!("{} · {} bytes", file.name, file.size)),
                    )
                    .child(
                        button(("download-file", index), "Save file", false).on_click(cx.listener(
                            move |view, _, window, cx| {
                                if let Some(file) = Attachment::from_message(&message) {
                                    view.save_chat_file(scope, file, window, cx);
                                }
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    fn refresh_chat_previews(
        &mut self,
        scope: AttachmentScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let history = match scope {
            AttachmentScope::Direct(id) if self.social.section == Section::ChatRequests => {
                self.direct_history(id)
            }
            AttachmentScope::Group(id) if self.social.section == Section::Groups => {
                self.group_history(id)
            }
            _ => return,
        };
        let Some(history) = history else {
            if self.social.preview_scope == Some(scope) {
                self.social.clear_previews();
            }
            return;
        };
        let files: Vec<_> = history
            .iter()
            .rev()
            .filter_map(|message| Attachment::from_message(&message.text))
            .filter(Attachment::is_image)
            .take(16)
            .collect();
        if self.social.preview_scope != Some(scope) {
            self.social.clear_previews();
            self.social.preview_scope = Some(scope);
        }
        self.social
            .previews
            .retain(|id, _| files.iter().any(|file| file.object == *id));
        let files: Vec<_> = files
            .into_iter()
            .filter(|file| {
                let item = self.social.previews.entry(file.object).or_default();
                if item.pending
                    || item
                        .checked_at
                        .is_some_and(|check| check.elapsed() < Duration::from_secs(12))
                {
                    return false;
                }
                item.pending = true;
                true
            })
            .collect();
        if files.is_empty() {
            return;
        }
        let revision = self.social.preview_revision;
        let client = self.client.clone();
        let owner = session.username.clone();
        let token = zeroize::Zeroizing::new(session.token.clone());
        let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
        let task = self.runtime.spawn(async move {
            for file in files {
                if sender.is_closed() {
                    break;
                }
                let thumbnail = client
                    .attachment_thumbnail(&owner, &token, scope, &file)
                    .await
                    .ok();
                if sender.send((file.object, thumbnail)).await.is_err() {
                    break;
                }
            }
        });
        cx.spawn_in(window, async move |view, cx| {
            while let Some((id, thumbnail)) = receiver.recv().await {
                let current = view
                    .update_in(cx, |view, _, cx| {
                        if view.social.preview_revision != revision {
                            return false;
                        }
                        if let Some(preview) = view.social.previews.get_mut(&id) {
                            preview.pending = false;
                            preview.checked_at = Some(Instant::now());
                            preview.image = thumbnail.map(|image| {
                                Arc::new(gpui_kit::RenderImage::new([image::Frame::new(image)]))
                            });
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    break;
                }
            }
            task.abort();
        })
        .detach();
    }

    fn pick_chat_file(
        &mut self,
        scope: AttachmentScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a file up to 8 MiB".into()),
        });
        let generation = self.social.generation;
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(paths))) = result.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation == generation {
                    match scope {
                        AttachmentScope::Direct(id) => view.send_direct_file(id, path, window, cx),
                        AttachmentScope::Group(id) => view.send_group_file(id, path, window, cx),
                    }
                }
            });
        })
        .detach();
    }

    fn save_chat_file(
        &mut self,
        scope: AttachmentScope,
        file: Attachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let token = session.token.clone();
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        let generation = self.social.generation;
        let result = cx.prompt_for_new_path(std::path::Path::new(""), Some(&file.name));
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(path))) = result.await else {
                return;
            };
            let saved = runtime
                .spawn(async move {
                    client
                        .download_attachment(&token, scope, &file, &path)
                        .await
                })
                .await;
            let notice = if matches!(saved, Ok(Ok(()))) {
                "File saved."
            } else {
                "Couldn't save the file. Check access and choose a new destination."
            };
            let _ = view.update_in(cx, |view, _, cx| {
                if view.social.generation == generation {
                    match scope {
                        AttachmentScope::Direct(id) => view.direct_file_notice(id, notice),
                        AttachmentScope::Group(id) => view.group_file_notice(id, notice),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

const HOME: &[u8] = include_bytes!("../../assets/friends/home.svg");
const FRIENDS: &[u8] = include_bytes!("../../assets/friends/friends.svg");
const REQUESTS: &[u8] = include_bytes!("../../assets/friends/requests.svg");
const ADD: &[u8] = include_bytes!("../../assets/friends/add.svg");
const SEARCH: &[u8] = include_bytes!("../../assets/friends/search.svg");
const SETTINGS: &[u8] = include_bytes!("../../assets/friends/settings.svg");
const MINIMIZE: &[u8] = include_bytes!("../../assets/friends/minimize.svg");
const MAXIMIZE: &[u8] = include_bytes!("../../assets/friends/maximize.svg");
const CLOSE: &[u8] = include_bytes!("../../assets/friends/close.svg");
const MORE: &[u8] = include_bytes!("../../assets/friends/more.svg");
const MESSAGE: &[u8] = include_bytes!("../../assets/friends/message.svg");

const ROW_HEIGHT: f32 = 32.;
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
    Groups,
}

impl Section {
    const HOME_TABS: [Self; 4] = [
        Self::Friends,
        Self::Requests,
        Self::AddFriend,
        Self::Privacy,
    ];

    fn icon(self) -> Option<&'static [u8]> {
        match self {
            Self::Friends => Some(FRIENDS),
            Self::Requests => Some(REQUESTS),
            Self::AddFriend => Some(ADD),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Friends => "Friends",
            Self::Requests => "Requests",
            Self::AddFriend => "Add Friend",
            Self::Privacy => "Privacy",
            Self::Communities => "Communities",
            Self::ChatRequests => "Chat Requests",
            Self::Groups => "Group Chats",
        }
    }

    fn top(self) -> f32 {
        self as u8 as f32 * (ROW_HEIGHT + ROW_GAP)
    }
}

#[derive(Default)]
struct Directory {
    contacts: Vec<Contact>,
    loaded: bool,
    offline: bool,
    refreshing: bool,
    refresh_queued: bool,
    last_refresh: Option<Instant>,
    mutating: bool,
    pending_send: Option<(String, [u8; 16])>,
    notice: Option<&'static str>,
    request_to_show: Option<Contact>,
    confirm_removal: Option<[u8; 16]>,
    open_actions: Option<[u8; 16]>,
}

#[derive(Default)]
struct Preview {
    image: Option<Arc<gpui_kit::RenderImage>>,
    checked_at: Option<Instant>,
    pending: bool,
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
    groups: groups::GroupPanel,
    preview_scope: Option<AttachmentScope>,
    preview_revision: u64,
    previews: HashMap<[u8; 16], Preview>,
    #[cfg(feature = "webrtc")]
    calls: calls::Calls,
}

impl SocialView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        Self {
            target: cx.new(|cx| InputState::new(window, cx).placeholder("Username")),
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
            groups: groups::GroupPanel::new(window, cx),
            preview_scope: None,
            preview_revision: 0,
            previews: HashMap::new(),
            #[cfg(feature = "webrtc")]
            calls: calls::Calls::default(),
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
        self.groups.reset(window, cx);
        self.clear_previews();
        #[cfg(feature = "webrtc")]
        {
            self.calls = calls::Calls::default();
        }
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.target
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn clear_previews(&mut self) {
        self.preview_scope = None;
        self.preview_revision += 1;
        self.previews.clear();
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
            self.social.clear_previews();
            self.social.directory.notice = None;
            self.social.directory.request_to_show = None;
            self.social.directory.confirm_removal = None;
            self.social.directory.open_actions = None;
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
            if section == Section::Groups {
                self.refresh_groups(window, cx);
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
            match self.social.section {
                Section::ChatRequests => self.refresh_direct(window, cx),
                Section::Groups => self.refresh_groups(window, cx),
                _ => {}
            }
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
                        directory.loaded = true;
                    }
                    directory.offline = offline;
                } else {
                    directory.offline = true;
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
            || self.social.directory.offline
            || self.social.directory.request_to_show.is_some()
        {
            return;
        }
        let username = self.social.target.read(cx).value().trim().to_owned();
        if username.trim_start_matches('@').is_empty() {
            return;
        }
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
        if directory.mutating || directory.offline {
            return;
        }
        directory.mutating = true;
        directory.notice = None;
        directory.request_to_show = None;
        directory.confirm_removal = None;
        directory.open_actions = None;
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
                            .then(|| contact.clone());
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
        let wide = window.viewport_size().width >= px(1010.);
        let sidebar = div()
            .w(px(if wide { 240. } else { 176. }))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .pt(px(4.))
            .px(px(4.))
            .rounded_t(px(12.))
            .bg(rgb(PANEL))
            .child(
                button("find-chat", "Find or start a chat", false)
                    .h(px(32.))
                    .w_full()
                    .bg(rgb(0x1b1e24))
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.open_chat_request(None, window, cx);
                    })),
            )
            .child(
                div()
                    .mt(px(12.))
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(ROW_GAP))
                    .when(Section::HOME_TABS.contains(&section), |nav| {
                        nav.child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .top(px(top))
                                .h(px(ROW_HEIGHT))
                                .rounded(px(8.))
                                .bg(rgb(SURFACE)),
                        )
                    })
                    .children(Section::HOME_TABS.into_iter().map(|tab| {
                        let count = match tab {
                            Section::Requests => directory
                                .contacts
                                .iter()
                                .filter(|contact| contact.relationship == Relationship::Incoming)
                                .count(),
                            _ => 0,
                        };
                        Button::new(tab.label())
                            .accessibility_label(tab.label())
                            .h(px(ROW_HEIGHT))
                            .w_full()
                            .px(px(8.))
                            .rounded(px(8.))
                            .text_size(px(12.))
                            .text_color(rgb(TEXT))
                            .focus_visible(|button| button.border_1().border_color(rgb(AMBER)))
                            .child(
                                div()
                                    .flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(tab.label())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .when(count > 0, |row| row.child(count.to_string()))
                                            .children(
                                                tab.icon().map(|bytes| icon(bytes, 16., TEXT)),
                                            ),
                                    ),
                            )
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.select_social(tab, window, cx);
                            }))
                    })),
            )
            .child(div().mx(px(6.)).my(px(12.)).h(px(1.)).bg(rgb(LINE)))
            .child(
                div()
                    .id("sidebar-chats")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(ROW_GAP))
                    .children([Section::ChatRequests, Section::Groups].map(|tab| {
                        button(tab.label(), tab.label(), false)
                            .when(section == tab, |row| row.bg(rgb(SURFACE)))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.select_social(tab, window, cx);
                            }))
                    }))
                    .children(self.direct_sidebar(cx))
                    .children(self.groups_sidebar(cx)),
            )
            .child(
                div()
                    .mb(px(8.))
                    .p(px(8.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(rgb(LINE))
                    .bg(rgb(0x1c1c1c))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(avatar(&session.username, 24., None))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(format!("@{}", session.username)),
                            )
                            .child(
                                icon_button("social-settings", "Settings", SETTINGS, self.busy)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        if let Screen::Friends(session) = &view.screen {
                                            view.switch(
                                                Screen::AccountSettings(session.clone()),
                                                window,
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    )
                    .child(self.presence_controls(cx))
                    .child(
                        button("social-sign-out", "Sign out", self.busy)
                            .on_click(cx.listener(|view, _, window, cx| view.sign_out(window, cx))),
                    ),
            );
        let body = match section {
            Section::Friends => self.friends_directory(cx),
            Section::Requests => self.friend_requests(cx),
            Section::AddFriend => self.add_friend(cx),
            Section::Privacy => self.privacy_panel(cx),
            Section::Communities => self.community_panel(&session.username, cx),
            Section::ChatRequests => self.direct_panel(cx),
            Section::Groups => self.groups_panel(&session.username, cx),
        };
        let social_page = matches!(
            section,
            Section::Friends | Section::Requests | Section::AddFriend
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family("Inter")
            .text_size(px(12.))
            .child(
                div()
                    .h(px(26.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(
                        icon_button("vox-minimize", "Minimize", MINIMIZE, false)
                            .on_click(|_, window, _| window.minimize_window()),
                    )
                    .child(
                        icon_button("vox-maximize", "Maximize or restore", MAXIMIZE, false)
                            .on_click(|_, window, _| window.zoom_window()),
                    )
                    .child(
                        icon_button("vox-close", "Close", CLOSE, false)
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w(px(51.))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                icon_button("vox-home", "Home", HOME, false)
                                    .size(px(32.))
                                    .bg(rgb(0x020617))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.select_social(Section::Friends, window, cx);
                                    })),
                            )
                            .child(div().w(px(24.)).h(px(1.)).bg(rgb(LINE)))
                            .child(
                                button("community-rail", "", false)
                                    .accessibility_label("Communities")
                                    .w_full()
                                    .px_0()
                                    .text_xs()
                                    .when(section == Section::Communities, |row| row.bg(rgb(PANEL)))
                                    .child(if self.social.community.unread_channels() > 0 {
                                        "◉"
                                    } else {
                                        "◎"
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.select_social(Section::Communities, window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("joined-communities")
                                    .min_h_0()
                                    .flex_1()
                                    .overflow_y_scroll()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(8.))
                                    .children(self.community_rail(cx)),
                            ),
                    )
                    .child(sidebar)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(24.))
                            .pr(px(8.))
                            .pb(px(8.))
                            .pl(px(if wide { 32. } else { 16. }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .pt(px(4.))
                                    .gap(px(14.))
                                    .child(
                                        div()
                                            .text_size(px(24.))
                                            .line_height(px(30.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(0xffffff))
                                            .child(section.label()),
                                    )
                                    .when(directory.offline && social_page, |body| {
                                        body.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.))
                                                .text_color(rgb(AMBER))
                                                .child(if directory.loaded {
                                                    "Disconnected · showing saved contacts"
                                                } else {
                                                    "Friends are unavailable"
                                                })
                                                .child(
                                                    button(
                                                        "friends-retry",
                                                        "Retry",
                                                        directory.refreshing,
                                                    )
                                                    .on_click(cx.listener(|view, _, window, cx| {
                                                        view.refresh_friends(window, cx)
                                                    })),
                                                ),
                                        )
                                    })
                                    .children(
                                        directory
                                            .notice
                                            .filter(|_| {
                                                social_page && section != Section::AddFriend
                                            })
                                            .map(|notice| {
                                                div().text_color(rgb(TEXT)).child(notice)
                                            }),
                                    )
                                    .children(self.community_voice_panel(cx))
                                    .children(self.call_panel(cx))
                                    .child(body),
                            )
                            .when(wide && social_page, |main| {
                                main.child(self.active_friends())
                            }),
                    ),
            )
            .into_any_element()
    }

    fn active_friends(&self) -> impl IntoElement {
        let presence = &self.social.presence;
        let active: Vec<_> = self
            .social
            .directory
            .contacts
            .iter()
            .filter(|contact| {
                contact.relationship == Relationship::Friend
                    && presence.is_active(&contact.username)
            })
            .collect();
        div()
            .id("active-friends")
            .w(px(256.))
            .flex_shrink_0()
            .p(px(12.))
            .rounded(px(12.))
            .bg(rgb(PANEL))
            .flex()
            .flex_col()
            .gap(px(12.))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .child("Active Friends"),
                    )
                    .child(
                        div()
                            .rounded(px(8.))
                            .bg(rgb(0x202020))
                            .px(px(8.))
                            .py(px(3.))
                            .child(active.len().to_string()),
                    ),
            )
            .when(active.is_empty(), |pane| {
                pane.child(div().text_color(rgb(MUTED)).child(if presence.available() {
                    "No friends online."
                } else {
                    "Presence is unavailable."
                }))
            })
            .children(active.into_iter().map(|contact| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .p(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(SURFACE))
                    .child(avatar(
                        &contact.username,
                        24.,
                        presence.status_color(&contact.username),
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .child(div().truncate().child(format!("@{}", contact.username)))
                            .child(presence.status_label(&contact.username)),
                    )
            }))
    }

    fn friends_directory(&self, cx: &mut Context<Self>) -> AnyElement {
        let search = self
            .social
            .search
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let directory = &self.social.directory;
        let presence = &self.social.presence;
        let mut contacts = directory
            .contacts
            .iter()
            .filter(|contact| contact.relationship == Relationship::Friend)
            .peekable();
        let empty = contacts.peek().is_none();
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

        let hint = if !directory.loaded {
            (!directory.offline).then_some("Loading friends…")
        } else if empty {
            Some("No friends yet.")
        } else if presence.filter_needs_snapshot() {
            Some("Presence is unavailable.")
        } else {
            Some("No matching friends.")
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(self.presence_filters(cx))
                    .child(
                        div().min_w_0().flex_1().child(
                            social_input(&self.social.search, "Search friends")
                                .prefix(icon(SEARCH, 14., MUTED)),
                        ),
                    ),
            )
            .child(div().text_color(rgb(MUTED)).child(format!(
                "{} friends · {}",
                presence.filter_label(),
                rows.len()
            )))
            .child(
                div()
                    .id("friends-list")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .rounded(px(12.))
                    .bg(rgb(PANEL))
                    .p(px(8.))
                    .when(rows.is_empty(), |list| {
                        list.children(
                            hint.map(|hint| div().p(px(8.)).text_color(rgb(TEXT)).child(hint)),
                        )
                        .when(directory.loaded && empty, |list| {
                            list.child(button("social-empty-add", "Add Friend", false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.select_social(Section::AddFriend, window, cx);
                                }),
                            ))
                        })
                        .when(!empty && !search.is_empty(), |list| {
                            list.child(
                                button("friends-clear-search", "Clear search", false).on_click(
                                    cx.listener(|view, _, window, cx| {
                                        view.social.search.update(cx, |input, cx| {
                                            input.set_value("", window, cx)
                                        });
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
                    .children(rows),
            )
            .into_any_element()
    }

    fn friend_requests(&self, cx: &mut Context<Self>) -> AnyElement {
        let directory = &self.social.directory;
        if !directory.loaded {
            return div()
                .text_color(rgb(MUTED))
                .when(!directory.offline, |pane| pane.child("Loading requests…"))
                .into_any_element();
        }
        let groups = if self.social.selected_request.is_some()
            && self.social.request_direction == Relationship::Outgoing
        {
            [
                ("Outgoing", Relationship::Outgoing),
                ("Incoming", Relationship::Incoming),
            ]
        } else {
            [
                ("Incoming", Relationship::Incoming),
                ("Outgoing", Relationship::Outgoing),
            ]
        };
        div()
            .id("friend-requests")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(20.))
            .children(groups.into_iter().map(|(label, direction)| {
                let mut contacts: Vec<_> = directory
                    .contacts
                    .iter()
                    .filter(|contact| contact.relationship == direction)
                    .collect();
                contacts.sort_by_key(|contact| {
                    Some(contact.request_id) != self.social.selected_request
                });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().font_weight(FontWeight::MEDIUM).child(label))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .p(px(8.))
                            .rounded(px(12.))
                            .bg(rgb(PANEL))
                            .when(contacts.is_empty(), |group| {
                                group.child(div().p(px(8.)).text_color(rgb(MUTED)).child(
                                    match direction {
                                        Relationship::Incoming => "No incoming requests.",
                                        _ => "No outgoing requests.",
                                    },
                                ))
                            })
                            .children(
                                contacts
                                    .into_iter()
                                    .map(|contact| self.friend_row(contact, cx)),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn add_friend(&self, cx: &mut Context<Self>) -> AnyElement {
        let directory = &self.social.directory;
        let send_disabled = directory.offline
            || directory.mutating
            || self
                .social
                .target
                .read(cx)
                .value()
                .trim()
                .trim_start_matches('@')
                .is_empty();
        let card = if let Some(contact) = &directory.request_to_show {
            let id = contact.request_id;
            let direction = contact.relationship;
            let outgoing = direction == Relationship::Outgoing;
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().size(px(8.)).rounded_full().bg(rgb(if outgoing {
                            0x22c55e
                        } else {
                            AMBER
                        })))
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(if outgoing {
                                    "Request sent"
                                } else {
                                    "Incoming request"
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(avatar(&contact.username, 32., None))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("@{}", contact.username)),
                        )
                        .child(
                            button("social-view-requests", "View requests", false)
                                .h(px(32.))
                                .px(px(12.))
                                .bg(rgb(0x12141a))
                                .border_1()
                                .border_color(rgb(0x2b313a))
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.social.request_direction = direction;
                                    view.social.selected_request = Some(id);
                                    view.select_social(Section::Requests, window, cx);
                                })),
                        ),
                )
                .child(
                    button("social-send-another", "Add another friend", false).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.social.directory.request_to_show = None;
                            view.social.directory.notice = None;
                            view.social
                                .target
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            view.social
                                .target
                                .read(cx)
                                .focus_handle(cx)
                                .focus(window, cx);
                            cx.notify();
                        }),
                    ),
                )
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(div().font_weight(FontWeight::MEDIUM).child("Username"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div().flex_1().min_w_0().child(
                                social_input(&self.social.target, "Friend's username")
                                    .h(px(36.))
                                    .text_size(px(13.))
                                    .bg(rgb(0x12141a))
                                    .border_1()
                                    .border_color(rgb(0x2b313a))
                                    .prefix(div().text_size(px(14.)).child("@"))
                                    .disabled(directory.mutating),
                            ),
                        )
                        .child(
                            button(
                                "social-send",
                                if directory.mutating {
                                    "Sending…"
                                } else {
                                    "Send request"
                                },
                                send_disabled,
                            )
                            .flex_shrink_0()
                            .h(px(32.))
                            .px(px(12.))
                            .bg(rgb(0x12141a))
                            .border_1()
                            .border_color(rgb(0x2b313a))
                            .opacity(if send_disabled { 0.45 } else { 1. })
                            .on_click(cx.listener(
                                |view, _, window, cx| view.send_friend_request(window, cx),
                            )),
                        ),
                )
                .children(
                    directory
                        .notice
                        .map(|notice| div().text_color(rgb(TEXT)).child(notice)),
                )
        };
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                div()
                    .text_size(px(13.))
                    .child("Send a request using your friend’s Vox username."),
            )
            .child(card.p(px(16.)).rounded(px(12.)).bg(rgb(PANEL)))
            .into_any_element()
    }

    fn friend_row(&self, contact: &Contact, cx: &mut Context<Self>) -> AnyElement {
        let id = contact.request_id;
        let directory = &self.social.directory;
        let disabled = directory.mutating || directory.offline;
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
            Relationship::Friend if directory.open_actions == Some(id) => {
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
            Relationship::Friend => {
                let username = contact.username.clone();
                actions = actions
                    .child(
                        icon_button(
                            format!("chat-friend-{}", hex::encode(id)),
                            "Request a chat",
                            MESSAGE,
                            disabled,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.open_chat_request(Some(&username), window, cx);
                            },
                        )),
                    )
                    .child(
                        icon_button(
                            format!("more-friend-{}", hex::encode(id)),
                            "Friend actions",
                            MORE,
                            disabled,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.social.directory.open_actions = Some(id);
                            cx.notify();
                        })),
                    );
            }
            _ => {}
        }
        div()
            .min_h(px(48.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.))
            .px(px(8.))
            .rounded(px(8.))
            .when(self.social.selected_request == Some(id), |row| {
                row.bg(rgb(0x2b313a))
            })
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.))
                    .child(avatar(
                        &contact.username,
                        32.,
                        self.social.presence.status_color(&contact.username),
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .child(div().truncate().child(format!("@{}", contact.username)))
                            .when(contact.relationship == Relationship::Friend, |row| {
                                row.child(self.social.presence.status_label(&contact.username))
                            }),
                    ),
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
            self.social.directory.mutating || self.social.directory.offline,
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

fn avatar(username: &str, width: f32, status: Option<u32>) -> impl IntoElement {
    let initial = username
        .chars()
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().collect());
    div()
        .relative()
        .size(px(width))
        .flex_shrink_0()
        .rounded_full()
        .bg(rgb(0x2b313a))
        .flex()
        .items_center()
        .justify_center()
        .font_weight(FontWeight::MEDIUM)
        .child(initial)
        .children(status.map(|fill| {
            div()
                .absolute()
                .bottom_0()
                .right_0()
                .size(px(9.))
                .rounded_full()
                .border_1()
                .border_color(rgb(PANEL))
                .bg(rgb(fill))
        }))
}

fn icon_button(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    bytes: &'static [u8],
    disabled: bool,
) -> Button {
    Button::new(id)
        .accessibility_label(label)
        .disabled(disabled)
        .size(px(26.))
        .rounded(px(8.))
        .hover(|button| button.bg(rgb(LINE)))
        .focus_visible(|button| button.border_1().border_color(rgb(AMBER)))
        .child(icon(bytes, 16., TEXT))
}

pub(super) fn place_window(hwnd: HWND, scale: f32, show_friends: bool) {
    use windows::Win32::{
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        },
        UI::WindowsAndMessaging::{
            IsWindow, IsZoomed, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, ShowWindow,
        },
    };

    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        if IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetWindowRgn(hwnd, None, true);
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut client = RECT::default();
        let mut frame = RECT::default();
        if GetMonitorInfoW(monitor, &mut info).as_bool()
            && GetClientRect(hwnd, &mut client).is_ok()
            && GetWindowRect(hwnd, &mut frame).is_ok()
        {
            let work = info.rcWork;
            let (width, height) = if show_friends {
                (1152., 648.)
            } else {
                (480., 540.)
            };
            let width = ((width * scale).round() as i32 + frame.right - frame.left - client.right)
                .min(work.right - work.left);
            let height =
                ((height * scale).round() as i32 + frame.bottom - frame.top - client.bottom)
                    .min(work.bottom - work.top);
            let _ = SetWindowPos(
                hwnd,
                None,
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
    if !show_friends {
        clip_card(hwnd, scale);
    }
}

fn social_input(input: &Entity<InputState>, label: &'static str) -> Input {
    Input::new(input)
        .aria_label(label)
        .appearance(false)
        .bordered(false)
        .h(px(32.))
        .text_size(px(12.))
        .bg(rgb(0x1b1e24))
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
        .text_size(px(12.))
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
