//! The desktop window. Downloads run in the background worker, which this same
//! program becomes when it is started with `--data-dir <folder> worker`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    if let Some(data_dir) = worker_folder(std::env::args_os().skip(1).collect()) {
        let ended_well = dame_core::runtime().is_ok_and(|runtime| {
            runtime.block_on(dame_worker::run(&data_dir, Duration::from_secs(10)))
        });
        return match ended_well {
            true => ExitCode::SUCCESS,
            false => ExitCode::FAILURE,
        };
    }
    let data_dir = std::env::var_os("DM_DATA_DIR")
        .map(PathBuf::from)
        .or_else(dame_worker::default_data_dir)
        .and_then(|dir| std::path::absolute(dir).ok());
    let Some(data_dir) = data_dir else {
        eprintln!("error: cannot find a data folder; set DM_DATA_DIR");
        return ExitCode::FAILURE;
    };
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(commands::App::new(data_dir))
        .invoke_handler(tauri::generate_handler![
            commands::request,
            commands::restart_worker,
            commands::start_info,
            commands::free_space,
            commands::pick_folder,
            commands::open_file,
            commands::show_file,
        ])
        .run(tauri::generate_context!());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The arguments that `dame_worker` starts its worker with.
fn worker_folder(args: Vec<std::ffi::OsString>) -> Option<PathBuf> {
    match &args[..] {
        [flag, dir, worker] if flag == "--data-dir" && worker == "worker" => Some(dir.into()),
        _ => None,
    }
}
