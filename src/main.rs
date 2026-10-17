// Link libXfixes for click-through OSD windows (XFixesSetWindowShapeRegion etc.)
#[cfg(all(target_os = "linux", feature = "x11"))]
#[link(name = "Xfixes")]
unsafe extern "C" {}

mod app;
mod constants;
mod errors;
mod pulse;
mod ui;

use gdk::prelude::ApplicationExtManual;

use app::Application;

// glibc reserves a 64 MB malloc arena per malloc-ing thread, up to 8 * nproc, and
// returns freed memory to the arena instead of the OS. A long-lived process
// therefore accumulates pages that are unreachable but never reclaimed: 14
// arenas and 892 MB reserved for 13 threads measured on a live instance.
unsafe extern "C" {
    fn mallopt(param: i32, value: i32) -> i32;
}

const M_ARENA_MAX: i32 = -8;
// Two: enough that the GTK and PulseAudio threads do not share one lock.
const ARENA_MAX: i32 = 2;

/// Quiet by default; `VOLCTL_LOG=debug` (or `trace`) turns on the pulse thread's
/// lifecycle log, which is how a monitor stream that outlived its stream gets
/// traced on a machine that can't be reproduced in a lab.
fn log_level() -> tracing::Level {
    match std::env::var("VOLCTL_LOG").as_deref() {
        Ok("trace") => tracing::Level::TRACE,
        Ok("debug") => tracing::Level::DEBUG,
        _ => tracing::Level::INFO,
    }
}

fn main() -> gtk::glib::ExitCode {
    // Before any thread or allocation exists. No-op on non-glibc.
    unsafe { mallopt(M_ARENA_MAX, ARENA_MAX) };

    tracing_subscriber::fmt().with_max_level(log_level()).init();

    gtk::init().expect("Failed to initialize GTK.");

    let app = Application::default();
    app.run()
}
