use std::time::Duration;

use gdk::prelude::ApplicationExtManual;
use gdk::subclass::prelude::{ApplicationImpl, ApplicationImplExt};
use glib::clone;
use glib::subclass::types::ObjectSubclassExt;
use gtk::prelude::SettingsExt;
use ksni::blocking::TrayMethods;

use crate::constants::{MAX_NATURAL_VOL, SETTINGS_MOUSE_WHEEL_STEP, SETTINGS_USE_SYMBOLIC_ICONS};
use crate::ui::dialog::show_error;
use crate::ui::osd::OsdController;
use crate::ui::tray::{TrayMessage, VolctlTray};

use super::super::Application as App;
use super::Application;

impl ApplicationImpl for Application {
    fn activate(&self) {
        self.parent_activate();

        // Everything below is one-time startup, not "bring the app forward":
        // re-running it adds another tray registration and timer, and PulseAudio
        // answers the second connect with "Bad state". Returning before hold()
        // also keeps the first guard instead of replacing it.
        if self.activated.get() {
            tracing::debug!("activate: already initialised, ignoring re-activation");
            return;
        }
        self.activated.set(true);

        // Prevent GTK main loop from exiting without window.
        *self.hold_guard.borrow_mut() = Some(self.obj().hold());

        // Load the user's osd.css, if any
        crate::ui::osd::user_css::init();

        // Create OSD controller (window creation needs GTK to be initialised)
        #[cfg(feature = "x11")]
        let osd_controller =
            OsdController::new(&self.settings, self.x11_context, self.display_type);
        #[cfg(not(feature = "x11"))]
        let osd_controller = OsdController::new(&self.settings, self.display_type);
        *self.osd_controller.borrow_mut() = Some(osd_controller);

        self.init_tray();
        self.init_pulse();
    }
}

impl Application {
    fn init_pulse(&self) {
        // Connect to PulseAudio
        if let Err(e) = self.pulse.borrow_mut().connect() {
            tracing::error!(error = %e, "Failed to connect PulseAudio");
            show_error(&e);
            return;
        }

        // Periodically update widgets from PulseAudio
        let app = self.obj();
        let source_id = glib::timeout_add_local(
            Duration::from_millis(1000 / 30),
            clone!(
                #[strong]
                app,
                move || {
                    app.update();
                    glib::ControlFlow::Continue
                }
            ),
        );
        *self.update_timer.borrow_mut() = Some(source_id);
    }

    fn init_tray(&self) {
        // Tray service lives in another thread, so we communicate via a channel.
        // https://gtk-rs.org/gtk4-rs/stable/latest/book/main_event_loop.html#channels
        let (tx, rx) = async_channel::bounded::<TrayMessage>(1);

        // Start tray service
        let use_symbolic_icons = self.settings.boolean(SETTINGS_USE_SYMBOLIC_ICONS);
        self.use_symbolic_icons.set(use_symbolic_icons);
        let tray = VolctlTray {
            tx,
            volume: 0,
            muted: false,
            use_symbolic_icons,
        };

        // A tray host (waybar, swaync, ...) started from the same autostart hook
        // is usually not on the bus yet, so keep running and let ksni register as
        // soon as a StatusNotifierWatcher shows up. Without this volctl died on
        // Hyprland autostart, see https://github.com/buzz/volctl/issues/96
        match tray.assume_sni_available(true).spawn() {
            Ok(handle) => *self.tray_handle.borrow_mut() = Some(handle),
            Err(e) => {
                tracing::error!(error = %e, "Failed to spawn system tray");
                show_error(&e);
                self.obj().request_quit();
                return;
            }
        }

        // Listen for messages from the tray thread
        let settings_clone = self.settings.clone();
        let app = self.obj();
        glib::spawn_future_local(clone!(
            #[weak]
            app,
            async move {
                while let Ok(msg) = rx.recv().await {
                    match msg {
                        TrayMessage::About => App::show_about(),
                        TrayMessage::Activate(x, y) => app.toggle_mixer_popup(x, y),
                        TrayMessage::ExternalMixer => app.external_mixer(),
                        TrayMessage::Mute => app.toggle_muted_active_sink_volume(),
                        TrayMessage::Preferences => App::show_prefs(),
                        TrayMessage::Scroll(delta) => {
                            let step = settings_clone.int(SETTINGS_MOUSE_WHEEL_STEP);
                            app.change_active_sink_volume(
                                // scale step (in %) to MAX_NATURAL_VOL
                                (-delta as f32 * (step as f32 / 100.0) * MAX_NATURAL_VOL as f32)
                                    .round() as i32,
                            );
                        }
                        TrayMessage::Quit => {
                            app.request_quit();
                            break;
                        }
                    }
                }
            }
        ));
    }
}
