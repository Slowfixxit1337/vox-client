use super::*;
use gpui_kit::component::input::{Textarea, TextareaState};
use std::collections::HashMap;
use vox_protocol::community::*;

#[derive(Default)]
struct State {
    memberships: Vec<Membership>,
    selected: Option<CommunityView>,
    channel: Option<ChannelId>,
    messages: Vec<ChannelMessage>,
    invites: Vec<Invite>,
    invite_preview: Option<(InviteCode, String)>,
    pending_create: Option<(String, [u8; 16])>,
    pending_post: Option<(ChannelId, String, Option<u64>, [u8; 16])>,
    reply_to: Option<u64>,
    editing: Option<u64>,
    problem: Option<&'static str>,
    busy: bool,
    posting: bool,
    queued_post: Option<CommunityAction>,
    queued_community: Option<CommunityId>,
    management: bool,
    filter: Option<CommunityAction>,
    queued: bool,
    inbox: Option<Vec<InboxEntry>>,
    opening_channel: Option<ChannelId>,
    confirm_delete: Option<(ChannelId, u64)>,
    confirm_member: Option<String>,
    confirm_transfer: Option<String>,
    unread_channels: usize,
    refreshing_badge: bool,
    badge_queued: bool,
    drafts: HashMap<ChannelId, String>,
    marks: Option<MessageMarks>,
}

pub(super) struct Communities {
    state: State,
    name: Entity<InputState>,
    invite: Entity<InputState>,
    draft: Entity<TextareaState>,
    query: Entity<InputState>,
    rules: Entity<InputState>,
    target: Entity<InputState>,
    _enter: Subscription,
    #[cfg(feature = "webrtc")]
    voice: Option<VoiceUi>,
    #[cfg(feature = "webrtc")]
    voice_revision: u64,
    #[cfg(feature = "webrtc")]
    audio_selection: crate::voice::AudioSelection,
}

#[cfg(feature = "webrtc")]
struct VoiceUi {
    room: [u8; 16],
    name: String,
    status: crate::auth_net::VoiceStatus,
    abort: tokio::task::AbortHandle,
    muted: tokio::sync::watch::Sender<bool>,
    selection: tokio::sync::watch::Sender<crate::voice::AudioSelection>,
    devices: crate::voice::AudioDevices,
    audio_open: bool,
}

#[cfg(feature = "webrtc")]
impl Drop for VoiceUi {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl Communities {
    pub(super) fn unread_channels(&self) -> usize {
        self.state.unread_channels
    }

    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        let draft = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a message")
                .rows(2)
                .submit_on_enter(true)
        });
        let enter = cx.subscribe_in(&draft, window, |view, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                view.publish_community_message(window, cx);
            }
        });
        Self {
            state: State::default(),
            name: cx.new(|cx| InputState::new(window, cx).placeholder("Name")),
            invite: cx.new(|cx| InputState::new(window, cx).placeholder("Invite or channel link")),
            draft,
            query: cx.new(|cx| InputState::new(window, cx).placeholder("Search this channel")),
            rules: cx.new(|cx| InputState::new(window, cx).placeholder("Community rules")),
            target: cx.new(|cx| InputState::new(window, cx).placeholder("Member's @username")),
            _enter: enter,
            #[cfg(feature = "webrtc")]
            voice: None,
            #[cfg(feature = "webrtc")]
            voice_revision: 0,
            #[cfg(feature = "webrtc")]
            audio_selection: Default::default(),
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.state = State::default();
        #[cfg(feature = "webrtc")]
        {
            self.voice = None;
            self.voice_revision += 1;
            self.audio_selection = Default::default();
        }
        for field in [
            &self.name,
            &self.invite,
            &self.query,
            &self.rules,
            &self.target,
        ] {
            field.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.draft
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}

fn switch_channel(
    state: &mut State,
    input: &Entity<TextareaState>,
    channel: Option<ChannelId>,
    window: &mut Window,
    cx: &mut Context<AuthView>,
) {
    if state.channel == channel {
        return;
    }
    if let Some(previous) = state.channel
        && state.editing.is_none()
    {
        let text = input.read(cx).value().to_string();
        if text.is_empty() {
            state.drafts.remove(&previous);
        } else {
            state.drafts.insert(previous, text);
        }
    }
    state.channel = channel;
    state.messages.clear();
    state.filter = None;
    state.reply_to = None;
    state.editing = None;
    state.confirm_delete = None;
    state.marks = None;
    let text = channel
        .and_then(|id| state.drafts.get(&id))
        .cloned()
        .unwrap_or_default();
    input.update(cx, |field, cx| field.set_value(text, window, cx));
}

impl AuthView {
    #[cfg(feature = "webrtc")]
    pub(super) fn join_community_voice(
        &mut self,
        channel: ChannelId,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::auth_net::{VoiceStatus, VoiceTarget};
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let owner = session.username.clone();
        let token = zeroize::Zeroizing::new(session.token.clone());
        let target = if self.social.calls.active == Some(channel) {
            VoiceTarget::Call(channel)
        } else {
            VoiceTarget::Channel(channel)
        };
        let community = &mut self.social.community;
        community.voice = None;
        community.state.problem = None;
        community.voice_revision += 1;
        let revision = community.voice_revision;
        let client = self.client.clone();
        let (status, mut updates) = tokio::sync::watch::channel(VoiceStatus::Connecting);
        let (muted, mute_updates) = tokio::sync::watch::channel(false);
        let (selection, selection_updates) =
            tokio::sync::watch::channel(community.audio_selection.clone());
        let (audio_status, mut audio_updates) =
            tokio::sync::watch::channel(crate::voice::AudioDevices::default());
        let mut task = self.runtime.spawn(async move {
            client
                .run_voice(
                    &owner,
                    &token,
                    target,
                    status,
                    mute_updates,
                    selection_updates,
                    audio_status,
                )
                .await
        });
        community.voice = Some(VoiceUi {
            room: channel,
            name,
            status: VoiceStatus::Connecting,
            abort: task.abort_handle(),
            muted,
            selection,
            devices: Default::default(),
            audio_open: false,
        });
        cx.spawn_in(window, async move |view, cx| {
            loop {
                tokio::select! {
                    biased;
                    result = &mut task => {
                        let _ = view.update_in(cx, |view, _, cx| {
                            let community = &mut view.social.community;
                            if community.voice_revision == revision {
                                community.voice = None;
                                if !matches!(result, Ok(Ok(()))) {
                                    community.state.problem = Some("Voice disconnected. Check channel access and verify the devices of the other participants.");
                                }
                                cx.notify();
                            }
                        });
                        break;
                    }
                    Ok(()) = audio_updates.changed() => {
                        let devices = audio_updates.borrow_and_update().clone();
                        let _ = view.update_in(cx, |view, _, cx| {
                            let community = &mut view.social.community;
                            if community.voice_revision == revision && let Some(voice) = &mut community.voice {
                                community.audio_selection = devices.selected.clone();
                                voice.devices = devices;
                                cx.notify();
                            }
                        });
                    }
                    Ok(()) = updates.changed() => {
                        let next = *updates.borrow_and_update();
                        let _ = view.update_in(cx, |view, _, cx| {
                            let community = &mut view.social.community;
                            if community.voice_revision == revision && let Some(voice) = &mut community.voice {
                                voice.status = next;
                                cx.notify();
                            }
                        });
                    }
                }
            }
        }).detach();
        cx.notify();
    }

    #[cfg(feature = "webrtc")]
    pub(super) fn stop_voice_room(&mut self, room: [u8; 16], cx: &mut Context<Self>) {
        let community = &mut self.social.community;
        if community
            .voice
            .as_ref()
            .is_some_and(|voice| voice.room == room)
        {
            community.voice_revision += 1;
            community.voice = None;
            cx.notify();
        }
    }

    pub(super) fn community_voice_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        #[cfg(feature = "webrtc")]
        {
            use crate::auth_net::VoiceStatus;
            let voice = self.social.community.voice.as_ref()?;
            let room = voice.room;
            let direct = self.social.calls.active == Some(room);
            let status = match voice.status {
                VoiceStatus::Connecting => "Connecting",
                VoiceStatus::WaitingForKeys => "Securing audio",
                VoiceStatus::Connected { .. } => "Connected",
                VoiceStatus::Reconnecting => "Reconnecting",
            };
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(voice.devices.error)
                    .when(voice.audio_open, |panel| {
                        panel
                            .child(self.voice_device_choices(voice, true, cx))
                            .child(self.voice_device_choices(voice, false, cx))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(format!("{} · {}", voice.name, status))
                            .child(
                                button("voice-audio-devices", "Audio devices", false).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        if let Some(voice) = &mut view.social.community.voice {
                                            voice.audio_open = !voice.audio_open;
                                            cx.notify();
                                        }
                                    }),
                                ),
                            )
                            .child(
                                button(
                                    "mute-community-voice",
                                    if *voice.muted.borrow() {
                                        "Unmute"
                                    } else {
                                        "Mute"
                                    },
                                    false,
                                )
                                .on_click(cx.listener(
                                    |view, _, _, cx| {
                                        if let Some(voice) = &view.social.community.voice {
                                            let muted = *voice.muted.borrow();
                                            voice.muted.send_replace(!muted);
                                            cx.notify();
                                        }
                                    },
                                )),
                            )
                            .child(
                                button(
                                    "leave-community-voice",
                                    if direct { "End call" } else { "Leave voice" },
                                    direct && self.social.calls.busy,
                                )
                                .on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        view.stop_voice_room(room, cx);
                                        if direct {
                                            view.call_action(
                                                vox_protocol::calls::CallAction::End { id: room },
                                                window,
                                                cx,
                                            );
                                        }
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
            )
        }
        #[cfg(not(feature = "webrtc"))]
        {
            let _ = cx;
            None
        }
    }

    #[cfg(feature = "webrtc")]
    fn voice_device_choices(
        &self,
        voice: &VoiceUi,
        input: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (label, devices, selected) = if input {
            (
                "Microphone",
                &voice.devices.inputs,
                &voice.devices.selected.input,
            )
        } else {
            (
                "Audio output",
                &voice.devices.outputs,
                &voice.devices.selected.output,
            )
        };
        let choices = std::iter::once((None, "Windows default")).chain(
            devices
                .iter()
                .map(|(id, name)| (Some(id.as_str()), name.as_str())),
        );
        div()
            .flex()
            .flex_wrap()
            .gap(px(4.))
            .items_center()
            .child(label)
            .children(choices.map(|(id, name)| {
                let id = id.map(str::to_owned);
                button(
                    format!("voice-{label}-{}", id.as_deref().unwrap_or("default")),
                    "",
                    false,
                )
                .when(*selected == id, |item| item.bg(rgb(LINE)))
                .child(name.to_owned())
                .on_click(cx.listener(move |view, _, _, _| {
                    if let Some(voice) = &view.social.community.voice {
                        voice.selection.send_modify(|current| {
                            let target = if input {
                                &mut current.input
                            } else {
                                &mut current.output
                            };
                            target.clone_from(&id);
                        });
                    }
                }))
            }))
    }

    fn open_linked_channel(
        &mut self,
        community: CommunityId,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.social.community.state;
        if state.busy {
            return;
        }
        state.opening_channel = Some(channel);
        self.community_command(CommunityAction::Open { community }, window, cx);
    }

    pub(in crate::auth_ui) fn refresh_community_badge(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let state = &mut self.social.community.state;
        if state.inbox.is_some() {
            return;
        }
        if state.refreshing_badge {
            state.badge_queued = true;
            return;
        }
        state.refreshing_badge = true;
        let token = session.token.clone();
        let generation = self.social.generation;
        let client = self.client.clone();
        let task = self
            .runtime
            .spawn(async move { client.community(&token, CommunityAction::Inbox).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if generation != view.social.generation {
                    return;
                }
                let state = &mut view.social.community.state;
                state.refreshing_badge = false;
                let queued = std::mem::take(&mut state.badge_queued);
                if state.inbox.is_some() {
                    return;
                }
                if queued {
                    view.refresh_community_badge(window, cx);
                    return;
                }
                state.unread_channels = match result {
                    Ok(Ok(CommunityResult::Inbox(entries))) => entries.len(),
                    _ => 0,
                };
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::auth_ui) fn refresh_community(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.social.section == Section::Communities;
        let state = &mut self.social.community.state;
        if state.busy {
            state.queued = true;
            return;
        }
        let action = if !selected {
            CommunityAction::List
        } else if let Some(community) = state.queued_community.take() {
            CommunityAction::Open { community }
        } else if state.inbox.is_some() {
            CommunityAction::Inbox
        } else {
            state
                .selected
                .as_ref()
                .map_or(CommunityAction::List, |view| CommunityAction::Open {
                    community: view.membership.id,
                })
        };
        self.community_command(action, window, cx);
    }

    fn community_command(
        &mut self,
        action: CommunityAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let state = &mut self.social.community.state;
        if state.busy {
            return;
        }
        state.busy = true;
        state.posting = matches!(
            &action,
            CommunityAction::Post { .. } | CommunityAction::Edit { .. }
        );
        state.problem = None;
        let token = session.token.clone();
        let client = self.client.clone();
        let generation = self.social.generation;
        let sent = action.clone();
        let task = self
            .runtime
            .spawn(async move { client.community(&token, sent).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                view.social.community.state.busy = false;
                view.social.community.state.posting = false;
                match result {
                    Ok(Ok(result)) => view.community_result(action, result, window, cx),
                    _ => {
                        let state = &mut view.social.community.state;
                        state.opening_channel = None;
                        state.problem = Some("Couldn't reach Communities. Try again.");
                    }
                }
                let state = &mut view.social.community.state;
                if !state.busy {
                    if let Some(action) = state.queued_post.take().filter(|action| {
                        matches!(action, CommunityAction::Post { channel, .. } | CommunityAction::Edit { channel, .. }
                            if Some(*channel) == state.channel)
                    }) && view.social.section == Section::Communities {
                        view.community_command(action, window, cx);
                    } else if std::mem::take(&mut state.queued) {
                        view.refresh_community(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn community_result(
        &mut self,
        action: CommunityAction,
        result: CommunityResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let community = &mut self.social.community;
        let state = &mut community.state;
        let mut next = None;
        match result {
            CommunityResult::Communities(list) => state.memberships = list,
            CommunityResult::Inbox(entries) => {
                state.unread_channels = entries.len();
                state.inbox = Some(entries);
            }
            CommunityResult::Marks(marks) => state.marks = Some(marks),
            CommunityResult::Opened(view) => {
                state.inbox = None;
                if state.selected.as_ref().map(|old| old.membership.id) != Some(view.membership.id)
                {
                    switch_channel(state, &community.draft, None, window, cx);
                    state.management = false;
                    state.confirm_transfer = None;
                    state.invites.clear();
                    state.reply_to = None;
                    state.editing = None;
                    state.pending_post = None;
                    community.rules.update(cx, |value, cx| {
                        value.set_value(view.rules.clone(), window, cx)
                    });
                    community
                        .name
                        .update(cx, |value, cx| value.set_value("", window, cx));
                }
                if let Some(channel) = state.opening_channel.take() {
                    state.management = false;
                    if view
                        .channels
                        .iter()
                        .any(|entry| entry.id == channel && entry.kind == ChannelKind::Text)
                    {
                        switch_channel(state, &community.draft, Some(channel), window, cx);
                        state.filter = None;
                    } else {
                        switch_channel(state, &community.draft, None, window, cx);
                        state.problem = Some(community_error(CommunityError::Unavailable));
                    }
                }
                if view.membership.role == Role::Member {
                    state.management = false;
                    state.invites.clear();
                }
                if let Some(channel) = state.channel {
                    if view.channels.iter().any(|entry| entry.id == channel) {
                        next = Some(state.filter.clone().unwrap_or(CommunityAction::History {
                            channel,
                            before: None,
                        }));
                    } else {
                        switch_channel(state, &community.draft, None, window, cx);
                    }
                }
                state.selected = Some(view);
                state.invite_preview = None;
                state.pending_create = None;
            }
            CommunityResult::Invite(invite) => state.invites.insert(0, invite),
            CommunityResult::Invites(invites) => state.invites = invites,
            CommunityResult::InvitePreview { name } => {
                if let CommunityAction::PreviewInvite { code } = action {
                    state.invite_preview = Some((code, name));
                }
            }
            CommunityResult::Messages(mut messages) => {
                if matches!(
                    action,
                    CommunityAction::Search { .. } | CommunityAction::Pinned { .. }
                ) {
                    state.filter = Some(action.clone());
                }
                if matches!(
                    action,
                    CommunityAction::History {
                        before: Some(_),
                        ..
                    }
                ) {
                    messages.append(&mut state.messages);
                }
                state.messages = messages;
            }
            CommunityResult::Posted(_) | CommunityResult::Updated => {
                next = match action {
                    CommunityAction::Post { channel, body, .. }
                    | CommunityAction::Edit { channel, body, .. } => {
                        if community.draft.read(cx).value().as_str() == body {
                            let restored = if state.editing.is_some() {
                                state.drafts.remove(&channel).unwrap_or_default()
                            } else {
                                state.drafts.remove(&channel);
                                String::new()
                            };
                            community
                                .draft
                                .update(cx, |value, cx| value.set_value(restored, window, cx));
                        }
                        state.reply_to = None;
                        state.editing = None;
                        state.pending_post = None;
                        state.filter = None;
                        Some(CommunityAction::History {
                            channel,
                            before: None,
                        })
                    }
                    CommunityAction::Delete { channel, .. } => {
                        state.confirm_delete = None;
                        Some(CommunityAction::History {
                            channel,
                            before: None,
                        })
                    }
                    CommunityAction::RevokeInvite { community, .. } => {
                        Some(CommunityAction::ListInvites { community })
                    }
                    CommunityAction::RemoveMember { community, .. } => {
                        state.confirm_member = None;
                        Some(CommunityAction::Open { community })
                    }
                    CommunityAction::TransferOwnership { community, .. } => {
                        state.confirm_transfer = None;
                        Some(CommunityAction::Open { community })
                    }
                    CommunityAction::Leave { .. } => {
                        state.selected = None;
                        switch_channel(state, &community.draft, None, window, cx);
                        Some(CommunityAction::List)
                    }
                    _ => None,
                };
            }
            CommunityResult::Rejected(error) => {
                state.problem = Some(community_error(error));
                if matches!(action, CommunityAction::Open { .. })
                    && error == CommunityError::Unavailable
                {
                    if let Some(channel) = state.opening_channel.take()
                        && let Some(entries) = &mut state.inbox
                    {
                        entries.retain(|entry| entry.channel != channel);
                        state.unread_channels = entries.len();
                    }
                    state.selected = None;
                    switch_channel(state, &community.draft, None, window, cx);
                    state.invites.clear();
                }
                if matches!(
                    action,
                    CommunityAction::History { .. }
                        | CommunityAction::Search { .. }
                        | CommunityAction::Pinned { .. }
                        | CommunityAction::Marks { .. }
                ) && error == CommunityError::Unavailable
                {
                    switch_channel(state, &community.draft, None, window, cx);
                }
            }
        }
        if let Some(next) = next {
            self.community_command(next, window, cx);
        }
    }

    fn create_community(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .social
            .community
            .name
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let state = &mut self.social.community.state;
        let op = match &state.pending_create {
            Some((pending, op)) if pending == &name => *op,
            _ => {
                let Some(op) = operation_id() else { return };
                state.pending_create = Some((name.clone(), op));
                op
            }
        };
        self.community_command(
            CommunityAction::Create {
                name,
                rules: String::new(),
                client_op_id: op,
            },
            window,
            cx,
        );
    }

    fn publish_community_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.social.section != Section::Communities {
            return;
        }
        let community = &mut self.social.community;
        let state = &mut community.state;
        let Some(channel) = state.channel else { return };
        let body = community.draft.read(cx).value().to_string();
        if body.trim().is_empty() {
            return;
        }
        let action = if let Some(message) = state.editing {
            CommunityAction::Edit {
                channel,
                message,
                body,
            }
        } else {
            let reply_to = state.reply_to;
            let op = match &state.pending_post {
                Some((pending_channel, pending_body, pending_reply, op))
                    if *pending_channel == channel
                        && pending_body == &body
                        && *pending_reply == reply_to =>
                {
                    *op
                }
                _ => {
                    let Some(op) = operation_id() else {
                        return;
                    };
                    state.pending_post = Some((channel, body.clone(), reply_to, op));
                    op
                }
            };
            CommunityAction::Post {
                channel,
                body,
                reply_to,
                client_op_id: op,
            }
        };
        if state.busy {
            if !state.posting && state.queued_post.is_none() {
                state.queued_post = Some(action);
                cx.notify();
            }
            return;
        }
        self.community_command(action, window, cx);
    }

    pub(super) fn community_rail(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.social
            .community
            .state
            .memberships
            .iter()
            .map(|membership| {
                let community = membership.id;
                let name = membership.name.clone();
                let initial = name.chars().next().unwrap_or('•').to_string();
                button(
                    format!("community-rail-{}", hex::encode(community)),
                    "",
                    false,
                )
                .accessibility_label(name)
                .size(px(32.))
                .child(initial)
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.social.community.state.queued_community = Some(community);
                    if view.social.section == Section::Communities {
                        view.refresh_community(window, cx);
                    } else {
                        view.select_social(Section::Communities, window, cx);
                    }
                }))
                .into_any_element()
            })
            .collect()
    }

    pub(super) fn community_panel(&self, account: &str, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.social.community.state;
        let body = if let Some(entries) = &state.inbox {
            self.community_inbox(entries, cx)
        } else {
            match &state.selected {
                Some(view) if state.management => self.community_settings(view, cx),
                Some(view) => self.community_open(view, account, cx),
                None => self.community_home(cx),
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(6.))
            .children(
                state
                    .problem
                    .map(|problem| div().text_sm().text_color(rgb(ERROR)).child(problem)),
            )
            .child(body)
            .into_any_element()
    }

    fn community_home(&self, cx: &mut Context<Self>) -> AnyElement {
        let community = &self.social.community;
        let state = &community.state;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(6.))
            .child(self.community_button(
                "open-community-inbox",
                "Inbox",
                CommunityAction::Inbox,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(social_input(&community.name, "Community name"))
                    .child(button("create-community", "Create", state.busy).on_click(
                        cx.listener(|view, _, window, cx| view.create_community(window, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(social_input(&community.invite, "Invite or channel link"))
                    .child(
                        button("open-community-link", "Open link", state.busy).on_click(
                            cx.listener(|view, _, window, cx| {
                                let value = view.social.community.invite.read(cx).value();
                                if let Some((community, channel)) =
                                    decode_channel_link(value.trim())
                                {
                                    view.open_linked_channel(community, channel, window, cx);
                                    return;
                                }
                                let Some(code) = decode_invite(value.trim()) else {
                                    view.social.community.state.problem =
                                        Some("Enter a valid invite or channel link.");
                                    cx.notify();
                                    return;
                                };
                                view.community_command(
                                    CommunityAction::PreviewInvite { code },
                                    window,
                                    cx,
                                );
                            }),
                        ),
                    ),
            )
            .children(state.invite_preview.as_ref().map(|(code, name)| {
                div()
                    .flex()
                    .justify_between()
                    .child(name.clone())
                    .child(self.community_button(
                        "join-community",
                        "Join",
                        CommunityAction::Join { code: *code },
                        cx,
                    ))
            }))
            .child(
                div()
                    .id("community-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(state.memberships.iter().map(|membership| {
                        self.community_button(
                            format!("community-{}", hex::encode(membership.id)),
                            "Open",
                            CommunityAction::Open {
                                community: membership.id,
                            },
                            cx,
                        )
                        .child(membership.name.clone())
                    })),
            )
            .into_any_element()
    }

    fn community_inbox(&self, entries: &[InboxEntry], cx: &mut Context<Self>) -> AnyElement {
        let busy = self.social.community.state.busy;
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .flex_1()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        button("close-community-inbox", "Back", busy).on_click(cx.listener(
                            |view, _, window, cx| {
                                view.social.community.state.inbox = None;
                                view.community_command(CommunityAction::List, window, cx);
                            },
                        )),
                    )
                    .child(div().text_sm().child("Unread channels")),
            )
            .when(entries.is_empty(), |pane| {
                pane.child(div().text_sm().child("No unread messages."))
            })
            .child(
                div()
                    .id("community-inbox-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(entries.iter().map(|entry| {
                        let community = entry.community;
                        let channel = entry.channel;
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(5.))
                            .text_sm()
                            .child(format!(
                                "{} / #{} · {}",
                                entry.community_name, entry.channel_name, entry.unread
                            ))
                            .child(
                                button(format!("inbox-{}", hex::encode(channel)), "Open", busy)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.open_linked_channel(community, channel, window, cx);
                                    })),
                            )
                    })),
            )
            .into_any_element()
    }

    fn community_open(
        &self,
        view: &CommunityView,
        account: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.social.community.state;
        let id = view.membership.id;
        let title = div()
            .flex()
            .justify_between()
            .items_center()
            .child(
                button("community-back", "Back", state.busy).on_click(cx.listener(
                    |view, _, window, cx| {
                        view.social.community.state.selected = None;
                        let community = &mut view.social.community;
                        switch_channel(&mut community.state, &community.draft, None, window, cx);
                        view.community_command(CommunityAction::List, window, cx);
                    },
                )),
            )
            .child(div().truncate().child(view.membership.name.clone()))
            .child(if view.membership.role != Role::Member {
                button("community-settings", "Manage", state.busy).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.social.community.state.management = true;
                        cx.notify();
                    },
                ))
            } else {
                self.community_button(
                    "leave-community",
                    "Leave",
                    CommunityAction::Leave { community: id },
                    cx,
                )
            });
        let body = if let Some(channel) = state.channel {
            self.community_chat(id, channel, account, view.rules_accepted, cx)
        } else {
            div()
                .id("channels")
                .flex()
                .flex_col()
                .min_h_0()
                .overflow_y_scroll()
                .children(view.channels.iter().map(|channel| {
                    let selected = channel.id;
                    let is_voice = channel.kind == ChannelKind::Voice;
                    #[cfg(feature = "webrtc")]
                    let name = channel.name.clone();
                    let label = if channel.kind == ChannelKind::Text {
                        "#"
                    } else {
                        "Voice"
                    };
                    button(
                        format!("channel-{}", hex::encode(selected)),
                        label,
                        state.busy
                            || (is_voice && (!cfg!(feature = "webrtc") || !view.rules_accepted)),
                    )
                    .child(channel.name.clone())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        if is_voice {
                            #[cfg(feature = "webrtc")]
                            view.join_community_voice(selected, name.clone(), window, cx);
                            return;
                        }
                        let community = &mut view.social.community;
                        switch_channel(
                            &mut community.state,
                            &community.draft,
                            Some(selected),
                            window,
                            cx,
                        );
                        view.community_command(
                            CommunityAction::History {
                                channel: selected,
                                before: None,
                            },
                            window,
                            cx,
                        );
                    }))
                }))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(4.))
            .child(title)
            .when(!view.rules_accepted, |panel| {
                panel
                    .child(
                        div()
                            .id("community-rules")
                            .max_h(px(68.))
                            .overflow_y_scroll()
                            .text_sm()
                            .child(view.rules.clone()),
                    )
                    .child(self.community_button(
                        "accept-community-rules",
                        "Accept rules",
                        CommunityAction::AcceptRules {
                            community: id,
                            version: view.rules_version,
                        },
                        cx,
                    ))
            })
            .child(body)
            .into_any_element()
    }

    fn community_settings(&self, view: &CommunityView, cx: &mut Context<Self>) -> AnyElement {
        let community = &self.social.community;
        let state = &community.state;
        let id = view.membership.id;
        div()
            .id("community-settings-pane")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.))
            .overflow_y_scroll()
            .child(
                button("close-community-settings", "Back to channels", state.busy).on_click(
                    cx.listener(|view, _, _, cx| {
                        view.social.community.state.management = false;
                        cx.notify();
                    }),
                ),
            )
            .child(social_input(&community.name, "Channel name"))
            .child(
                div().flex().gap(px(4.)).children(
                    [
                        ("Text", ChannelKind::Text, Audience::Members),
                        ("Voice", ChannelKind::Voice, Audience::Members),
                        ("Staff text", ChannelKind::Text, Audience::Moderators),
                    ]
                    .into_iter()
                    .map(|(label, kind, audience)| {
                        button(label, label, state.busy).on_click(cx.listener(
                            move |view, _, window, cx| {
                                let name = view.social.community.name.read(cx).value().to_string();
                                view.community_command(
                                    CommunityAction::CreateChannel {
                                        community: id,
                                        name,
                                        kind,
                                        audience,
                                    },
                                    window,
                                    cx,
                                );
                            },
                        ))
                    }),
                ),
            )
            .children(view.channels.iter().map(|channel| {
                let (label, audience) = if channel.audience == Audience::Members {
                    ("Restrict to staff", Audience::Moderators)
                } else {
                    ("Open to members", Audience::Members)
                };
                div()
                    .flex()
                    .justify_between()
                    .child(channel.name.clone())
                    .child(self.community_button(
                        format!("audience-{}", hex::encode(channel.id)),
                        label,
                        CommunityAction::SetAudience {
                            channel: channel.id,
                            audience,
                        },
                        cx,
                    ))
            }))
            .when(view.membership.role == Role::Owner, |pane| {
                pane.child(social_input(&community.rules, "Community rules"))
                    .child(
                        button("save-rules", "Save rules", state.busy).on_click(cx.listener(
                            move |view, _, window, cx| {
                                let rules =
                                    view.social.community.rules.read(cx).value().to_string();
                                view.community_command(
                                    CommunityAction::SetRules {
                                        community: id,
                                        rules,
                                    },
                                    window,
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        div().flex().gap(px(4.)).children(
                            [
                                ("Make moderator", Role::Moderator),
                                ("Make member", Role::Member),
                            ]
                            .into_iter()
                            .map(|(label, role)| {
                                button(label, label, state.busy).on_click(cx.listener(
                                    move |view, _, window, cx| {
                                        let username = view
                                            .social
                                            .community
                                            .target
                                            .read(cx)
                                            .value()
                                            .to_string();
                                        view.community_command(
                                            CommunityAction::SetRole {
                                                community: id,
                                                username,
                                                role,
                                            },
                                            window,
                                            cx,
                                        );
                                    },
                                ))
                            }),
                        ),
                    )
            })
            .child(social_input(&community.target, "Member's @username"))
            .when(view.membership.role == Role::Owner, |pane| {
                pane.child(
                    button("transfer-community", "Transfer ownership", state.busy).on_click(
                        cx.listener(|view, _, _, cx| {
                            let community = &mut view.social.community;
                            let username = community.target.read(cx).value().trim().to_owned();
                            if username.is_empty() {
                                community.state.problem = Some("Enter the new owner's username.");
                            } else {
                                community.state.confirm_transfer = Some(username);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .children(state.confirm_transfer.clone().map(|username| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(format!(
                            "Make {username} the owner? Your role will become Moderator."
                        ))
                        .child(
                            div()
                                .flex()
                                .gap(px(4.))
                                .child(self.community_button(
                                    "confirm-transfer-community",
                                    "Confirm transfer",
                                    CommunityAction::TransferOwnership {
                                        community: id,
                                        username,
                                    },
                                    cx,
                                ))
                                .child(
                                    button("cancel-transfer-community", "Cancel", state.busy)
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.social.community.state.confirm_transfer = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                }))
            })
            .child(
                button("community-remove-member", "Remove member", state.busy).on_click(
                    cx.listener(|view, _, _, cx| {
                        let username = view
                            .social
                            .community
                            .target
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        view.social.community.state.confirm_member = Some(username);
                        cx.notify();
                    }),
                ),
            )
            .children(state.confirm_member.clone().map(|username| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(format!("Remove {username} from this community?"))
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(self.community_button(
                                "confirm-remove-member",
                                "Confirm removal",
                                CommunityAction::RemoveMember {
                                    community: id,
                                    username,
                                },
                                cx,
                            ))
                            .child(
                                button("cancel-remove-member", "Cancel", state.busy).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.social.community.state.confirm_member = None;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
            }))
            .child(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(self.community_button(
                        "invite-one",
                        "One-use invite",
                        CommunityAction::CreateInvite {
                            community: id,
                            max_uses: Some(1),
                            lifetime_seconds: 604800,
                        },
                        cx,
                    ))
                    .child(self.community_button(
                        "invite-many",
                        "Seven-day invite",
                        CommunityAction::CreateInvite {
                            community: id,
                            max_uses: None,
                            lifetime_seconds: 604800,
                        },
                        cx,
                    )),
            )
            .child(self.community_button(
                "invite-list",
                "List invites",
                CommunityAction::ListInvites { community: id },
                cx,
            ))
            .children(state.invites.iter().map(|invite| {
                let value = format!("vox://invite/{}", hex::encode(invite.code));
                div()
                    .flex()
                    .flex_col()
                    .text_sm()
                    .child(div().truncate().child(value.clone()))
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(
                                button(
                                    format!("copy-{}", hex::encode(invite.code)),
                                    "Copy",
                                    invite.revoked,
                                )
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                            value.clone(),
                                        ));
                                    },
                                )),
                            )
                            .child(self.community_button(
                                format!("revoke-{}", hex::encode(invite.code)),
                                if invite.revoked { "Revoked" } else { "Revoke" },
                                CommunityAction::RevokeInvite {
                                    community: id,
                                    code: invite.code,
                                },
                                cx,
                            )),
                    )
            }))
            .into_any_element()
    }

    fn community_chat(
        &self,
        community_id: CommunityId,
        id: ChannelId,
        account: &str,
        can_post: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let community = &self.social.community;
        let state = &community.state;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .gap(px(4.))
                    .child(button("back-to-channels", "Channels", state.busy).on_click(
                        cx.listener(|view, _, window, cx| {
                            let community = &mut view.social.community;
                            switch_channel(
                                &mut community.state,
                                &community.draft,
                                None,
                                window,
                                cx,
                            );
                            cx.notify();
                        }),
                    ))
                    .child(
                        button("copy-channel-link", "Copy link", state.busy).on_click(cx.listener(
                            move |_, _, _, cx| {
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                    channel_link(community_id, id),
                                ));
                            },
                        )),
                    )
                    .child(social_input(&community.query, "Search this channel"))
                    .child(
                        button("search-community", "Find", state.busy).on_click(cx.listener(
                            move |view, _, window, cx| {
                                let query =
                                    view.social.community.query.read(cx).value().to_string();
                                view.community_command(
                                    CommunityAction::Search { channel: id, query },
                                    window,
                                    cx,
                                );
                            },
                        )),
                    ),
            )
            .when(state.filter.is_some(), |body| {
                body.child(
                    button("exit-search-community", "Show history", state.busy).on_click(
                        cx.listener(move |view, _, window, cx| {
                            view.social.community.state.filter = None;
                            view.community_command(
                                CommunityAction::History {
                                    channel: id,
                                    before: None,
                                },
                                window,
                                cx,
                            );
                        }),
                    ),
                )
            })
            .when(state.filter.is_none(), |pane| {
                pane.child(
                    button("community-pins", "Pinned messages", state.busy).on_click(cx.listener(
                        move |view, _, window, cx| {
                            view.community_command(
                                CommunityAction::Pinned { channel: id },
                                window,
                                cx,
                            );
                        },
                    )),
                )
            })
            .child(
                div()
                    .id("community-messages")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap(px(7.))
                    .when(
                        state.messages.len() >= 32 && state.filter.is_none(),
                        |list| {
                            list.child(self.community_button(
                                "older-community",
                                "Load older",
                                CommunityAction::History {
                                    channel: id,
                                    before: state.messages.first().map(|m| m.id),
                                },
                                cx,
                            ))
                        },
                    )
                    .children(
                        state
                            .messages
                            .iter()
                            .map(|message| self.community_message(id, account, message, cx)),
                    ),
            )
            .children(
                state
                    .editing
                    .or(state.reply_to)
                    .map(|id| div().text_sm().child(format!("Message #{id}"))),
            )
            .children(
                state
                    .messages
                    .last()
                    .filter(|_| state.filter.is_none())
                    .map(|message| {
                        self.community_button(
                            "mark-community-read",
                            "Mark read",
                            CommunityAction::MarkRead {
                                channel: id,
                                through: message.id,
                            },
                            cx,
                        )
                    }),
            )
            .children(
                state
                    .confirm_delete
                    .filter(|(channel, _)| *channel == id)
                    .map(|(channel, message)| {
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(self.community_button(
                                "confirm-community-delete",
                                "Confirm delete",
                                CommunityAction::Delete { channel, message },
                                cx,
                            ))
                            .child(
                                button("cancel-community-delete", "Cancel", state.busy).on_click(
                                    cx.listener(|view, _, _, cx| {
                                        view.social.community.state.confirm_delete = None;
                                        cx.notify();
                                    }),
                                ),
                            )
                    }),
            )
            .when(can_post, |body| {
                body.child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(
                            Textarea::new(&community.draft)
                                .aria_label("Channel message")
                                .disabled(state.posting || state.queued_post.is_some())
                                .appearance(false)
                                .bg(rgb(FIELD))
                                .rounded(px(8.))
                                .w_full(),
                        )
                        .child(
                            button(
                                "send-community",
                                if state.editing.is_some() {
                                    "Save"
                                } else {
                                    "Send"
                                },
                                state.posting || state.queued_post.is_some(),
                            )
                            .on_click(cx.listener(
                                |view, _, window, cx| view.publish_community_message(window, cx),
                            )),
                        ),
                )
            })
            .into_any_element()
    }

    fn community_message(
        &self,
        channel: ChannelId,
        account: &str,
        message: &ChannelMessage,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = message.id;
        let own = message.author == account;
        let staff = self
            .social
            .community
            .state
            .selected
            .as_ref()
            .is_some_and(|view| view.membership.role != Role::Member);
        let body = message.body.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .p(px(5.))
            .rounded(px(7.))
            .bg(rgb(FIELD))
            .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                "@{}{}",
                message.author,
                if message.edited { " · Edited" } else { "" }
            )))
            .children(
                message
                    .reply_to
                    .map(|reply| div().text_size(px(11.)).child(format!("Reply to #{reply}"))),
            )
            .child(
                div().text_sm().child(
                    body.clone()
                        .unwrap_or_else(|| "Message from a blocked account".into()),
                ),
            )
            .when(body.is_some(), |row| {
                row.child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(
                            button(
                                ("reply", id),
                                "Reply",
                                self.social.community.state.busy
                                    || self.social.community.state.editing.is_some(),
                            )
                            .on_click(cx.listener(
                                move |view, _, window, cx| {
                                    view.social.community.state.reply_to = Some(id);
                                    view.social.community.state.editing = None;
                                    view.social
                                        .community
                                        .draft
                                        .read(cx)
                                        .focus_handle(cx)
                                        .focus(window, cx);
                                    cx.notify();
                                },
                            )),
                        )
                        .when(own, |actions| {
                            actions.child(
                                button(("edit", id), "Edit", self.social.community.state.busy)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        if view.social.community.state.editing.is_none() {
                                            let draft = view
                                                .social
                                                .community
                                                .draft
                                                .read(cx)
                                                .value()
                                                .to_string();
                                            view.social
                                                .community
                                                .state
                                                .drafts
                                                .insert(channel, draft);
                                        }
                                        view.social.community.state.editing = Some(id);
                                        view.social.community.state.reply_to = None;
                                        view.social.community.draft.update(cx, |input, cx| {
                                            input.set_value(
                                                body.clone().unwrap_or_default(),
                                                window,
                                                cx,
                                            )
                                        });
                                        view.social
                                            .community
                                            .draft
                                            .read(cx)
                                            .focus_handle(cx)
                                            .focus(window, cx);
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(own || staff, |actions| {
                            actions.child(
                                button(("delete", id), "Delete", self.social.community.state.busy)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.social.community.state.confirm_delete =
                                            Some((channel, id));
                                        cx.notify();
                                    })),
                            )
                        }),
                )
            })
            .when(message.body.is_some(), |row| {
                row.child(self.community_button(
                    ("marks", id),
                    "Reactions and pin",
                    CommunityAction::Marks {
                        channel,
                        message: id,
                    },
                    cx,
                ))
                .children(
                    self.social
                        .community
                        .state
                        .marks
                        .as_ref()
                        .filter(|marks| marks.id == id)
                        .map(|marks| {
                            let like = if marks.liked { "Remove like" } else { "Like" };
                            let heart = if marks.hearted {
                                "Remove heart"
                            } else {
                                "Heart"
                            };
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(div().text_sm().child(format!(
                                    "Likes {} · Hearts {}",
                                    marks.likes, marks.hearts
                                )))
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(4.))
                                        .child(self.community_button(
                                            ("like", id),
                                            like,
                                            CommunityAction::SetReaction {
                                                channel,
                                                message: id,
                                                reaction: Reaction::Like,
                                                active: !marks.liked,
                                            },
                                            cx,
                                        ))
                                        .child(self.community_button(
                                            ("heart", id),
                                            heart,
                                            CommunityAction::SetReaction {
                                                channel,
                                                message: id,
                                                reaction: Reaction::Heart,
                                                active: !marks.hearted,
                                            },
                                            cx,
                                        ))
                                        .when(staff, |actions| {
                                            actions.child(self.community_button(
                                                ("pin", id),
                                                if marks.pinned { "Unpin" } else { "Pin" },
                                                CommunityAction::SetPinned {
                                                    channel,
                                                    message: id,
                                                    pinned: !marks.pinned,
                                                },
                                                cx,
                                            ))
                                        }),
                                )
                        }),
                )
            })
            .into_any_element()
    }

    fn community_button(
        &self,
        id: impl Into<gpui_kit::ElementId>,
        label: &'static str,
        action: CommunityAction,
        cx: &mut Context<Self>,
    ) -> Button {
        button(id, label, self.social.community.state.busy).on_click(cx.listener(
            move |view, _, window, cx| view.community_command(action.clone(), window, cx),
        ))
    }
}

fn operation_id() -> Option<[u8; 16]> {
    let mut op = [0; 16];
    SysRng.try_fill_bytes(&mut op).ok()?;
    Some(op)
}

fn decode_invite(value: &str) -> Option<InviteCode> {
    decode_id(value.strip_prefix("vox://invite/").unwrap_or(value))
}

fn channel_link(community: CommunityId, channel: ChannelId) -> String {
    format!(
        "vox://channel/{}/{}",
        hex::encode(community),
        hex::encode(channel)
    )
}

fn decode_channel_link(value: &str) -> Option<(CommunityId, ChannelId)> {
    let (community, channel) = value.strip_prefix("vox://channel/")?.split_once('/')?;
    Some((decode_id(community)?, decode_id(channel)?))
}

fn decode_id(value: &str) -> Option<[u8; 16]> {
    let mut id = [0; 16];
    hex::decode_to_slice(value, &mut id).ok()?;
    Some(id)
}

#[test]
fn channel_links_require_both_ids_and_do_not_parse_as_invites() {
    let link = channel_link([0xa1; 16], [0xb2; 16]);
    assert_eq!(decode_channel_link(&link), Some(([0xa1; 16], [0xb2; 16])));
    assert_eq!(decode_invite(&link), None);
    assert_eq!(decode_channel_link(&format!("{link}/extra")), None);
    assert_eq!(decode_channel_link("vox://channel/ab/cd"), None);
}

fn community_error(error: CommunityError) -> &'static str {
    match error {
        CommunityError::InvalidInput => "Check the entered values.",
        CommunityError::Unavailable => "This community, channel, or invite is unavailable.",
        CommunityError::Forbidden => "You don't have permission for this action.",
        CommunityError::RulesRequired => "Accept the community rules to post.",
        CommunityError::RulesChanged => "The rules changed. Reopen this community.",
        CommunityError::LimitReached => "The community limit has been reached.",
    }
}
