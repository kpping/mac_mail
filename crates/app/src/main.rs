mod footer;
mod links;
mod model;
mod power;
mod prep;
mod settings;
mod selftest;
mod sync_bridge;
mod loader;
mod manage_ui;
mod syncboard;
mod ui;

use objc2::{runtime::ProtocolObject, MainThreadMarker};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

/// Default data folder: ~/Library/Application Support/mMail
fn default_store() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    format!("{home}/Library/Application Support/mMail")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    // --open-id=N and --tab=... are handed to the window through the environment
    for a in &args {
        if let Some(v) = a.strip_prefix("--open-id=") { std::env::set_var("MAIL_OPEN_ID", v); }
        if let Some(v) = a.strip_prefix("--only=") { std::env::set_var("MAIL_ONLY", v); }
        if let Some(v) = a.strip_prefix("--tab=") { std::env::set_var("MAIL_OPEN_TAB", v); }
    }
    prep::set_grid_tables(std::env::var_os("MMAIL_TABLE_GRID").is_some()); // data tables as real cells in the Rich tab: off unless asked for
    let fixture = has("--selftest-fixture");
    let selftest = has("--selftest") || fixture;
    let snapshot = args.iter().find_map(|a| a.strip_prefix("--snapshot=")).map(String::from);
    let dir = if fixture {
        let d = std::env::temp_dir().join(format!("mailapp-fixture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.to_string_lossy().into_owned()
    } else {
        args.iter().find(|a| !a.starts_with("--")).cloned().unwrap_or_else(default_store)
    };
    let _ = std::fs::create_dir_all(&dir);
    let store = mail_core::Store::open(&dir).expect("cannot open the mail store");
    if fixture { selftest::fixture(&store); }

    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let controller = ui::Controller::new(mtm, model::Model::empty(store), selftest, snapshot.clone(), dir.clone());
    app.setMainMenu(Some(&ui::build_menu(mtm, &controller)));
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    sync_bridge::set_controller(controller.clone());
    // Live sync only in normal runs: tests and snapshots must never touch the network.
    if !selftest && snapshot.is_none() && !has("--no-sync") {
        sync_bridge::start(dir);
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.run();
}
