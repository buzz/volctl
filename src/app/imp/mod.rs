use std::cell::{Cell, RefCell};
use std::process::Child;
use std::rc::Rc;

use glib::SourceId;
use glib::subclass::object::ObjectImpl;
use glib::subclass::types::ObjectSubclass;
use gtk::gio;
use gtk::subclass::prelude::GtkApplicationImpl;
use ksni::blocking::Handle;

use crate::constants::{SETTINGS_PATH, SETTINGS_SCHEMA_KEY};
use crate::pulse::Pulse;
use crate::ui::osd::OsdController;
use crate::ui::utils::{DisplayType, get_display_type};
#[cfg(feature = "x11")]
use crate::ui::x11::X11Context;
use crate::ui::{mixer_window::MixerWindow, tray::VolctlTray};

mod activate;

pub struct Application {
    pub(super) hold_guard: RefCell<Option<gio::ApplicationHoldGuard>>,
    pub(super) mixer_child: RefCell<Option<Child>>,
    pub(super) mixer_window: Rc<RefCell<Option<MixerWindow>>>,
    pub(super) osd_controller: RefCell<Option<OsdController>>,
    pub(super) pulse: Rc<RefCell<Pulse>>,
    pub(super) settings: gio::Settings,
    pub(super) tray_handle: RefCell<Option<Handle<VolctlTray>>>,
    #[cfg(feature = "x11")]
    pub(super) x11_context: Option<X11Context>,

    pub(super) display_type: DisplayType,
    // Timer for periodic PulseAudio updates
    pub(super) update_timer: RefCell<Option<SourceId>>,

    // Previous values (tray icon)
    pub(super) volume: Cell<u32>,
    pub(super) muted: Cell<bool>,
    pub(super) use_symbolic_icons: Cell<bool>,

    // Startup work runs on the first activation only.
    pub(super) activated: Cell<bool>,
}

#[glib::object_subclass]
impl ObjectSubclass for Application {
    const NAME: &'static str = "VolctlApplication";
    type Type = super::Application;
    type ParentType = gtk::Application;
}

impl ObjectImpl for Application {}

impl GtkApplicationImpl for Application {}

impl Default for Application {
    fn default() -> Self {
        let pulse_instance = Pulse::new();
        let settings = gio::Settings::with_path(SETTINGS_SCHEMA_KEY, SETTINGS_PATH);

        #[cfg(feature = "x11")]
        #[allow(unused_assignments)] // initial None is overwritten in the X11 arm
        let mut x11_context = None;
        let display_type = match get_display_type() {
            #[cfg(feature = "x11")]
            Ok(DisplayType::X11) => {
                x11_context = Some(X11Context::new().expect("X11 context required on X11 display"));
                DisplayType::X11
            }
            #[cfg(feature = "wayland")]
            Ok(DisplayType::Wayland) => DisplayType::Wayland,
            // Catch-all: satisfies exhaustiveness when one feature is disabled.
            #[allow(unreachable_patterns)]
            Ok(other) => unreachable!(
                "get_display_type returned Ok({other:?}) but no matching feature is compiled"
            ),
            Err(e) => {
                tracing::error!(error = %e, "Failed to detect display type, assuming Wayland");
                #[cfg(feature = "wayland")]
                {
                    DisplayType::Wayland
                }
                #[cfg(not(feature = "wayland"))]
                {
                    eprintln!("Error: {e}");
                    eprintln!("Aborting.");
                    std::process::exit(1);
                }
            }
        };

        Self {
            hold_guard: RefCell::from(None),
            mixer_child: RefCell::from(None),
            mixer_window: Rc::new(RefCell::new(None)),
            osd_controller: RefCell::from(None),
            pulse: Rc::from(RefCell::from(pulse_instance)),
            settings,
            tray_handle: RefCell::from(None),
            update_timer: RefCell::from(None),
            #[cfg(feature = "x11")]
            x11_context,
            display_type,
            volume: Cell::new(0),
            muted: Cell::new(false),
            use_symbolic_icons: Cell::new(true),
            activated: Cell::new(false),
        }
    }
}
