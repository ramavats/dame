//! What the page can ask for.

use std::path::{Path, PathBuf};

use dame_core::{Kind, Status};
use dame_worker::{Client, Error, Item, Reply, Request, Settings};
use serde::Serialize;
use tauri::{State, Window};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Mutex;

pub struct App {
    data_dir: PathBuf,
    link: Mutex<Link>,
}

/// One connection, used by one request at a time. It keeps the worker from ending
/// while the window is open.
#[derive(Default)]
struct Link {
    client: Option<Client>,
    /// Sent again if the worker had to be started anew.
    settings: Settings,
    started_queue: bool,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    message: String,
    /// The running worker belongs to another version and has to be restarted.
    other_version: bool,
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure {
            other_version: matches!(e, Error::OtherVersion),
            message: e.to_string(),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure {
            message,
            other_version: false,
        }
    }
}

type Result<T, E = Failure> = std::result::Result<T, E>;

impl App {
    pub fn new(data_dir: PathBuf) -> Self {
        App {
            data_dir,
            link: Mutex::default(),
        }
    }

    async fn ask(&self, request: Request) -> Result<Reply> {
        let mut link = self.link.lock().await;
        if let Request::Configure(new) = &request {
            link.remember(new);
        }
        let only_reads = matches!(
            request,
            Request::List | Request::Find { .. } | Request::Inspect { .. } | Request::Settings
        );
        let first_try = link.ask(&self.data_dir, &request).await;
        match first_try {
            // Anything else might have been carried out already.
            Err(Error::Lost(_)) if only_reads => Ok(link.ask(&self.data_dir, &request).await?),
            other => Ok(other?),
        }
    }

    async fn find(&self, id: String) -> Result<Item> {
        match self.ask(Request::Find { id }).await? {
            Reply::Item(item) => Ok(item),
            _ => Err("unexpected answer from the background worker"
                .to_string()
                .into()),
        }
    }
}

impl Link {
    async fn ask(&mut self, data_dir: &Path, request: &Request) -> dame_worker::Result<Reply> {
        let client = match &mut self.client {
            Some(client) => client,
            None => {
                let program = std::env::current_exe()?;
                let mut client = Client::connect_or_spawn(data_dir, &program).await?;
                if self.settings != Settings::default() {
                    let settings = Request::Configure(self.settings.clone());
                    client.request(&settings).await?;
                }
                // Continue what a restart of the computer interrupted. Only once: if the
                // user stops the worker with `dm stop`, that must not be undone.
                if !self.started_queue {
                    client.request(&Request::StartQueued).await?;
                    self.started_queue = true;
                }
                self.client.insert(client)
            }
        };
        let reply = client.request(request).await;
        if matches!(reply, Err(Error::Lost(_))) {
            self.client = None;
        }
        reply
    }

    fn remember(&mut self, new: &Settings) {
        let s = &mut self.settings;
        s.max_active = new.max_active.or(s.max_active);
        s.max_per_host = new.max_per_host.or(s.max_per_host);
        s.max_segments = new.max_segments.or(s.max_segments);
        s.max_retries = new.max_retries.or(s.max_retries);
        s.rate_limit = new.rate_limit.or(s.rate_limit);
    }
}

/// Everything about downloads goes through here; the worker checks the input.
#[tauri::command]
pub async fn request(app: State<'_, App>, request: Request) -> Result<Reply> {
    match request {
        Request::Hello { .. } | Request::Stop | Request::Wait { .. } => {
            Err("not available from the window".to_string().into())
        }
        Request::Add(new) if !new.dest_dir.is_absolute() => Err(
            "“Save to” needs a complete folder path. Use Choose to pick one."
                .to_string()
                .into(),
        ),
        request => app.ask(request).await,
    }
}

/// Replace a worker that belongs to another version. Its downloads go back in the queue.
#[tauri::command]
pub async fn restart_worker(app: State<'_, App>) -> Result<()> {
    let mut link = app.link.lock().await;
    link.client = None;
    link.started_queue = false;
    if let Some(old) = Client::connect(&app.data_dir).await? {
        old.stop().await?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct StartInfo {
    downloads: Option<PathBuf>,
    platform: &'static str,
    version: &'static str,
}

#[tauri::command]
pub fn start_info() -> StartInfo {
    StartInfo {
        downloads: dirs::download_dir().or_else(dirs::home_dir),
        platform: std::env::consts::OS,
        version: env!("CARGO_PKG_VERSION"),
    }
}

/// Bytes free and in total on the disk that holds this folder.
#[tauri::command]
pub async fn free_space(folder: PathBuf) -> Option<(u64, u64)> {
    let disk = fs4::statvfs(folder).ok()?;
    Some((disk.available_space(), disk.total_space()))
}

#[tauri::command]
pub async fn pick_folder(window: Window, start: PathBuf) -> Option<PathBuf> {
    let dialog = window
        .dialog()
        .file()
        .set_parent(&window)
        .set_directory(start);
    let (send, receive) = tokio::sync::oneshot::channel();
    dialog.pick_folder(move |folder| {
        let _ = send.send(folder);
    });
    receive.await.ok()??.into_path().ok()
}

/// Open a finished file with its usual program. Programs are only shown in their
/// folder: nothing that was downloaded is ever run from here.
#[tauri::command]
pub async fn open_file(app: State<'_, App>, id: String) -> Result<()> {
    let item = app.find(id).await?;
    if item.status != Status::Completed {
        return Err("this download is not finished yet".to_string().into());
    }
    // Judged by the name, whatever type the user has filed it under.
    if Kind::of(&item.filename) == Kind::Program || is_script(&item.filename) {
        return reveal(&item);
    }
    if !item.path.exists() {
        return Err(gone(&item));
    }
    tauri_plugin_opener::open_path(&item.path, None::<&str>)
        .map_err(|e| format!("could not open {}: {e}", item.filename).into())
}

/// Other names that run when they are opened.
fn is_script(filename: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "bat",
        "cmd",
        "com",
        "scr",
        "pif",
        "cpl",
        "ps1",
        "vbs",
        "vbe",
        "js",
        "jse",
        "wsf",
        "wsh",
        "hta",
        "jar",
        "lnk",
        "url",
        "reg",
        "msc",
        "msp",
        "mst",
        "appx",
        "appxbundle",
        "msixbundle",
        "application",
        "gadget",
        "sh",
        "command",
        "desktop",
        "run",
        "py",
        "pyw",
        "app",
        "chm",
        "settingcontent-ms",
        "library-ms",
        "search-ms",
    ];
    // Windows ignores dots and spaces at the end.
    let name = filename.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| EXTENSIONS.contains(&extension))
}

#[tauri::command]
pub async fn show_file(app: State<'_, App>, id: String) -> Result<()> {
    reveal(&app.find(id).await?)
}

fn reveal(item: &Item) -> Result<()> {
    let folder = item.path.parent().unwrap_or(&item.path).to_path_buf();
    let file = [&item.path, &item.part_path]
        .into_iter()
        .find(|p| p.exists());
    let shown = match file {
        Some(file) => tauri_plugin_opener::reveal_item_in_dir(file),
        None if item.status == Status::Completed => return Err(gone(item)),
        None => tauri_plugin_opener::open_path(folder, None::<&str>),
    };
    shown.map_err(|e| format!("could not open the folder: {e}").into())
}

fn gone(item: &Item) -> Failure {
    format!("{} was moved or deleted", item.filename).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_that_runs_is_opened() {
        for name in ["a.BAT", "photo.jpg.lnk", "x.ps1", "x.cmd. .", "run.sh"] {
            assert!(is_script(name), "{name}");
        }
        for name in ["a.pdf", "notes.txt", "js", "a.zip"] {
            assert!(!is_script(name), "{name}");
        }
    }
}
