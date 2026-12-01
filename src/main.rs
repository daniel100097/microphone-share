mod audio;
mod discovery;
mod network;
mod saved;
mod transport;
mod tray;

use std::{
    cell::RefCell,
    env,
    net::{Shutdown, TcpStream},
    rc::Rc,
    sync::mpsc,
    thread::{self, JoinHandle},
};

use anyhow::{Context as _, Result, bail};
use async_channel::Sender;
use audio::DesktopMode;
use discovery::{Discovery, Peer};
use gpui::{
    App, Bounds, ClipboardItem, Context, Div, Entity, FontWeight, QuitMode, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_component::{
    Disableable, Root, Theme, ThemeMode,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    input::{Input, InputEvent, InputState},
    switch::Switch,
};
use network::{DEFAULT_PORT, Target};
use transport::{Control, Event};

enum Message {
    Inbound(TcpStream),
    Peers(Vec<Peer>),
    Dialed(u64, Result<TcpStream>),
    Progress(u64, Event),
    Finished(u64, Result<()>),
    TrayAvailable(bool),
    ShowWindow,
    Close,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowAction {
    None,
    Open,
    Hide,
    Quit,
}

enum Phase {
    Idle,
    Dialing,
    Request,
    Incoming,
    Exchanging,
    Verify(String),
    Confirmed,
    Live { sending: bool, desktop: DesktopMode },
    Closing,
}

struct Session {
    commands: mpsc::Sender<Control>,
    socket: TcpStream,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.commands.send(Control::Cancel);
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct AppState {
    tray_available: bool,
    address_input: String,
    tx: Sender<Message>,
    discovery: Option<Discovery>,
    peers: Vec<Peer>,
    local_name: String,
    listen_port: u16,
    saved_devices: Vec<saved::Device>,
    reconnect_address: Option<String>,
    listen_address: Option<String>,
    setup_error: Option<String>,
    notice: Option<String>,
    peer: String,
    phase: Phase,
    share_microphone: bool,
    desktop_choice: DesktopMode,
    generation: u64,
    session: Option<Session>,
}

impl AppState {
    fn new(port: u16, tx: Sender<Message>) -> Self {
        let mut discovery = None;
        let mut listen_address = None;
        let mut listen_port = 0;
        let mut setup_error = None;
        match network::listen(port) {
            Ok(listener) => {
                let port = listener.local_addr().expect("bound TCP listener").port();
                listen_port = port;
                listen_address = Some(
                    discovery::lan_address(port)
                        .map(|addr| addr.to_string())
                        .unwrap_or_else(|| format!("TCP port {port}")),
                );
                let inbox = tx.clone();
                network::accept_connections(listener, move |socket| {
                    !matches!(
                        inbox.try_send(Message::Inbound(socket)),
                        Err(async_channel::TrySendError::Closed(_))
                    )
                });
                let updates = tx.clone();
                match Discovery::start(port, move |peers| {
                    let _ = updates.send_blocking(Message::Peers(peers));
                }) {
                    Ok(handle) => discovery = Some(handle),
                    Err(error) => setup_error = Some(format!("LAN discovery unavailable. {error}")),
                }
            }
            Err(error) => {
                setup_error = Some(format!(
                    "Cannot listen on port {port}. {error}. You can still connect by address."
                ))
            }
        }

        let saved = saved::settings_dir().and_then(|dir| saved::load(&dir));
        let (saved_devices, notice) = match saved {
            Ok(devices) => (devices, None),
            Err(error) => (
                Vec::new(),
                Some(format!("Could not read saved devices: {error:#}")),
            ),
        };

        Self {
            tray_available: false,
            address_input: String::new(),
            tx,
            discovery,
            peers: Vec::new(),
            local_name: discovery::local_name(),
            listen_port,
            saved_devices,
            reconnect_address: None,
            listen_address,
            setup_error,
            notice,
            peer: String::new(),
            phase: Phase::Idle,
            share_microphone: false,
            desktop_choice: DesktopMode::Off,
            generation: 0,
            session: None,
        }
    }

    fn handle(&mut self, message: Message) -> WindowAction {
        match message {
            Message::Peers(peers) => self.peers = peers,
            Message::Inbound(socket) if matches!(self.phase, Phase::Idle) => {
                self.generation += 1;
                self.notice = None;
                self.peer = network::peer_address(&socket)
                    .map(|addr| addr.to_string())
                    .unwrap_or_else(|_| "Remote device".into());
                self.begin(socket, false);
            }
            Message::Dialed(id, result) if id == self.generation => match result {
                Ok(socket) => self.begin(socket, true),
                Err(error) => self.end(Some(format!("{error:#}"))),
            },
            Message::Progress(id, event)
                if id == self.generation && !matches!(self.phase, Phase::Closing) =>
            {
                self.phase = match event {
                    Event::Incoming => {
                        self.phase = Phase::Incoming;
                        return WindowAction::Open;
                    }
                    Event::Verify(code) => {
                        self.phase = Phase::Verify(code);
                        return WindowAction::Open;
                    }
                    Event::Paired { name, listen_port } => {
                        self.remember(name, listen_port);
                        Phase::Confirmed
                    }
                    Event::Connected { sending, desktop } => Phase::Live { sending, desktop },
                };
            }
            Message::Finished(id, result) if id == self.generation => {
                let notice = if matches!(self.phase, Phase::Closing) {
                    None
                } else {
                    result.err().map(|error| format!("{error:#}"))
                };
                self.end(notice);
            }
            Message::TrayAvailable(available) => {
                self.tray_available = available;
                if !available {
                    return WindowAction::Open;
                }
            }
            Message::ShowWindow => return WindowAction::Open,
            Message::Close if self.tray_available => return WindowAction::Hide,
            Message::Close | Message::Quit => return WindowAction::Quit,
            _ => {}
        }
        WindowAction::None
    }

    fn update_saved(&mut self, address: &str, name: Option<&str>) {
        match saved::settings_dir().and_then(|dir| saved::change(&dir, address, name)) {
            Ok(devices) => self.saved_devices = devices,
            Err(error) => self.notice = Some(format!("Could not update saved devices: {error:#}")),
        }
    }

    fn remember(&mut self, name: Option<String>, listen_port: Option<u16>) {
        // On inbound TCP the source port is ephemeral. Only the authenticated
        // peer's advertised listening port is a usable return address.
        let address = self.reconnect_address.clone().or_else(|| {
            let mut addr = network::peer_address(&self.session.as_ref()?.socket).ok()?;
            addr.set_port(listen_port?);
            Some(addr.to_string())
        });
        if let Some(address) = address {
            let name = name.unwrap_or_else(|| self.peer.clone());
            self.update_saved(&address, Some(&name));
            self.peer = name;
        }
    }

    fn end(&mut self, notice: Option<String>) {
        self.session.take();
        self.reconnect_address = None;
        self.phase = Phase::Idle;
        self.share_microphone = false;
        self.desktop_choice = DesktopMode::Off;
        self.notice = notice;
    }

    fn begin(&mut self, socket: TcpStream, outgoing: bool) {
        let cancel_socket = match socket.try_clone() {
            Ok(socket) => socket,
            Err(error) => return self.end(Some(error.to_string())),
        };
        if outgoing && self.reconnect_address.is_none() {
            self.reconnect_address = network::peer_address(&socket)
                .ok()
                .map(|addr| addr.to_string());
        }
        let port = self.listen_port;
        let name = self.local_name.clone();
        let (commands, rx) = mpsc::channel();
        let updates = self.tx.clone();
        let id = self.generation;
        let worker = thread::spawn(move || {
            let result = transport::run(socket, outgoing, port, &name, rx, |event| {
                let _ = updates.send_blocking(Message::Progress(id, event));
            });
            let _ = updates.send_blocking(Message::Finished(id, result));
        });
        self.session = Some(Session {
            commands,
            socket: cancel_socket,
            worker: Some(worker),
        });
        self.phase = Phase::Request;
    }

    fn dial(&mut self, target: Target, peer: String) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        self.generation += 1;
        self.phase = Phase::Dialing;
        self.notice = None;
        self.reconnect_address = match &target {
            Target::Address(address) => Some(address.clone()),
            Target::Nearby(_) => None,
        };
        self.peer = peer;
        let id = self.generation;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send_blocking(Message::Dialed(id, target.connect()));
        });
    }

    fn consent(&mut self, control: Control) {
        if let Some(session) = &self.session {
            let _ = session.commands.send(control);
            self.phase = match control {
                Control::Accept => Phase::Exchanging,
                Control::Confirm { .. } => Phase::Confirmed,
                Control::Cancel => Phase::Closing,
            };
        }
    }

    fn cancel(&mut self) {
        if self.session.is_some() {
            self.consent(Control::Cancel);
        } else {
            self.generation += 1;
            self.end(None);
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        self.tx.close();
        self.session.take();
    }
}

struct MicrophoneShare {
    state: Rc<RefCell<AppState>>,
    input: Entity<InputState>,
}

impl MicrophoneShare {
    fn new(state: Rc<RefCell<AppState>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Hostname or IP address")
                .default_value(state.borrow().address_input.clone())
        });
        cx.subscribe(&input, |this, input, event, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.dial_input(cx);
            } else if matches!(event, InputEvent::Change) {
                this.state.borrow_mut().address_input = input.read(cx).value().to_string();
                cx.notify();
            }
        })
        .detach();
        // X11 still holds its client borrow inside this callback. Handle the request
        // on the next event-loop turn, after the window-manager callback returns.
        let tx = state.borrow().tx.clone();
        window.on_window_should_close(cx, move |_, cx| {
            let tx = tx.clone();
            cx.spawn(async move |_| {
                let _ = tx.send(Message::Close).await;
            })
            .detach();
            false
        });
        Self { state, input }
    }

    fn dial_input(&mut self, cx: &mut Context<Self>) {
        let mut state = self.state.borrow_mut();
        if !matches!(state.phase, Phase::Idle) {
            return;
        }
        match network::endpoint(self.input.read(cx).value().as_ref()) {
            Ok(addr) => state.dial(Target::Address(addr.clone()), addr),
            Err(error) => state.notice = Some(error.to_string()),
        }
        cx.notify();
    }
}

const BG: u32 = 0x141819;
const PANEL: u32 = 0x1e2425;
const LINE: u32 = 0x343d3d;
const TEXT: u32 = 0xeff3ee;
const MUTED: u32 = 0xb1bcb7;
const LIME: u32 = 0xc3ee92;

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_5()
        .rounded_lg()
        .bg(rgb(PANEL))
        .border_1()
        .border_color(rgb(LINE))
}

fn heading(label: &'static str) -> Div {
    div()
        .text_size(px(17.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(label)
}

fn detail(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(14.))
        .text_color(rgb(MUTED))
        .child(text.into())
}

fn primary(id: &'static str, label: &'static str, cx: &App) -> Button {
    Button::new(id).label(label).custom(
        ButtonCustomVariant::new(cx)
            .color(rgb(LIME).into())
            .hover(rgb(0xd2f6aa).into())
            .active(rgb(0xa6ce79).into())
            .foreground(rgb(0x1a2813).into()),
    )
}

impl Render for MicrophoneShare {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.borrow();
        let idle = matches!(state.phase, Phase::Idle);
        let live = matches!(state.phase, Phase::Live { .. });
        let mut body = div().flex().flex_col().gap_3();

        if idle {
            if !state.saved_devices.is_empty() {
                let mut saved = card().child(heading("Saved devices"));
                for (i, device) in state.saved_devices.iter().enumerate() {
                    let device = device.clone();
                    let address = device.address.clone();
                    saved = saved.child(
                        div()
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(device.name.clone()),
                                    )
                                    .child(detail(device.address.clone())),
                            )
                            .child(Button::new(("forget", i)).ghost().label("Forget").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.state.borrow_mut().update_saved(&address, None);
                                    cx.notify();
                                }),
                            ))
                            .child(Button::new(("reconnect", i)).label("Reconnect").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.state.borrow_mut().dial(
                                        Target::Address(device.address.clone()),
                                        device.name.clone(),
                                    );
                                    cx.notify()
                                }),
                            )),
                    );
                }
                body = body.child(saved);
            }
            let mut nearby = card().child(heading("Nearby devices"));
            if state.peers.is_empty() {
                nearby = nearby.child(detail(if state.discovery.is_some() {
                    "Searching the local network. Open Microphone Share on the other computer."
                } else {
                    "Local discovery is unavailable."
                }));
            }
            for (index, peer) in state.peers.iter().enumerate() {
                let peer = peer.clone();
                nearby = nearby.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(peer.name.clone()),
                                )
                                .child(detail(peer.addresses[0].to_string())),
                        )
                        .child(Button::new(("nearby", index)).label("Connect").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.state.borrow_mut().dial(
                                    Target::Nearby(peer.addresses.clone()),
                                    peer.name.clone(),
                                );
                                cx.notify()
                            }),
                        )),
                );
            }
            body = body.child(nearby).child(
                card()
                    .child(heading("Direct connection"))
                    .child(detail(
                        "Enter the other computer’s address, including its port if needed.",
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.input)))
                            .child(
                                primary("connect", "Connect", cx)
                                    .disabled(self.input.read(cx).value().trim().is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| this.dial_input(cx))),
                            ),
                    ),
            );
        } else {
            let (title, info) = match &state.phase {
                Phase::Dialing => ("Connecting", "Contacting the other computer…"),
                Phase::Request => (
                    "Connection request",
                    "Waiting for the connection request to be accepted.",
                ),
                Phase::Incoming => (
                    "Incoming connection",
                    "Accept to exchange keys. Both devices will then verify a pairing code.",
                ),
                Phase::Exchanging => ("Exchanging keys", "Establishing an encrypted connection…"),
                Phase::Verify(_) => (
                    "Verify pairing code",
                    "Compare all five groups with the other person in person or over a trusted call. Confirm only if every group matches.",
                ),
                Phase::Confirmed => (
                    "Waiting for confirmation",
                    "The connection will open when the other person confirms the code.",
                ),
                Phase::Live { sending: true, .. } => (
                    "Audio connected",
                    "Your local microphone is being shared. Select “Shared Microphone” as the input in the app that needs the remote audio.",
                ),
                Phase::Live { sending: false, .. } => (
                    "Audio connected",
                    "Your local microphone is off. Select “Shared Microphone” in an app to use the other computer’s microphone.",
                ),
                Phase::Closing => ("Disconnecting", "Closing the connection…"),
                Phase::Idle => unreachable!(),
            };
            let mut session = card()
                .child(heading(title))
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(rgb(LIME))
                        .child(state.peer.clone()),
                )
                .child(detail(info));
            if let Phase::Verify(code) = &state.phase {
                session = session
                    .child(
                        div()
                            .rounded_md()
                            .p_3()
                            .bg(rgb(BG))
                            .font_family("monospace")
                            .text_size(px(22.))
                            .child(code.clone()),
                    )
                    .child(
                        Switch::new("share-microphone")
                            .label("Share this computer’s microphone")
                            .checked(state.share_microphone)
                            .on_click(cx.listener(|this, checked, _, cx| {
                                this.state.borrow_mut().share_microphone = *checked;
                                cx.notify();
                            })),
                    );
                let mut roles = div().flex().items_center().gap_2();
                for (id, label, mode) in [
                    ("system-off", "Off", DesktopMode::Off),
                    ("system-send", "Send", DesktopMode::Send),
                    ("system-play", "Play", DesktopMode::Play),
                ] {
                    let button = if mode == state.desktop_choice {
                        primary(id, label, cx)
                    } else {
                        Button::new(id).label(label)
                    };
                    roles = roles.child(button.on_click(cx.listener(move |this, _, _, cx| {
                        this.state.borrow_mut().desktop_choice = mode;
                        cx.notify();
                    })));
                }
                session = session
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child("System audio")
                            .child(roles),
                    )
                    .child(detail(
                        "Choose Send here and Play on the computer with the speakers.",
                    ));
            }
            if let Phase::Live { desktop, .. } = state.phase {
                let route = match desktop {
                    DesktopMode::Send => Some(
                        "Select Remote Speakers as the output in your sound settings or in the app you want to send.",
                    ),
                    DesktopMode::Play => {
                        Some("The other computer’s system audio plays through your local output.")
                    }
                    DesktopMode::Off if state.desktop_choice != DesktopMode::Off => Some(
                        "System audio is off. To enable it, reconnect and choose Send on one computer and Play on the other.",
                    ),
                    DesktopMode::Off => None,
                };
                if let Some(route) = route {
                    session = session.child(heading("System audio")).child(detail(route));
                }
            }
            let mut buttons = div().flex().gap_2();
            if matches!(state.phase, Phase::Incoming) {
                buttons = buttons.child(primary("accept", "Accept connection", cx).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.state.borrow_mut().consent(Control::Accept);
                        cx.notify();
                    }),
                ));
            } else if matches!(state.phase, Phase::Verify(_)) {
                buttons = buttons.child(primary("confirm", "Codes match", cx).on_click(
                    cx.listener(|this, _, _, cx| {
                        let mut state = this.state.borrow_mut();
                        let choice = Control::Confirm {
                            share_microphone: state.share_microphone,
                            desktop: state.desktop_choice,
                        };
                        state.consent(choice);
                        cx.notify();
                    }),
                ));
            }
            if !matches!(state.phase, Phase::Closing) {
                let label = if live {
                    "Disconnect"
                } else if matches!(state.phase, Phase::Incoming | Phase::Verify(_)) {
                    "Decline"
                } else {
                    "Cancel"
                };
                buttons = buttons.child(Button::new("cancel").label(label).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.state.borrow_mut().cancel();
                        cx.notify();
                    },
                )));
            }
            body = body.child(session.child(buttons));
        }
        for message in [&state.setup_error, &state.notice].into_iter().flatten() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xffcb98))
                    .child(message.clone()),
            );
        }
        let local = state.listen_address.clone();
        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .border_t_1()
            .border_color(rgb(LINE))
            .pt_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(detail(format!("This computer · {}", state.local_name)))
                    .child(
                        div().font_family("monospace").text_sm().child(
                            local
                                .clone()
                                .unwrap_or_else(|| "Incoming connections unavailable".into()),
                        ),
                    ),
            )
            .when_some(local.filter(|s| s.contains(':')), |footer, address| {
                footer.child(Button::new("copy").ghost().label("Copy address").on_click(
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(address.clone()));
                    },
                ))
            });
        let mark = div()
            .size(px(42.))
            .rounded_lg()
            .bg(rgb(0x2d3b2b))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(3.))
            .children(
                [10., 19., 26., 15., 8.]
                    .map(|height| div().w(px(3.)).h(px(height)).rounded_full().bg(rgb(LIME))),
            );
        div()
            .id("page")
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .min_h_full()
                    .p_6()
                    .flex()
                    .flex_col()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div().flex().items_center().gap_3().child(mark).child(
                                    div()
                                        .text_size(px(25.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("Microphone Share"),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().size(px(7.)).rounded_full().bg(rgb(if live {
                                        LIME
                                    } else {
                                        MUTED
                                    })))
                                    .child(detail(if live {
                                        "Live"
                                    } else if idle {
                                        "Standby"
                                    } else {
                                        "Pairing"
                                    })),
                            ),
                    )
                    .child(body.flex_1())
                    .child(footer),
            )
    }
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let port = match args.next().as_deref() {
        None => DEFAULT_PORT,
        Some("--port") => args
            .next()
            .context("Expected --port PORT")?
            .parse::<u16>()
            .context("Invalid port")?,
        Some("--help" | "-h") => {
            println!("Usage: microphone-share [--port PORT]\nDefault TCP port: {DEFAULT_PORT}");
            return Ok(());
        }
        Some(other) => bail!("Unknown argument {other}. Use --help for usage."),
    };
    if args.next().is_some() {
        bail!("Unexpected arguments. Use --help for usage.");
    }
    let (tx, rx) = async_channel::bounded(32);
    let Some(_desktop_services) = tray::start(port, tx.clone()) else {
        return Ok(());
    };
    let quit = tx.clone();
    if let Err(error) = ctrlc::set_handler(move || {
        let _ = quit.send_blocking(Message::Quit);
    }) {
        eprintln!("Could not install termination handler: {error}");
    }
    let state = Rc::new(RefCell::new(AppState::new(port, tx)));
    let window_state = state.clone();
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            open_window(window_state.clone(), cx);

            cx.spawn(async move |cx| {
                while let Ok(message) = rx.recv().await {
                    let action = window_state.borrow_mut().handle(message);
                    cx.update(|cx| {
                        let window = cx.windows().first().copied();
                        match action {
                            WindowAction::None => cx.refresh_windows(),
                            WindowAction::Open => {
                                if let Some(window) = window {
                                    let _ =
                                        window.update(cx, |_, window, _| window.activate_window());
                                    cx.refresh_windows();
                                } else {
                                    open_window(window_state.clone(), cx);
                                }
                            }
                            WindowAction::Hide => {
                                if let Some(window) = window {
                                    let _ =
                                        window.update(cx, |_, window, _| window.remove_window());
                                }
                            }
                            WindowAction::Quit => cx.quit(),
                        }
                    });
                    if action == WindowAction::Quit {
                        break;
                    }
                }
            })
            .detach();
        });
    // The running session belongs to the process, even when GPUI has no windows.
    state.borrow().tx.close();
    state.borrow_mut().session.take();
    Ok(())
}

fn open_window(state: Rc<RefCell<AppState>>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(590.), px(560.)), cx);
    if let Err(error) = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(420.), px(330.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Microphone Share".into()),
                ..Default::default()
            }),
            app_id: Some("microphone-share".into()),
            ..Default::default()
        },
        |window, cx| {
            let view = cx.new(|cx| MicrophoneShare::new(state.clone(), window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        },
    ) {
        eprintln!("Could not open Microphone Share window: {error:#}");
        if !state.borrow().tray_available {
            cx.quit();
        }
    }
}
