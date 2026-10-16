use std::cell::RefCell;
use std::error::Error;

use gtk::prelude::*;
use gtk::{AlertDialog, Window, glib};

thread_local! {
    // Message of the dialog currently on screen, cleared when it is dismissed.
    static OPEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Show an error dialog. Safe to call from any thread.
///
/// Uses `MainContext::invoke` to marshal to the GTK main thread,
/// so callers from the Pulse thread, tray thread, or async tasks
/// don't need to worry about threading.
///
/// At most one dialog is ever on screen. Nothing dismisses these on its own, so
/// a failing operation would otherwise stack one modal per retry; later errors
/// are logged instead.
pub fn show_error<E: Error + 'static>(err: &E) {
    let message = err.to_string();
    let title = std::any::type_name::<E>()
        .rsplit("::")
        .next()
        .unwrap_or("Error");

    glib::MainContext::default().invoke(move || {
        if let Some(on_screen) = OPEN.with(|open| open.borrow().clone()) {
            tracing::warn!(error = %message, open = %on_screen, "error dialog already on screen");
            return;
        }

        let dialog = AlertDialog::default();
        dialog.set_message(&message);
        dialog.set_detail(&format!("{} - volctl", title));
        dialog.set_buttons(&["OK"]);

        OPEN.with(|open| *open.borrow_mut() = Some(message));
        dialog.choose(
            transient_parent().as_ref(),
            None::<&gtk::gio::Cancellable>,
            move |_| {
                OPEN.with(|open| *open.borrow_mut() = None);
            },
        );
    });
}

/// A parentless dialog cannot be grouped with the app by the WM. Tray-only runs
/// have no window to attach to, so `None` stays normal.
fn transient_parent() -> Option<Window> {
    gtk::gio::Application::default()
        .and_downcast::<gtk::Application>()?
        .active_window()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_error_does_not_stack_another_dialog() {
        if gtk::init().is_err() {
            eprintln!("skipped: needs a display");
            return;
        }

        let ctx = glib::MainContext::default();
        let show = |message: &str| {
            show_error(&std::io::Error::other(message));
            while ctx.pending() {
                ctx.iteration(false);
            }
        };

        let before = gtk::Window::list_toplevels().len();
        show("first");
        let after_first = gtk::Window::list_toplevels().len();
        show("second");

        assert_eq!(after_first - before, 1, "first error opens one dialog");
        assert_eq!(
            gtk::Window::list_toplevels().len(),
            after_first,
            "second error must reuse the screen, not stack a dialog"
        );
    }
}
