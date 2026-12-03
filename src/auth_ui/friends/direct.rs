use super::dm_notifications::Notifications;
use super::*;
use crate::auth_net::archive::{Archive, Entry, RecoveryKey};
use crate::auth_net::{DeviceSnapshot, DirectChat, DirectMessage, TrustState};
use gpui_kit::component::input::{Textarea, TextareaState};
use std::sync::Arc;
use vox_protocol::direct::{
    Decision, DirectAction, DirectRequest, DirectResult, DmPolicy, RequestState,
};

pub(super) struct DirectView {
    input: Entity<InputState>,
    fingerprint: Entity<InputState>,
    message: Entity<TextareaState>,
    message_search: Entity<InputState>,
    requests: Vec<DirectRequest>,
    chat_revision: u64,
    policy: Option<DmPolicy>,
    notice: Option<&'static str>,
    pending: Option<(String, [u8; 16])>,
    busy: bool,
    queued: bool,
    peer: Option<PeerCheck>,
    chat: Option<ChatPanel>,
    archive_key: Entity<InputState>,
    archive: Option<Arc<Archive>>,
    archive_busy: bool,
    archive_notice: Option<&'static str>,
    notifications: Option<Notifications>,
    notification_check: bool,
    notification_check_queued: bool,
    _fingerprint_submit: Subscription,
    _message_submit: Subscription,
    _message_search: Subscription,
}

struct ChatPanel {
    request: DirectRequest,
    snapshot: Option<DirectChat>,
    cached: Vec<DirectMessage>,
    revision: u64,
    history_page: usize,
    busy: bool,
    refresh_queued: bool,
    send_queued: bool,
    file_queued: Option<std::path::PathBuf>,
    sending: bool,
    notice: Option<&'static str>,
}

struct PeerCheck {
    request: DirectRequest,
    snapshot: Option<DeviceSnapshot>,
    comparing: bool,
    notice: Option<&'static str>,
}

impl DirectView {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AuthView>) -> Self {
        let fingerprint =
            cx.new(|cx| InputState::new(window, cx).placeholder("Fingerprint from the other PC"));
        let fingerprint_submit =
            cx.subscribe_in(&fingerprint, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && view.social.section == Section::ChatRequests
                    && let Some(peer) = &view.social.direct.peer
                {
                    view.check_peer(peer.request.clone(), true, window, cx);
                }
            });
        let message = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a message")
                .rows(2)
                .submit_on_enter(true)
        });
        let message_submit = cx.subscribe_in(&message, window, |view, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { shift: false, .. })
                && view.social.section == Section::ChatRequests
            {
                view.sync_secure_chat(true, window, cx);
            }
            cx.notify();
        });
        let message_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search this chat"));
        let search_subscription =
            cx.subscribe_in(&message_search, window, |_, _, _: &InputEvent, _, cx| {
                cx.notify()
            });
        Self {
            input: cx.new(|cx| InputState::new(window, cx).placeholder("@username")),
            fingerprint,
            message,
            message_search,
            requests: Vec::new(),
            chat_revision: 0,
            policy: None,
            notice: None,
            pending: None,
            busy: false,
            queued: false,
            peer: None,
            chat: None,
            archive_key: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Recovery key")
                    .masked(true)
            }),
            archive: None,
            archive_busy: false,
            archive_notice: None,
            notifications: None,
            notification_check: false,
            notification_check_queued: false,
            _fingerprint_submit: fingerprint_submit,
            _message_submit: message_submit,
            _message_search: search_subscription,
        }
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<AuthView>) {
        self.requests.clear();
        self.policy = None;
        self.notice = None;
        self.pending = None;
        self.busy = false;
        self.queued = false;
        self.peer = None;
        self.chat = None;
        self.archive = None;
        self.archive_busy = false;
        self.archive_notice = None;
        self.notifications = None;
        self.notification_check = false;
        self.notification_check_queued = false;
        self.archive_key
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.input
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.fingerprint
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.message
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.message_search
            .update(cx, |field, cx| field.set_value("", window, cx));
    }
}

impl AuthView {
    pub(in crate::auth_ui) fn check_dm_notifications(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.notification_session() else {
            return;
        };
        if window.is_window_active() {
            return;
        }
        let owner = session.username.clone();
        let token = zeroize::Zeroizing::new(session.token.clone());
        let direct = &mut self.social.direct;
        if direct.notification_check {
            direct.notification_check_queued = true;
            return;
        }
        direct.notification_check = true;
        let generation = self.social.generation;
        let client = self.client.clone();
        let task = self
            .runtime
            .spawn(async move { client.pending_dm_notifications(&owner, &token).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let direct = &mut view.social.direct;
                direct.notification_check = false;
                let queued = std::mem::take(&mut direct.notification_check_queued);
                if let Ok(Ok(ids)) = result
                    && !ids.is_empty()
                    && !window.is_window_active()
                {
                    if direct.notifications.is_none()
                        && let Some((notifications, clicks)) = Notifications::new(window)
                    {
                        direct.notifications = Some(notifications);
                        cx.spawn_in(window, async move |view, cx| {
                            while let Ok(id) = clicks.recv().await {
                                if view
                                    .update_in(cx, |view, window, cx| {
                                        if view.social.generation == generation {
                                            view.open_dm_notification(id, window, cx);
                                        }
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    if let Some(notifications) = &mut direct.notifications {
                        for id in ids {
                            notifications.show(id);
                        }
                    }
                }
                if window.is_window_active() {
                    view.refresh_direct(window, cx);
                } else if queued {
                    view.check_dm_notifications(window, cx);
                }
            });
        })
        .detach();
    }

    fn notification_session(&self) -> Option<&Session> {
        match &self.screen {
            Screen::Friends(session)
            | Screen::AccountSettings(session)
            | Screen::Devices(session, _)
            | Screen::FactorSettings(session)
            | Screen::FactorOverview(session, _)
            | Screen::FactorManage(session, _)
            | Screen::FactorSetup(session, _)
            | Screen::FactorBackupCodes(session, _) => Some(session),
            _ => None,
        }
    }

    fn open_dm_notification(&mut self, icon: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.notification_session().cloned() else {
            return;
        };
        let Some(id) = self
            .social
            .direct
            .notifications
            .as_mut()
            .and_then(|notices| notices.take(icon))
        else {
            return;
        };
        let generation = self.social.generation;
        let client = self.client.clone();
        let owner = session.username.clone();
        let token = zeroize::Zeroizing::new(session.token.clone());
        let task = self
            .runtime
            .spawn(async move { client.open_notified_dm(&owner, &token, id).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation || view.notification_session().is_none() {
                    return;
                }
                window.activate_window();
                if !matches!(view.screen, Screen::Friends(_)) {
                    view.switch(Screen::Friends(session), window, cx);
                }
                view.select_social(Section::ChatRequests, window, cx);
                let direct = &mut view.social.direct;
                direct.archive = None;
                direct.notice = None;
                match result {
                    Ok(Ok((request, snapshot))) => {
                        direct.chat_revision += 1;
                        direct.chat = Some(ChatPanel {
                            revision: direct.chat_revision,
                            history_page: 0,
                            cached: Vec::new(),
                            request,
                            snapshot: Some(snapshot),
                            busy: false,
                            refresh_queued: false,
                            send_queued: false,
                            file_queued: None,
                            sending: false,
                            notice: None,
                        });
                    }
                    _ => {
                        direct.chat = None;
                        direct.notice = Some("This chat is no longer available.");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn archive_action(&mut self, export: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let direct = &mut self.social.direct;
        if direct.archive_busy {
            return;
        }
        let key = RecoveryKey::parse(&direct.archive_key.read(cx).value());
        let Ok(key) = key else {
            direct.archive_notice = Some("Enter a 64-digit recovery key.");
            cx.notify();
            return;
        };
        let request = direct.chat.as_ref().map(|chat| chat.request.clone());
        if export && request.is_none() {
            return;
        }
        direct
            .archive_key
            .update(cx, |field, cx| field.set_value("", window, cx));
        direct.archive_busy = true;
        direct.archive_notice = None;
        let generation = self.social.generation;
        let owner = session.username.clone();
        let token = session.token.clone();
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        let folder = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                if export {
                    "Choose an empty archive folder"
                } else {
                    "Choose the archive folder"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = if let Ok(Ok(Some(paths))) = folder.await
                && let Some(path) = paths.into_iter().next()
            {
                Some(
                    runtime
                        .spawn(async move {
                            if let Some(request) = request.filter(|_| export) {
                                client
                                    .export_dm_archive(&owner, &token, &request, &path, &key)
                                    .await?;
                                Ok::<_, anyhow::Error>(None)
                            } else {
                                client.import_dm_archive(&owner, &path, &key).map(Some)
                            }
                        })
                        .await,
                )
            } else {
                None
            };
            let _ = view.update_in(cx, |view, _, cx| {
                if view.social.generation != generation {
                    return;
                }
                let direct = &mut view.social.direct;
                direct.archive_busy = false;
                match result {
                    Some(Ok(Ok(Some(archive)))) => {
                        direct.archive = Some(Arc::new(archive));
                    }
                    Some(Ok(Ok(None))) => {
                        direct.archive_notice = Some("Encrypted archive saved.");
                    }
                    Some(_) => {
                        direct.archive_notice = Some(
                            "Couldn't open or save the archive. Check the key, folder and access.",
                        );
                    }
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn archive_controls(&self, export: bool, cx: &mut Context<Self>) -> AnyElement {
        let direct = &self.social.direct;
        div().flex().flex_col().gap(px(4.))
            .child(div().flex().gap(px(4.))
                .child(social_input(&direct.archive_key, "Archive recovery key"))
                .when(export, |row| row.child(
                    button("generate-archive-key", "Generate and copy key", direct.archive_busy)
                        .on_click(cx.listener(|view, _, window, cx| {
                            let direct = &mut view.social.direct;
                            if let Ok(key) = RecoveryKey::generate() {
                                let encoded = key.encoded();
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(encoded.clone()));
                                direct.archive_key.update(cx, |field, cx| field.set_value(encoded, window, cx));
                                direct.archive_notice = Some("Recovery key copied. Keep a copy separate from the archive.");
                            } else {
                                direct.archive_notice = Some("Couldn't generate a recovery key.");
                            }
                            cx.notify();
                        }))))
                .child(button("dm-archive-action", if export { "Export archive" } else { "Open archive" }, direct.archive_busy)
                    .on_click(cx.listener(move |view, _, window, cx| view.archive_action(export, window, cx)))))
            .children(direct.archive_notice)
            .into_any_element()
    }

    fn archive_panel(&self, archive: &Arc<Archive>, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(6.))
            .child(
                button("close-dm-archive", "Close archive", false).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.social.direct.archive = None;
                        view.social.direct.archive_notice = None;
                        cx.notify();
                    },
                )),
            )
            .child(format!("Archive · @{}", archive.peer))
            .children(self.social.direct.archive_notice)
            .child(
                div()
                    .id("dm-archive-entries")
                    .overflow_y_scroll()
                    .min_h_0()
                    .flex_1()
                    .children(archive.entries.iter().enumerate().map(|(index, entry)| {
                        let mine = match entry {
                            Entry::Text { mine, .. } | Entry::File { mine, .. } => *mine,
                        };
                        let row = div().child(if mine {
                            "You".to_owned()
                        } else {
                            format!("@{}", archive.peer)
                        });
                        match entry {
                            Entry::Text { text, .. } => row.child(chat_markdown(
                                ("archive-text", index),
                                if text.starts_with('\0') {
                                    "Unsupported message"
                                } else {
                                    text
                                },
                            )),
                            Entry::File { name, .. } => {
                                let name = name.clone();
                                let archive = Arc::clone(archive);
                                row.child(name.clone()).child(
                                    button(("archive-file", index), "Save file", false).on_click(
                                        cx.listener(move |view, _, window, cx| {
                                            view.save_archive_file(
                                                Arc::clone(&archive),
                                                index,
                                                &name,
                                                window,
                                                cx,
                                            );
                                        }),
                                    ),
                                )
                            }
                        }
                    })),
            )
            .into_any_element()
    }

    fn save_archive_file(
        &mut self,
        archive: Arc<Archive>,
        index: usize,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let result = cx.prompt_for_new_path(std::path::Path::new(""), Some(name));
        let generation = self.social.generation;
        let runtime = self.runtime.clone();
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(path))) = result.await else {
                return;
            };
            let saved = runtime
                .spawn_blocking(move || archive.write_attachment(index, &path))
                .await;
            let _ = view.update_in(cx, |view, _, cx| {
                if view.social.generation == generation {
                    view.social.direct.archive_notice = Some(if matches!(saved, Ok(Ok(()))) {
                        "Archived file saved."
                    } else {
                        "Couldn't save the archived file. Choose a new destination."
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn sync_secure_chat(&mut self, send: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_secure_chat_inner(send, None, window, cx);
    }

    pub(super) fn send_direct_file(
        &mut self,
        id: [u8; 16],
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self
            .social
            .direct
            .chat
            .as_mut()
            .filter(|chat| chat.request.id == id)
        else {
            return;
        };
        if self.social.section != Section::ChatRequests {
            return;
        }
        let ready = chat
            .snapshot
            .as_ref()
            .is_some_and(|chat| chat.ready && !chat.queued);
        if ready && chat.busy && !chat.sending && !chat.send_queued && chat.file_queued.is_none() {
            chat.file_queued = Some(path);
            chat.notice = Some("File queued while the chat updates.");
            cx.notify();
        } else if ready && !chat.busy {
            self.sync_secure_chat_inner(false, Some(path), window, cx);
        } else {
            chat.notice = Some("The chat is updating. Choose the file again when ready.");
            cx.notify();
        }
    }

    pub(super) fn direct_file_notice(&mut self, id: [u8; 16], notice: &'static str) {
        if let Some(chat) = self
            .social
            .direct
            .chat
            .as_mut()
            .filter(|chat| chat.request.id == id)
        {
            chat.notice = Some(notice);
        }
    }

    fn sync_secure_chat_inner(
        &mut self,
        send: bool,
        file: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let direct = &mut self.social.direct;
        let Some(chat) = &mut direct.chat else {
            return;
        };
        if chat.busy {
            chat.refresh_queued |= !send && file.is_none();
            if send
                && !chat.sending
                && chat.file_queued.is_none()
                && chat
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.ready && !snapshot.queued)
            {
                chat.send_queued = true;
                chat.notice = Some("Message queued while the chat updates.");
                cx.notify();
            }
            return;
        }
        let text = if send {
            let input = direct.message.read(cx).value().trim().to_owned();
            if input.is_empty()
                || input.len() > 1800
                || !chat
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.ready && !snapshot.queued)
            {
                return;
            }
            Some(input)
        } else {
            None
        };
        chat.busy = true;
        chat.sending = send || file.is_some();
        chat.notice = None;
        let request = chat.request.clone();
        let id = request.id;
        let client = self.client.clone();
        let owner = session.username.clone();
        let token = session.token.clone();
        let generation = self.social.generation;
        let uploading = file.is_some();
        let revision = chat.revision;
        let (cached, cached_messages) = tokio::sync::oneshot::channel();
        if chat.snapshot.is_none() {
            cx.spawn_in(window, async move |view, cx| {
                let Ok(messages) = cached_messages.await else {
                    return;
                };
                let _ = view.update_in(cx, |view, window, cx| {
                    if view.social.generation == generation
                        && let Some(chat) = view
                            .social
                            .direct
                            .chat
                            .as_mut()
                            .filter(|chat| chat.revision == revision && chat.busy)
                    {
                        chat.cached = messages;
                        view.refresh_chat_previews(AttachmentScope::Direct(id), window, cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let task = self.runtime.spawn(async move {
            let text = if let Some(file) = file {
                let attachment = client
                    .upload_attachment(&token, AttachmentScope::Direct(id), 0, &file)
                    .await?;
                Some(attachment.message()?)
            } else {
                text
            };
            client
                .sync_direct_chat_with_cache(&owner, &token, &request, text, Some(cached))
                .await
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let direct = &mut view.social.direct;
                let Some(chat) = direct.chat.as_mut().filter(|chat| chat.revision == revision) else {
                    return;
                };
                chat.busy = false;
                chat.sending = false;
                chat.cached.clear();
                let refresh = std::mem::take(&mut chat.refresh_queued);
                match result {
                    Ok(Ok(snapshot)) => {
                        chat.snapshot = Some(snapshot);
                        if send {
                            direct.message.update(cx, |field, cx| field.set_value("", window, cx));
                        }
                    }
                    _ if uploading => {
                        chat.notice = Some("Couldn't send the file. Check access and the 8 MiB file limit.");
                    }
                    _ => {
                        chat.snapshot = None;
                        if chat.send_queued || chat.file_queued.is_some() {
                            chat.file_queued = None;
                            chat.send_queued = false;
                            chat.notice = Some("Couldn't confirm chat access. Your queued message or file was not sent.");
                        } else {
                            chat.notice = Some("Couldn't sync this chat. Check that the peer has one verified, active device and try again.");
                        }
                    }
                }
                view.refresh_chat_previews(AttachmentScope::Direct(id), window, cx);
                let Some(chat) = view.social.direct.chat.as_mut().filter(|chat| chat.revision == revision) else { return; };
                if (chat.send_queued || chat.file_queued.is_some())
                    && chat.snapshot.as_ref().is_some_and(|snapshot| snapshot.ready && !snapshot.queued)
                    && view.social.section == Section::ChatRequests
                {
                    let send = std::mem::take(&mut chat.send_queued);
                    let file = chat.file_queued.take();
                    chat.refresh_queued = refresh;
                    view.sync_secure_chat_inner(send, file, window, cx);
                } else {
                    if chat.send_queued || chat.file_queued.is_some() {
                        chat.notice = Some("Waiting for the chat to be ready to send.");
                    }
                    if refresh { view.sync_secure_chat(false, window, cx); }
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn check_peer(
        &mut self,
        request: DirectRequest,
        verify: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Screen::Friends(session) = &self.screen else {
            return;
        };
        let direct = &mut self.social.direct;
        if direct.busy || request.state != RequestState::Accepted {
            return;
        }
        let fingerprint = verify.then(|| direct.fingerprint.read(cx).value().trim().to_owned());
        if fingerprint.as_deref() == Some("") {
            return;
        }
        direct.busy = true;
        direct.peer = Some(PeerCheck {
            request: request.clone(),
            snapshot: None,
            comparing: verify,
            notice: None,
        });
        let generation = self.social.generation;
        let client = self.client.clone();
        let owner = session.username.clone();
        let token = session.token.clone();
        let task = self.runtime.spawn(async move {
            client
                .peer_devices(&owner, &token, &request, fingerprint.as_deref())
                .await
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.social.generation != generation {
                    return;
                }
                let direct = &mut view.social.direct;
                direct.busy = false;
                if let Some(peer) = &mut direct.peer {
                    peer.snapshot = match result {
                        Ok(Ok(snapshot)) => {
                            if verify {
                                peer.comparing = false;
                                peer.notice = Some("Device verified.");
                                direct
                                    .fingerprint
                                    .update(cx, |field, cx| field.set_value("", window, cx));
                            }
                            Some(snapshot)
                        }
                        _ => {
                            peer.notice = Some(if verify {
                                "Couldn't verify that fingerprint against the current devices."
                            } else {
                                "Couldn't load the peer's current devices."
                            });
                            None
                        }
                    };
                }
                if std::mem::take(&mut direct.queued) {
                    view.refresh_direct(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn hide_direct_history(&mut self) {
        let direct = &mut self.social.direct;
        if let Some(chat) = &mut direct.chat {
            direct.chat_revision += 1;
            chat.revision = direct.chat_revision;
            chat.cached.clear();
            chat.snapshot = None;
            chat.busy = false;
            chat.sending = false;
            chat.send_queued = false;
            chat.file_queued = None;
            chat.refresh_queued = false;
        }
    }

    pub(super) fn direct_history(&self, id: [u8; 16]) -> Option<&[DirectMessage]> {
        self.social
            .direct
            .chat
            .as_ref()
            .filter(|chat| chat.request.id == id)
            .and_then(|chat| {
                chat.snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.messages.as_slice())
                    .or_else(|| (!chat.cached.is_empty()).then_some(chat.cached.as_slice()))
            })
    }

    pub(super) fn direct_sidebar(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.social
            .direct
            .requests
            .iter()
            .filter(|request| request.state == RequestState::Accepted)
            .map(|request| {
                let request = request.clone();
                button(format!("sidebar-dm-{}", hex::encode(request.id)), "", false)
                    .accessibility_label(format!("Open chat with {}", request.username))
                    .child(div().truncate().child(format!("@{}", request.username)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_social(Section::ChatRequests, window, cx);
                        if view
                            .social
                            .direct
                            .chat
                            .as_ref()
                            .is_some_and(|chat| chat.request.id == request.id)
                        {
                            return;
                        }
                        let direct = &mut view.social.direct;
                        direct
                            .message
                            .update(cx, |field, cx| field.set_value("", window, cx));
                        direct
                            .message_search
                            .update(cx, |field, cx| field.set_value("", window, cx));
                        direct.archive = None;
                        direct.chat_revision += 1;
                        direct.chat = Some(ChatPanel {
                            revision: direct.chat_revision,
                            history_page: 0,
                            cached: Vec::new(),
                            request: request.clone(),
                            snapshot: None,
                            busy: false,
                            refresh_queued: false,
                            send_queued: false,
                            file_queued: None,
                            sending: false,
                            notice: None,
                        });
                        view.sync_secure_chat(false, window, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn open_chat_request(
        &mut self,
        username: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_social(Section::ChatRequests, window, cx);
        let input = &self.social.direct.input;
        if let Some(username) = username {
            input.update(cx, |input, cx| {
                input.set_value(format!("@{username}"), window, cx)
            });
        }
        input.read(cx).focus_handle(cx).focus(window, cx);
    }

    pub(in crate::auth_ui) fn refresh_direct(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.screen, Screen::Friends(_)) {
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
                        if let Some(peer) = &direct.peer
                            && !requests.contains(&peer.request)
                        {
                            direct.peer = None;
                            direct
                                .fingerprint
                                .update(cx, |field, cx| field.set_value("", window, cx));
                        }
                        if let Some(chat) = &direct.chat
                            && !requests.contains(&chat.request)
                        {
                            direct.chat = None;
                            direct
                                .message
                                .update(cx, |field, cx| field.set_value("", window, cx));
                        }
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
                        if !mutation {
                            view.hide_direct_history();
                            view.social.clear_previews();
                            cx.notify();
                            return;
                        }
                        false
                    }
                    _ => {
                        direct.notice = Some("Couldn't reach chat requests. Try again.");
                        if !mutation {
                            view.hide_direct_history();
                            view.social.clear_previews();
                            cx.notify();
                            return;
                        }
                        false
                    }
                };
                if changed | std::mem::take(&mut direct.queued) {
                    view.refresh_direct(window, cx);
                } else {
                    view.sync_secure_chat(false, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn direct_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let direct = &self.social.direct;
        if let Some(archive) = &direct.archive {
            return self.archive_panel(archive, cx);
        }
        if let Some(chat) = &direct.chat {
            return self.secure_chat_panel(chat, cx);
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(7.))
            .child(self.archive_controls(false, cx))
            .child(div().text_sm().child("Who can request a chat"))
            .child(
                div().flex().gap(px(4.)).children(
                    [
                        ("dm-policy-friends", "Friends", DmPolicy::FriendsOnly),
                        (
                            "dm-policy-requests",
                            "Allow requests",
                            DmPolicy::AllowRequests,
                        ),
                        ("dm-policy-nobody", "Nobody", DmPolicy::Nobody),
                    ]
                    .into_iter()
                    .map(|(id, label, policy)| {
                        button(id, label, direct.busy || direct.policy == Some(policy)).on_click(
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
            .children(
                direct
                    .peer
                    .as_ref()
                    .map(|peer| self.peer_check_panel(peer, cx)),
            )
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
                                let request = request.clone();
                                let chat_request = request.clone();
                                row.child(
                                    button(
                                        format!("peer-device-{}", hex::encode(id)),
                                        "Verify devices",
                                        direct.busy,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            view.social
                                                .direct
                                                .fingerprint
                                                .update(cx, |field, cx| {
                                                    field.set_value("", window, cx)
                                                });
                                            view.check_peer(request.clone(), false, window, cx);
                                        },
                                    )),
                                )
                                .child(
                                    button(
                                        format!("open-secure-chat-{}", hex::encode(id)),
                                        "Open chat",
                                        direct.busy,
                                    )
                                    .on_click(cx.listener(
                                        move |view, _, window, cx| {
                                            let direct = &mut view.social.direct;
                                            direct.chat_revision += 1;
                                            direct.chat = Some(ChatPanel {
                                                revision: direct.chat_revision,
                                                history_page: 0,
                                                cached: Vec::new(),
                                                request: chat_request.clone(),
                                                snapshot: None,
                                                busy: false,
                                                refresh_queued: false,
                                                send_queued: false,
                                                file_queued: None,
                                                sending: false,
                                                notice: None,
                                            });
                                            view.sync_secure_chat(false, window, cx);
                                        },
                                    )),
                                )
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

    fn secure_chat_panel(&self, chat: &ChatPanel, cx: &mut Context<Self>) -> AnyElement {
        let direct = &self.social.direct;
        let ready = chat
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.ready && !snapshot.queued);
        let message = direct.message.read(cx).value();
        let history = chat
            .snapshot
            .as_ref()
            .map_or(chat.cached.as_slice(), |snapshot| {
                snapshot.messages.as_slice()
            });
        let search = direct.message_search.read(cx).value().trim().to_lowercase();
        let send_disabled = !ready
            || chat.sending
            || chat.send_queued
            || chat.file_queued.is_some()
            || message.trim().is_empty()
            || message.trim().len() > 1800;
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
                    .gap(px(6.))
                    .child(
                        button("secure-chat-back", "Back to requests", false).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.social.direct.chat = None;
                                view.social
                                    .direct
                                    .message
                                    .update(cx, |field, cx| field.set_value("", window, cx));
                                view.social
                                    .direct
                                    .message_search
                                    .update(cx, |field, cx| field.set_value("", window, cx));
                                cx.notify();
                            }),
                        ),
                    )
                    .child(div().flex_1().child(format!("@{}", chat.request.username)))
                    .children({
                        #[cfg(feature = "webrtc")]
                        {
                            let peer = chat.request.username.clone();
                            Some(
                                button("secure-chat-call", "Call", !ready || chat.busy).on_click(
                                    cx.listener(move |view, _, window, cx| {
                                        view.ring_peer(peer.clone(), window, cx);
                                    }),
                                ),
                            )
                        }
                        #[cfg(not(feature = "webrtc"))]
                        {
                            None::<gpui_kit::base::Button>
                        }
                    })
                    .child(
                        button("secure-chat-refresh", "Refresh", chat.busy).on_click(cx.listener(
                            |view, _, window, cx| view.sync_secure_chat(false, window, cx),
                        )),
                    ),
            )
            .children(chat.notice)
            .child(self.archive_controls(true, cx))
            .when(!history.is_empty(), |panel| {
                panel.child(social_input(&direct.message_search, "Search this chat"))
            })
            .when(chat.busy && chat.snapshot.is_none(), |panel| {
                panel.child("Opening secure chat…")
            })
            .when(chat.snapshot.is_some() || !history.is_empty(), |panel| {
                panel.child({
                    let messages: Vec<_> = history
                        .iter()
                        .enumerate()
                        .filter(|(_, message)| {
                            search.is_empty()
                                || match Attachment::from_message(&message.text) {
                                    Some(file) => file.name.to_lowercase().contains(&search),
                                    None => message.text.to_lowercase().contains(&search),
                                }
                        })
                        .collect();
                    let page = chat
                        .history_page
                        .min(messages.len().saturating_sub(1) / HISTORY_PAGE_SIZE);
                    let range = history_page(messages.len(), page);
                    let older = range.start != 0;
                    let newer = range.end != messages.len();
                    div()
                        .id("direct-mls-history")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(8.))
                        .rounded(px(8.))
                        .bg(rgb(PANEL))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .when(
                            chat.snapshot
                                .as_ref()
                                .is_some_and(|snapshot| !snapshot.ready),
                            |list| list.child("Waiting for your peer to open this chat."),
                        )
                        .when(
                            chat.snapshot
                                .as_ref()
                                .is_some_and(|snapshot| snapshot.queued),
                            |list| list.child("A secure packet is queued for delivery."),
                        )
                        .when(!search.is_empty() && messages.is_empty(), |list| {
                            list.child("No matching messages.")
                        })
                        .when(older || newer, |list| {
                            list.child(
                                div().flex().gap(px(6.)).children(
                                    [
                                        ("dm-older", "Older", !older, page + 1),
                                        ("dm-newer", "Newer", !newer, page.saturating_sub(1)),
                                    ]
                                    .map(
                                        |(id, label, disabled, page)| {
                                            button(id, label, disabled).on_click(cx.listener(
                                                move |view, _, _, cx| {
                                                    if let Some(chat) = &mut view.social.direct.chat
                                                    {
                                                        chat.history_page = page;
                                                        cx.notify();
                                                    }
                                                },
                                            ))
                                        },
                                    ),
                                ),
                            )
                        })
                        .children(messages[range].iter().copied().map(|(index, message)| {
                            div()
                                .child(div().text_color(rgb(MUTED)).child(if message.mine {
                                    "You".to_owned()
                                } else {
                                    format!("@{}", chat.request.username)
                                }))
                                .child(self.chat_message(
                                    index,
                                    &message.text,
                                    AttachmentScope::Direct(chat.request.id),
                                    cx,
                                ))
                        }))
                })
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div().min_w_0().flex_1().child(
                            Textarea::new(&direct.message)
                                .aria_label("Private message")
                                .appearance(false)
                                .bg(rgb(FIELD))
                                .rounded(px(8.))
                                .w_full()
                                .disabled(chat.sending || chat.send_queued),
                        ),
                    )
                    .child(
                        button(
                            "secure-chat-attach",
                            "Attach file",
                            !ready
                                || chat.sending
                                || chat.send_queued
                                || chat.file_queued.is_some(),
                        )
                        .on_click(cx.listener({
                            let id = chat.request.id;
                            move |view, _, window, cx| {
                                view.pick_chat_file(AttachmentScope::Direct(id), window, cx)
                            }
                        })),
                    )
                    .child(button("secure-chat-send", "Send", send_disabled).on_click(
                        cx.listener(|view, _, window, cx| view.sync_secure_chat(true, window, cx)),
                    )),
            )
            .into_any_element()
    }

    fn peer_check_panel(&self, peer: &PeerCheck, cx: &mut Context<Self>) -> AnyElement {
        let direct = &self.social.direct;
        let request = peer.request.clone();
        let verify_request = request.clone();
        let has_unverified = peer.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .entries
                .iter()
                .any(|entry| entry.state == TrustState::Unverified)
        });
        div()
            .p(px(12.))
            .rounded(px(8.))
            .bg(rgb(PANEL))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(format!("@{} · Devices", request.username))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(
                                button("peer-device-refresh", "Refresh", direct.busy).on_click(
                                    cx.listener(move |view, _, window, cx| {
                                        view.check_peer(request.clone(), false, window, cx);
                                    }),
                                ),
                            )
                            .child(button("peer-device-close", "Close", direct.busy).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.social.direct.peer = None;
                                    view.social
                                        .direct
                                        .fingerprint
                                        .update(cx, |field, cx| field.set_value("", window, cx));
                                    cx.notify();
                                }),
                            )),
                    ),
            )
            .when(direct.busy && peer.snapshot.is_none(), |panel| {
                panel.child(if peer.comparing {
                    "Verifying…"
                } else {
                    "Loading devices…"
                })
            })
            .children(peer.notice)
            .children(peer.snapshot.as_ref().map(|snapshot| {
                div()
                    .id("peer-device-list")
                    .max_h(px(150.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .when(snapshot.entries.is_empty(), |list| {
                        list.child("No devices registered.")
                    })
                    .children(snapshot.entries.iter().map(|entry| {
                        let label = match entry.state {
                            TrustState::Unverified => "Unverified",
                            TrustState::Verified => "Verified",
                            TrustState::Changed => "Key changed",
                            TrustState::Revoked => "Revoked",
                            TrustState::Missing => "Missing",
                            TrustState::Local => "This PC",
                        };
                        div().child(format!("{} · {label}", hex::encode(entry.id)))
                    }))
            }))
            .when(has_unverified || peer.comparing, |panel| {
                panel
                    .child("Get the full fingerprint directly from the other PC, outside Vox.")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div().min_w_0().flex_1().child(
                                    social_input(
                                        &direct.fingerprint,
                                        "Independently received fingerprint",
                                    )
                                    .disabled(direct.busy),
                                ),
                            )
                            .child(
                                button("peer-device-verify", "Verify fingerprint", direct.busy)
                                    .flex_shrink_0()
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.check_peer(verify_request.clone(), true, window, cx);
                                    })),
                            ),
                    )
            })
            .into_any_element()
    }
}
