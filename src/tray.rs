use async_channel::Sender;
use ksni::{MenuItem, OfflineReason, Tray, blocking::TrayMethods, menu::StandardItem};
use zbus::{blocking::Connection, fdo::RequestNameFlags};

use crate::Message;

struct Icon(Sender<Message>);

impl Tray for Icon {
    fn id(&self) -> String {
        "microphone-share".into()
    }

    fn title(&self) -> String {
        "Microphone Share".into()
    }

    fn icon_name(&self) -> String {
        "audio-input-microphone".into()
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.0.send_blocking(Message::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open Microphone Share".into(),
                activate: Box::new(|this: &mut Self| this.activate(0, 0)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.0.send_blocking(Message::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        let _ = self.0.send_blocking(Message::TrayAvailable(true));
    }

    fn watcher_offline(&self, _: OfflineReason) -> bool {
        let _ = self.0.send_blocking(Message::TrayAvailable(false));
        true
    }
}

struct Launcher(Sender<Message>);

const OBJECT: &str = "/MicrophoneShare";
const INTERFACE: &str = "io.github.daniel100097.MicrophoneShare";

#[zbus::interface(name = "io.github.daniel100097.MicrophoneShare")]
impl Launcher {
    fn open(&self) {
        let _ = self.0.send_blocking(Message::ShowWindow);
    }
}

pub struct Handle {
    _icon: Option<ksni::blocking::Handle<Icon>>,
    _bus: Option<Connection>,
}

// A missing session bus or panel still permits ordinary windowed operation.
// Only a successful handoff to an existing process suppresses a new window.
pub fn start(port: u16, tx: Sender<Message>) -> Option<Handle> {
    let bus = Connection::session().ok();
    if let Some(conn) = &bus {
        let service = format!("{INTERFACE}.p{port}");
        if conn
            .object_server()
            .at(OBJECT, Launcher(tx.clone()))
            .is_ok()
            && matches!(
                conn.request_name_with_flags(service.as_str(), RequestNameFlags::DoNotQueue.into()),
                Err(zbus::Error::NameTaken)
            )
            && conn
                .call_method(Some(service.as_str()), OBJECT, Some(INTERFACE), "Open", &())
                .is_ok()
        {
            return None;
        }
    }
    let icon = bus.as_ref().and_then(|_| Icon(tx.clone()).spawn().ok());
    if icon.is_some() {
        let _ = tx.send_blocking(Message::TrayAvailable(true));
    }
    Some(Handle {
        _bus: bus,
        _icon: icon,
    })
}
