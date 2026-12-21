use sdl3::{
    EventSubsystem, IntegerOrSdlError, JoystickSubsystem,
    event::{Event, EventWatch, EventWatchCallback},
    joystick::{Joystick, JoystickId},
    keyboard::Scancode,
    sys::guid::SDL_GUID,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[cfg(windows)]
pub mod raw_input;

/// Every joystick plugged in (wheels, button boxes, pedals), kept open: SDL only reports the
/// buttons of the joysticks that are open.
pub struct Joysticks {
    subsystem: JoystickSubsystem,
    open: HashMap<JoystickId, Joystick>,
    /// SDL's DirectInput is off (see `main`): wheels come through Raw Input instead
    #[cfg(windows)]
    wheels: raw_input::Wheels,
}

impl Joysticks {
    pub fn new(subsystem: &JoystickSubsystem) -> Self {
        let mut this = Self {
            subsystem: subsystem.clone(),
            open: HashMap::new(),
            #[cfg(windows)]
            wheels: raw_input::Wheels::new(),
        };
        match subsystem.joysticks() {
            Ok(ids) => ids.into_iter().for_each(|id| this.open(id)),
            Err(e) => log::error!("Couldn't list the joysticks: {e}"),
        }
        return this;
    }

    /// Opens the joysticks plugged in later, and lets go of the ones unplugged.
    pub fn event(&mut self, event: &Event) {
        // Any event will do: the wheels' thread sends one to wake the main thread for this
        #[cfg(windows)]
        self.wheels.update(&self.subsystem);
        match *event {
            Event::JoyDeviceAdded { which, .. } => self.open(which),
            Event::JoyDeviceRemoved { which, .. } => {
                if let Some(joystick) = self.open.remove(&which) {
                    log::info!("Joystick unplugged: {}", joystick.name());
                }
            }
            _ => {}
        }
    }

    fn open(&mut self, id: JoystickId) {
        if self.open.contains_key(&id) {
            return;
        }
        match self.subsystem.open(id) {
            Ok(joystick) => {
                log::info!(
                    "Joystick: {} ({} buttons)",
                    joystick.name(),
                    joystick.num_buttons()
                );
                self.open.insert(id, joystick);
            }
            Err(e) => log::error!("Couldn't open joystick {}: {e}", id.raw()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Key(Scancode),
    Joystick(JoystickId, u8),
}

impl Button {
    pub fn to_config(
        self,
        joystick: &JoystickSubsystem,
    ) -> Result<ConfigButton, IntegerOrSdlError> {
        return Ok(match self {
            Button::Key(scancode) => ConfigButton::Key(scancode),
            Button::Joystick(id, button) => ConfigButton::Joystick {
                guid: joystick.open(id)?.guid().raw(),
                button,
            },
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigButton {
    Key(#[serde(with = "scancode")] Scancode),
    Joystick {
        #[serde(with = "guid")]
        guid: SDL_GUID,
        button: u8,
    },
}

impl ConfigButton {
    /// Whether `event` presses this button (key repeats aside).
    pub fn pressed(&self, event: &Event) -> bool {
        match (self, event) {
            (
                ConfigButton::Key(key),
                Event::KeyDown {
                    scancode: Some(scancode),
                    repeat: false,
                    ..
                },
            ) => key == scancode,
            (
                ConfigButton::Joystick { guid, button },
                Event::JoyButtonDown {
                    which, button_idx, ..
                },
            ) => button == button_idx && is_joystick(guid, *which),
            _ => false,
        }
    }

    /// Whether `event` lets go of this button.
    pub fn released(&self, event: &Event) -> bool {
        match (self, event) {
            (
                ConfigButton::Key(key),
                Event::KeyUp {
                    scancode: Some(scancode),
                    ..
                },
            ) => key == scancode,
            (
                ConfigButton::Joystick { guid, button },
                Event::JoyButtonUp {
                    which, button_idx, ..
                },
            ) => button == button_idx && is_joystick(guid, *which),
            _ => false,
        }
    }
}

/// Whether `which` is the joystick saved as `guid`. A wheel read through Raw Input (Windows) is a
/// virtual joystick, whose GUID isn't the one SDL's DirectInput gave the wheel before: it's the
/// same wheel if the vendor and product are.
fn is_joystick(guid: &SDL_GUID, which: JoystickId) -> bool {
    use sdl3::sys::joystick::{
        SDL_GetJoystickGUIDForID, SDL_GetJoystickGUIDInfo, SDL_GetJoystickProductForID,
        SDL_GetJoystickVendorForID, SDL_IsJoystickVirtual, SDL_JoystickID,
    };
    let id = SDL_JoystickID(which.raw());
    if unsafe { SDL_GetJoystickGUIDForID(id) } == *guid {
        return true;
    }
    if !unsafe { SDL_IsJoystickVirtual(id) } {
        return false;
    }
    let (mut vendor, mut product, mut version, mut crc) = (0, 0, 0, 0);
    unsafe { SDL_GetJoystickGUIDInfo(*guid, &mut vendor, &mut product, &mut version, &mut crc) };
    vendor != 0
        && unsafe { SDL_GetJoystickVendorForID(id) } == vendor
        && unsafe { SDL_GetJoystickProductForID(id) } == product
}

pub struct ButtonWatcher {
    _watch: EventWatch<ButtonWatcherCallback>,
    recv: tokio::sync::mpsc::UnboundedReceiver<Button>,
}

impl ButtonWatcher {
    pub fn new(event: &EventSubsystem) -> anyhow::Result<Self> {
        let (send, recv) = tokio::sync::mpsc::unbounded_channel();
        let watch = event.add_event_watch(ButtonWatcherCallback { send });
        Ok(Self {
            _watch: watch,
            recv,
        })
    }

    pub async fn next(&mut self) -> Option<Button> {
        return self.recv.recv().await;
    }
}

struct ButtonWatcherCallback {
    send: tokio::sync::mpsc::UnboundedSender<Button>,
}

impl EventWatchCallback for ButtonWatcherCallback {
    fn callback(&mut self, event: Event) {
        match event {
            Event::KeyDown {
                scancode: Some(scancode),
                ..
            } if !scancode.name().is_empty() => {
                let _ = self.send.send(Button::Key(scancode));
            }
            Event::JoyButtonDown {
                which, button_idx, ..
            } => {
                let _ = self.send.send(Button::Joystick(which, button_idx));
            }
            _ => {}
        }
    }
}

mod guid {
    use sdl3::sys::guid::SDL_GUID;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[inline]
    pub fn serialize<S: Serializer>(v: &SDL_GUID, s: S) -> Result<S::Ok, S::Error> {
        u128::from_le_bytes(v.data).serialize(s)
    }

    #[inline]
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SDL_GUID, D::Error> {
        Ok(SDL_GUID {
            data: u128::deserialize(d)?.to_le_bytes(),
        })
    }
}

mod scancode {
    use sdl3::keyboard::Scancode;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[inline]
    pub fn serialize<S: Serializer>(v: &Scancode, s: S) -> Result<S::Ok, S::Error> {
        let name = v.name();
        // SDL has unnamed keys and duplicate names (Return and Return2).
        if Scancode::from_name(name) == Some(*v) {
            name.serialize(s)
        } else {
            v.to_i32().serialize(s)
        }
    }

    #[inline]
    pub fn deserialize<'de, D>(d: D) -> Result<Scancode, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum SavedScancode {
            Name(String),
            Code(i32),
        }

        let key = match SavedScancode::deserialize(d)? {
            SavedScancode::Name(name) => Scancode::from_name(&name),
            SavedScancode::Code(code) => Scancode::from_i32(code),
        };
        return key.ok_or_else(|| {
            <D::Error as serde::de::Error>::custom("expected a valid scancode name or code")
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by the tests that initialize SDL: the `sdl3` crate only lets one thread at a time.
    pub(super) static SDL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn scancodes_round_trip_through_json() {
        for code in 0..Scancode::Count.to_i32() {
            let Some(key) = Scancode::from_i32(code) else {
                continue;
            };
            let saved = serde_json::to_vec(&ConfigButton::Key(key)).unwrap();
            let loaded: ConfigButton = serde_json::from_slice(&saved).unwrap();
            assert!(
                matches!(loaded, ConfigButton::Key(actual) if actual == key),
                "{key:?}"
            );
        }
    }

    #[test]
    fn keeps_legacy_key_names_and_rejects_invalid_keys() {
        assert_eq!(
            serde_json::to_value(ConfigButton::Key(Scancode::Backslash)).unwrap(),
            serde_json::json!({"Key": "\\"})
        );
        for value in [
            serde_json::json!({"Key": ""}),
            serde_json::json!({"Key": "not a key"}),
            serde_json::json!({"Key": -1}),
        ] {
            assert!(serde_json::from_value::<ConfigButton>(value).is_err());
        }
    }

    #[test]
    fn virtual_joysticks_match_saved_wheels_by_vendor_and_product() {
        use sdl3::sys::joystick::*;
        let _sdl = SDL.lock().unwrap_or_else(|e| e.into_inner());
        let sdl = sdl3::init().unwrap();
        let _joystick = sdl.joystick().unwrap();
        let attach = |vendor, product, name: &std::ffi::CStr| {
            let desc = SDL_VirtualJoystickDesc {
                vendor_id: vendor,
                product_id: product,
                nbuttons: 1,
                name: name.as_ptr(),
                ..Default::default()
            };
            let id = unsafe { SDL_AttachVirtualJoystick(&desc) };
            assert_ne!(id.0, 0, "{}", sdl3::get_error());
            id
        };
        let saved = attach(0x346e, 0x0006, c"saved");
        let same = attach(0x346e, 0x0006, c"same");
        let other = attach(0x346e, 0x0007, c"saved");
        let guid = unsafe { SDL_GetJoystickGUIDForID(saved) };
        assert_ne!(guid, unsafe { SDL_GetJoystickGUIDForID(same) });
        assert!(is_joystick(&guid, saved.0.into()));
        assert!(is_joystick(&guid, same.0.into()));
        assert!(!is_joystick(&guid, other.0.into()));
        // A GUID without a vendor can't match by it
        assert!(!is_joystick(&SDL_GUID { data: [0; 16] }, same.0.into()));
        for id in [saved, same, other] {
            unsafe { SDL_DetachVirtualJoystick(id) };
        }
    }

    #[test]
    fn watcher_ignores_unnamed_keys() {
        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let mut watcher = ButtonWatcherCallback { send };
        let unnamed = Scancode::Reserved;
        assert!(unnamed.name().is_empty());
        for key in [unnamed, Scancode::Backslash] {
            watcher.callback(Event::KeyDown {
                timestamp: 0,
                window_id: 0,
                keycode: None,
                scancode: Some(key),
                keymod: sdl3::keyboard::Mod::NOMOD,
                repeat: false,
                which: 0,
                raw: 0,
            });
        }
        assert_eq!(recv.try_recv().unwrap(), Button::Key(Scancode::Backslash));
        assert!(recv.try_recv().is_err());
    }
}
