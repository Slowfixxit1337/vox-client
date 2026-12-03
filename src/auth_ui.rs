use crate::auth_net::Client;
use gpui_kit::base::{Button, OtpEvent, OtpInput as BaseOtpInput, OtpState};
use gpui_kit::component::{
    Theme,
    input::{Input, InputContentType, InputEvent, InputState},
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, Focusable, FontWeight, Hsla, SharedString,
    Subscription, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowControlArea, WindowOptions, div, linear_color_stop, linear_gradient, prelude::*, px, rgb,
    size, svg,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;
use vox_protocol::auth::{AuthError, Operation, Outcome, TwoFactorAction};

mod devices;
mod friends;
mod two_factor;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DwmSetWindowAttribute},
    Graphics::Gdi::{ClientToScreen, CreatePolygonRgn, DeleteObject, SetWindowRgn, WINDING},
    UI::WindowsAndMessaging::{GetClientRect, GetWindowRect},
};

const BACKGROUND: u32 = 0x020617;
const CARD: &[u8] = include_bytes!("../assets/auth/card.svg");
const FIELD: u32 = 0x0f172a;
const BORDER: u32 = 0x1e293b;
const BORDER_TOP: u32 = 0x334155;
const TEXT: u32 = 0xe2e8f0;
const MUTED: u32 = 0xcbd5e1;
const AMBER: u32 = 0xf59e0b;
const PRIMARY: u32 = 0xd97706;
const ERROR: u32 = 0xfca5a5;
const LOGO: &[u8] = include_bytes!("../assets/auth/auth-logo.svg");
const REGISTRATION_LOGO: &[u8] = include_bytes!("../assets/auth/registration-logo.svg");
const CONFIRMATION_LOGO: &[u8] = include_bytes!("../assets/auth/confirmation-logo.svg");
const PASSWORD_ICON: &[u8] = include_bytes!("../assets/auth/password.svg");
const SIGN_IN_ICON: &[u8] = include_bytes!("../assets/auth/signin-login.svg");
const REGISTRATION_ICON: &[u8] = include_bytes!("../assets/auth/registration-login.svg");
const MAIL_ICON: &[u8] = include_bytes!("../assets/auth/email.svg");

pub fn show(client: Client) {
    let handle = Handle::current();
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        let _ = cx
            .text_system()
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../assets/auth/Inter.ttf"
            ))]);
        Theme::update(cx, |theme| {
            theme.font_family = "Inter".into();
            theme.background = Hsla::transparent_black();
            theme.foreground = rgb(TEXT).into();
            theme.muted_foreground = rgb(MUTED).into();
            theme.input = rgb(BORDER).into();
            theme.ring = rgb(AMBER).into();
            theme.caret = rgb(AMBER).into();
            theme.shadow = false;
        });
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(480.), px(540.)), cx)),
            titlebar: Some(TitlebarOptions {
                title: Some("Vox".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            window_background: WindowBackgroundAppearance::Transparent,
            is_resizable: false,
            ..Default::default()
        };
        if let Err(error) = gpui_kit::open_window(options, cx, |window, cx| {
            if let Ok(RawWindowHandle::Win32(handle)) =
                HasWindowHandle::window_handle(window).map(|handle| handle.as_raw())
            {
                // Windows 11 otherwise outlines the transparent corners of the card.
                let color = DWMWA_COLOR_NONE;
                unsafe {
                    let _ = DwmSetWindowAttribute(
                        HWND(handle.hwnd.get() as _),
                        DWMWA_BORDER_COLOR,
                        (&raw const color).cast(),
                        size_of_val(&color) as u32,
                    );
                }
            }
            cx.new(|cx| AuthView::new(client, handle, window, cx))
        }) {
            eprintln!("Could not open the Vox account window: {error:#}");
            cx.quit();
        }
    });
}

// Clip the native backdrop and pointer hit area to the same continuous corners
// as card.svg. GPUI paints the antialiased edge inside this physical-pixel region.
fn native_window(window: &Window) -> Option<HWND> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    Some(HWND(handle.hwnd.get() as _))
}

fn clip_card(hwnd: HWND, scale: f32) {
    let mut client = RECT::default();
    let mut frame = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        if GetClientRect(hwnd, &mut client).is_err()
            || GetWindowRect(hwnd, &mut frame).is_err()
            || !ClientToScreen(hwnd, &mut origin).as_bool()
        {
            return;
        }
    }
    if client.right <= 0 || client.bottom <= 0 {
        return;
    }
    let mut points = Vec::new();
    let radius = 36. * scale;
    for corner in 0..4 {
        for step in 0..=24 {
            let t = step as f32 / 24.;
            let a = (radius * t.powi(3)).floor() as i32;
            let b = (radius * (1. - t).powi(3)).floor() as i32;
            let (x, y) = match corner {
                0 => (b, a),
                1 => (a, client.bottom - b),
                2 => (client.right - b, client.bottom - a),
                _ => (client.right - a, b),
            };
            points.push(POINT {
                x: x + origin.x - frame.left,
                y: y + origin.y - frame.top,
            });
        }
    }
    unsafe {
        let region = CreatePolygonRgn(&points, WINDING);
        // A successful SetWindowRgn transfers ownership to Windows.
        if !region.is_invalid() && SetWindowRgn(hwnd, Some(region), true) == 0 {
            let _ = DeleteObject(region.into());
        }
    }
}

#[derive(Clone)]
struct Session {
    username: String,
    token: String,
}

struct Verification {
    token: String,
    email: String,
    resend_at: Instant,
    expires_at: Instant,
    confirmed: Option<Session>,
    checking_since: Option<Instant>,
    rejected_at: Option<Instant>,
    retry_code: bool,
}

enum Screen {
    SignIn,
    Registration,
    RequestPasswordReset,
    ResetPassword,
    Confirmation(Verification),
    Friends(Session),
    AccountSettings(Session),
    Devices(Session, devices::DevicePanel),
    FactorSettings(Session),
    FactorOverview(Session, u32),
    FactorManage(Session, TwoFactorAction),
    FactorSetup(Session, String),
    FactorBackupCodes(Session, Vec<String>),
    FactorSignIn(String),
}

#[derive(Clone, Copy)]
enum Request {
    Register,
    SignIn,
    SendResetLink,
    ResetPassword,
    ChangePassword,
    BeginTwoFactor,
    ConfirmTwoFactor,
    CompleteTwoFactor,
    ReadTwoFactor,
    ManageTwoFactor,
    Confirm,
    Resend,
    Resume,
    SignOut,
    CancelConfirmed,
    Remember,
}

struct AuthView {
    client: Client,
    runtime: Handle,
    screen: Screen,
    login: Entity<InputState>,
    username: Entity<InputState>,
    email: Entity<InputState>,
    password: Entity<InputState>,
    current_password: Entity<InputState>,
    confirm_password: Entity<InputState>,
    factor_code: Entity<InputState>,
    device_fingerprint: Entity<InputState>,
    reset_email: Entity<InputState>,
    reset_link: Entity<InputState>,
    otp: Entity<OtpState>,
    busy: bool,
    status: Option<&'static str>,
    device_subscription: Option<gpui_kit::Task<()>>,
    live_devices: Option<crate::auth_net::DeviceSnapshot>,
    social: friends::SocialView,
    _subscriptions: Vec<Subscription>,
}

impl AuthView {
    fn new(client: Client, runtime: Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let social = friends::SocialView::new(window, cx);
        let login = cx.new(|cx| InputState::new(window, cx).placeholder("Login"));
        let username = cx.new(|cx| InputState::new(window, cx).placeholder("Login"));
        let email = cx.new(|cx| InputState::new(window, cx).placeholder("Mail"));
        let reset_email = cx.new(|cx| InputState::new(window, cx).placeholder("Email"));
        let reset_link = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste reset link")
                .masked(true)
        });
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Password")
                .masked(true)
        });
        let current_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Current password")
                .masked(true)
        });
        let confirm_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Confirm new password")
                .masked(true)
        });
        let factor_code = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Authenticator or backup code")
                .masked(true)
        });
        let device_fingerprint = cx
            .new(|cx| InputState::new(window, cx).placeholder("Fingerprint from the other device"));
        let otp = cx.new(|cx| OtpState::new(6, window, cx));
        let scale = window.scale_factor();
        if let Some(hwnd) = native_window(window) {
            cx.foreground_executor()
                .spawn(async move { clip_card(hwnd, scale) })
                .detach();
        }
        let mut shape_size = (window.viewport_size(), scale);
        let subscriptions = vec![
            cx.observe_window_activation(window, |view, window, cx| {
                if window.is_window_active() {
                    view.refresh_direct(window, cx);
                } else {
                    view.check_dm_notifications(window, cx);
                }
            }),
            cx.subscribe_in(&social.target, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.send_friend_request(window, cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(&social.search, window, |_, _, _: &InputEvent, _, cx| {
                cx.notify()
            }),
            cx.observe_window_bounds(window, move |view, window, cx| {
                let size = (window.viewport_size(), window.scale_factor());
                if size != shape_size {
                    shape_size = size;
                    if !matches!(view.screen, Screen::Friends(_))
                        && let Some(hwnd) = native_window(window)
                    {
                        cx.foreground_executor()
                            .spawn(async move { clip_card(hwnd, size.1) })
                            .detach();
                    }
                }
            }),
            cx.subscribe_in(&password, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && !matches!(view.screen, Screen::AccountSettings(_))
                {
                    view.submit(window, cx);
                }
            }),
            cx.subscribe_in(&confirm_password, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.submit(window, cx);
                }
            }),
            cx.subscribe_in(&factor_code, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.submit(window, cx);
                }
            }),
            cx.subscribe_in(&reset_email, window, |view, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    view.submit(window, cx);
                }
            }),
            cx.subscribe_in(&otp, window, |view, _, event, window, cx| match event {
                OtpEvent::Complete => view.submit(window, cx),
                _ => cx.notify(),
            }),
        ];
        cx.defer_in(window, |view, window, cx| {
            view.focus(window, cx);
            view.resume(window, cx);
        });
        cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if view
                    .update_in(cx, |view, window, cx| {
                        if let Screen::Confirmation(verification) = &view.screen {
                            if !view.busy
                                && verification.confirmed.is_none()
                                && verification.expires_at <= Instant::now()
                            {
                                if !view.otp.read(cx).value().is_empty() {
                                    view.otp.update(cx, |otp, cx| otp.set_value("", window, cx));
                                }
                                view.status = Some(error_text(AuthError::ExpiredCode));
                            }
                            cx.notify();
                        }
                        view.refresh_friends_if_due(window, cx);
                        #[cfg(feature = "webrtc")]
                        view.refresh_calls(false, window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            client,
            runtime,
            screen: Screen::SignIn,
            login,
            username,
            email,
            password,
            current_password,
            confirm_password,
            factor_code,
            device_fingerprint,
            reset_email,
            reset_link,
            otp,
            busy: false,
            status: None,
            device_subscription: None,
            live_devices: None,
            social,
            _subscriptions: subscriptions,
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.screen {
            Screen::SignIn => self.login.read(cx).focus_handle(cx).focus(window, cx),
            Screen::Registration => self.username.read(cx).focus_handle(cx).focus(window, cx),
            Screen::AccountSettings(_) | Screen::FactorSettings(_) | Screen::FactorManage(..) => {
                self.current_password
                    .read(cx)
                    .focus_handle(cx)
                    .focus(window, cx)
            }
            Screen::FactorSetup(..) | Screen::FactorSignIn(_) => {
                self.factor_code.read(cx).focus_handle(cx).focus(window, cx)
            }
            Screen::RequestPasswordReset => {
                self.reset_email.read(cx).focus_handle(cx).focus(window, cx)
            }
            Screen::ResetPassword => self.reset_link.read(cx).focus_handle(cx).focus(window, cx),
            Screen::Confirmation(verification) if verification.confirmed.is_none() => {
                self.otp.update(cx, |otp, cx| otp.focus(window, cx));
            }
            _ => {}
        }
    }

    fn switch(&mut self, screen: Screen, window: &mut Window, cx: &mut Context<Self>) {
        let was_friends = matches!(self.screen, Screen::Friends(_));
        let show_friends = matches!(screen, Screen::Friends(_));
        if matches!(screen, Screen::SignIn) {
            self.device_subscription = None;
            self.live_devices = None;
            self.social.reset(window, cx);
        }
        self.screen = screen;
        if was_friends != show_friends
            && let Some(hwnd) = native_window(window)
        {
            let scale = window.scale_factor();
            // SetWindowPos sends WM_SIZE synchronously. GPUI must be able to
            // borrow the window again when its native resize callback runs.
            cx.foreground_executor()
                .spawn(async move { friends::place_window(hwnd, scale, show_friends) })
                .detach();
        }
        self.status = None;
        self.password
            .update(cx, |password, cx| password.set_value("", window, cx));
        self.current_password
            .update(cx, |password, cx| password.set_value("", window, cx));
        self.confirm_password
            .update(cx, |password, cx| password.set_value("", window, cx));
        self.factor_code
            .update(cx, |code, cx| code.set_value("", window, cx));
        self.device_fingerprint
            .update(cx, |value, cx| value.set_value("", window, cx));
        self.reset_link
            .update(cx, |link, cx| link.set_value("", window, cx));
        self.focus(window, cx);
        self.refresh_friends(window, cx);
        if show_friends && !was_friends {
            self.refresh_direct(window, cx);
            self.refresh_groups(window, cx);
            self.refresh_community(window, cx);
        }
        cx.notify();
    }

    fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run(Request::Resume, window, cx, |client| async move {
            let Some(session) = client.saved_session()? else {
                return Ok(None);
            };
            let outcome = client.call(Operation::ResumeSession { session }).await?;
            if matches!(
                outcome,
                Outcome::Rejected {
                    code: AuthError::SessionExpired | AuthError::InvalidCredentials,
                    ..
                }
            ) {
                client.clear_session()?;
            }
            Ok(Some(outcome))
        });
    }

    fn run<F, Fut>(
        &mut self,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: F,
    ) where
        F: FnOnce(Client) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<Outcome>>> + Send + 'static,
    {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = None;
        let client = self.client.clone();
        let task = self.runtime.spawn(async move { action(client).await });
        cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.busy = false;
                if matches!(request, Request::Confirm)
                    && let Screen::Confirmation(verification) = &mut view.screen
                {
                    verification.checking_since = None;
                    verification.retry_code = !matches!(result, Ok(Ok(Some(_))));
                }
                match result {
                    Ok(Ok(Some(outcome))) => view.outcome(request, outcome, window, cx),
                    Ok(Ok(None)) => {}
                    _ => {
                        view.status = Some(match request {
                            Request::Confirm => "Couldn't verify the code.",
                            Request::Remember => {
                                "Vox couldn't save this session on this PC. Try again."
                            }
                            _ => "Vox couldn't connect to the account service. Try again.",
                        })
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn send(
        &mut self,
        request: Request,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run(request, window, cx, move |client| async move {
            let outcome = client.call(operation).await?;
            match (&request, &outcome) {
                (
                    Request::SignIn | Request::CompleteTwoFactor,
                    Outcome::Authenticated { session, .. },
                ) => client.remember_session(session)?,
                (
                    Request::SignOut,
                    Outcome::SignedOut
                    | Outcome::Rejected {
                        code: AuthError::SessionExpired | AuthError::InvalidCredentials,
                        ..
                    },
                ) => client.clear_session()?,
                (
                    Request::ChangePassword
                    | Request::BeginTwoFactor
                    | Request::ConfirmTwoFactor
                    | Request::ReadTwoFactor
                    | Request::ManageTwoFactor,
                    Outcome::Rejected {
                        code: AuthError::SessionExpired,
                        ..
                    },
                ) => {
                    client.clear_session()?;
                }
                _ => {}
            }
            Ok(Some(outcome))
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        match &self.screen {
            Screen::SignIn | Screen::Registration => {
                let password = self.password.read(cx).value().to_string();
                let (request, operation) = if matches!(self.screen, Screen::SignIn) {
                    let login = self.login.read(cx).value().trim().to_owned();
                    if login.is_empty() || password.is_empty() {
                        self.status = Some("Enter your login and password.");
                        cx.notify();
                        return;
                    }
                    (Request::SignIn, Operation::SignIn { login, password })
                } else {
                    let username = self.username.read(cx).value().trim().to_owned();
                    let email = self.email.read(cx).value().trim().to_owned();
                    if username.is_empty() || email.is_empty() || password.is_empty() {
                        self.status = Some("Enter a login, email and password.");
                        cx.notify();
                        return;
                    }
                    (
                        Request::Register,
                        Operation::Register {
                            username,
                            email,
                            password,
                        },
                    )
                };
                self.password
                    .update(cx, |password, cx| password.set_value("", window, cx));
                self.send(request, operation, window, cx);
            }
            Screen::Confirmation(verification) => {
                if let Some(session) = &verification.confirmed {
                    let username = session.username.clone();
                    let session = session.token.clone();
                    self.run(Request::Remember, window, cx, |client| async move {
                        client.remember_session(&session)?;
                        Ok(Some(Outcome::Authenticated {
                            username,
                            session,
                            expires_in_seconds: 0,
                        }))
                    });
                    return;
                }
                let code = self.otp.read(cx).value().to_string();
                if code.len() != 6 || !code.bytes().all(|digit| digit.is_ascii_digit()) {
                    self.status = Some("Enter the six-digit code.");
                    cx.notify();
                    return;
                }
                if Instant::now() >= verification.expires_at {
                    self.status = Some("This code has expired. Request a new code.");
                    cx.notify();
                    return;
                }
                let verification = verification.token.clone();
                if let Screen::Confirmation(verification) = &mut self.screen {
                    verification.checking_since = Some(Instant::now());
                    verification.retry_code = false;
                }
                self.send(
                    Request::Confirm,
                    Operation::ConfirmEmail { verification, code },
                    window,
                    cx,
                );
            }
            Screen::RequestPasswordReset => {
                let email = self.reset_email.read(cx).value().trim().to_owned();
                if email.is_empty() {
                    self.status = Some("Enter your email address.");
                    cx.notify();
                    return;
                }
                self.send(
                    Request::SendResetLink,
                    Operation::RequestPasswordReset { email },
                    window,
                    cx,
                );
            }
            Screen::ResetPassword => {
                let link = self.reset_link.read(cx).value();
                let token = link.trim().strip_prefix("vox://reset/").filter(|token| {
                    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
                let Some(token) = token else {
                    self.status = Some("Paste the full reset link from your email.");
                    cx.notify();
                    return;
                };
                let password = self.password.read(cx).value().to_string();
                if !(8..=128).contains(&password.len()) || password.chars().any(char::is_control) {
                    self.status =
                        Some("Enter a password of 8 to 128 bytes without control characters.");
                    cx.notify();
                    return;
                }
                self.send(
                    Request::ResetPassword,
                    Operation::ResetPassword {
                        token: token.to_ascii_lowercase(),
                        password,
                    },
                    window,
                    cx,
                );
            }
            Screen::AccountSettings(session) => {
                let current_password = self.current_password.read(cx).value().to_string();
                let new_password = self.password.read(cx).value().to_string();
                let confirmation = self.confirm_password.read(cx).value();
                let error = if current_password.is_empty() {
                    Some("Enter your current password.")
                } else if !(8..=128).contains(&new_password.len())
                    || new_password.chars().any(char::is_control)
                {
                    Some("Enter a password of 8 to 128 bytes without control characters.")
                } else if new_password != confirmation.as_ref() {
                    Some("The new passwords do not match.")
                } else if new_password == current_password {
                    Some("Choose a different new password.")
                } else {
                    None
                };
                if let Some(message) = error {
                    self.status = Some(message);
                    cx.notify();
                    return;
                }
                self.send(
                    Request::ChangePassword,
                    Operation::ChangePassword {
                        session: session.token.clone(),
                        current_password,
                        new_password,
                    },
                    window,
                    cx,
                );
            }
            Screen::FactorSettings(_)
            | Screen::FactorSetup(..)
            | Screen::FactorSignIn(_)
            | Screen::FactorManage(..) => self.submit_two_factor(window, cx),
            Screen::Friends(_)
            | Screen::FactorBackupCodes(..)
            | Screen::FactorOverview(..)
            | Screen::Devices(..) => {}
        }
    }

    fn resend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Screen::Confirmation(verification) = &self.screen
            && verification.confirmed.is_none()
            && Instant::now() >= verification.resend_at
        {
            let verification = verification.token.clone();
            self.send(
                Request::Resend,
                Operation::ResendCode { verification },
                window,
                cx,
            );
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Screen::Confirmation(verification) = &self.screen {
            if let Some(session) = &verification.confirmed {
                let session = session.token.clone();
                self.send(
                    Request::CancelConfirmed,
                    Operation::SignOut { session },
                    window,
                    cx,
                );
            } else {
                self.switch(Screen::Registration, window, cx);
            }
        }
    }

    fn sign_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Screen::Friends(session) = &self.screen {
            let session = session.token.clone();
            self.send(Request::SignOut, Operation::SignOut { session }, window, cx);
        }
    }

    fn outcome(
        &mut self,
        request: Request,
        outcome: Outcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (request, outcome) {
            (
                Request::ReadTwoFactor,
                Outcome::TwoFactorStatus {
                    enabled,
                    backup_codes_left,
                },
            ) => {
                if let Screen::AccountSettings(session) = &self.screen {
                    let screen = if enabled {
                        Screen::FactorOverview(session.clone(), backup_codes_left)
                    } else {
                        Screen::FactorSettings(session.clone())
                    };
                    self.switch(screen, window, cx);
                }
            }
            (Request::ManageTwoFactor, Outcome::TwoFactorDisabled) => {
                if let Screen::FactorManage(session, _) = &self.screen {
                    self.switch(Screen::FactorSettings(session.clone()), window, cx);
                    self.status = Some("Two-factor authentication is disabled.");
                }
            }
            (Request::ManageTwoFactor, Outcome::TwoFactorEnabled { backup_codes }) => {
                if let Screen::FactorManage(session, _) = &self.screen {
                    self.switch(
                        Screen::FactorBackupCodes(session.clone(), backup_codes),
                        window,
                        cx,
                    );
                }
            }
            (Request::SignIn, Outcome::TwoFactorRequired { challenge, .. }) => {
                self.switch(Screen::FactorSignIn(challenge), window, cx);
            }
            (Request::BeginTwoFactor, Outcome::TwoFactorSetup { secret, .. }) => {
                if let Screen::FactorSettings(session) = &self.screen {
                    self.switch(Screen::FactorSetup(session.clone(), secret), window, cx);
                }
            }
            (Request::ConfirmTwoFactor, Outcome::TwoFactorEnabled { backup_codes }) => {
                if let Screen::FactorSetup(session, _) = &self.screen {
                    self.switch(
                        Screen::FactorBackupCodes(session.clone(), backup_codes),
                        window,
                        cx,
                    );
                }
            }
            (
                Request::BeginTwoFactor
                | Request::ConfirmTwoFactor
                | Request::ReadTwoFactor
                | Request::ManageTwoFactor,
                Outcome::Rejected {
                    code: AuthError::SessionExpired,
                    ..
                },
            ) => {
                self.switch(Screen::SignIn, window, cx);
                self.status = Some(error_text(AuthError::SessionExpired));
            }
            (
                Request::CompleteTwoFactor,
                Outcome::Rejected {
                    code: AuthError::ExpiredCode,
                    ..
                },
            ) => {
                self.switch(Screen::SignIn, window, cx);
                self.status = Some("The sign-in challenge expired. Enter your password again.");
            }
            (Request::ChangePassword, Outcome::PasswordChanged) => {
                if let Screen::AccountSettings(session) = &self.screen {
                    self.switch(Screen::Friends(session.clone()), window, cx);
                    self.status = Some("Password changed. Other sessions were signed out.");
                }
            }
            (
                Request::ChangePassword,
                Outcome::Rejected {
                    code: AuthError::SessionExpired,
                    ..
                },
            ) => {
                self.switch(Screen::SignIn, window, cx);
                self.status = Some(error_text(AuthError::SessionExpired));
            }
            (
                Request::ChangePassword,
                Outcome::Rejected {
                    code: AuthError::InvalidCredentials,
                    ..
                },
            ) => {
                self.status = Some("The current password is incorrect.");
                self.current_password
                    .update(cx, |password, cx| password.set_value("", window, cx));
                self.focus(window, cx);
            }
            (Request::SendResetLink, Outcome::PasswordResetRequested) => {
                self.switch(Screen::ResetPassword, window, cx);
            }
            (Request::ResetPassword, Outcome::PasswordReset) => {
                self.switch(Screen::SignIn, window, cx);
                self.status = Some("Password changed. Sign in with your new password.");
            }
            (
                Request::ResetPassword,
                Outcome::Rejected {
                    code: AuthError::InvalidCode,
                    ..
                },
            ) => {
                self.status = Some("This reset link is expired or has already been used.");
            }
            (
                Request::Register | Request::SignIn | Request::Resend,
                Outcome::VerificationRequired {
                    verification,
                    email,
                    retry_after_seconds,
                    expires_in_seconds,
                },
            ) => {
                let now = Instant::now();
                self.otp.update(cx, |otp, cx| otp.set_value("", window, cx));
                self.switch(
                    Screen::Confirmation(Verification {
                        token: verification,
                        email,
                        resend_at: now + Duration::from_secs(retry_after_seconds.into()),
                        expires_at: now + Duration::from_secs(expires_in_seconds.into()),
                        confirmed: None,
                        checking_since: None,
                        rejected_at: None,
                        retry_code: false,
                    }),
                    window,
                    cx,
                );
            }
            (
                Request::Confirm,
                Outcome::Authenticated {
                    username, session, ..
                },
            ) => {
                if let Screen::Confirmation(verification) = &mut self.screen {
                    verification.confirmed = Some(Session {
                        username,
                        token: session,
                    });
                }
            }
            (
                Request::SignIn | Request::Resume | Request::Remember | Request::CompleteTwoFactor,
                Outcome::Authenticated {
                    username, session, ..
                },
            ) => {
                let account = self.client.clone();
                let device_user = username.clone();
                let device_session = session.clone();
                self.runtime.spawn(async move {
                    let _ = account
                        .ensure_device_registered(&device_user, &device_session)
                        .await;
                });
                self.subscribe_devices(&username, &session, window, cx);
                self.switch(
                    Screen::Friends(Session {
                        username,
                        token: session,
                    }),
                    window,
                    cx,
                );
            }
            (
                Request::SignOut | Request::CancelConfirmed,
                Outcome::SignedOut
                | Outcome::Rejected {
                    code: AuthError::SessionExpired | AuthError::InvalidCredentials,
                    ..
                },
            ) => {
                self.switch(Screen::SignIn, window, cx);
            }
            (
                _,
                Outcome::Rejected {
                    code,
                    retry_after_seconds,
                },
            ) => {
                if let Screen::Confirmation(verification) = &mut self.screen {
                    let now = Instant::now();
                    if retry_after_seconds > 0 {
                        verification.resend_at = verification
                            .resend_at
                            .max(now + Duration::from_secs(retry_after_seconds.into()));
                    }
                    if code == AuthError::ExpiredCode {
                        verification.expires_at = now;
                    }
                    if matches!(code, AuthError::InvalidCode | AuthError::ExpiredCode) {
                        if code == AuthError::InvalidCode {
                            verification.rejected_at = Some(now);
                        }
                        self.otp.update(cx, |otp, cx| otp.set_value("", window, cx));
                        self.focus(window, cx);
                    }
                }
                self.status = Some(error_text(code));
            }
            _ => self.status = Some("Vox returned an unexpected account response. Try again."),
        }
    }

    fn credentials(&self, registration: bool, cx: &mut Context<Self>) -> AnyElement {
        let login = if registration {
            &self.username
        } else {
            &self.login
        };
        let login_icon = if registration {
            REGISTRATION_ICON
        } else {
            SIGN_IN_ICON
        };
        let body = div()
            .flex()
            .flex_col()
            .child(field(
                login,
                "Login",
                InputContentType::Username,
                login_icon,
                self.busy,
            ))
            .when(registration, |body| {
                body.child(div().mt(px(16.)).child(field(
                    &self.email,
                    "Mail",
                    InputContentType::EmailAddress,
                    MAIL_ICON,
                    self.busy,
                )))
            })
            .child(
                div()
                    .mt(px(if registration { 24. } else { 16. }))
                    .child(field(
                        &self.password,
                        "Password",
                        if registration {
                            InputContentType::NewPassword
                        } else {
                            InputContentType::Password
                        },
                        PASSWORD_ICON,
                        self.busy,
                    )),
            )
            .when(!registration, |body| {
                body.child(
                    div().flex().justify_end().mt(px(12.)).child(
                        link("forgot-password", "Forgot password?", self.busy)
                            .text_color(rgb(MUTED))
                            .font_weight(FontWeight::NORMAL)
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.switch(Screen::RequestPasswordReset, window, cx);
                            })),
                    ),
                )
            });
        let footer = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(primary(
                "submit-form",
                if registration { "Register" } else { "Sign in" },
                self.busy,
                cx.listener(|view, _, window, cx| view.submit(window, cx)),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .text_size(px(14.))
                    .line_height(px(17.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xffffff))
                    .child(if registration {
                        "Have account?"
                    } else {
                        "No account?"
                    })
                    .child(
                        link(
                            "switch-form",
                            if registration { "Login" } else { "Register" },
                            self.busy,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.switch(
                                    if registration {
                                        Screen::SignIn
                                    } else {
                                        Screen::Registration
                                    },
                                    window,
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        self.layout(
            if registration {
                "Registration"
            } else {
                "Authentication"
            },
            if registration {
                REGISTRATION_LOGO
            } else {
                LOGO
            },
            body.mt(px(40.)).into_any_element(),
            footer.into_any_element(),
            None,
        )
    }

    fn password_recovery(&self, has_link: bool, cx: &mut Context<Self>) -> AnyElement {
        let body = if has_link {
            div()
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(field(
                    &self.reset_link,
                    "Reset link",
                    InputContentType::Password,
                    MAIL_ICON,
                    self.busy,
                ))
                .child(field(
                    &self.password,
                    "New password",
                    InputContentType::NewPassword,
                    PASSWORD_ICON,
                    self.busy,
                ))
        } else {
            div().child(field(
                &self.reset_email,
                "Email",
                InputContentType::EmailAddress,
                MAIL_ICON,
                self.busy,
            ))
        };
        let footer = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(primary(
                "password-recovery-action",
                if has_link {
                    "Reset password"
                } else {
                    "Send reset link"
                },
                self.busy,
                cx.listener(|view, _, window, cx| view.submit(window, cx)),
            ))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        link("password-recovery-back", "Back to sign in", self.busy).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.switch(Screen::SignIn, window, cx);
                            }),
                        ),
                    )
                    .child(
                        link(
                            "password-recovery-switch",
                            if has_link {
                                "Request a new link"
                            } else {
                                "I have a reset link"
                            },
                            self.busy,
                        )
                        .on_click(cx.listener(
                            move |view, _, window, cx| {
                                view.switch(
                                    if has_link {
                                        Screen::RequestPasswordReset
                                    } else {
                                        Screen::ResetPassword
                                    },
                                    window,
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        self.layout(
            "Reset password",
            LOGO,
            body.mt(px(24.)).into_any_element(),
            footer.into_any_element(),
            Some(SharedString::from(if has_link {
                "If an account exists, we’ll email a link. Paste it here."
            } else {
                "Use the email address linked to your account."
            })),
        )
    }

    fn confirmation(
        &self,
        verification: &Verification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let confirmed = verification.confirmed.is_some();
        let now = Instant::now();
        let wait = verification.resend_at.saturating_duration_since(now);
        let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
        let expired = verification.expires_at <= now;
        let state = self.otp.read(cx);
        let digits = state.value();
        let focused = state.focus_handle(cx).is_focused(window);
        let cursor = digits.chars().count();
        let pulse = verification.checking_since.map(|since| {
            window.request_animation_frame();
            let phase = since.elapsed().as_secs_f32() * std::f32::consts::TAU;
            0.45 + 0.2 * phase.sin()
        });
        let shake = verification.rejected_at.map_or(0., |since| {
            let progress = (since.elapsed().as_secs_f32() / 0.24).min(1.);
            if progress < 1. {
                window.request_animation_frame();
            }
            (progress * std::f32::consts::TAU * 3.).sin() * (1. - progress) * 5.
        });
        let cells = div()
            .relative()
            .left(px(shake))
            .flex()
            .gap(px(12.))
            .children((0..6).map(|position| {
                let digit = digits.chars().nth(position);
                let active = focused && position == cursor;
                let highlight = pulse.unwrap_or(if active { 1. } else { 0. });
                let tint = Hsla::from(rgb(AMBER)).opacity(highlight);
                frame(
                    Hsla::from(rgb(BORDER_TOP)).blend(tint),
                    Hsla::from(rgb(BORDER)).blend(tint),
                )
                .size(px(48.))
                .child(
                    div()
                        .size_full()
                        .flex()
                        .justify_center()
                        .items_center()
                        .bg(rgb(FIELD))
                        .rounded(px(11.))
                        .text_size(px(32.))
                        .line_height(px(39.))
                        .text_color(rgb(MUTED))
                        .font_weight(FontWeight::MEDIUM)
                        .children(digit.map(|digit| digit.to_string())),
                )
            }));
        let focus_otp = self.otp.clone();
        let body =
            div()
                .mx_auto()
                .w(px(348.))
                .flex()
                .flex_col()
                .font_weight(FontWeight::MEDIUM)
                .line_height(px(19.))
                .gap(px(12.))
                .child(
                    div()
                        .text_size(px(16.))
                        .line_height(px(19.))
                        .text_color(rgb(MUTED))
                        .child("Enter verification code"),
                )
                .child(
                    BaseOtpInput::new(&self.otp)
                        .disabled(self.busy || expired || confirmed)
                        .child(cells.on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            move |_, window, cx| {
                                focus_otp.update(cx, |state, cx| state.focus(window, cx));
                            },
                        )),
                )
                .child(
                    div()
                        .text_size(px(16.))
                        .text_center()
                        .text_color(rgb(MUTED))
                        .when(confirmed, |bar| bar.child("Email confirmed"))
                        .when(!confirmed && seconds > 0, |bar| {
                            bar.child(format!("Resend code in {seconds}s"))
                        })
                        .when(!confirmed && seconds == 0, |bar| {
                            bar.child(link("resend-code", "Resend code", self.busy).on_click(
                                cx.listener(|view, _, window, cx| view.resend(window, cx)),
                            ))
                        })
                        .when(verification.retry_code, |bar| {
                            bar.child(div().mt(px(8.)).child(
                                link("retry-code", "Retry", self.busy).on_click(
                                    cx.listener(|view, _, window, cx| view.submit(window, cx)),
                                ),
                            ))
                        }),
                )
                .into_any_element();
        let footer = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(12.))
            .child(primary(
                "confirm-email",
                "Continue",
                self.busy || !confirmed,
                cx.listener(|view, _, window, cx| view.submit(window, cx)),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(14.))
                    .line_height(px(17.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xffffff))
                    .child("Wrong account?")
                    .child(
                        link("cancel-confirmation", "Cancel", self.busy)
                            .on_click(cx.listener(|view, _, window, cx| view.cancel(window, cx))),
                    ),
            );
        self.layout(
            "Confirmation",
            CONFIRMATION_LOGO,
            div().mt(px(29.)).child(body).into_any_element(),
            footer.into_any_element(),
            Some(format!("Code sent to {}", mask_email(&verification.email)).into()),
        )
    }

    fn account_settings(&self, session: &Session, cx: &mut Context<Self>) -> AnyElement {
        let body = div()
            .mt(px(30.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(field(
                &self.current_password,
                "Current password",
                InputContentType::Password,
                PASSWORD_ICON,
                self.busy,
            ))
            .child(field(
                &self.password,
                "New password",
                InputContentType::NewPassword,
                PASSWORD_ICON,
                self.busy,
            ))
            .child(field(
                &self.confirm_password,
                "Confirm new password",
                InputContentType::NewPassword,
                PASSWORD_ICON,
                self.busy,
            ));
        let footer = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .items_center()
            .child(primary(
                "change-password",
                "Change password",
                self.busy,
                cx.listener(|view, _, window, cx| view.submit(window, cx)),
            ))
            .child(
                link("open-two-factor", "Two-factor authentication", self.busy).on_click(
                    cx.listener(|view, _, window, cx| {
                        if let Screen::AccountSettings(session) = &view.screen {
                            view.send(
                                Request::ReadTwoFactor,
                                Operation::GetTwoFactorStatus {
                                    session: session.token.clone(),
                                },
                                window,
                                cx,
                            );
                        }
                    }),
                ),
            )
            .child(
                link("account-devices", "Devices", self.busy).on_click(cx.listener(
                    |view, _, window, cx| {
                        if let Screen::AccountSettings(session) = &view.screen {
                            let panel =
                                devices::DevicePanel::with_snapshot(view.live_devices.clone());
                            view.switch(Screen::Devices(session.clone(), panel), window, cx);
                            view.load_devices(devices::DeviceAction::Refresh, window, cx);
                        }
                    },
                )),
            )
            .child(
                link("account-settings-back", "Back to Friends", self.busy).on_click(cx.listener(
                    |view, _, window, cx| {
                        if let Screen::AccountSettings(session) = &view.screen {
                            view.switch(Screen::Friends(session.clone()), window, cx);
                        }
                    },
                )),
            );
        self.layout(
            "Account settings",
            LOGO,
            body.into_any_element(),
            footer.into_any_element(),
            Some(format!("@{}", session.username).into()),
        )
    }

    fn layout(
        &self,
        title: &'static str,
        logo: &'static [u8],
        body: AnyElement,
        footer: AnyElement,
        subtitle: Option<SharedString>,
    ) -> AnyElement {
        div()
            .relative()
            .flex()
            .justify_center()
            .size_full()
            .child(
                svg()
                    .data(CARD)
                    .absolute()
                    .inset_0()
                    .size_full()
                    .text_color(rgb(BACKGROUND)),
            )
            .text_color(rgb(TEXT))
            .font_family("Inter")
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(px(64.))
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                div()
                    .w(px(384.))
                    .h_full()
                    .pt(px(64.))
                    .pb(px(35.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .window_control_area(WindowControlArea::Drag)
                            .child(icon(logo, 50., AMBER))
                            .child(
                                div()
                                    .mt(px(16.))
                                    .text_size(px(24.))
                                    .line_height(px(29.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .children(subtitle.map(|text| {
                                div()
                                    .mt(px(8.))
                                    .text_size(px(16.))
                                    .line_height(px(19.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(MUTED))
                                    .child(text)
                            })),
                    )
                    .child(body)
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_center()
                            .text_size(px(13.))
                            .text_color(rgb(ERROR))
                            .children(self.status),
                    )
                    .child(footer),
            )
            .into_any_element()
    }
}

impl Render for AuthView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.screen {
            Screen::SignIn => self.credentials(false, cx),
            Screen::Registration => self.credentials(true, cx),
            Screen::RequestPasswordReset => self.password_recovery(false, cx),
            Screen::ResetPassword => self.password_recovery(true, cx),
            Screen::Confirmation(verification) => self.confirmation(verification, window, cx),
            Screen::Friends(session) => self.friends(session, window, cx),
            Screen::AccountSettings(session) => self.account_settings(session, cx),
            Screen::Devices(_, panel) => self.device_panel(panel, cx),
            Screen::FactorSettings(_)
            | Screen::FactorOverview(..)
            | Screen::FactorManage(..)
            | Screen::FactorSetup(..)
            | Screen::FactorBackupCodes(..)
            | Screen::FactorSignIn(_) => self.render_two_factor(cx),
        }
    }
}

fn icon(bytes: &'static [u8], width: f32, color: u32) -> impl IntoElement {
    svg().data(bytes).size(px(width)).text_color(rgb(color))
}

fn frame(top: Hsla, bottom: Hsla) -> Div {
    div().rounded(px(12.)).p(px(1.)).bg(linear_gradient(
        180.,
        linear_color_stop(top, 0.),
        linear_color_stop(bottom, 1.),
    ))
}

fn field(
    state: &Entity<InputState>,
    label: &'static str,
    content_type: InputContentType,
    bytes: &'static [u8],
    disabled: bool,
) -> impl IntoElement {
    frame(rgb(BORDER_TOP).into(), rgb(BORDER).into())
        .h(px(48.))
        .w_full()
        .child(
            Input::new(state)
                .appearance(false)
                .bordered(false)
                .aria_label(label)
                .content_type(content_type)
                .prefix(icon(bytes, 24., MUTED))
                .disabled(disabled)
                .bg(rgb(FIELD))
                .rounded(px(11.))
                .px(px(16.))
                .py_0()
                .gap(px(12.))
                .text_size(px(16.))
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                // Input::h and h_full only affect multiline editors.
                .size_full(),
        )
}

fn primary(
    id: &'static str,
    label: &'static str,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (top, bottom, fill) = if disabled {
        (BORDER_TOP, BORDER, FIELD)
    } else {
        (AMBER, PRIMARY, PRIMARY)
    };
    frame(rgb(top).into(), rgb(bottom).into())
        .w_full()
        .h(px(48.))
        .child(
            Button::new(id)
                .accessibility_label(label)
                .disabled(disabled)
                .size_full()
                .rounded(px(11.))
                .bg(rgb(fill))
                .hover(|button| button.bg(rgb(AMBER)))
                .active(|button| button.bg(rgb(PRIMARY)))
                .focus_visible(|button| button.border_1().border_color(rgb(TEXT)))
                .text_color(rgb(TEXT))
                .text_size(px(20.))
                .line_height(px(24.))
                .font_weight(FontWeight::BOLD)
                .child(label)
                .on_click(on_click),
        )
}

fn link(id: &'static str, label: &'static str, disabled: bool) -> Button {
    Button::new(id)
        .accessibility_label(label)
        .disabled(disabled)
        .h(px(17.))
        .line_height(px(17.))
        .text_color(rgb(AMBER))
        .text_size(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|link| link.underline())
        .focus_visible(|link| link.underline())
        .child(label)
}

fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((name, domain)) => format!("{}***@{domain}", name.chars().next().unwrap_or('*')),
        None => "***".into(),
    }
}

fn error_text(code: AuthError) -> &'static str {
    match code {
        AuthError::InvalidInput => "Check the fields and try again.",
        AuthError::AlreadyExists => "That login or email is already in use.",
        AuthError::InvalidCredentials => "The login or password is incorrect.",
        AuthError::InvalidCode => "That code is incorrect. Try the latest code.",
        AuthError::ExpiredCode => "This code has expired. Request a new code.",
        AuthError::RateLimited => "Too many attempts. Wait before trying again.",
        AuthError::SessionExpired => "Your session expired. Sign in again.",
        AuthError::Unavailable => "The account service is unavailable. Try again.",
        AuthError::TwoFactorAlreadyEnabled => "Two-factor authentication is already enabled.",
        AuthError::DeviceKeyConflict => "This device key conflicts with the account directory.",
        AuthError::DeviceRevoked => "This device was revoked.",
        AuthError::DeviceLimit => "This account has reached its device limit.",
    }
}
