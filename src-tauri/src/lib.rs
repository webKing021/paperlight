mod clipboard;
mod commands;
mod content;
mod db;
mod dupes;
mod error;
mod indexer;
mod paths;
mod search;
mod shell;
mod state;

use tauri::{Manager, RunEvent};

use crate::db::Db;
use crate::state::AppState;

/// Opens the index and starts everything that works on it.
fn start(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // PAPERLIGHT_DATA_DIR keeps a separate index (demos, screenshots, testing).
    let data_dir = match std::env::var_os("PAPERLIGHT_DATA_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => app.path().app_data_dir()?,
    };
    let db_path = data_dir.join("paperlight.db");
    let (db, damaged) = Db::open_or_replace(&db_path)?;
    if let Some(damaged) = damaged {
        let rescued = if damaged.all_rescued {
            "Your favourites, tags and settings were kept."
        } else {
            "Whatever could still be read was kept, but some favourites and tags may be missing."
        };
        shell::message(&format!(
            "Paperlight's index was damaged, so a new one was made. {rescued} Your documents are \
             not affected.\n\nThe damaged index is now called {}",
            damaged.moved_to.display()
        ));
    }
    indexer::seed_defaults(&db)?;
    app.manage(AppState::new(db));
    let reader = content::start(app.handle())?;
    *state::lock(&app.state::<AppState>().content_wake) = Some(reader);
    indexer::sync_on_launch_if_stale(app.handle())?;
    let indexed =
        db::roots::get_setting(&app.state::<AppState>().db.reader(), "last_scan_at")?.is_some();
    if indexed {
        if let Err(e) = indexer::watcher::restart(app.handle()) {
            eprintln!("paperlight: could not start watcher: {e}");
        }
    }
    shell::setup(app.handle())?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if std::env::args().nth(1).as_deref() == Some(content::worker::ARGUMENT) {
        // Started by Paperlight itself to read documents (see worker.rs).
        if let Err(e) = content::worker::serve(content::extract::extract) {
            eprintln!("paperlight: could not read documents: {e}");
        }
        return;
    }
    let app = tauri::Builder::default()
        // Must be first: a second launch just brings the running Paperlight forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            shell::focus_main(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        // In-app updates: checks the signed latest.json on GitHub Releases (see tauri.conf.json).
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(shell::AUTOSTART_NAME)
                .arg("--hidden")
                .build(),
        )
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| shell::on_hotkey(app, event.state()))
                .build(),
        )
        .setup(|app| {
            if let Err(e) = start(app) {
                // Nobody would see an error otherwise: there is no window yet.
                shell::message(&format!("Paperlight couldn't start.\n\n{e}"));
                std::process::exit(1);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_overview,
            commands::list_files,
            commands::search_files,
            commands::open_file,
            commands::reveal_file,
            commands::copy_file,
            commands::drag_file,
            commands::add_root,
            commands::remove_root,
            commands::set_root_enabled,
            commands::add_exclusion,
            commands::remove_exclusion,
            commands::start_scan,
            commands::cancel_scan,
            commands::set_favourite,
            commands::list_tags,
            commands::create_tag,
            commands::update_tag,
            commands::delete_tag,
            commands::set_file_tag,
            commands::file_details,
            commands::preview_pdf,
            commands::shell_info,
            commands::set_autostart,
            commands::set_hotkey,
            commands::set_theme,
            commands::main_ready,
            commands::open_website,
            commands::hide_quick,
            commands::show_main,
            commands::get_settings,
            commands::reset_index,
            commands::storage_insights,
            commands::find_duplicates,
            commands::list_formats,
            commands::set_formats,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Paperlight");

    app.run(|_app, event| {
        // Closing the last window keeps Paperlight in the tray (watching files). Only "Quit"
        // from the tray menu, which exits with a code, really ends the app.
        if let RunEvent::ExitRequested { api, code, .. } = event {
            if code.is_none() {
                api.prevent_exit();
            }
        }
    });
}
