mod choco;
mod desktop;
mod detect;
mod download;
mod env_path;
mod folder_dialog;
mod installer;
mod logger;
mod msix;
mod msstore;
mod msstore_soap;
mod paths;
mod portable;
mod process;
mod residue;
mod shortcuts;
mod start_menu;
mod store;
mod techpowerup;
mod webapp;

use detect::AppStatus;
use download::{SharedDownloads, TaskSnapshot, TaskState};
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use store::{InstalledInfo, Settings};
use tauri::async_runtime;
use tauri::{AppHandle, Emitter, Manager, State};

/// The Start Menu folder the store publishes itself under. Its own folder, and
/// not a loose shortcut, because that is the shape Open-Shell lists.
const CENTER_START_MENU_FOLDER: &str = "WinSlimCenter";

/// The terminal the store ships. While it came as a zip the store unpacked, the
/// store published it in the Start Menu itself, under
/// [`LEGACY_TERMINAL_SHORTCUT`]. It now comes as a setup that publishes its own
/// entry and whose uninstaller takes it back, so the store's only remaining
/// job is withdrawing the old one.
const TERMINAL_APP_ID: &str = "winslim_terminal";

/// Folder and shortcut name of the Start Menu entry the store wrote for the
/// unpacked terminal. Fixed rather than read from the card: renaming the card
/// must not leave the old shortcut behind.
const LEGACY_TERMINAL_SHORTCUT: &str = "WinSlimTerminal";

const VISIBLE_CATALOG_SECTIONS: [&str; 9] = [
    "Juegos",
    "Emuladores",
    "Navegadores",
    "Desarrollo",
    "IA",
    "Utilidades",
    "Multimedia",
    "Productividad",
    "Social y Comunicación",
];

fn is_visible_catalog_section(section: &str) -> bool {
    VISIBLE_CATALOG_SECTIONS.contains(&section)
}

pub struct AppState {
    pub catalog_path: Mutex<PathBuf>,
    pub catalog: Mutex<Vec<Value>>,
    pub repo_entries: Mutex<HashMap<String, Value>>,
    pub installed: Mutex<HashMap<String, InstalledInfo>>,
    pub statuses: Mutex<HashMap<String, AppStatus>>,
    /// Applications whose state nothing has answered for yet: neither the quick
    /// start-up pass nor the previous session's snapshot. The interface shows
    /// them as being checked until the first complete scan empties this.
    pub status_pending: Mutex<HashSet<String>>,
    pub settings: Mutex<Settings>,
    pub downloads: SharedDownloads,
}

impl AppState {
    // Search results must remain detectable after the installer returns, without
    // writing third-party search results into the user's catalog file.
    fn detection_catalog(&self) -> Vec<Value> {
        let mut catalog = self.catalog.lock().clone();
        for entry in self.repo_entries.lock().values() {
            if !catalog.iter().any(|item| item.get("id") == entry.get("id")) {
                catalog.push(entry.clone());
            }
        }
        catalog
    }
}

#[derive(Clone, Serialize)]
struct DlEvent {
    tasks: Vec<TaskSnapshot>,
}

#[derive(Clone, Serialize)]
struct BackgroundProgressEvent {
    stage: &'static str,
    message: &'static str,
    progress: u8,
}

fn emit_background_progress(
    app: Option<&AppHandle>,
    stage: &'static str,
    message: &'static str,
    progress: u8,
) {
    if let Some(app) = app {
        let _ = app.emit(
            "background-progress",
            BackgroundProgressEvent {
                stage,
                message,
                progress,
            },
        );
    }
    logger::debug(
        "background-progress",
        format!("etapa={stage}, progreso={progress}, mensaje={message}"),
    );
}

const DOWNLOAD_EVENT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

struct DownloadEventThrottle {
    last_emit: Option<std::time::Instant>,
    scheduled: bool,
}

static DOWNLOAD_EVENT_THROTTLE: Mutex<DownloadEventThrottle> = Mutex::new(DownloadEventThrottle {
    last_emit: None,
    scheduled: false,
});
static DOWNLOAD_CLEANUP_SCHEDULED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static DOWNLOAD_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn acquire_download_slot(
    flags: &download::DownloadFlags,
) -> Result<tokio::sync::SemaphorePermit<'static>, String> {
    if flags.cancel.load(Ordering::SeqCst) {
        return Err(installer::CANCELLED_MARKER.to_string());
    }
    // Keep one waiter registered with the fair semaphore. Recreating the
    // acquire future on every cancellation poll moved a queued task to the back
    // every 100 ms and could let newer downloads overtake it indefinitely.
    let acquire = DOWNLOAD_SLOTS.acquire();
    tokio::pin!(acquire);
    loop {
        tokio::select! {
            permit = &mut acquire => {
                return permit
                    .map_err(|_| "La cola de descargas se cerró inesperadamente.".into());
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {
                if flags.cancel.load(Ordering::SeqCst) {
                    return Err(installer::CANCELLED_MARKER.to_string());
                }
            }
        }
    }
}

fn emit_dl_now(app: &AppHandle, state: &AppState) {
    let (tasks, should_schedule_cleanup) = {
        let mut downloads = state.downloads.lock();
        downloads.prune_finished();
        (downloads.snapshots(), downloads.has_cleanup_pending())
    };
    // The downloads mutex is deliberately gone before invoking frontend code.
    let _ = app.emit("downloads-changed", DlEvent { tasks });

    if should_schedule_cleanup
        && DOWNLOAD_CLEANUP_SCHEDULED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let app_handle = app.clone();
        async_runtime::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            DOWNLOAD_CLEANUP_SCHEDULED.store(false, Ordering::Release);
            let state = app_handle.state::<AppState>();
            emit_dl(&app_handle, &state);
        });
    }
}

/// Coalesce progress bursts to five snapshots per second. State transitions are
/// still delivered promptly, while fast network chunks no longer serialize and
/// send hundreds of identical task arrays through IPC.
fn emit_dl(app: &AppHandle, state: &AppState) {
    let delay = {
        let mut throttle = DOWNLOAD_EVENT_THROTTLE.lock();
        let elapsed = throttle
            .last_emit
            .map(|last| last.elapsed())
            .unwrap_or(DOWNLOAD_EVENT_INTERVAL);
        if elapsed >= DOWNLOAD_EVENT_INTERVAL {
            throttle.last_emit = Some(std::time::Instant::now());
            throttle.scheduled = false;
            None
        } else if throttle.scheduled {
            return;
        } else {
            throttle.scheduled = true;
            Some(DOWNLOAD_EVENT_INTERVAL - elapsed)
        }
    };

    if let Some(delay) = delay {
        let app_handle = app.clone();
        async_runtime::spawn(async move {
            tokio::time::sleep(delay).await;
            {
                let mut throttle = DOWNLOAD_EVENT_THROTTLE.lock();
                throttle.last_emit = Some(std::time::Instant::now());
                throttle.scheduled = false;
            }
            let state = app_handle.state::<AppState>();
            emit_dl_now(&app_handle, &state);
        });
    } else {
        emit_dl_now(app, state);
    }
}

// Detection is expensive and several UI/background actions can request it at
// the same time. One worker performs it; requests that arrived while that scan
// was running reuse its result. Catalog/installed mutations carry a separate
// generation so a scan based on old inputs is never committed over new data.
static STATUS_SCAN_LOCK: Mutex<()> = Mutex::new(());
static STATUS_SOURCE_LOCK: Mutex<()> = Mutex::new(());
static STATUS_SCAN_REQUESTED: AtomicU64 = AtomicU64::new(0);
static STATUS_SCAN_COMPLETED: AtomicU64 = AtomicU64::new(0);
static STATUS_SOURCE_GENERATION: AtomicU64 = AtomicU64::new(0);
static UPDATE_CHECK_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static UPDATE_CHECK_REQUESTED: AtomicU64 = AtomicU64::new(0);
static UPDATE_CHECK_COMPLETED: AtomicU64 = AtomicU64::new(0);
static UPDATE_CHECK_COVERED_GENERATION: AtomicU64 = AtomicU64::new(0);
static STARTUP_CLEANUP_SCHEDULED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn mark_status_sources_changed() {
    STATUS_SOURCE_GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn schedule_startup_cleanup(app: AppHandle) {
    if STARTUP_CLEANUP_SCHEDULED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    // Initial detection owns the disk first. Package staging is disposable and
    // can wait until the first complete scan has already reached the GUI.
    async_runtime::spawn(async move {
        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        loop {
            // Do not put the four-permit maintenance waiter in front of work
            // that is already visible in the user's queue. Tokio semaphores
            // are fair, so such a waiter would otherwise head-of-line block
            // every later one-permit download while it waited for all slots.
            if app.state::<AppState>().downloads.lock().has_active_tasks() {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                continue;
            }
            // Owning every slot closes the check/purge race: a new request may
            // enter the visible queue, but cannot create staging until this
            // cleanup has finished.
            let Ok(all_slots) = DOWNLOAD_SLOTS.acquire_many(4).await else {
                return;
            };
            let state = app.state::<AppState>();
            if state.downloads.lock().has_active_tasks() {
                drop(all_slots);
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                continue;
            }
            let _ = async_runtime::spawn_blocking(move || {
                let _slots = all_slots;
                paths::purge_retired_folders();
                let (removed, freed) = paths::purge_downloads();
                if removed > 0 {
                    logger::info(
                        "startup-cleanup",
                        format!(
                            "Paquetes descargados eliminados: {removed}, espacio liberado: {:.1} MB",
                            freed as f64 / (1024.0 * 1024.0)
                        ),
                    );
                }
            })
            .await;
            break;
        }
    });
}

fn scan_detection_sources(
    app: Option<&AppHandle>,
) -> (Vec<detect::SystemApp>, Vec<detect::StartApp>, String) {
    // Registry, Start Menu and WinGet do not depend on one another. Starting
    // them together makes the scan cost approximately the slowest source rather
    // than the sum of all three.
    std::thread::scope(|scope| {
        let system_task = scope.spawn(detect::scan_installed_programs);
        let start_apps_task = scope.spawn(detect::scan_start_apps);
        let winget_task = scope.spawn(detect::scan_winget_packages);

        emit_background_progress(
            app,
            "registry",
            "Revisando aplicaciones registradas en Windows...",
            15,
        );
        let system = system_task.join().unwrap_or_else(|_| {
            logger::error(
                "status",
                "Falló la lectura paralela del registro de Windows.",
            );
            Vec::new()
        });
        emit_background_progress(
            app,
            "start-apps",
            "Localizando aplicaciones y accesos ejecutables...",
            40,
        );
        let start_apps = start_apps_task.join().unwrap_or_else(|_| {
            logger::error("status", "Falló la lectura paralela del menú Inicio.");
            Vec::new()
        });
        emit_background_progress(
            app,
            "winget",
            "Consultando paquetes administrados por Winget...",
            62,
        );
        let winget_packages = winget_task.join().unwrap_or_else(|_| {
            logger::error("status", "Falló la consulta paralela de WinGet.");
            String::new()
        });
        (system, start_apps, winget_packages)
    })
}

/// Opens the window with what the previous session last knew.
///
/// The quick start-up pass only answers for what the store can confirm without
/// asking Windows: its own installations, web-app shortcuts, components and
/// Velopack manifests. Everything else reads "not installed" until the full
/// scan returns, which on a cold disk is seconds. The last committed scan fills
/// those gaps; the ids nothing can answer for yet are returned, so the
/// interface shows them as being checked instead of offering to install them.
fn seed_statuses_from_snapshot(
    catalog: &[Value],
    statuses: &mut HashMap<String, AppStatus>,
    snapshot: &HashMap<String, AppStatus>,
) -> HashSet<String> {
    let mut pending = HashSet::new();
    for entry in catalog {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(current) = statuses.get_mut(id) else {
            continue;
        };
        let confirmed = current.installed
            || matches!(
                entry.get("source_type").and_then(Value::as_str),
                Some("component" | "webapp")
            );
        match snapshot.get(id) {
            Some(previous) if confirmed => {
                // Same installation as last time: what the last update check
                // said about it still stands until the next one answers.
                if previous.installed && current.installed && previous.version == current.version {
                    current.update_available = previous.update_available;
                    current.latest_version = previous.latest_version.clone();
                    current.pending_restart = previous.pending_restart;
                }
            }
            // Not there last time either; the quick pass already says so, with
            // the catalog's current version rather than last session's.
            Some(previous) if !previous.installed => {}
            // `installed.json` is the whole truth about the store's own
            // installations, and it no longer lists this one: whatever is
            // there now, only the scan can tell.
            Some(previous) if previous.origin != "center" => *current = previous.clone(),
            _ if confirmed => {}
            _ => {
                pending.insert(id.to_string());
            }
        }
        // La instantánea anterior puede traer una oferta de WinGet para el
        // launcher clásico. Conservamos la instalación, pero hasta consultar
        // el canal del instalador no sabemos si su versión es más reciente.
        if redirect_version_source(entry).is_some() {
            apply_redirect_version(current, None);
        }
    }
    pending
}

static STATUS_SNAPSHOT_WRITE: Mutex<()> = Mutex::new(());

/// Saves what the next start-up opens with. The map is read inside the write
/// lock, so whichever of two writers goes last writes the newest statuses
/// rather than the ones it happened to capture first.
fn persist_status_snapshot(state: &AppState) {
    let _write = STATUS_SNAPSHOT_WRITE.lock();
    let statuses = state.statuses.lock().clone();
    if let Err(error) = store::save_status_snapshot(&statuses) {
        logger::debug(
            "status",
            format!("No se pudo guardar la instantánea de estados: {error}"),
        );
    }
}

fn preserve_update_metadata(
    previous: &HashMap<String, AppStatus>,
    rebuilt: &mut HashMap<String, AppStatus>,
) {
    for (app_id, status) in rebuilt.iter_mut() {
        let Some(old) = previous.get(app_id) else {
            continue;
        };
        if status.installed && old.installed && status.version == old.version {
            status.update_available = old.update_available;
            status.latest_version = old.latest_version.clone();
            // A rescan cannot see a staged package — that is the whole problem —
            // so the pending restart is carried across and only ever cleared by
            // `settle_pending_restart`, which asks Windows directly.
            status.pending_restart = old.pending_restart;
            settle_pending_restart(status);
        }
    }
}

/// Works out whether a packaged application that was updated while it was
/// running has been restarted since.
///
/// Windows applies the staged package once the last of its processes exits, and
/// tells nobody. The answer has to be asked for, which is one registry read, so
/// it is asked on every status pass — and it is the only thing that takes the
/// "reinicia la aplicación" notice off the card and leaves the version right.
fn settle_pending_restart(status: &mut AppStatus) {
    if !status.pending_restart {
        return;
    }
    let Some(family) = msix::family_from_identifier(&status.install_path) else {
        // Not a packaged application after all, so nothing here was ever
        // deferred: the notice would sit on the card forever.
        status.pending_restart = false;
        return;
    };
    let target = status.latest_version.clone().unwrap_or_default();
    // With no version to wait for there is nothing to compare against, and a
    // notice nothing can clear is worse than no notice.
    if !target.trim().is_empty() && !msix::registration_caught_up(&family, &target) {
        return;
    }
    status.pending_restart = false;
    status.update_available = false;
    if let Some(package) = msix::registered_package(&family) {
        status.version = package.version;
    }
    logger::info(
        "updates",
        format!("Windows ya aplicó la actualización en espera de {family}."),
    );
}

fn rebuild_statuses_with_progress(state: &AppState, app: Option<&AppHandle>) {
    let request = STATUS_SCAN_REQUESTED.fetch_add(1, Ordering::AcqRel) + 1;
    let _scan = STATUS_SCAN_LOCK.lock();
    if STATUS_SCAN_COMPLETED.load(Ordering::Acquire) >= request {
        emit_background_progress(app, "complete", "Comprobación del sistema completada.", 100);
        return;
    }

    loop {
        let started = std::time::Instant::now();
        logger::debug("status", "Reconstruyendo estados de aplicaciones.");
        emit_background_progress(
            app,
            "prepare",
            "Preparando la comprobación del sistema...",
            5,
        );

        // Prune and persist from the live map. This function runs on the
        // blocking pool for async callers, so the filesystem checks do not
        // occupy a Tokio worker.
        let (source_generation, catalog, installed) = {
            let _source = STATUS_SOURCE_LOCK.lock();
            let catalog = state.detection_catalog();
            let mut guard = state.installed.lock();
            let before = guard.len();
            guard.retain(|_, info| {
                info.install_path.is_empty() || PathBuf::from(&info.install_path).exists()
            });
            if guard.len() != before {
                let _ = store::save_installed(&guard);
                mark_status_sources_changed();
            }
            (
                STATUS_SOURCE_GENERATION.load(Ordering::Acquire),
                catalog,
                guard.clone(),
            )
        };
        let (system, start_apps, winget_packages) = scan_detection_sources(app);
        emit_background_progress(
            app,
            "statuses",
            "Actualizando botones, rutas y estados de instalación...",
            78,
        );
        let mut statuses =
            detect::build_statuses(&catalog, &installed, &system, &start_apps, &winget_packages);

        // Source mutation and the generation check share a tiny lock. A scan
        // that began with an older catalog/installed map is discarded instead
        // of briefly overwriting the current state.
        let _source = STATUS_SOURCE_LOCK.lock();
        if STATUS_SOURCE_GENERATION.load(Ordering::Acquire) != source_generation {
            logger::debug(
                "status",
                "Resultado descartado porque catálogo o instalaciones cambiaron durante el escaneo.",
            );
            continue;
        }

        // Preserve authoritative update results and replace the detection map
        // under one lock. `check_updates` can finish while this scan is running;
        // separating the read from the write let this older snapshot overwrite
        // the metadata that check had just committed.
        let status_details = {
            let mut live = state.statuses.lock();
            preserve_update_metadata(&live, &mut statuses);
            *live = statuses;
            live.iter()
                .filter(|(_, status)| status.installed)
                .map(|(app_id, status)| {
                    format!(
                        "app_id={app_id}, origen={}, versión={}, ruta={}, abrir={}, desinstalar={}, actualización={}",
                        status.origin,
                        status.version,
                        status.install_path,
                        status.can_launch,
                        status.can_uninstall,
                        status.update_available
                    )
                })
                .collect::<Vec<_>>()
        };
        STATUS_SCAN_COMPLETED.store(
            STATUS_SCAN_REQUESTED.load(Ordering::Acquire),
            Ordering::Release,
        );
        drop(_source);
        // Every application has a real answer now.
        state.status_pending.lock().clear();
        persist_status_snapshot(state);
        installer::persist_launch_cache();
        logger::info(
            "status",
            format!(
                "Estados reconstruidos: catálogo={}, instaladas_centro={}, detectadas_sistema={}, apps_inicio={}, duración={} ms",
                catalog.len(),
                installed.len(),
                system.len(),
                start_apps.len(),
                started.elapsed().as_millis()
            ),
        );
        for detail in status_details {
            logger::debug("status-detail", detail);
        }
        emit_background_progress(app, "complete", "Comprobación del sistema completada.", 100);
        return;
    }
}

async fn rebuild_statuses_async(
    app: AppHandle,
    report_progress: bool,
) -> Result<HashMap<String, AppStatus>, String> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        rebuild_statuses_with_progress(&state, if report_progress { Some(&app) } else { None });
        let statuses = state.statuses.lock().clone();
        statuses
    })
    .await
    .map_err(|error| format!("Falló la comprobación del sistema: {error}"))
}

/// An installed application that is open, and therefore in the way.
#[derive(Debug, Clone, Serialize)]
pub struct RunningApp {
    pub name: String,
    pub processes: usize,
    /// Windows can stage a packaged update and apply it whenever the user next
    /// quits the application. Everything else has to be closed here and now,
    /// because an installer cannot overwrite a file somebody holds open. The
    /// interface offers "instalar igualmente" only where it means something.
    pub packaged: bool,
}

/// How long an application is given to close its own windows before it is
/// stopped. Long enough for a save prompt to appear and be answered, short
/// enough that an update does not look stuck.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(8);

/// Folders too broad to sweep for processes.
///
/// Everything running out of a folder is taken to belong to the application
/// installed there, which stops being true the moment the folder is one every
/// program on the machine sits inside. An install location recorded as the
/// Program Files root — and some installers do record exactly that — would
/// otherwise put half of Windows on the list of things to close.
fn is_specific_enough_to_sweep(folder: &Path) -> bool {
    const CONTAINERS: [&str; 10] = [
        "program files",
        "program files (x86)",
        "programdata",
        "windows",
        "users",
        "appdata",
        "local",
        "locallow",
        "roaming",
        "desktop",
    ];
    let Some(name) = folder.file_name().and_then(|name| name.to_str()) else {
        // No file name means a drive root, and nothing else.
        return false;
    };
    if CONTAINERS.contains(&name.to_ascii_lowercase().as_str()) {
        return false;
    }
    // A drive plus one folder is a real installation; a bare root is not.
    folder.components().count() >= 2
}

/// Where an installed application's processes live, whether Windows packaged
/// it or an installer copied it into a folder of its own.
///
/// The install path doubles as the launch target, so it can be an executable
/// deep inside the tree; the install location is the folder Windows itself
/// recorded and is preferred when there is one. Neither is trusted blindly: a
/// location that covers half the disk is dropped rather than swept.
fn running_folder_of(install_path: &str, install_location: Option<&str>) -> Option<PathBuf> {
    if msix::is_packaged(install_path) {
        return msix::folder_of(install_path);
    }
    let candidate = install_location
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| Some(install_path.trim().to_string()).filter(|value| !value.is_empty()))
        .filter(|value| !value.starts_with("shell:"))
        .map(PathBuf::from)?;
    let folder = if candidate.is_dir() {
        candidate
    } else {
        candidate.parent()?.to_path_buf()
    };
    if !folder.is_dir() || !is_specific_enough_to_sweep(&folder) {
        return None;
    }
    // The store lives in a folder like any other program's. Offering to close
    // the window the user is clicking in is never the right answer.
    if folder == paths::exe_dir() {
        return None;
    }
    Some(folder)
}

/// Whether this operation has to wait for the user to close something first.
///
/// Asked of every installed application, not only the packaged ones. Windows
/// will not swap or remove a package whose processes are still running: it
/// stages the work and applies it whenever the last one exits, which is minutes
/// or hours later and looks exactly like an update that did not happen. An
/// ordinary program fails differently but no better — its installer cannot
/// overwrite the files the running copy holds open and rolls the whole thing
/// back — so both deserve the same question before anything is downloaded.
#[tauri::command]
async fn running_blocker(app: AppHandle, app_id: String) -> Result<Option<RunningApp>, String> {
    let state = app.state::<AppState>();
    let Some((name, packaged, folder)) = catalog_running_target(&state, &app_id) else {
        return Ok(None);
    };
    let processes = async_runtime::spawn_blocking(move || process::processes_running_at(&folder))
        .await
        .map_err(|error| format!("No se pudo comprobar si la aplicación está abierta: {error}"))?;
    if processes > 0 {
        logger::info(
            "running-blocker",
            format!("{name} está en ejecución: {processes} proceso(s), empaquetada={packaged}"),
        );
    }

    Ok((processes > 0).then_some(RunningApp {
        name,
        processes,
        packaged,
    }))
}

/// What `running_blocker` needs of an installed catalog application: the name
/// to show, whether Windows packaged it and the folder its processes run from.
/// `None` when it is not installed or its folder is too broad to sweep.
fn catalog_running_target(state: &AppState, app_id: &str) -> Option<(String, bool, PathBuf)> {
    let status = state
        .statuses
        .lock()
        .get(app_id)
        .filter(|status| status.installed)
        .cloned()?;
    let name = state
        .catalog
        .lock()
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(app_id))
        .and_then(|entry| entry.get("name").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| app_id.to_string());
    let packaged = msix::is_packaged(&status.install_path);
    let folder = running_folder_of(&status.install_path, status.install_location.as_deref())?;
    Some((name, packaged, folder))
}

/// The name and package folder of an application from the Microsoft Store.
fn msstore_running_target(app: &msstore::InstalledApp) -> Option<(String, PathBuf)> {
    let folder = PathBuf::from(&app.install_location);
    if !msix::is_package_folder(&folder) {
        return None;
    }
    let name = if app.display_name.trim().is_empty() {
        app.name.clone()
    } else {
        app.display_name.clone()
    };
    Some((name, folder))
}

/// The same question for an application that came from the Microsoft Store,
/// which the catalog knows nothing about: it is addressed by package family
/// and its folder is the one Windows registered for the package.
#[tauri::command]
async fn msstore_running_blocker(family: String) -> Result<Option<RunningApp>, String> {
    let found = async_runtime::spawn_blocking(move || {
        let app = msstore::installed_by_family(&family)?;
        let (name, folder) = msstore_running_target(&app)?;
        Some((name, process::processes_running_at(&folder)))
    })
    .await
    .map_err(|error| format!("No se pudo comprobar si la aplicación está abierta: {error}"))?;

    Ok(found.and_then(|(name, processes)| {
        (processes > 0).then_some(RunningApp {
            name,
            processes,
            packaged: true,
        })
    }))
}

/// One open application of a batch, named by what the caller asked about: its
/// catalog id or, for the Microsoft Store, its package family.
#[derive(Debug, Clone, Serialize)]
pub struct RunningTarget {
    pub target: String,
    #[serde(flatten)]
    pub app: RunningApp,
}

/// `running_blocker` and `msstore_running_blocker` for a whole batch of
/// updates, answered together before the batch starts.
///
/// The batch used to close whatever was open on its own, warned about only in
/// the confirmation text; now the user is shown what is open and decides. The
/// process list and the Store inventory are read once for every application,
/// since one PowerShell each kept the question waiting for seconds. Only the
/// applications that are running come back.
#[tauri::command]
async fn running_blockers(
    app: AppHandle,
    app_ids: Vec<String>,
    families: Vec<String>,
) -> Result<Vec<RunningTarget>, String> {
    let state = app.state::<AppState>();
    let mut targets: Vec<(String, String, bool, PathBuf)> = app_ids
        .iter()
        .filter_map(|app_id| {
            catalog_running_target(&state, app_id)
                .map(|(name, packaged, folder)| (app_id.clone(), name, packaged, folder))
        })
        .collect();
    let running = async_runtime::spawn_blocking(move || {
        if !families.is_empty() {
            let installed = msstore::installed_apps();
            for family in families {
                let Some((name, folder)) = installed
                    .iter()
                    .find(|app| app.family.eq_ignore_ascii_case(&family))
                    .and_then(msstore_running_target)
                else {
                    continue;
                };
                targets.push((family, name, true, folder));
            }
        }
        let folders: Vec<PathBuf> = targets.iter().map(|target| target.3.clone()).collect();
        let counts = process::processes_running_in(&folders);
        targets
            .into_iter()
            .zip(counts)
            .filter(|(_, processes)| *processes > 0)
            .map(|((target, name, packaged, _), processes)| RunningTarget {
                target,
                app: RunningApp {
                    name,
                    processes,
                    packaged,
                },
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| format!("No se pudo comprobar qué aplicaciones están abiertas: {error}"))?;

    if !running.is_empty() {
        logger::info(
            "running-blocker",
            format!(
                "Abiertas antes de actualizar: {}",
                running
                    .iter()
                    .map(|found| format!("{} ({})", found.app.name, found.app.processes))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }
    Ok(running)
}

/// Closes a packaged application so Windows will act on its package now rather
/// than at some point after the user next quits it.
///
/// Never done without being asked: the request carries the user's answer to the
/// dialog, because closing somebody's application costs them whatever they had
/// on screen.
fn close_packaged_app(install_path: &str, name: &str) {
    let Some(folder) = msix::folder_of(install_path) else {
        return;
    };
    if !msix::is_package_folder(&folder) {
        logger::warn(
            "install",
            format!("No se cierra {name}: {} no parece un paquete.", folder.display()),
        );
        return;
    }
    let stopped = process::close_application_at(&folder, CLOSE_GRACE);
    if stopped.was_running() {
        logger::info("install", format!("{name} se cerró antes de la operación."));
    }
}

/// Closes whatever an installed application is running, packaged or not.
///
/// Never done without being asked either: this is reached only when the user
/// answered the dialog by choosing to close it. An ordinary program gets its
/// window closed first and a few seconds to save, exactly as a packaged one
/// does, because the cost of getting this wrong is the same in both cases.
fn close_running_app(install_path: &str, install_location: Option<&str>, name: &str) {
    if msix::is_packaged(install_path) {
        close_packaged_app(install_path, name);
        return;
    }
    let Some(folder) = running_folder_of(install_path, install_location) else {
        logger::warn(
            "install",
            format!("No se cierra {name}: no se sabe desde qué carpeta se ejecuta."),
        );
        return;
    };
    let stopped = process::close_application_at(&folder, CLOSE_GRACE);
    if stopped.was_running() {
        logger::info(
            "install",
            format!("{name} se cerró antes de la operación ({}).", folder.display()),
        );
    }
}

/// Refresh one application while an install/uninstall is being confirmed.
/// Building all ~250 catalog entries on every half-second poll dominated the
/// operation even though the caller only inspected one result.
fn probe_app_status(state: &AppState, app_id: &str) -> Option<AppStatus> {
    let _scan = STATUS_SCAN_LOCK.lock();
    loop {
        let started = std::time::Instant::now();
        let (source_generation, entry, installed) = {
            let _source = STATUS_SOURCE_LOCK.lock();
            let entry = state
                .detection_catalog()
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(app_id))
                .cloned()?;
            (
                STATUS_SOURCE_GENERATION.load(Ordering::Acquire),
                entry,
                state.installed.lock().clone(),
            )
        };

        // Center-managed installs, web apps and components can often be
        // confirmed from their exact path alone. Only an absent/system program
        // needs registry, Start Menu and WinGet.
        let provisional =
            detect::build_statuses(std::slice::from_ref(&entry), &installed, &[], &[], "")
                .remove(app_id);
        let exact_path_source = matches!(
            entry.get("source_type").and_then(Value::as_str),
            Some("webapp" | "component")
        );
        let mut status = match provisional {
            Some(status) if status.installed || exact_path_source => status,
            _ => {
                let (system, start_apps, winget_packages) = scan_detection_sources(None);
                detect::build_statuses(
                    std::slice::from_ref(&entry),
                    &installed,
                    &system,
                    &start_apps,
                    &winget_packages,
                )
                .remove(app_id)?
            }
        };

        let _source = STATUS_SOURCE_LOCK.lock();
        if STATUS_SOURCE_GENERATION.load(Ordering::Acquire) != source_generation {
            continue;
        }
        let mut statuses = state.statuses.lock();
        if let Some(previous) = statuses.get(app_id) {
            if status.installed && previous.installed && status.version == previous.version {
                status.update_available = previous.update_available;
                status.latest_version = previous.latest_version.clone();
                status.pending_restart = previous.pending_restart;
                settle_pending_restart(&mut status);
            }
        }
        statuses.insert(app_id.to_string(), status.clone());
        logger::debug(
            "status-probe",
            format!(
                "app_id={app_id}, instalada={}, origen={}, duración={} ms",
                status.installed,
                status.origin,
                started.elapsed().as_millis()
            ),
        );
        return Some(status);
    }
}

async fn probe_app_status_async(
    app: AppHandle,
    app_id: String,
) -> Result<Option<AppStatus>, String> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        probe_app_status(&state, &app_id)
    })
    .await
    .map_err(|error| format!("Falló la comprobación de la aplicación: {error}"))
}

/// Comprobar acceso real, no solo que haya un adaptador conectado. Dos destinos
/// independientes evitan confundir la caída de un proveedor con falta de red.
#[tauri::command]
async fn check_connection() -> Result<bool, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(4))
        .build()
        .map_err(|error| format!("No se pudo comprobar la conexión: {error}"))?;
    let mut probes = futures_util::stream::FuturesUnordered::new();
    for url in ["https://www.microsoft.com/", "https://github.com/"] {
        probes.push(client.head(url).send());
    }
    while let Some(result) = probes.next().await {
        // Incluso un rechazo HTTP confirma acceso al servidor por HTTPS.
        if result.is_ok() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tauri::command]
fn get_bootstrap(state: State<'_, AppState>) -> Result<Value, String> {
    logger::info("bootstrap", "La interfaz solicitó los datos iniciales.");
    let catalog = state.catalog.lock().clone();
    let installed = state.installed.lock().clone();
    let statuses = state.statuses.lock().clone();
    let settings = state.settings.lock().clone();
    let tasks = state.downloads.lock().snapshots();
    let status_pending = state.status_pending.lock().iter().cloned().collect::<Vec<_>>();
    Ok(serde_json::json!({
        "catalog": catalog,
        "repo_entries": state.repo_entries.lock().values().cloned().collect::<Vec<_>>(),
        "installed": installed,
        "statuses": statuses,
        "status_pending": status_pending,
        "settings": settings,
        "tasks": tasks,
        "app_version": env!("CARGO_PKG_VERSION"),
        "apps_dir": paths::apps_root().to_string_lossy(),
        "catalog_path": state.catalog_path.lock().to_string_lossy(),
    }))
}

#[tauri::command]
async fn refresh_statuses(app: AppHandle) -> Result<HashMap<String, AppStatus>, String> {
    logger::info("status", "Refresco manual de estados solicitado.");
    let cleanup_app = app.clone();
    let statuses = rebuild_statuses_async(app, true).await?;
    schedule_startup_cleanup(cleanup_app);
    publish_center_shortcut_once();
    Ok(statuses)
}

/// Open-Shell only finds what has a shortcut under `shell:programs`, so the
/// store leaves one there the first time it runs. Written after the first
/// complete scan, like the cleanup: it costs a PowerShell process, and from
/// `setup` that process started on a first run just as the window appeared,
/// against WebView2 creating its profile, and the start-up animation stuttered.
fn publish_center_shortcut_once() {
    static PUBLISHED: std::sync::Once = std::sync::Once::new();
    PUBLISHED.call_once(|| {
        if let Ok(executable) = std::env::current_exe() {
            std::thread::spawn(move || {
                start_menu::publish_if_missing(
                    CENTER_START_MENU_FOLDER,
                    CENTER_START_MENU_FOLDER,
                    &executable,
                );
            });
        }
    });
}

#[tauri::command]
fn get_tasks(state: State<'_, AppState>) -> Vec<TaskSnapshot> {
    state.downloads.lock().snapshots()
}

#[tauri::command]
fn reload_catalog(state: State<'_, AppState>) -> Result<Vec<Value>, String> {
    let path = state.catalog_path.lock().clone();
    let apps = store::load_catalog(&path);
    logger::info(
        "catalog",
        format!(
            "Catálogo recargado desde {}: {} entradas",
            path.display(),
            apps.len()
        ),
    );
    {
        let _source = STATUS_SOURCE_LOCK.lock();
        *state.catalog.lock() = apps.clone();
        mark_status_sources_changed();
    }
    Ok(apps)
}

#[tauri::command]
async fn save_catalog(
    app: AppHandle,
    state: State<'_, AppState>,
    apps: Vec<Value>,
) -> Result<String, String> {
    logger::info(
        "catalog",
        format!("Guardado de catálogo solicitado: {} entradas", apps.len()),
    );
    let mut ids = HashSet::new();
    for (idx, entry) in apps.iter().enumerate() {
        if !entry.is_object() {
            return Err(format!("Entrada {idx} no es un objeto."));
        }
        for req in ["id", "name", "source_type"] {
            if entry
                .get(req)
                .and_then(|v| v.as_str())
                .is_none_or(|value| value.trim().is_empty())
            {
                return Err(format!(
                    "Entrada {idx} ({}) falta '{req}'.",
                    entry.get("id").and_then(|v| v.as_str()).unwrap_or("?")
                ));
            }
        }
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        if !ids.insert(id) {
            return Err(format!("El identificador '{id}' está duplicado."));
        }
        let section = entry
            .get("section")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("Entrada {idx} ({id}) falta 'section'."))?;
        if !is_visible_catalog_section(section) {
            return Err(format!(
                "Entrada {idx} ({id}) usa una sección no visible: '{section}'."
            ));
        }
        let source_type = entry
            .get("source_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let required_source_field = match source_type {
            "direct" | "wget" => Some("download_url"),
            "github_release" | "github_repo" => Some("github_repo"),
            "winget" => Some("winget_id"),
            "choco" => Some("choco_id"),
            "web" | "webapp" => Some("web_url"),
            // TechPowerUp no publica un enlace fijo: se resuelve por su ficha,
            // y de ella solo hace falta saber el nombre.
            "techpowerup" => Some("techpowerup_slug"),
            // Un componente no se descarga: llega dentro de otra aplicación y
            // solo hace falta saber dónde queda su ejecutable.
            "component" => Some("known_launch_paths"),
            other => {
                return Err(format!(
                    "Entrada {idx} usa un origen desconocido: '{other}'."
                ))
            }
        };
        // El dato puede ser un texto — una URL, un identificador — o una lista,
        // como las rutas conocidas de un componente. Vale cualquiera de los dos
        // mientras traiga algo dentro.
        let states_its_source = |field: &str| match entry.get(field) {
            Some(Value::String(value)) => !value.trim().is_empty(),
            Some(Value::Array(items)) => items
                .iter()
                .any(|item| item.as_str().is_some_and(|value| !value.trim().is_empty())),
            _ => false,
        };
        let resolves_download_page = matches!(source_type, "direct" | "wget")
            && states_its_source("download_page")
            && states_its_source("download_link_pattern");
        if !resolves_download_page
            && required_source_field.is_some_and(|field| !states_its_source(field))
        {
            return Err(format!(
                "Entrada {idx} ({id}) no contiene el dato necesario para su origen."
            ));
        }
        if entry.get("residual_paths").is_some_and(|value| {
            value.as_array().is_none_or(|items| {
                items
                    .iter()
                    .any(|item| item.as_str().is_none_or(|path| path.trim().is_empty()))
            })
        }) {
            return Err(format!(
                "Entrada {idx} ({id}) contiene residual_paths no válidas."
            ));
        }
        if entry.get("winget_dependencies").is_some_and(|value| {
            value.as_array().is_none_or(|items| {
                items.iter().any(|item| {
                    item.get("winget_id")
                        .and_then(Value::as_str)
                        .is_none_or(|package| package.trim().is_empty())
                })
            })
        }) {
            return Err(format!(
                "Entrada {idx} ({id}) contiene dependencias WinGet no válidas."
            ));
        }
    }
    let path = state.catalog_path.lock().clone();
    let target = {
        let beside = paths::exe_dir().join("apps.json");
        if path == beside || !cfg!(debug_assertions) {
            beside
        } else {
            path
        }
    };
    let (target, apps) = async_runtime::spawn_blocking(move || {
        store::save_json(&target, &apps)?;
        Ok::<_, String>((target, apps))
    })
    .await
    .map_err(|error| format!("Falló el guardado del catálogo: {error}"))??;
    {
        let _source = STATUS_SOURCE_LOCK.lock();
        *state.catalog_path.lock() = target.clone();
        *state.catalog.lock() = apps;
        mark_status_sources_changed();
    }
    rebuild_statuses_async(app, false).await?;
    Ok(target.to_string_lossy().to_string())
}

#[tauri::command]
fn get_templates() -> Vec<Value> {
    store::app_templates()
}

#[tauri::command]
fn save_settings(state: State<'_, AppState>, settings: Settings) -> Result<(), String> {
    logger::info(
        "settings",
        format!(
            "Guardando apariencia: tema={}, acento={}",
            settings.theme, settings.accent
        ),
    );
    let appearance = store::migrate_settings(settings);
    // This command belongs to the appearance dialog, which knows nothing about
    // which build of an application was installed, the browser chosen for web
    // applications, the folders or the language. Storing its payload whole
    // would forget all of that each time the theme changed.
    let mut s = state.settings.lock().clone();
    s.theme = appearance.theme;
    s.accent = appearance.accent;
    store::save_settings(&s)?;
    *state.settings.lock() = s;
    Ok(())
}

#[tauri::command]
fn open_apps_dir(app: AppHandle) -> Result<(), String> {
    open_storage_location(app, "apps".into())
}

/// Where each of the store's folders is, for the settings dialog.
fn storage_locations(settings: &Settings) -> Value {
    let location = |in_use: PathBuf, default: PathBuf, configured: &Option<String>| {
        serde_json::json!({
            "path": in_use.to_string_lossy(),
            "default": default.to_string_lossy(),
            "configured": configured,
            // Saved, but its drive is not there this session.
            "unavailable": configured.as_deref().is_some_and(|saved| {
                paths::path_key(Path::new(saved)) != paths::path_key(&in_use)
            }),
        })
    };
    let configured_data = paths::configured_data_dir().map(|dir| dir.to_string_lossy().to_string());
    let mut data = location(paths::app_dir(), paths::default_app_dir(), &configured_data);
    // The data only moves at the next start: what is queued, and why the last
    // move did not happen, if it did not.
    data["pending"] = serde_json::json!(paths::pending_data_dir().map(|dir| dir.to_string_lossy().to_string()));
    data["error"] = serde_json::json!(paths::data_move_error());
    serde_json::json!({
        "downloads": location(paths::downloads_dir(), paths::default_downloads_dir(), &settings.downloads_dir),
        "apps": location(paths::apps_root(), paths::default_app_dir(), &settings.apps_dir),
        "data": data,
        "backups": portable::backup_root().to_string_lossy(),
    })
}

#[tauri::command]
fn get_storage_locations(state: State<'_, AppState>) -> Value {
    storage_locations(&state.settings.lock())
}

#[tauri::command]
fn open_storage_location(app: AppHandle, kind: String) -> Result<(), String> {
    let dir = match kind.as_str() {
        "downloads" => paths::downloads_dir(),
        "apps" => paths::apps_root(),
        "data" => paths::app_dir(),
        other => return Err(format!("Ubicación desconocida: {other}")),
    };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    tauri_plugin_opener::OpenerExt::opener(&app)
        .open_path(dir.to_string_lossy().to_string(), None::<String>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn choose_folder(
    window: tauri::WebviewWindow,
    title: String,
    initial: Option<String>,
) -> Result<Option<String>, String> {
    #[cfg(windows)]
    let owner = window.hwnd().map(|hwnd| hwnd.0 as isize).unwrap_or(0);
    #[cfg(not(windows))]
    let owner = {
        let _ = &window;
        0
    };
    let picked = folder_dialog::pick_folder(owner, title, initial.map(PathBuf::from)).await?;
    Ok(picked.map(|path| path.to_string_lossy().to_string()))
}

/// Moves the downloads or the installation root, or puts it back on its default
/// with `path: None`; for the store's own data, queues the move for the next
/// start. Refused while anything downloads or installs: an operation half-way
/// through would look for its files in the old place.
#[tauri::command]
async fn set_storage_location(
    app: AppHandle,
    kind: String,
    path: Option<String>,
) -> Result<Value, String> {
    let kind = paths::StorageKind::parse(&kind)?;
    let busy = "Espera a que terminen las descargas e instalaciones en curso para cambiar las carpetas.";
    // Holding every download slot keeps a new download from staging its files
    // while the folder changes under it, as the start-up cleanup does.
    let _slots = DOWNLOAD_SLOTS.try_acquire_many(4).map_err(|_| busy.to_string())?;
    if SELF_UPDATE.available_permits() == 0 || app.state::<AppState>().downloads.lock().has_active_tasks() {
        return Err(busy.into());
    }
    async_runtime::spawn_blocking(move || {
        let target = match path.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            Some(chosen) => paths::validate_storage_choice(kind, Path::new(chosen))?,
            None => None,
        };
        let state = app.state::<AppState>();
        if kind == paths::StorageKind::Data {
            paths::schedule_data_move(target.as_deref())?;
            logger::info(
                "settings",
                format!(
                    "Datos de la tienda: traslado pendiente a {}",
                    paths::pending_data_dir().map_or("(ninguno)".into(), |dir| dir.display().to_string())
                ),
            );
            return Ok(storage_locations(&state.settings.lock()));
        }
        let mut current = state.settings.lock();
        let mut settings = current.clone();
        let previous_downloads = paths::downloads_dir();
        let target_text = target.as_ref().map(|path| path.to_string_lossy().to_string());
        match kind {
            paths::StorageKind::Downloads => settings.downloads_dir = target_text,
            // Queued above; it never reaches settings.json.
            paths::StorageKind::Data => {}
            paths::StorageKind::Apps => {
                // What was installed under the old root stays there: remember it
                // so updates and uninstalls still find those applications.
                let previous = paths::apps_root();
                let default = paths::default_app_dir();
                let new_root = target.clone().unwrap_or_else(|| default.clone());
                if paths::path_key(&previous) != paths::path_key(&default)
                    && paths::path_key(&previous) != paths::path_key(&new_root)
                    && !settings.former_apps_dirs.iter().any(|former| {
                        paths::path_key(Path::new(former)) == paths::path_key(&previous)
                    })
                {
                    settings.former_apps_dirs.push(previous.to_string_lossy().to_string());
                }
                settings
                    .former_apps_dirs
                    .retain(|former| paths::path_key(Path::new(former)) != paths::path_key(&new_root));
                settings.apps_dir = target_text;
            }
        }
        store::save_settings(&settings)?;
        *current = settings.clone();
        drop(current);
        paths::apply_storage_settings(&settings);
        paths::ensure_dirs()?;
        let current_downloads = paths::downloads_dir();
        if paths::path_key(&previous_downloads) != paths::path_key(&current_downloads) {
            paths::retire_downloads_dir(&previous_downloads);
        }
        logger::info(
            "settings",
            format!(
                "Carpetas: descargas={}, aplicaciones={}",
                current_downloads.display(),
                paths::apps_root().display()
            ),
        );
        Ok(storage_locations(&settings))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Restarts the store so a queued move of its data takes effect. The same rule
/// as for changing folders: nothing may be downloading or installing.
#[tauri::command]
fn restart_store(app: AppHandle) -> Result<(), String> {
    if SELF_UPDATE.available_permits() == 0 || app.state::<AppState>().downloads.lock().has_active_tasks() {
        return Err("Espera a que terminen las operaciones en curso para reiniciar la tienda.".into());
    }
    logger::info("settings", "Reinicio pedido desde la configuración.");
    // Through the exit event, so the log closes as on any normal exit.
    app.request_restart();
    Ok(())
}

/// The interface language, `None` to follow Windows. Only remembered here: the
/// interface translates itself.
#[tauri::command]
fn set_language(state: State<'_, AppState>, language: Option<String>) -> Result<(), String> {
    let language = language.filter(|code| {
        !code.is_empty() && code.len() <= 8 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    let mut current = state.settings.lock();
    let mut settings = current.clone();
    settings.language = language;
    store::save_settings(&settings)?;
    logger::info(
        "settings",
        format!("Idioma: {}", settings.language.as_deref().unwrap_or("el del sistema")),
    );
    *current = settings;
    Ok(())
}

/// Stores the accent selected by the interface after checking its CSS shape.
#[tauri::command]
fn set_accent(state: State<'_, AppState>, accent: String) -> Result<(), String> {
    let accent = accent.trim().to_ascii_lowercase();
    if accent.len() != 7
        || !accent.starts_with('#')
        || !accent[1..].chars().all(|character| character.is_ascii_hexdigit())
    {
        return Err("El color elegido no es válido.".into());
    }
    let mut current = state.settings.lock();
    let mut settings = current.clone();
    settings.accent = accent;
    store::save_settings(&settings)?;
    logger::info("settings", format!("Color de acento: {}", settings.accent));
    *current = settings;
    Ok(())
}

#[tauri::command]
fn set_check_updates_on_startup(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let mut current = state.settings.lock();
    let mut settings = current.clone();
    settings.check_updates_on_startup = enabled;
    store::save_settings(&settings)?;
    logger::info(
        "settings",
        format!(
            "Comprobar actualizaciones al iniciar: {}",
            if enabled { "sí" } else { "no" }
        ),
    );
    *current = settings;
    Ok(())
}

/// Removes only the store's disposable staging directory, never user files.
#[tauri::command]
async fn clean_downloads(app: AppHandle) -> Result<Value, String> {
    let busy = "Espera a que terminen las descargas e instalaciones para limpiar los temporales.";
    let _slots = DOWNLOAD_SLOTS.try_acquire_many(4).map_err(|_| busy.to_string())?;
    if SELF_UPDATE.available_permits() == 0 || app.state::<AppState>().downloads.lock().has_active_tasks() {
        return Err(busy.into());
    }
    async_runtime::spawn_blocking(move || {
        let (removed, freed) = paths::purge_downloads();
        logger::info(
            "settings",
            format!("Limpieza manual: {removed} elementos, {freed} bytes liberados."),
        );
        serde_json::json!({ "removed": removed, "freed": freed })
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn open_portable_backups(app: AppHandle) -> Result<(), String> {
    let root = portable::backup_root();
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    tauri_plugin_opener::OpenerExt::opener(&app)
        .open_path(root.to_string_lossy().to_string(), None::<String>)
        .map_err(|e| e.to_string())
}

/// The folder whose data an install/update or uninstall is about to replace or
/// delete, if any. The backend refuses to touch such a folder without a data
/// choice, so each branch here mirrors the one the operation itself will take.
#[tauri::command]
async fn portable_data_info(app: AppHandle, app_id: String, for_update: Option<bool>) -> Result<Option<Value>, String> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let entry = state
            .detection_catalog()
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(app_id.as_str()))
            .unwrap_or_else(|| serde_json::json!({ "id": app_id }));
        if entry.get("source_type").and_then(Value::as_str) == Some("webapp") {
            return Ok(None);
        }
        let directory = if for_update.unwrap_or(false) {
            // Installing always swaps into this folder, whatever installed.json
            // remembers. External installations remain the vendor's job.
            let target = paths::managed_install_dir(&app_id);
            (target.is_dir() && !installer::directory_is_empty(&target)).then_some(target)
        } else {
            let status = state.statuses.lock().get(&app_id).cloned();
            let Some(status) = status.filter(|st| st.installed) else { return Ok(None); };
            if status.origin == "system" {
                let identity = residue::AppIdentity::from_catalog(&entry, status.uninstall_command.as_deref())
                    .with_install_location(status.install_location.as_deref());
                installer::portable_directory(&PathBuf::from(status.install_path), &identity)
            } else {
                // `remove_managed_install` asks for a choice whenever this exists.
                let managed = state.installed.lock().get(&app_id).map(|info| PathBuf::from(&info.install_path));
                managed.filter(|path| path.exists())
            }
        };
        Ok(directory.map(|directory| serde_json::json!({
            "directory": directory.to_string_lossy(),
            "backup_root": portable::backup_root().to_string_lossy(),
        })))
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
fn open_logs(app: AppHandle) -> Result<String, String> {
    let path = logger::path().ok_or("El registro de sesión todavía no está disponible")?;
    logger::info("logs", format!("Abriendo el registro: {}", path.display()));
    tauri_plugin_opener::OpenerExt::opener(&app)
        .open_path(path.to_string_lossy().to_string(), None::<String>)
        .map_err(|error| {
            logger::error("logs", format!("No se pudo abrir el registro: {error}"));
            error.to_string()
        })?;
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
fn write_log(level: String, event: String, details: String) {
    logger::log(&level, &format!("frontend:{event}"), details);
}

/// The script `/woa` runs, published as a release asset of its own repository.
///
/// The address is fixed here on purpose: the command takes no arguments, so
/// nothing typed in the search box can send it somewhere else.
const WOA_SCRIPT_URL: &str =
    "https://github.com/Christianlg97/W-OA.vbs/releases/download/latest/WOA.vbs";

/// Downloads WOA.vbs and hands it to the Windows Script Host.
///
/// The copy lands in the download folder the store empties on every start, so
/// the script is always the one published now and never a leftover. It is run
/// through `wscript.exe` by name rather than opened: a `.vbs` may be associated
/// with an editor, and the point of the command is to run it.
#[tauri::command]
async fn run_woa() -> Result<String, String> {
    logger::info("woa", "Comando /woa solicitado.");
    paths::ensure_dirs()?;
    let script = paths::package_download_dir("woa").join("WOA.vbs");
    let flags = download::DownloadFlags::new();
    download::download_url(WOA_SCRIPT_URL, &script, &flags, |_, _, _| {}).await?;

    #[cfg(windows)]
    {
        std::process::Command::new("wscript.exe")
            .arg(&script)
            .spawn()
            .map_err(|error| format!("Windows no pudo ejecutar {}: {error}", script.display()))?;
        logger::info("woa", format!("WOA en marcha desde {}", script.display()));
        Ok(script.to_string_lossy().to_string())
    }

    #[cfg(not(windows))]
    Err("WOA solo se puede ejecutar en Windows.".into())
}

#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    let cleaned = url.trim();
    if cleaned.is_empty() {
        return Err("URL vacía".into());
    }
    // The catalog is editable from the UI, so restrict what a `web_url` may hand
    // to the shell. Without this, an entry could point at `file://` or any other
    // registered protocol handler.
    let scheme_allowed = url::Url::parse(cleaned)
        .map(|parsed| matches!(parsed.scheme(), "http" | "https"))
        .unwrap_or(false);
    if !scheme_allowed {
        return Err("Solo se pueden abrir enlaces http o https.".into());
    }
    logger::info(
        "open-url",
        format!("Abriendo URL: {}", logger::safe_url(cleaned)),
    );
    tauri_plugin_opener::OpenerExt::opener(&app)
        .open_url(cleaned.to_string(), None::<String>)
        .map_err(|e| e.to_string())
}

/// Waits until Windows stops reporting the application as installed.
///
/// This used to force `installed = false` after four seconds and return `Ok`,
/// so a cancelled or silently failed uninstall was announced as "uninstalled
/// successfully" and then reappeared on the next refresh. The status is no
/// longer falsified: if Windows still lists the app, the caller is told.
/// How often a confirmation probe pays for a full rescan of the cached detection
/// sources.
///
/// The registry is always read fresh, so registry-detected apps are confirmed on
/// the first cheap probe. Packaged apps (Start Menu entries) and WinGet-only
/// packages live behind caches, and polling them without invalidation just re-read
/// the same stale answer for the whole loop — which reported a perfectly
/// successful uninstall as "Windows still says it is installed".
const DETECTION_RESCAN_EVERY: u32 = 3;

async fn confirm_uninstalled(
    app: &AppHandle,
    state: &AppState,
    app_id: &str,
    name: &str,
    attempted: &[String],
) -> Result<(), String> {
    // What Windows actually knows about a packaged application, which is not
    // what the Start Menu says about it. Asked once, before the polling starts:
    // if the package is gone the answer is already here and there is nothing to
    // wait for.
    let packaged_family = state
        .statuses
        .lock()
        .get(app_id)
        .and_then(|status| msix::family_from_identifier(&status.install_path));
    if let Some(family) = packaged_family.as_deref() {
        if !msix::is_registered(family) {
            logger::info(
                "uninstall-verify",
                format!("Desinstalación confirmada: app_id={app_id}, el paquete {family} ya no está registrado."),
            );
            if let Some(status) = state.statuses.lock().get_mut(app_id) {
                status.installed = false;
                status.origin = "none".into();
                status.install_path.clear();
                status.update_available = false;
                status.pending_restart = false;
                status.latest_version = None;
                status.can_uninstall = false;
                status.can_launch = false;
            }
            return Ok(());
        }
    }

    for attempt in 1..=12 {
        if attempt % DETECTION_RESCAN_EVERY == 1 {
            detect::clear_detection_caches();
        }
        let installed = probe_app_status_async(app.clone(), app_id.to_string())
            .await?
            .map(|status| status.installed)
            .unwrap_or(false);
        if !installed {
            logger::info(
                "uninstall-verify",
                format!("Desinstalación confirmada: app_id={app_id}, intento={attempt}"),
            );
            return Ok(());
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    // Before calling it a failure, check what Windows is actually still holding
    // on to. The Start Menu answers from a cache that outlives the shortcut it
    // describes, so an entry pointing at nothing is not an installed program.
    let lingering_target = state
        .statuses
        .lock()
        .get(app_id)
        .filter(|status| status.installed)
        .map(|status| status.install_path.clone());
    if let Some(target) =
        lingering_target.filter(|value| value.starts_with(residue::START_MENU_PREFIX))
    {
        let names = vec![name.to_string()];
        let target_for_task = target.clone();
        let is_real = async_runtime::spawn_blocking(move || {
            residue::start_menu_target_is_real(&target_for_task, &names)
        })
        .await
        .unwrap_or(true);
        if !is_real {
            if let Some(status) = state.statuses.lock().get_mut(app_id) {
                status.installed = false;
                status.origin = "none".into();
                status.install_path.clear();
                status.update_available = false;
                status.latest_version = None;
                status.can_uninstall = false;
                status.can_launch = false;
                status.uninstall_command = None;
                status.uninstall_command_full = None;
                status.install_location = None;
            }
            logger::info(
                "uninstall-verify",
                format!(
                    "Desinstalación confirmada: app_id={app_id}. Windows aún lista '{target}' en el menú Inicio, pero esa entrada ya no apunta a nada."
                ),
            );
            return Ok(());
        }
    }

    logger::warn(
        "uninstall-verify",
        format!("Windows sigue informando de que {app_id} está instalada"),
    );
    // A package still registered after a successful removal is Windows waiting
    // for the application to close, not an uninstaller that failed. Saying so is
    // the difference between a user who closes the app and one who goes hunting
    // for a problem that does not exist.
    if let Some(family) = packaged_family.as_deref() {
        if msix::is_registered(family) {
            return Err(format!(
                "Se quitó '{name}', pero Windows no completará la desinstalación mientras la aplicación siga abierta.                  Ciérrala del todo y volverá a comprobarse sola."
            ));
        }
    }
    // Saying "the uninstall ran" when nothing could act on the application was
    // the most confusing part of the old message: it sent the user looking for
    // an uninstaller window that never existed.
    if attempted.is_empty() {
        return Err(format!(
            "Se ejecutó la desinstalación, pero Windows sigue informando de que '{name}' está instalada. \
             Es posible que el desinstalador siga en curso, que requiera reiniciar el equipo o que se cancelara."
        ));
    }
    Err(format!(
        "No se encontró ninguna forma de desinstalar '{name}' y Windows la sigue dando por instalada. \
         Se intentó: {}",
        attempted.join("; ")
    ))
}

/// How long Windows is given to admit that the application arrived.
///
/// Bounded by the clock rather than by a number of attempts: each attempt
/// rebuilds the statuses, which asks WinGet and the Start Menu and can take
/// seconds on its own. Sixty attempts of that ran for minutes with the interface
/// showing a finished installation the whole time.
const INSTALL_CONFIRMATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Waits for Windows to agree that the application is really there.
///
/// An installer having exited says less than it seems: Battle.net's setup is a
/// bootstrapper that returns success the moment its own window closes, whether
/// it installed anything or not. Only what Windows reports afterwards settles
/// it.
async fn confirm_installed(
    app: &AppHandle,
    app_id: &str,
    name: &str,
    flags: &Arc<download::DownloadFlags>,
    mut report: impl FnMut(&str),
) -> Result<AppStatus, String> {
    let started = std::time::Instant::now();
    let mut attempt = 0_u32;
    while started.elapsed() < INSTALL_CONFIRMATION_TIMEOUT {
        attempt += 1;
        if flags.cancel.load(std::sync::atomic::Ordering::SeqCst) {
            logger::info(
                "install-verify",
                format!("Comprobación interrumpida por el usuario: app_id={app_id}"),
            );
            return Err(installer::CANCELLED_MARKER.to_string());
        }
        // Same reasoning as `confirm_uninstalled`: a newly installed packaged app
        // will not show up until the Start Menu cache is dropped.
        if attempt % DETECTION_RESCAN_EVERY == 1 {
            detect::clear_detection_caches();
        }
        // Leaving "instalado correctamente" on screen throughout told the user
        // the operation was over long before it was.
        report("Comprobando la instalación...");
        if let Some(status) = probe_app_status_async(app.clone(), app_id.to_string()).await? {
            if status.installed {
                logger::info(
                    "install-verify",
                    format!(
                        "Instalación confirmada: app_id={app_id}, intento={attempt}, origen={}, ruta={}, abrir={}",
                        status.origin, status.install_path, status.can_launch
                    ),
                );
                return Ok(status);
            }
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }
    logger::warn(
        "install-verify",
        format!(
            "Windows no registra {app_id} tras {} s desde que el instalador terminó",
            started.elapsed().as_secs()
        ),
    );
    // A detection timeout is not evidence that the user cancelled the setup.
    Err(format!(
        "El instalador de {name} terminó, pero Windows todavía no permite confirmar la instalación."
    ))
}

/// Waits, briefly, for an uninstall somebody else is running to take effect.
///
/// Only used for the retries handed to Explorer, which reports back the moment
/// it accepts the request. The application's own file going away is the only
/// proof available from here; an application whose path was never found cannot
/// be checked, and the confirmation Windows is asked for afterwards decides.
fn uninstall_took_effect(install_path: &str) -> bool {
    let target = PathBuf::from(install_path);
    if install_path.trim().is_empty() || !target.exists() {
        return true;
    }
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if !target.exists() {
            return true;
        }
    }
    false
}

/// How long a step of the uninstall chain is given to take effect before it is
/// judged to have done nothing.
///
/// An uninstall is hardly ever finished when the command that started it
/// returns: WinGet hands the job to the vendor's own uninstaller and answers
/// straight away. Asking four milliseconds later — which is what the store did —
/// found Parsec's entry still in place, concluded WinGet had achieved nothing
/// and ran Parsec's uninstaller a second time. Rockstar's entry, the one that
/// really does survive its own uninstaller, is still there when the time is up.
const UNINSTALL_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// Waits for Windows to stop listing the application, up to the time above.
fn windows_forgets_the_app(identity: &residue::AppIdentity) -> bool {
    let started = std::time::Instant::now();
    loop {
        if !still_listed_by_windows(identity) {
            return true;
        }
        if started.elapsed() >= UNINSTALL_SETTLE_TIMEOUT {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// `true` while Windows still has an uninstall entry for the application.
///
/// Read straight from the registry, with no cache in the way: it is asked in the
/// middle of an uninstall precisely to find out whether the step that just ran
/// achieved anything.
fn still_listed_by_windows(identity: &residue::AppIdentity) -> bool {
    let Some((name, alternatives)) = identity.names.split_first() else {
        return false;
    };
    detect::match_system_app(
        name,
        alternatives,
        &identity.excluded_names,
        &detect::scan_installed_programs(),
    )
    .is_some()
}

/// Removes what the application leaves behind and reports what could not be
/// cleaned, without ever failing the operation on its own.
async fn run_uninstall_cleanup(entry: Value, target: PathBuf) -> Result<Vec<String>, String> {
    let (shortcuts, residuals) = async_runtime::spawn_blocking(move || {
        let shortcuts = installer::cleanup_shortcuts_for_install_target(&target);
        let residuals = installer::cleanup_declared_residual_paths(&entry, &target);
        (shortcuts, residuals)
    })
    .await
    .map_err(|error| format!("Falló la limpieza de accesos directos: {error}"))?;
    Ok([shortcuts.err(), residuals.err()]
        .into_iter()
        .flatten()
        .collect())
}

/// Clears what the application left behind, confirms with Windows that it is
/// really gone and drops its downloaded package.
///
/// The shortcuts are cleared *before* confirming whenever the files are already
/// gone. A leftover Start Menu shortcut is itself one of the sources Windows
/// answers "installed" from, so cleaning up only after a successful confirmation
/// was a deadlock: the shortcut kept the application visible, the confirmation
/// never arrived and the cleanup that would have removed it never ran. When the
/// files are still there the old order is kept, so an uninstall the user
/// cancelled does not lose its shortcuts.
/// `attempted` carries the reasons every removal method declined to act. It is
/// empty when one of them reported success, and that is what separates "the
/// program was removed" from "the program was never on this computer and only
/// its leftovers were".
async fn finish_uninstall(
    app: &AppHandle,
    state: &AppState,
    app_id: &str,
    app_name: &str,
    entry: Value,
    target: PathBuf,
    attempted: Vec<String>,
) -> Result<String, String> {
    let files_removed = !target.exists();
    let packaged = target.to_string_lossy().starts_with("shell:");
    let mut warnings = Vec::new();
    if files_removed {
        // Los accesos que la tienda escribió con el nombre de la ficha se van
        // con el ejecutable al que apuntaban, y antes de preguntar por él: el
        // menú Inicio es una de las fuentes de las que Windows contesta
        // «instalada», así que uno que sobreviva desmentiría la desinstalación
        // que acaba de ocurrir.
        let name = app_name.to_string();
        let _ = async_runtime::spawn_blocking(move || shortcuts::withdraw_dead(&name, false)).await;
        warnings = run_uninstall_cleanup(entry.clone(), target.clone()).await?;
    }
    confirm_uninstalled(app, state, app_id, app_name, &attempted).await?;
    // Ya confirmada: también el de una aplicación empaquetada, que no tiene ruta
    // de destino con la que demostrar que ya no lleva a ninguna parte.
    let name = app_name.to_string();
    let _ = async_runtime::spawn_blocking(move || shortcuts::withdraw_dead(&name, packaged)).await;
    // Los accesos directos que la tienda puso por la suite se van con ella: sus
    // programas ya no están detrás.
    let shortcut_handle = app.clone();
    let shortcut_suite_id = app_id.to_string();
    async_runtime::spawn_blocking(move || {
        let state = shortcut_handle.state::<AppState>();
        remove_component_shortcuts(&state, &shortcut_suite_id);
    })
    .await
    .map_err(|error| format!("Falló la limpieza de accesos de componentes: {error}"))?;
    if !files_removed {
        warnings = run_uninstall_cleanup(entry, target).await?;
    }
    let refresh_handle = app.clone();
    let refresh_suite_id = app_id.to_string();
    let package_id = app_id.to_string();
    let package_cleanup = async_runtime::spawn_blocking(move || {
        let state = refresh_handle.state::<AppState>();
        refresh_component_statuses(&state, &refresh_suite_id);
        installer::cleanup_package_download(&package_id)
    })
    .await
    .map_err(|error| format!("Falló la actualización final de la desinstalación: {error}"))?;
    if !warnings.is_empty() {
        return Err(warnings.join("\n"));
    }
    if let Err(error) = package_cleanup {
        logger::warn("cleanup", error);
    }
    Ok(if attempted.is_empty() {
        format!("{app_name} se desinstaló correctamente del equipo.")
    } else {
        // Reached both when the program was never here and when an earlier
        // uninstall already removed it and only its marks survived. Saying "no
        // estaba instalada" was wrong in the second case, which is the one the
        // user sees right after uninstalling something.
        format!(
            "Ya no queda nada de {app_name} en el equipo. Solo seguían ahí las marcas que la daban por instalada y se han limpiado, así que vuelve a aparecer como disponible para instalar."
        )
    })
}

#[tauri::command]
async fn uninstall_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_id: String,
    close_running: Option<bool>,
    portable_data: Option<String>,
) -> Result<String, String> {
    logger::info(
        "uninstall",
        format!("Solicitud de desinstalación: app_id={app_id}"),
    );
    // Actualizar la tienda la cierra: una desinstalación empezada mientras se
    // descarga la nueva versión se quedaría a medias, igual que una instalación.
    if SELF_UPDATE.available_permits() == 0 {
        return Err("Espera a que termine la actualización de WinSlimCenter.".into());
    }
    let st = state
        .statuses
        .lock()
        .get(&app_id)
        .cloned()
        .ok_or_else(|| "No se encontró el estado de la aplicación".to_string())?;
    if !st.can_uninstall {
        return Err("No se puede desinstalar esta aplicación desde Center.".into());
    }
    // Windows defers the removal of a package that is in use in the same way it
    // defers an update: WinGet reports success, the package stays registered,
    // and the store spent six seconds probing before announcing that Windows
    // still had the application installed. Closing it first is what makes the
    // removal something the verification below can actually observe.
    if close_running.unwrap_or(false) {
        let identity = st.install_path.clone();
        let location = st.install_location.clone();
        let closing_name = app_id.clone();
        if let Err(error) = async_runtime::spawn_blocking(move || {
            close_running_app(&identity, location.as_deref(), &closing_name)
        })
        .await
        {
            logger::warn(
                "uninstall",
                format!("No se pudo esperar el cierre de {app_id}: {error}"),
            );
        }
    }
    let mut catalog_entry = state
        .detection_catalog()
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(app_id.as_str()))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "id": app_id }));
    // Keeping data also keeps declared external settings folders. Shortcut and
    // registry cleanup still run normally.
    if portable_data.as_deref() == Some("preserve") {
        catalog_entry.as_object_mut().map(|entry| entry.remove("residual_paths"));
    }
    let app_name = catalog_entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(app_id.as_str())
        .to_string();

    // Una aplicación web se quita quitando lo que se escribió: sus dos accesos
    // directos y el icono. No hay desinstalador que buscar ni residuos que
    // barrer, así que el resto de la cadena no tiene nada que hacer aquí.
    if catalog_entry.get("source_type").and_then(Value::as_str) == Some("webapp") {
        let removal_handle = app.clone();
        let removal_entry = catalog_entry.clone();
        let removal_id = app_id.clone();
        async_runtime::spawn_blocking(move || {
            webapp::uninstall(&removal_entry)?;
            let state = removal_handle.state::<AppState>();
            let _source = STATUS_SOURCE_LOCK.lock();
            let mut installed = state.installed.lock();
            installed.remove(&removal_id);
            store::save_installed(&installed)?;
            mark_status_sources_changed();
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("Falló la desinstalación de la aplicación web: {error}"))??;
        probe_app_status_async(app, app_id.clone()).await?;
        logger::info("uninstall", format!("Aplicación web eliminada: {app_name}"));
        return Ok(format!("{app_name} se ha desinstalado correctamente"));
    }

    if let Some(portable) = choco::portable_status(&catalog_entry) {
        // Chocolatey debe retirar también sus shims, accesos y metadatos. Si
        // falla, no se borra su carpeta por el fallback de portables genéricos.
        let command = portable.uninstall_command.ok_or("Falta el desinstalador de Chocolatey")?;
        async_runtime::spawn_blocking(move || installer::uninstall_system_app(&command))
            .await
            .map_err(|error| format!("Falló la desinstalación de Chocolatey: {error}"))??;
        return finish_uninstall(
            &app,
            &state,
            &app_id,
            &app_name,
            catalog_entry,
            PathBuf::from(portable.install_path),
            Vec::new(),
        )
        .await;
    }

    if st.origin == "system" {
        logger::info(
            "uninstall",
            format!(
                "Desinstalación del sistema: app_id={app_id}, ruta={}",
                st.install_path
            ),
        );
        let uninstall_command = st.uninstall_command.clone();
        let uninstall_command_full = st.uninstall_command_full.clone();
        let install_path = st.install_path.clone();
        let indexed_target = install_path.clone();
        let cleanup_entry = catalog_entry.clone();
        // Portable programs are indexed from a shortcut or a PATH entry and
        // never sat where the store expected them, so the fallback needs to know
        // what the application is called and which executable it ships to find
        // its real folder.
        let identity =
            residue::AppIdentity::from_catalog(&catalog_entry, st.uninstall_command.as_deref())
                .with_install_location(st.install_location.as_deref());
        // Whether WinGet can be asked about this application depends on it
        // having a package identifier, not on the catalog having used WinGet to
        // install it: PowerToys is published here as a GitHub release and is
        // detected through `winget list`, which left the store offering an
        // uninstall button it then had no way to honour. The same identifier
        // that makes the button appear is the one tried first.
        let winget = catalog_entry
            .get("winget_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| {
                (
                    id.to_string(),
                    catalog_entry
                        .get("winget_source")
                        .and_then(Value::as_str)
                        .unwrap_or("winget")
                        .to_string(),
                )
            });
        let is_msstore = catalog_entry
            .get("winget_source")
            .and_then(Value::as_str)
            .is_some_and(|source| source.eq_ignore_ascii_case("msstore"));
        let (handled_directory, attempted) = async_runtime::spawn_blocking(move || {
            let mut fallback_data = portable_data.clone();
            if let Some(directory) = installer::portable_directory(Path::new(&install_path), &identity) {
                let policy = portable::DataPolicy::parse(portable_data.as_deref())?;
                if policy == portable::DataPolicy::Preserve {
                    let stopped = process::close_application_at(&directory, CLOSE_GRACE);
                    process::start_services(&stopped.services);
                    portable::backup(&directory, directory.file_name().and_then(|s| s.to_str()).unwrap_or("portable"))?;
                    // Already backed up before asking WinGet, which may remove
                    // the same portable folder. Do not duplicate the snapshot.
                    fallback_data = Some("delete".into());
                }
            }
            // Whether anything other than WinGet can act on this application: a
            // command Windows registered for it, or a real folder on disk.
            // Without either, a packaged application really is WinGet's business
            // alone and deleting files would be both useless and unsafe.
            let has_local_handle = uninstall_command.is_some()
                || installer::is_filesystem_target(&PathBuf::from(&install_path));
            let mut errors = Vec::new();
            if let Some((package_id, source)) = winget {
                match installer::uninstall_with_winget(&package_id, &source) {
                    // WinGet reports success as soon as the vendor's uninstaller
                    // accepts the job, and some accept it without doing anything:
                    // Rockstar's exits zero in half a second and leaves the
                    // program, its folder and its uninstall entry exactly where
                    // they were. Taking that exit code as proof ended the chain
                    // here and never tried the uninstaller Windows had
                    // registered, which is the one that actually works.
                    Ok(installer::WingetUninstall::Removed) => {
                        if windows_forgets_the_app(&identity) {
                            return Ok((None, Vec::new()));
                        }
                        logger::warn(
                            "uninstall",
                            format!(
                                "WinGet dijo haber desinstalado {package_id}, pero Windows la sigue registrando; se continúa con los demás métodos."
                            ),
                        );
                    }
                    // WinGet not having the package says nothing about the copy
                    // the user installed from the vendor's own setup, so the
                    // chain carries on to what Windows did register.
                    Ok(installer::WingetUninstall::NotInstalled) => logger::info(
                        "uninstall",
                        format!(
                            "WinGet no tiene instalado {package_id}; se continúa con lo que Windows registró para la aplicación."
                        ),
                    ),
                    Err(error) => {
                        logger::warn("uninstall", format!("Fallback tras WinGet: {error}"));
                        if installer::is_winget_user_scope_elevation_error(&error) {
                            // The package belongs to the user's own account and
                            // this process is elevated, so the work is handed to
                            // Explorer, which holds the interactive token. The
                            // uninstaller Windows registered goes first when
                            // there is one; WinGet itself answers for packages
                            // like Kimi, which register nothing at all and could
                            // not be removed by any means before this.
                            let retried = match uninstall_command.as_deref() {
                                Some(command) => installer::uninstall_system_app_as_user(command)
                                    .or_else(|first| {
                                        logger::warn(
                                            "uninstall-user-fallback",
                                            format!("Falló el desinstalador registrado como usuario: {first}"),
                                        );
                                        installer::uninstall_with_winget_as_user(
                                            &package_id,
                                            &source,
                                        )
                                    }),
                                None => {
                                    installer::uninstall_with_winget_as_user(&package_id, &source)
                                }
                            };
                            match retried {
                                // Explorer answers as soon as it accepts the
                                // request, not when the uninstaller has
                                // finished, so its word is not proof of
                                // anything. Taking it for one ended the chain on
                                // a retry that had done nothing at all and left
                                // SpaceSniffer exactly where it was, with every
                                // remaining method untried.
                                Ok(()) if uninstall_took_effect(&install_path) => {
                                    return Ok((None, Vec::new()))
                                }
                                Ok(()) => {
                                    logger::warn(
                                        "uninstall-user-fallback",
                                        "El reintento como usuario no quitó la aplicación; se continúa con los demás métodos.",
                                    );
                                    errors.push(
                                        "Reintento con el usuario interactivo: la aplicación seguía ahí después".into(),
                                    );
                                }
                                Err(user_error) => {
                                    logger::warn(
                                        "uninstall-user-fallback",
                                        format!("Falló el reintento como usuario: {user_error}"),
                                    );
                                    errors.push(format!(
                                        "Fallback con el usuario interactivo: {user_error}"
                                    ));
                                }
                            }
                        }
                        errors.push(error);
                        if is_msstore && !has_local_handle {
                            return Err(errors.join("; "));
                        }
                    }
                }
            }
            // A vendor's quiet switch is a claim, not a fact. Rockstar registers
            // `uninstall.exe /S` as its quiet command and that exits zero in
            // half a second having removed nothing at all, so an exit code is
            // not proof either: what Windows says afterwards decides, the same
            // test WinGet's own answer already gets above. Only then is the
            // full command Windows registered beside it worth running.
            let mut ran_without_error = false;
            for (label, command) in [
                ("Desinstalador registrado", uninstall_command),
                ("Desinstalador completo", uninstall_command_full),
            ] {
                let Some(command) = command else {
                    continue;
                };
                match installer::uninstall_system_app(&command) {
                    Ok(()) => {
                        ran_without_error = true;
                        if windows_forgets_the_app(&identity) {
                            return Ok((None, Vec::new()));
                        }
                        logger::warn(
                            "uninstall",
                            format!(
                                "{label} terminó sin error, pero Windows sigue registrando la aplicación."
                            ),
                        );
                    }
                    Err(registry_error) => errors.push(format!("{label}: {registry_error}")),
                }
            }
            // An uninstaller that ran without complaining is either still on
            // screen waiting for the user — Winamp's NSIS stub exits the moment
            // it relaunches itself, so it looks finished when it has not even
            // started — or it has done all it intends to. Neither is a reason to
            // go looking for another uninstaller inside the folder and open a
            // second window on top of the first. Whether it worked is settled by
            // the confirmation that follows, which waits.
            if ran_without_error {
                return Ok((None, Vec::new()));
            }
            // The fallback is attempted even without an indexed path: that is
            // exactly the case of portable programs, which Windows lists as
            // installed without saying where they are.
            match installer::uninstall_from_install_path(&PathBuf::from(&install_path), &identity, fallback_data.as_deref()) {
                Ok(directory) => {
                    return Ok((Some(directory.to_string_lossy().to_string()), Vec::new()))
                }
                Err(error) => errors.push(format!("Fallback de carpeta: {error}")),
            }
            // Nothing could be removed because there was nothing left to remove:
            // whatever told the store the application was installed is a
            // leftover, and clearing it is the uninstall. Whether that was
            // enough is not decided here — Windows is asked again afterwards.
            let cleared = residue::purge_stale_index_entries(&identity);
            logger::warn(
                "uninstall",
                format!(
                    "Ningún método pudo actuar sobre la aplicación; marcas obsoletas limpiadas: {cleared}. Detalle: {}",
                    errors.join("; ")
                ),
            );
            Ok((None, errors))
        })
        .await
        .map_err(|error| format!("Falló la tarea de desinstalación: {error}"))??;

        // When the fallback had to go looking for the folder, the cleanup runs
        // on the one that really existed, not on the one the store had indexed.
        let cleanup_target = PathBuf::from(handled_directory.unwrap_or(indexed_target));
        return finish_uninstall(
            &app,
            &state,
            &app_id,
            &app_name,
            cleanup_entry,
            cleanup_target,
            attempted,
        )
        .await;
    }

    let cleanup_entry = catalog_entry;
    let managed_path = state
        .installed
        .lock()
        .get(&app_id)
        .map(|info| PathBuf::from(&info.install_path))
        .ok_or("App no instalada")?;
    let cleanup_target = managed_path.clone();
    let uninstall_id = app_id.clone();
    // The filesystem work runs off the lock (it retries and sleeps), and only the
    // bookkeeping is done under it.
    async_runtime::spawn_blocking(move || {
        installer::remove_managed_install(&uninstall_id, &managed_path, portable_data.as_deref())
    })
    .await
    .map_err(|error| format!("Falló la tarea de desinstalación: {error}"))??;
    let bookkeeping_handle = app.clone();
    let bookkeeping_id = app_id.clone();
    async_runtime::spawn_blocking(move || {
        let state = bookkeeping_handle.state::<AppState>();
        let _source = STATUS_SOURCE_LOCK.lock();
        let mut installed = state.installed.lock();
        installed.remove(&bookkeeping_id);
        store::save_installed(&installed)?;
        mark_status_sources_changed();
        Ok::<(), String>(())
    })
    .await
    .map_err(|error| format!("Falló el guardado de la desinstalación: {error}"))??;
    finish_uninstall(
        &app,
        &state,
        &app_id,
        &app_name,
        cleanup_entry,
        cleanup_target,
        Vec::new(),
    )
    .await
}

/// The desktop shortcut a component of `suite_id` gets, by name.
fn component_desktop_shortcut(name: &str) -> Option<PathBuf> {
    shortcuts::desktop_link(name)
}

/// Los accesos que necesita la ficha recién instalada, o nada si no es del
/// catálogo: lo que llega de una búsqueda en WinGet o Chocolatey suele ser una
/// herramienta de consola que nadie ha pedido ver en el escritorio.
fn shortcut_plan(state: &AppState, entry: &Value) -> Option<shortcuts::Plan> {
    let id = entry.get("id").and_then(Value::as_str)?;
    if !state
        .catalog
        .lock()
        .iter()
        .any(|known| known.get("id").and_then(Value::as_str) == Some(id))
    {
        return None;
    }
    let installed = state.installed.lock().get(id).cloned();
    let status = state.statuses.lock().get(id).cloned();
    shortcuts::plan_for(entry, installed.as_ref(), status.as_ref())
}

fn refresh_component_statuses(state: &AppState, suite_id: &str) {
    let catalog = state.catalog.lock().clone();
    let components = detect::components_of(&catalog, suite_id)
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    if components.is_empty() {
        return;
    }
    // Components are exact executable paths; they never need registry, Start
    // Menu or WinGet. Folding this small result keeps their cards in sync after
    // a suite install/uninstall without paying for a second global scan.
    let component_statuses =
        detect::build_statuses(&components, &state.installed.lock(), &[], &[], "");
    state.statuses.lock().extend(component_statuses);
}

/// Puts every program a suite installed on the desktop.
///
/// The icon is not set: a shortcut to `WINWORD.EXE` already wears Word's own,
/// straight from the executable, which is sharper than anything downloadable.
///
/// `before` is the desktop as it was ahead of an update. Then only the shortcuts
/// still there are rewritten: whoever removed Outlook's did not ask to see it
/// come back with every Office update.
fn publish_component_shortcuts(
    state: &AppState,
    suite_id: &str,
    before: Option<&desktop::Snapshot>,
) {
    let catalog = state.catalog.lock().clone();
    let components = detect::components_of(&catalog, suite_id)
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    if components.is_empty() {
        return;
    }
    for component in &components {
        let Some(name) = component.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(executable) = detect::known_launch_path(component) else {
            continue;
        };
        let Some(shortcut) = component_desktop_shortcut(name) else {
            continue;
        };
        if before.is_some_and(|before| !before.had(&shortcut)) {
            continue;
        }
        match start_menu::write_shortcut(
            &shortcut,
            &executable,
            name,
            &start_menu::Extras::default(),
        ) {
            Ok(()) => logger::info(
                "componentes",
                format!(
                    "Acceso directo en el escritorio: {name} -> {}",
                    executable.display()
                ),
            ),
            Err(error) => logger::warn(
                "componentes",
                format!("No se pudo crear el acceso directo de {name}: {error}"),
            ),
        }
    }
    refresh_component_statuses(state, suite_id);
}

/// Removes them again when the suite goes.
fn remove_component_shortcuts(state: &AppState, suite_id: &str) {
    let catalog = state.catalog.lock().clone();
    for component in detect::components_of(&catalog, suite_id) {
        if let Some(shortcut) = component
            .get("name")
            .and_then(Value::as_str)
            .and_then(component_desktop_shortcut)
        {
            let _ = std::fs::remove_file(shortcut);
        }
    }
}

/// The entry, carrying the browser the store's web applications use.
///
/// Written over whatever the entry brought, like the portable data policy: it
/// is the user's choice, and an editable catalog must not be able to point a
/// shortcut at some other executable.
fn with_web_browser(mut entry: Value, state: &AppState) -> Value {
    let browser = state.settings.lock().web_browser.clone();
    if let Some(fields) = entry.as_object_mut() {
        fields.insert(
            "_web_browser".into(),
            browser.map(Value::String).unwrap_or(Value::Null),
        );
    }
    entry
}

/// What the catalog itself found among its browsers, which may be portable
/// copies Windows was never told about.
fn catalog_browsers(state: &AppState) -> Vec<(String, PathBuf)> {
    let catalog = state.catalog.lock().clone();
    let statuses = state.statuses.lock();
    catalog
        .iter()
        .filter(|entry| entry.get("section").and_then(Value::as_str) == Some("Navegadores"))
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Value::as_str)?;
            let status = statuses.get(id).filter(|status| status.installed)?;
            let path = PathBuf::from(&status.install_path);
            webapp::is_known_browser(&path).then(|| {
                let name = entry.get("name").and_then(Value::as_str).unwrap_or(id);
                (name.to_string(), path)
            })
        })
        .collect()
}

#[derive(Serialize)]
struct WebBrowsers {
    browsers: Vec<webapp::BrowserChoice>,
    /// The store's choice, while that browser is still installed.
    selected: Option<String>,
}

/// The browsers installed, and which one the store's web applications use.
#[tauri::command]
async fn web_browsers(app: AppHandle) -> Result<WebBrowsers, String> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let browsers = webapp::installed_browsers(catalog_browsers(&state));
        let selected = state
            .settings
            .lock()
            .web_browser
            .clone()
            .filter(|path| webapp::browser_at(path.as_str()).is_some());
        WebBrowsers { browsers, selected }
    })
    .await
    .map_err(|error| format!("No se pudieron buscar los navegadores: {error}"))
}

/// Remembers the browser the store's web applications open in. Only one the
/// store itself found installed is accepted; Windows' default is not touched.
#[tauri::command]
async fn set_web_browser(app: AppHandle, path: String) -> Result<(), String> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let chosen = webapp::installed_browsers(catalog_browsers(&state))
            .into_iter()
            .find(|browser| webapp::same_path(&browser.path, &path))
            .ok_or("Ese navegador ya no está instalado en el equipo.")?;
        let settings = {
            let mut settings = state.settings.lock();
            settings.web_browser = Some(chosen.path.clone());
            settings.clone()
        };
        store::save_settings(&settings)?;
        logger::info(
            "webapp",
            format!(
                "Navegador de las aplicaciones web: {} ({}, modo aplicación={})",
                chosen.name, chosen.path, chosen.app_mode
            ),
        );
        Ok(())
    })
    .await
    .map_err(|error| format!("No se pudo guardar el navegador: {error}"))?
}

fn launch_app_internal(state: &AppState, app_id: &str) -> Result<String, String> {
    logger::info("launch", format!("Solicitud de apertura: app_id={app_id}"));
    let catalog_entry = state
        .detection_catalog()
        .iter()
        .find(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(app_id))
        .cloned();

    // La aplicación web se abre como la abre su acceso directo, sin depender de
    // que el archivo siga donde se dejó.
    if let Some(entry) = catalog_entry
        .as_ref()
        .filter(|entry| entry.get("source_type").and_then(Value::as_str) == Some("webapp"))
    {
        return webapp::launch(&with_web_browser(entry.clone(), state));
    }

    let preferred_executable = catalog_entry
        .as_ref()
        .and_then(|entry| entry.get("launch_executable"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let launch_args = catalog_entry
        .as_ref()
        .and_then(|entry| entry.get("launch_args"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();

    if let Some(path) = catalog_entry.as_ref().and_then(detect::known_launch_path) {
        logger::info(
            "launch",
            format!("Usando ruta directa conocida del catálogo: {}", path.display()),
        );
        return installer::launch_path_with_preferred_and_args(&path, None, &launch_args);
    }

    let cached_launch_path = state
        .installed
        .lock()
        .get(app_id)
        .and_then(|info| info.launch_path.clone())
        .filter(|path| PathBuf::from(path).is_file());
    if let Some(path) = cached_launch_path {
        logger::info("launch", format!("Usando ejecutable almacenado: {path}"));
        return installer::launch_path_with_preferred_and_args(
            &PathBuf::from(path),
            None,
            &launch_args,
        );
    }

    if let Some(st) = state.statuses.lock().get(app_id).cloned() {
        if st.installed && st.install_path.starts_with("shell:") {
            return installer::launch_shell_target(&st.install_path);
        }
        if st.installed && !st.install_path.is_empty() {
            return installer::launch_path_with_preferred_and_args(
                &PathBuf::from(&st.install_path),
                preferred_executable.as_deref(),
                &launch_args,
            );
        }
        if st.installed {
            return Err(
                "Windows detecta la aplicación, pero no registra una ruta de ejecución válida."
                    .into(),
            );
        }
    }
    let installed = state.installed.lock();
    if launch_args.is_empty() {
        installer::launch_app(app_id, &installed)
    } else {
        let info = installed
            .get(app_id)
            .ok_or("La aplicación no está instalada")?;
        installer::launch_path_with_preferred_and_args(
            &PathBuf::from(&info.install_path),
            preferred_executable.as_deref(),
            &launch_args,
        )
    }
}

#[tauri::command]
fn launch_app(state: State<'_, AppState>, app_id: String) -> Result<String, String> {
    launch_app_internal(&state, &app_id)
}

#[tauri::command]
fn launch_app_elevated(state: State<'_, AppState>, app_id: String) -> Result<String, String> {
    logger::info(
        "launch",
        format!("Solicitud de apertura elevada: app_id={app_id}"),
    );
    let catalog_entry = state
        .catalog
        .lock()
        .iter()
        .find(|entry| entry.get("id").and_then(|value| value.as_str()) == Some(app_id.as_str()))
        .cloned();
    let preferred_executable = catalog_entry
        .as_ref()
        .and_then(|entry| entry.get("launch_executable"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let launch_args = catalog_entry
        .as_ref()
        .and_then(|entry| entry.get("launch_args"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();

    let cached_launch_path = state
        .installed
        .lock()
        .get(&app_id)
        .and_then(|info| info.launch_path.clone())
        .filter(|path| PathBuf::from(path).is_file());
    if let Some(path) = cached_launch_path {
        return installer::launch_path_elevated_with_preferred_and_args(
            &PathBuf::from(path),
            None,
            &launch_args,
        );
    }

    if let Some(status) = state.statuses.lock().get(&app_id).cloned() {
        if status.installed && status.install_path.starts_with("shell:") {
            return Err("Las aplicaciones empaquetadas de Windows no admiten el inicio elevado desde WinSlimCenter.".into());
        }
        if status.installed && !status.install_path.is_empty() {
            return installer::launch_path_elevated_with_preferred_and_args(
                &PathBuf::from(status.install_path),
                preferred_executable.as_deref(),
                &launch_args,
            );
        }
    }

    let installed = state.installed.lock();
    let info = installed
        .get(&app_id)
        .ok_or("La aplicación no está instalada")?;
    installer::launch_path_elevated_with_preferred_and_args(
        &PathBuf::from(&info.install_path),
        preferred_executable.as_deref(),
        &launch_args,
    )
}

#[tauri::command]
fn pause_download(app: AppHandle, state: State<'_, AppState>, app_id: String) {
    logger::info("download", format!("Pausa solicitada: app_id={app_id}"));
    state.downloads.lock().pause(&app_id);
    emit_dl(&app, &state);
}

#[tauri::command]
fn resume_download(app: AppHandle, state: State<'_, AppState>, app_id: String) {
    logger::info(
        "download",
        format!("Reanudación solicitada: app_id={app_id}"),
    );
    state.downloads.lock().resume(&app_id);
    emit_dl(&app, &state);
}

#[tauri::command]
fn cancel_download(app: AppHandle, state: State<'_, AppState>, app_id: String) {
    logger::warn(
        "download",
        format!("Cancelación solicitada: app_id={app_id}"),
    );
    state.downloads.lock().cancel(&app_id);
    // The worker owns open download/archive handles and performs cleanup after
    // it has observed the flag. Deleting its directory concurrently can turn a
    // normal cancellation into an unrelated filesystem error.
    emit_dl(&app, &state);
}

#[tauri::command]
fn pause_all(app: AppHandle, state: State<'_, AppState>) {
    logger::info("download", "Pausa global solicitada.");
    state.downloads.lock().pause_all();
    emit_dl(&app, &state);
}

#[tauri::command]
fn resume_all(app: AppHandle, state: State<'_, AppState>) {
    logger::info("download", "Reanudación global solicitada.");
    state.downloads.lock().resume_all();
    emit_dl(&app, &state);
}

#[tauri::command]
fn cancel_all(app: AppHandle, state: State<'_, AppState>) {
    logger::warn("download", "Cancelación global solicitada.");
    state.downloads.lock().cancel_all();
    emit_dl(&app, &state);
}

// ---------------------------------------------------------------------------
// Microsoft Store
// ---------------------------------------------------------------------------
//
// Un producto de la Microsoft Store no está en el catálogo, así que no tiene
// `id`, ni estado instalado, ni ficha que abrir. Lo que sí comparte con
// cualquier otra instalación es la cola: se descarga y se instala como una
// tarea más, con el mismo panel, la misma barra de progreso y los mismos
// botones de pausar y cancelar. Para eso su tarea se llama `msstore:<producto>`,
// un nombre que ninguna aplicación del catálogo puede tener.

/// Lo que la interfaz necesita saber antes de enseñar la sección: qué canales
/// hay, cuál viene marcado y para qué arquitectura es este equipo.
#[tauri::command]
fn msstore_options() -> Value {
    serde_json::json!({
        "rings": msstore::RINGS
            .iter()
            .map(|(id, label)| serde_json::json!({ "id": id, "label": label }))
            .collect::<Vec<Value>>(),
        "default_ring": msstore::DEFAULT_RING,
        "host_arch": msstore::host_arch(),
    })
}

/// Busca en el catálogo de Microsoft.
///
/// Un identificador de producto o la dirección de su ficha no son una búsqueda:
/// señalan una aplicación concreta, y se contesta con ella sola marcada como
/// `direct` para que la interfaz abra su ficha en lugar de una lista de uno.
#[tauri::command]
async fn msstore_search(query: String) -> Result<Value, String> {
    if let Some(product_id) = msstore::product_id_in_query(&query) {
        logger::info(
            "msstore",
            format!("Producto pedido por identificador: {product_id}"),
        );
        let product = msstore::product_summary(&product_id).await?;
        return Ok(serde_json::json!({ "direct": true, "products": [product] }));
    }

    logger::info("msstore", format!("Búsqueda en la tienda: {query}"));
    let products = msstore::search(&query).await?;
    logger::info(
        "msstore",
        format!("La tienda devolvió {} resultados gratuitos.", products.len()),
    );
    Ok(serde_json::json!({ "direct": false, "products": products }))
}

/// La ficha completa de un producto, tal y como la publica Microsoft.
#[tauri::command]
async fn msstore_details(product_id: String) -> Result<Value, String> {
    msstore::details(&product_id).await
}

// --- Los otros dos repositorios -------------------------------------------
//
// La barra de arriba pregunta a cuatro sitios a la vez: al catálogo de la
// tienda, que es local; a la Microsoft Store; y a estos dos. Cada uno contesta
// en su propia subsección y ninguno espera a los demás, de modo que WinGet
// tardando no deja en blanco lo que Chocolatey ya ha traído.

/// Lo que WinGet ofrece para lo que se ha escrito.
#[tauri::command]
async fn winget_search(query: String) -> Result<Vec<installer::WingetPackage>, String> {
    logger::info("winget-search", format!("Búsqueda en WinGet: {query}"));
    let packages = installer::search_winget(&query).await?;
    logger::info(
        "winget-search",
        format!("WinGet devolvió {} paquetes.", packages.len()),
    );
    Ok(packages)
}

/// Lo que el repositorio de la comunidad de Chocolatey ofrece para lo mismo.
#[tauri::command]
async fn choco_search(query: String) -> Result<Vec<choco::ChocoPackage>, String> {
    logger::info("choco-search", format!("Búsqueda en Chocolatey: {query}"));
    let packages = choco::search(&query).await?;
    logger::info(
        "choco-search",
        format!("Chocolatey devolvió {} paquetes.", packages.len()),
    );
    Ok(packages)
}

/// Si el equipo tiene Chocolatey y con qué versión.
///
/// No sale a la red: mira el disco. La sección lo usa para decir, antes de
/// pulsar nada, que la primera instalación traerá también el gestor.
#[tauri::command]
async fn choco_status() -> Value {
    let version = async_runtime::spawn_blocking(choco::version)
        .await
        .unwrap_or(None);
    serde_json::json!({
        "available": version.is_some(),
        "version": version,
        // Todo lo de Chocolatey —instalarlo y instalar con él— escribe donde
        // sólo puede un administrador. La tienda instalada siempre lo es, así
        // que esto sólo llega en `false` ejecutando desde `cargo`, y decirlo
        // antes es mejor que fallar a medias después.
        "elevated": process::is_elevated(),
    })
}

/// Las aplicaciones de la tienda que Windows ya tiene registradas.
///
/// No sale a la red: es una consulta al propio equipo, así que la interfaz
/// puede pedirla cada vez que dibuja una lista.
#[tauri::command]
async fn msstore_installed() -> Result<Vec<msstore::InstalledApp>, String> {
    async_runtime::spawn_blocking(msstore::installed_apps)
        .await
        .map_err(|error| format!("No se pudo consultar lo instalado: {error}"))
}

/// Comprueba qué aplicaciones de la tienda tienen una versión más nueva.
///
/// Sin `families` mira todas las instaladas; con ellas, sólo esas — que es lo
/// que hace falta tras una búsqueda, donde como mucho una o dos de las que
/// aparecen están puestas.
#[derive(Clone, Serialize)]
struct MsStoreScanProgress {
    done: usize,
    total: usize,
}

#[tauri::command]
async fn msstore_check_updates(
    app: AppHandle,
    ring: Option<String>,
    arch: Option<String>,
    families: Option<Vec<String>>,
) -> Result<Vec<msstore::UpdateReport>, String> {
    let ring = ring.unwrap_or_else(|| msstore::DEFAULT_RING.to_string());
    let arch = arch.unwrap_or_else(|| "auto".into());
    let families = match families {
        Some(families) => families,
        None => async_runtime::spawn_blocking(|| {
            msstore::installed_apps()
                .into_iter()
                .map(|app| app.family)
                .collect::<Vec<String>>()
        })
        .await
        .map_err(|error| format!("No se pudo consultar lo instalado: {error}"))?,
    };
    if families.is_empty() {
        return Ok(Vec::new());
    }
    logger::info(
        "msstore",
        format!(
            "Comprobando actualizaciones de {} aplicaciones en el canal {ring}",
            families.len()
        ),
    );
    let started = std::time::Instant::now();
    let reports = msstore::scan_updates(families, &ring, &arch, |done, total| {
        let _ = app.emit("msstore-scan-progress", MsStoreScanProgress { done, total });
    })
    .await;
    let pending = reports
        .iter()
        .filter(|report| report.update_available)
        .count();
    logger::info(
        "msstore",
        format!(
            "Actualizaciones pendientes en la Microsoft Store: {pending}, duración={} ms",
            started.elapsed().as_millis()
        ),
    );
    Ok(reports)
}

/// Quita una aplicación de la tienda.
#[tauri::command]
async fn msstore_uninstall(family: String) -> Result<String, String> {
    logger::info("msstore", format!("Desinstalación solicitada: {family}"));
    if SELF_UPDATE.available_permits() == 0 {
        return Err("Espera a que termine la actualización de WinSlimCenter.".into());
    }
    let outcome = async_runtime::spawn_blocking(move || msstore::uninstall(&family))
        .await
        .map_err(|error| format!("La desinstalación no pudo completarse: {error}"))?;
    match &outcome {
        Ok(message) => logger::info("msstore", message),
        Err(error) => logger::error("msstore", format!("Desinstalación fallida: {error}")),
    }
    outcome
}

/// Abre una aplicación de la tienda a través del propio Windows.
///
/// Va por un hilo aparte porque saber qué abrir puede costar una consulta a
/// Windows, y la interfaz no tiene por qué esperarla parada.
#[tauri::command]
async fn msstore_launch(family: String) -> Result<String, String> {
    async_runtime::spawn_blocking(move || {
        let app = msstore::installed_by_family(&family)
            .ok_or_else(|| format!("Windows ya no tiene registrada la aplicación {family}."))?;
        let target = app.launch_target.ok_or_else(|| {
            format!(
                "'{}' no publica nada que abrir en el menú Inicio.",
                app.display_name
            )
        })?;
        installer::launch_shell_target(&target)
    })
    .await
    .map_err(|error| format!("No se pudo abrir la aplicación: {error}"))?
}

/// Descarga e instala un producto de la Microsoft Store.
///
/// Devuelve en cuanto la tarea está en la cola: el resto se sigue por los
/// mismos eventos que cualquier otra instalación.
#[tauri::command]
async fn msstore_install(
    app: AppHandle,
    state: State<'_, AppState>,
    product_id: String,
    name: Option<String>,
    ring: Option<String>,
    arch: Option<String>,
    // The family of the copy already installed, and the user's answer to
    // "this application is open". Windows stages an update over a running
    // package instead of applying it, so closing it first is what makes the
    // update happen now rather than the next time they quit.
    family: Option<String>,
    close_running: Option<bool>,
) -> Result<String, String> {
    let product_id = msstore::normalize_product_id(&product_id)?;
    let ring = msstore::normalize_ring(ring.as_deref().unwrap_or(msstore::DEFAULT_RING)).to_string();
    let arch = arch.unwrap_or_else(|| "auto".into());
    let task = msstore::task_id(&product_id);
    let name = name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| product_id.clone());

    let flags = {
        let mut downloads = state.downloads.lock();
        if SELF_UPDATE.available_permits() == 0 {
            return Err("Espera a que termine la actualización de WinSlimCenter.".into());
        }
        downloads
            .begin(&task, &name, None)
            .ok_or_else(|| format!("'{name}' ya está en la cola de descargas."))?
    };
    emit_dl(&app, &state);
    logger::info(
        "msstore",
        format!(
            "Instalación solicitada: producto={product_id}, canal={ring}, arquitectura={arch}"
        ),
    );

    let app_handle = app.clone();
    let task_for_job = task.clone();
    let name_for_job = name.clone();
    let close_family = close_running.unwrap_or(false).then_some(family).flatten();
    async_runtime::spawn(async move {
        let app_state = app_handle.state::<AppState>();
        let downloads = app_state.downloads.clone();
        let started = std::time::Instant::now();

        // Asked for in the dialog, and done before the download so the package
        // Windows receives can be applied straight away.
        if let Some(closing_family) = close_family {
            {
                let mut dl = downloads.lock();
                dl.update(
                    &task_for_job,
                    Some(TaskState::Installing),
                    Some(0),
                    Some(format!("Cerrando {name_for_job}...")),
                    None,
                );
            }
            emit_dl(&app_handle, &app_state);
            let closing_name = name_for_job.clone();
            if let Err(error) = async_runtime::spawn_blocking(move || {
                let Some(installed) = msstore::installed_by_family(&closing_family) else {
                    return;
                };
                let folder = PathBuf::from(&installed.install_location);
                if !msix::is_package_folder(&folder) {
                    return;
                }
                if process::close_application_at(&folder, CLOSE_GRACE).was_running() {
                    logger::info(
                        "msstore",
                        format!("{closing_name} se cerró antes de la actualización."),
                    );
                }
            })
            .await
            {
                logger::warn(
                    "msstore",
                    format!("No se pudo esperar el cierre de {name_for_job}: {error}"),
                );
            }
        }
        // La misma cola de cuatro descargas que respeta el catálogo. Sin ella,
        // «Actualizar todo» soltaba una descarga por aplicación y todas a la
        // vez —veinte en 85 ms la primera vez que se probó—, cada una de
        // cientos de megas: suficiente para agotar la línea y para que el otro
        // extremo empiece a rechazar peticiones. Mientras espera turno la tarea
        // se queda en «En cola», que es como la dejó `begin`.
        //
        // `run_msstore_install` suelta el permiso en cuanto termina de
        // descargar: el registro en Windows espera su turno en la cola de
        // instalación compartida y no debe tener parada una descarga ajena.
        let outcome = match acquire_download_slot(&flags).await {
            Ok(download_permit) => {
                run_msstore_install(
                    &app_handle,
                    &flags,
                    download_permit,
                    &task_for_job,
                    &product_id,
                    &ring,
                    &arch,
                )
                .await
            }
            // Sólo se sale de la cola por cancelación. Abajo se reconoce por la
            // bandera `flags.cancel` —que es justamente lo que hizo salir de
            // ella—, no por el texto del error, y se cuenta como cancelada en
            // lugar de como fallo.
            Err(cancelled) => Err(cancelled),
        };

        // Los paquetes ocupan cientos de megas y no sirven para nada una vez
        // registrados: se van tanto si la instalación salió bien como si no.
        let cleanup_task = task_for_job.clone();
        if let Ok(Err(error)) =
            async_runtime::spawn_blocking(move || installer::cleanup_package_download(&cleanup_task))
                .await
        {
            logger::warn("msstore", format!("Limpieza de {task_for_job}: {error}"));
        }

        match outcome {
            Ok(installed) => {
                logger::info(
                    "msstore",
                    format!(
                        "Instalación completada: producto={product_id}, paquetes={installed}, duración={} ms",
                        started.elapsed().as_millis()
                    ),
                );
                // Windows acaba de registrar un paquete: lo que se recordaba de
                // lo que hay puesto en el equipo ya no vale.
                msstore::forget_installed();
                detect::clear_detection_caches();
                {
                    let mut dl = downloads.lock();
                    dl.update(
                        &task_for_job,
                        Some(TaskState::Done),
                        Some(100),
                        Some(format!("{name_for_job} instalado correctamente")),
                        None,
                    );
                }
                emit_dl(&app_handle, &app_state);
                let _ = app_handle.emit(
                    "msstore-install-finished",
                    serde_json::json!({
                        "ok": true,
                        "product_id": product_id,
                        "name": name_for_job,
                        "packages": installed,
                    }),
                );
            }
            Err(error) => {
                let cancelled = installer::is_install_cancelled(&error)
                    || flags.cancel.load(Ordering::SeqCst);
                // Lo que se recordaba de esta conversación puede ser justo lo
                // que falló: una cookie caducada o unos enlaces firmados que ya
                // no valen. Reintentar sobre lo mismo volvería a fallar igual.
                msstore::forget_session();
                if cancelled {
                    logger::warn(
                        "msstore",
                        format!("Instalación cancelada: producto={product_id}"),
                    );
                } else {
                    logger::error(
                        "msstore",
                        format!("Instalación fallida: producto={product_id}, error={error}"),
                    );
                }
                {
                    let mut dl = downloads.lock();
                    if cancelled {
                        dl.update(
                            &task_for_job,
                            Some(TaskState::Cancelled),
                            Some(0),
                            Some("Descarga cancelada".into()),
                            None,
                        );
                    } else {
                        let summary: String = error.chars().take(60).collect();
                        dl.update(
                            &task_for_job,
                            Some(TaskState::Error),
                            None,
                            Some(format!("Error: {summary}")),
                            Some(error.clone()),
                        );
                    }
                }
                emit_dl(&app_handle, &app_state);
                let _ = app_handle.emit(
                    "msstore-install-finished",
                    serde_json::json!({
                        "ok": false,
                        "product_id": product_id,
                        "name": name_for_job,
                        "cancelled": cancelled,
                        "error": error,
                    }),
                );
            }
        }
    });

    Ok(task)
}

/// Descarga cada paquete y los registra en Windows, por orden.
///
/// El progreso se reparte entre las dos mitades del trabajo: la descarga ocupa
/// hasta el 70 % y la instalación el resto, para que la barra no se quede
/// clavada en el 100 % mientras Windows todavía está registrando paquetes.
///
/// Todo lo que toca AppX —el instalador oficial y el registro de cada
/// paquete— ocurre dentro de la cola de instalación compartida. «Actualizar
/// todo» lanza varias aplicaciones a la vez y muchas comparten frameworks
/// (VCLibs, UI.Xaml, .NET Native): dos `Add-AppxPackage` simultáneos del mismo
/// framework hacían que Windows rechazara uno con 0x80073CF9/0x80070490,
/// mientras que la misma actualización a solas terminaba bien.
async fn run_msstore_install(
    app: &AppHandle,
    flags: &Arc<download::DownloadFlags>,
    download_permit: tokio::sync::SemaphorePermit<'static>,
    task: &str,
    product_id: &str,
    ring: &str,
    arch: &str,
) -> Result<usize, String> {
    let downloads = app.state::<AppState>().downloads.clone();
    let report = |state: Option<TaskState>, progress: Option<u32>, status: String| {
        {
            let mut dl = downloads.lock();
            dl.update(task, state, progress, Some(status), None);
        }
        let app_state = app.state::<AppState>();
        emit_dl(app, &app_state);
    };
    let cancelled = || flags.cancel.load(Ordering::SeqCst);
    let give_up = || Err::<usize, String>(installer::CANCELLED_MARKER.to_string());

    report(
        Some(TaskState::Downloading),
        Some(2),
        "Consultando la Microsoft Store...".into(),
    );
    let packages = msstore::packages(product_id, ring, arch).await?;
    if cancelled() {
        return give_up();
    }

    // Estos dos componentes necesitan el flujo completo de adquisición y
    // despliegue de Microsoft Store. Registrar únicamente el bundle deja el
    // paquete principal fallando con 0x80073CF9 en algunos sistemas.
    let mut official_install_error = None;
    if msstore::uses_official_store_installer(product_id, ring) {
        downloads.lock().update_pausable(task, false);
        if installer::install_stage_busy() {
            report(
                Some(TaskState::Installing),
                Some(72),
                "Esperando a que termine otra instalación...".into(),
            );
        }
        let _install_stage = installer::acquire_install_stage(flags).await?;
        report(
            Some(TaskState::Installing),
            Some(72),
            "Actualizando mediante el instalador oficial de Microsoft Store...".into(),
        );
        let id = product_id.to_string();
        let targets = packages.clone();
        let official_result = async_runtime::spawn_blocking(move || {
            msstore::install_official_store_product(&id, &targets)
        })
        .await
        .map_err(|error| format!("La instalación oficial no pudo completarse: {error}"))?;
        match official_result {
            Ok(installed) => return Ok(installed),
            Err(error) => {
                logger::warn(
                    "msstore",
                    format!(
                        "La ruta oficial no completó {product_id}; se probará la descarga directa como respaldo: {error}"
                    ),
                );
                official_install_error = Some(error);
            }
        }
    }

    let ordered = msstore::install_order(&packages);
    let directory = msstore::download_dir(product_id, ring);
    let total = ordered.len().max(1);

    const DOWNLOAD_SHARE: u32 = 68;
    const DOWNLOAD_START: u32 = 4;

    // Se registran las dependencias primero, pero se descarga primero la
    // aplicación: lo recién publicado es ella, y si su archivo aún no está
    // disponible se sabe antes de bajar para nada los frameworks
    // (WinAppRuntime.Singleton bajaba diez, 280 MB, y luego fallaba).
    let mut download_order: Vec<&msstore::StorePackage> = ordered.iter().collect();
    download_order.sort_by_key(|package| package.is_dependency);

    for (index, package) in download_order.into_iter().enumerate() {
        if cancelled() {
            return give_up();
        }
        let path = msstore::package_path(&directory, package);
        let base = DOWNLOAD_START + (DOWNLOAD_SHARE * index as u32) / total as u32;
        let span = DOWNLOAD_SHARE / total as u32;
        let label = package_label(package, index, total);

        msstore::fetch_package(package, ring, &path, flags, |percent, status, pausable| {
            {
                let mut dl = downloads.lock();
                dl.update_pausable(task, pausable);
                dl.update(
                    task,
                    Some(TaskState::Downloading),
                    Some(base + (span * percent.min(100)) / 100),
                    Some(format!("{label} · {status}")),
                    None,
                );
            }
            let app_state = app.state::<AppState>();
            emit_dl(app, &app_state);
        })
        .await?;
    }
    drop(download_permit);

    if cancelled() {
        return give_up();
    }

    downloads.lock().update_pausable(task, false);
    if installer::install_stage_busy() {
        report(
            Some(TaskState::Installing),
            Some(DOWNLOAD_START + DOWNLOAD_SHARE),
            "Esperando a que termine otra instalación...".into(),
        );
    }
    let _install_stage = installer::acquire_install_stage(flags).await?;

    // A partir de aquí manda Windows: ni la pausa ni la cancelación pueden
    // prometer nada sobre un paquete que ya se está registrando.
    for (index, package) in ordered.iter().enumerate() {
        let path = msstore::package_path(&directory, package);
        let label = package_label(package, index, total);
        report(
            Some(TaskState::Installing),
            Some(DOWNLOAD_START + DOWNLOAD_SHARE + ((28 * index as u32) / total as u32)),
            format!("Instalando {label}..."),
        );
        let package = package.clone();
        let direct_result =
            async_runtime::spawn_blocking(move || msstore::install_package(&package, &path))
                .await
                .map_err(|error| format!("La instalación no pudo completarse: {error}"))?;
        if let Err(error) = direct_result {
            return Err(match official_install_error.as_deref() {
                Some(official) => format!(
                    "{error}\n\nEl instalador oficial de Microsoft Store tampoco pudo completar la actualización: {official}"
                ),
                None => error,
            });
        }
    }

    Ok(ordered.len())
}

/// Cómo se nombra un paquete mientras se trabaja con él.
///
/// El nombre completo de un paquete es ilegible —`Contoso.App_2.0.0.0_x64__abc`—
/// y de una lista de tres sólo importa por dónde va.
fn package_label(package: &msstore::StorePackage, index: usize, total: usize) -> String {
    let name = package
        .file_name
        .split('_')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(&package.file_name)
        .to_string();
    if total > 1 {
        format!("{name} ({}/{total})", index + 1)
    } else {
        name
    }
}

fn completed_update_check_covers(
    completed_request: u64,
    request: u64,
    covered_generation: u64,
    source_generation: u64,
) -> bool {
    completed_request >= request && covered_generation == source_generation
}

fn update_check_result_is_reusable(request: u64, source_generation: u64) -> bool {
    completed_update_check_covers(
        UPDATE_CHECK_COMPLETED.load(Ordering::Acquire),
        request,
        UPDATE_CHECK_COVERED_GENERATION.load(Ordering::Acquire),
        source_generation,
    )
}

/// Whether a GitHub release is an update over what is installed.
///
/// Tags without numbers ("nightly") can only be told apart by spelling, which is
/// right for a copy the store installed itself: it records the tag. An installed
/// version that is itself unknown — the catalog's "latest", or nothing — is a
/// different case. No tag is newer than it and every tag differs from it, so the
/// store offered SCSKiller 1.3.0 over 1.3.0, and would have gone on offering it
/// after installing, since that changes nothing the store can read.
///
/// The same goes for a release republished under the fixed tag "latest" with a
/// new setup each time (BSG Launcher, or VMware when its description carries no
/// version): its spelling differs from whatever version Windows reports, so the
/// store would offer the same setup over and over.
fn github_release_is_update(tag: &str, installed: &str) -> bool {
    let unknown = |version: &str| {
        version.is_empty() || matches!(version.to_ascii_lowercase().as_str(), "latest" | "lastest")
    };
    let tag = tag.trim();
    let installed = installed.trim();
    if unknown(installed) || unknown(tag) {
        return false;
    }
    detect::is_newer(tag, installed).unwrap_or(tag != installed)
}

fn apply_winget_upgrade(
    entry: &Value,
    status: &mut AppStatus,
    upgrade: Option<&installer::WingetUpgrade>,
) {
    status.update_available = false;
    status.latest_version = None;
    let Some(upgrade) = upgrade else {
        return;
    };

    let available = detect::published_version(entry, &upgrade.available);
    let catalog_version = entry.get("version").and_then(Value::as_str);
    // WinGet can report an upgrade for an older side-by-side installation.
    // Audacity's MSI appends a build number to the version WinGet offers.
    // A catalog version may only be a placeholder, so it cannot prove this.
    let same_release = status.version == available
        || status
            .version
            .strip_prefix(&available)
            .and_then(|suffix| suffix.strip_prefix('.'))
            .is_some_and(|build| !build.is_empty() && build.bytes().all(|byte| byte.is_ascii_digit()));
    if status.origin == "system"
        && same_release
        && catalog_version != Some(status.version.as_str())
    {
        return;
    }

    if !upgrade.installed.is_empty()
        && (status.version.is_empty() || status.version.eq_ignore_ascii_case("latest"))
    {
        status.version = detect::published_version(entry, &upgrade.installed);
    }
    status.update_available = true;
    status.latest_version = Some(available);
}

fn redirect_version_source(entry: &Value) -> Option<(&str, &str)> {
    let prefix = entry.get("version_from_redirect_path")?.as_str()?.trim();
    if !matches!(entry.get("source_type")?.as_str()?, "wget" | "direct") {
        return None;
    }
    let url = entry.get("download_url")?.as_str()?.trim();
    (!url.is_empty() && prefix.starts_with('/') && prefix.ends_with('/')).then_some((url, prefix))
}

fn apply_redirect_version(status: &mut AppStatus, published: Option<&str>) {
    status.update_available = published
        .and_then(|version| detect::is_newer(version, &status.version))
        .unwrap_or(false);
    status.latest_version = published.map(str::to_string);
}

async fn check_updates_once(state: &AppState) -> Result<HashMap<String, AppStatus>, String> {
    let started = std::time::Instant::now();
    logger::info("updates", "Comprobando actualizaciones.");
    let catalog = state.detection_catalog();
    let mut statuses = state.statuses.lock().clone();
    let baseline_statuses = statuses.clone();
    // The scan used to be skipped unless a `source_type: winget` app was
    // installed. Most of the catalog ships a `winget_id` while installing from
    // its own download URL, and WinGet knows about those packages just the
    // same, so the scan now runs whenever anything with an identifier is
    // present — that is the difference between "0 updates" and the three
    // upgrades WinGet was already reporting on the command line.
    let has_identified_install = catalog.iter().any(|entry| {
        let has_winget_id = entry
            .get("winget_id")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty());
        has_winget_id
            && entry
                .get("id")
                .and_then(|value| value.as_str())
                .and_then(|value| statuses.get(value))
                .map(|status| status.installed)
                .unwrap_or(false)
    });
    // Resolve every GitHub release with bounded concurrency instead of one
    // request after another. The cap keeps the unauthenticated API quota from
    // being spent in a single burst.
    // Which build of an application published in several is installed decides
    // which release the update check has to look at: Thorium publishes one per
    // CPU instruction set under the same tag.
    let chosen_variants = state.settings.lock().variants.clone();
    let github_targets: Vec<(String, String, Option<String>, bool, bool)> = catalog
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(|v| v.as_str())?;
            if entry.get("source_type").and_then(|v| v.as_str()) != Some("github_release") {
                return None;
            }
            if !statuses.get(id).map(|st| st.installed).unwrap_or(false) {
                return None;
            }
            let repo = entry.get("github_repo").and_then(|v| v.as_str())?;
            let resolved = store::apply_variant(entry, chosen_variants.get(id).map(String::as_str));
            Some((
                id.to_string(),
                repo.to_string(),
                resolved
                    .get("asset_pattern")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                resolved
                    .get("version_from_release_notes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                resolved
                    .get("asset_release_from_notes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            ))
        })
        .collect();

    let winget_lookup = async {
        if has_identified_install {
            match installer::winget_available_updates().await {
                Ok(output) => {
                    let parsed = installer::parse_winget_upgrades(&output);
                    logger::info(
                        "updates",
                        format!(
                            "WinGet reporta {} paquete(s) actualizable(s).",
                            parsed.len()
                        ),
                    );
                    Some(parsed)
                }
                Err(error) => {
                    logger::warn("updates", format!("No se pudo consultar WinGet: {error}"));
                    None
                }
            }
        } else {
            None
        }
    };
    let github_lookup = futures_util::stream::iter(github_targets)
        .map(|(id, repo, pattern, from_notes, asset_release_from_notes)| async move {
            let result = download::github_latest_release_asset(
                &repo,
                pattern.as_deref(),
                from_notes,
                asset_release_from_notes,
            )
            .await
            .map(|(_url, tag)| tag);
            (id, result)
        })
        .buffer_unordered(6)
        .collect::<Vec<(String, Result<String, String>)>>();

    // La versión publicada puede ir en el nombre del enlace de una página
    // (Tor Browser) o en la ruta a la que redirige el instalador (Epic).
    enum LinkSource {
        Page { page: String, pattern: String },
        Redirect { url: String, prefix: String },
    }
    let link_targets = catalog
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id").and_then(|v| v.as_str())?;
            if !matches!(
                entry.get("source_type").and_then(|v| v.as_str()),
                Some("wget" | "direct")
            ) || !statuses.get(id).is_some_and(|st| st.installed)
            {
                return None;
            }
            let source = if let Some((url, prefix)) = redirect_version_source(entry) {
                LinkSource::Redirect {
                    url: url.to_string(),
                    prefix: prefix.to_string(),
                }
            } else if entry.get("version_from_download_link").and_then(Value::as_bool) == Some(true)
            {
                LinkSource::Page {
                    page: entry.get("download_page")?.as_str()?.to_string(),
                    pattern: entry.get("download_link_pattern")?.as_str()?.to_string(),
                }
            } else {
                return None;
            };
            Some((id.to_string(), source))
        })
        .collect::<Vec<_>>();
    let link_lookup = futures_util::stream::iter(link_targets)
        .map(|(id, source)| async move {
            let result = match source {
                LinkSource::Page { page, pattern } => download::link_on_page(&page, &pattern)
                    .await
                    .map(|link| download::version_in_link(&link)),
                LinkSource::Redirect { url, prefix } => {
                    download::version_from_redirect(&url, &prefix).await
                }
            };
            let version = match result {
                Ok(version) => version,
                Err(error) => {
                    logger::warn(
                        "updates",
                        format!("No se pudo leer la última versión de {id}: {error}"),
                    );
                    None
                }
            };
            (id, version)
        })
        .buffer_unordered(6)
        .collect::<Vec<(String, Option<String>)>>();

    // WinGet is a local child process and GitHub is remote I/O. They are fully
    // independent, so waiting for both concurrently removes one whole serial
    // leg from every update check.
    let (winget_upgrades, github_lookups, link_lookups) =
        tokio::join!(winget_lookup, github_lookup, link_lookup);
    let link_versions: HashMap<String, String> = link_lookups
        .into_iter()
        .filter_map(|(id, version)| version.map(|version| (id, version)))
        .collect();

    // A single, explicit note beats one opaque failure per repository.
    if github_lookups.iter().any(|(_, result)| {
        result
            .as_ref()
            .err()
            .is_some_and(|error| download::is_github_rate_limit(error))
    }) {
        logger::warn(
            "updates",
            "Se alcanzó el límite de la API pública de GitHub; algunas versiones no se pudieron comprobar.",
        );
    }

    let github_results: HashMap<String, String> = github_lookups
        .into_iter()
        .filter_map(|(id, result)| result.ok().map(|tag| (id, tag)))
        .collect();

    for entry in &catalog {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(st) = statuses.get_mut(id) else {
            continue;
        };
        if !st.installed {
            continue;
        }
        // A GitHub-released app is updated from its release feed, so when that
        // lookup succeeds it is the authority on its own version. WinGet answers
        // for everything else, including the GitHub entries whose lookup failed
        // because the public API quota ran out.
        if let Some(tag) = github_results.get(id) {
            st.update_available = github_release_is_update(tag, &st.version);
            st.latest_version = Some(tag.clone());
            continue;
        }
        // WinGet identifica las dos generaciones de Epic con el mismo paquete.
        // Ni un fallo de red ni una versión desconocida permiten usar la del MSI.
        if redirect_version_source(entry).is_some() {
            apply_redirect_version(st, link_versions.get(id).map(String::as_str));
            continue;
        }
        // Same rule as a release tag: with no version on either side there is
        // nothing to compare, and no update is invented.
        if let Some(version) = link_versions.get(id) {
            st.update_available = github_release_is_update(version, &st.version);
            st.latest_version = Some(version.clone());
            continue;
        }

        // Windows still reports the version it has registered, which for a
        // package updated while it was running is the old one. WinGet therefore
        // keeps offering an upgrade that is already installed — the loop that
        // put the badge back on Claude's card every few seconds. Asked first, so
        // that a package merely waiting for a restart never reaches the
        // comparison below.
        settle_pending_restart(st);
        if st.pending_restart {
            continue;
        }

        let package_id = entry
            .get("winget_id")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let (Some(upgrades), Some(package_id)) = (winget_upgrades.as_deref(), package_id) {
            let hit = upgrades.iter().find(|upgrade| upgrade.matches(package_id));
            apply_winget_upgrade(entry, st, hit);
        }
    }

    // Merge only update metadata into the current detection map. An install or
    // uninstall may have completed while the network requests were in flight;
    // replacing the whole snapshot here used to resurrect its old state.
    let statuses = {
        let mut live = state.statuses.lock();
        for (app_id, checked) in &statuses {
            let Some(baseline) = baseline_statuses.get(app_id) else {
                continue;
            };
            let Some(current) = live.get_mut(app_id) else {
                continue;
            };
            if current.installed != baseline.installed || current.version != baseline.version {
                continue;
            }
            current.update_available = checked.update_available;
            current.latest_version = checked.latest_version.clone();
            current.pending_restart = checked.pending_restart;
            if !checked.version.is_empty()
                && (current.version.is_empty() || current.version.eq_ignore_ascii_case("latest"))
            {
                current.version = checked.version.clone();
            }
        }
        live.clone()
    };
    let available = statuses
        .values()
        .filter(|status| status.update_available)
        .count();
    logger::info(
        "updates",
        format!(
            "Comprobación terminada: disponibles={available}, duración={} ms",
            started.elapsed().as_millis()
        ),
    );
    Ok(statuses)
}

#[tauri::command]
async fn check_updates(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<HashMap<String, AppStatus>, String> {
    let request = UPDATE_CHECK_REQUESTED.fetch_add(1, Ordering::AcqRel) + 1;
    let _single_flight = UPDATE_CHECK_LOCK.lock().await;
    let source_generation = STATUS_SOURCE_GENERATION.load(Ordering::Acquire);
    if update_check_result_is_reusable(request, source_generation) {
        logger::debug(
            "updates",
            format!(
                "Comprobación concurrente reutilizada: solicitud={request}, generación={source_generation}"
            ),
        );
        return Ok(state.statuses.lock().clone());
    }

    let result = check_updates_once(&state).await;
    if result.is_ok() {
        // Waiting callers may reuse this result only while the exact catalog /
        // installed generation checked above is still current. If it changed
        // during network I/O, the generation mismatch makes the next waiter run
        // its own check against the new sources.
        UPDATE_CHECK_COVERED_GENERATION.store(source_generation, Ordering::Release);
        UPDATE_CHECK_COMPLETED.store(
            UPDATE_CHECK_REQUESTED.load(Ordering::Acquire),
            Ordering::Release,
        );
        // The updates it found are part of what the next start-up shows.
        async_runtime::spawn_blocking(move || persist_status_snapshot(&app.state::<AppState>()));
    }
    result
}

/// Build published by the store's own repository, under the rolling `latest`
/// tag. The archive holds `WinSlimCenter.exe` at its root, which is what the
/// update script below expects to copy over the installation directory.
const GITHUB_LATEST_URL: &str = "https://github.com/Christianlg97/WINSLIM_CENTER_STORE/releases/download/latest/WINSLIMCENTER_latest.zip";

/// The repository the two live behind: the archive above and the release notes
/// the version is read from.
const GITHUB_REPO: &str = "Christianlg97/WINSLIM_CENTER_STORE";

/// The version a release states about itself.
///
/// Every build is published under the same rolling `latest` tag, so the tag
/// never carries the number: it is written in the notes, whose heading reads
/// `### WinSlimCenter 1.6.0 ###`. The number is looked for right after the
/// product name first, because that one is unmistakably the release's own —
/// every other number in the notes belongs to somebody else, from a required
/// runtime to the pixel size of the screenshot below.
fn version_in_release_text(text: &str) -> Option<String> {
    const PRODUCT: &str = "winslimcenter";
    if let Some(index) = text.to_ascii_lowercase().find(PRODUCT) {
        if let Some(version) = first_version_number(&text[index + PRODUCT.len()..]) {
            return Some(version);
        }
    }
    first_version_number(text)
}

/// The first run of digits that reads as a version. A run without a dot is not
/// one: release notes are full of bare numbers.
fn first_version_number(text: &str) -> Option<String> {
    let mut run = String::new();
    // The trailing space closes the last run without repeating the check below.
    for character in text.chars().chain(std::iter::once(' ')) {
        if character.is_ascii_digit() || character == '.' {
            run.push(character);
            continue;
        }
        let candidate = run.trim_matches('.').to_string();
        run.clear();
        if candidate.contains('.')
            && candidate.starts_with(|c: char| c.is_ascii_digit())
            && candidate.ends_with(|c: char| c.is_ascii_digit())
        {
            return Some(candidate);
        }
    }
    None
}

/// A published release worth telling the user about.
#[derive(Serialize)]
struct StoreUpdate {
    /// Empty when the release does not say which version it is.
    version: String,
    current: String,
    /// What the release says it brings, shown in the update dialog. It comes in
    /// the same feed the version was read from, so it costs no request of its
    /// own; `None` when only the API answered and there was no feed to read.
    notes: Option<download::ReleaseNotes>,
    /// Where the release can be read in full, whatever answered.
    release_page: String,
}

/// Reports the published release when it is newer than the copy that is running.
///
/// `Ok(None)` means "nothing to offer": either the release is not newer, or it
/// does not state a version and there is nothing to compare against. Announcing
/// an update on every start because the release forgot to name itself would be
/// nagging, not helping.
#[tauri::command]
async fn check_store_update() -> Result<Option<StoreUpdate>, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    // The internal markers belong to the log, never to the sentence the user
    // reads in the About dialog.
    let text = download::github_release_text(GITHUB_REPO)
        .await
        .map_err(|error| installer::display_install_error(&error))?;
    let Some(published) = version_in_release_text(&text) else {
        logger::warn(
            "self-update",
            "La release publicada no indica su versión; no se puede comparar con la instalada.",
        );
        return Ok(None);
    };
    let newer = detect::is_newer(&published, &current) == Some(true);
    logger::info(
        "self-update",
        format!("Release publicada: {published}, instalada: {current}, más reciente: {newer}"),
    );
    Ok(newer.then(|| StoreUpdate {
        version: published,
        current,
        notes: download::release_notes_from_feed(&text, None),
        release_page: format!("https://github.com/{GITHUB_REPO}/releases/latest"),
    }))
}

/// The notes of a GitHub-hosted application's release, for its update dialog.
///
/// `tag` is the version the update will install, so the notes shown are the
/// ones of the release about to arrive and not of whatever was published last.
#[tauri::command]
async fn get_release_notes(
    repo: String,
    tag: Option<String>,
) -> Result<download::ReleaseNotes, String> {
    let repo = repo.trim();
    // Only `owner/name`: the value ends up in a URL.
    let valid = repo.split('/').count() == 2
        && repo.split('/').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        });
    if !valid {
        return Err(format!("Repositorio no válido: {repo}"));
    }
    let tag = tag.as_deref().map(str::trim).filter(|tag| !tag.is_empty());
    download::github_release_notes(repo, tag).await.map_err(|error| {
        logger::warn(
            "release-notes",
            format!("No se pudieron leer las notas de {repo} ({tag:?}): {error}"),
        );
        installer::display_install_error(&error)
    })
}

struct SelfUpdatePaths {
    package_dir: PathBuf,
    download_path: PathBuf,
    staging_dir: PathBuf,
    script_path: PathBuf,
}

fn prepare_self_update_download() -> Result<SelfUpdatePaths, String> {
    let package_dir = paths::package_download_dir("winslimcenter-update");
    let paths = SelfUpdatePaths {
        download_path: package_dir.join("WINSLIMCENTER_latest.zip"),
        staging_dir: package_dir.join("stage"),
        script_path: package_dir.join("update_center.ps1"),
        package_dir,
    };
    let _ = std::fs::remove_dir_all(&paths.package_dir);
    std::fs::create_dir_all(&paths.package_dir).map_err(|error| error.to_string())?;
    Ok(paths)
}

fn prepare_and_launch_self_update(update_paths: SelfUpdatePaths) -> Result<(), String> {
    std::fs::create_dir_all(&update_paths.staging_dir).map_err(|error| error.to_string())?;
    installer::extract_zip(&update_paths.download_path, &update_paths.staging_dir)?;

    let source_root = if update_paths.staging_dir.join("WinSlimCenter.exe").is_file() {
        update_paths.staging_dir.clone()
    } else if let Ok(entries) = std::fs::read_dir(&update_paths.staging_dir) {
        let dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .collect();
        if dirs.len() == 1 {
            dirs[0].path()
        } else {
            update_paths.staging_dir.clone()
        }
    } else {
        update_paths.staging_dir.clone()
    };
    if !source_root.join("WinSlimCenter.exe").is_file() {
        return Err("El paquete de actualización no contiene WinSlimCenter.exe.".into());
    }

    let exe_dir = paths::exe_dir();
    let exe_path = std::env::current_exe().map_err(|error| error.to_string())?;
    let powershell_path = |path: &std::path::Path| path.to_string_lossy().replace('\'', "''");
    // Wait for this very process to exit instead of guessing three seconds.
    // With a fixed sleep, a slower shutdown left the files locked, the copy
    // failed silently and the user was told the update had succeeded when
    // nothing had changed.
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms -ErrorAction SilentlyContinue
$source = '{}'
$target = '{}'
$exe = '{}'
$ownerPid = {}
try {{ Wait-Process -Id $ownerPid -Timeout 60 -ErrorAction SilentlyContinue }} catch {{ }}
$copied = $false
try {{
    if ((Test-Path $source) -and (Test-Path $target)) {{
        Get-ChildItem -Path $source -Force | ForEach-Object {{
            $dest = Join-Path $target $_.Name
            if ($_.PSIsContainer) {{
                if (Test-Path $dest) {{ Remove-Item $dest -Recurse -Force }}
                Copy-Item -Path $_.FullName -Destination $dest -Recurse -Force
            }} else {{
                Copy-Item -Path $_.FullName -Destination $dest -Force
            }}
        }}
        $copied = $true
    }}
}} catch {{
    [void][System.Windows.Forms.MessageBox]::Show(
        'WinSlimCenter no pudo aplicar la actualizacion: ' + $_.Exception.Message)
}}
if (-not $copied) {{
    [void][System.Windows.Forms.MessageBox]::Show(
        'WinSlimCenter no pudo aplicar la actualizacion. Se mantiene la version actual.')
}}
if (Test-Path $exe) {{
    Start-Process -FilePath $exe -WorkingDirectory $target
}}
Remove-Item -Path '{}' -Force -Recurse -ErrorAction SilentlyContinue
Remove-Item -Path '{}' -Force -ErrorAction SilentlyContinue
Remove-Item -Path '{}' -Force -Recurse -ErrorAction SilentlyContinue
Remove-Item -Path '{}' -Force -ErrorAction SilentlyContinue
"#,
        powershell_path(&source_root),
        powershell_path(&exe_dir),
        powershell_path(&exe_path),
        std::process::id(),
        powershell_path(&update_paths.staging_dir),
        powershell_path(&update_paths.download_path),
        powershell_path(&update_paths.package_dir),
        powershell_path(&update_paths.script_path),
    );
    std::fs::write(&update_paths.script_path, script).map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new("powershell");
    crate::process::background(&mut command);
    command
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &update_paths.script_path.to_string_lossy(),
        ])
        .spawn()
        .map_err(|error| format!("No se pudo iniciar el aplicador de la actualización: {error}"))?;
    Ok(())
}

static SELF_UPDATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[tauri::command]
async fn update_center_app(app: AppHandle) -> Result<String, String> {
    let _updating = SELF_UPDATE.try_acquire().map_err(|_| "La actualización de la tienda ya está en curso.")?;
    // La interfaz ya espera a que no quede nada en marcha antes de pedirla
    // (`whenStoreIdle`). Esto es la última barrera: cerrar la tienda con un
    // instalador a medias lo dejaría huérfano.
    if app.state::<AppState>().downloads.lock().has_active_tasks() {
        return Err("Espera a que terminen las instalaciones antes de actualizar WinSlimCenter.".into());
    }
    let _slot = DOWNLOAD_SLOTS.acquire().await.map_err(|e| e.to_string())?;
    logger::info("self-update", "Actualización de WinSlimCenter solicitada.");
    let result = async {
        let paths = async_runtime::spawn_blocking(prepare_self_update_download)
            .await.map_err(|error| error.to_string())??;
        let flags = download::DownloadFlags::new();
        download::download_url(GITHUB_LATEST_URL, &paths.download_path, &flags, |progress, status, _| {
            let _ = app.emit("self-update-progress", serde_json::json!({ "progress": progress, "status": status }));
        }).await?;
        async_runtime::spawn_blocking(move || prepare_and_launch_self_update(paths))
            .await.map_err(|error| error.to_string())??;
        Ok::<(), String>(())
    }.await;
    if let Err(error) = result {
        logger::error("self-update", &error);
        let _ = async_runtime::spawn_blocking(|| installer::cleanup_package_download("winslimcenter-update")).await;
        return Err(error);
    }
    app.exit(0);
    Ok("Actualización preparada. Reiniciando WinSlimCenter…".into())
}

#[tauri::command]
async fn install_app(
    app: AppHandle,
    state: State<'_, AppState>,
    app_entry: Value,
    force_update: Option<bool>,
    variant: Option<String>,
    // The user's answer to "this application is open": closing it is the only
    // way Windows applies a package update straight away, and it is never
    // decided here.
    close_running: Option<bool>,
    portable_data: Option<String>,
) -> Result<(), String> {
    let app_id = app_entry
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or("App sin id")?
        .to_string();
    // Which build was asked for is settled here rather than in the interface, so
    // that the update check and a later reinstall reach for the same one.
    let mut app_entry = store::apply_variant(&app_entry, variant.as_deref());
    // This is an operation choice, never a setting trusted from an editable catalog.
    app_entry.as_object_mut().ok_or("Ficha de aplicación no válida")?.insert(
        "_portable_data_policy".into(), portable_data.map(Value::String).unwrap_or(Value::Null),
    );
    let app_entry = with_web_browser(app_entry, &state);
    let settings_to_save = if let Some(chosen) = app_entry.get("variant").and_then(Value::as_str) {
        let mut settings = state.settings.lock();
        if settings.variants.get(&app_id).map(String::as_str) != Some(chosen) {
            settings.variants.insert(app_id.clone(), chosen.to_string());
            Some(settings.clone())
        } else {
            None
        }
    } else {
        None
    };
    if let Some(settings) = settings_to_save {
        match async_runtime::spawn_blocking(move || store::save_settings(&settings)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => logger::warn(
                "install",
                format!("No se pudo recordar la edición elegida de {app_id}: {error}"),
            ),
            Err(error) => logger::warn(
                "install",
                format!("No se pudo esperar el guardado de la edición de {app_id}: {error}"),
            ),
        }
    }
    let name = app_entry
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(&app_id)
        .to_string();
    let accent = app_entry
        .get("accent_color")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let force = force_update.unwrap_or(false);
    logger::info(
        "install",
        format!(
            "Solicitud recibida: app_id={app_id}, nombre={name}, actualización={force}, origen={}",
            app_entry
                .get("source_type")
                .and_then(|value| value.as_str())
                .unwrap_or("desconocido")
        ),
    );

    // Where the copy being replaced lives, so that whatever is running in that
    // folder can be stopped before its installer tries to overwrite it.
    let mut installed_at = None;
    let mut installed_identity = String::new();
    let mut installed_folder: Option<String> = None;
    let current_version = {
        let statuses = state.statuses.lock();
        if let Some(st) = statuses.get(&app_id) {
            if st.installed && !force && !st.update_available {
                if st.origin == "system" {
                    return Err(format!(
                        "'{name}' ya está instalada en el equipo. No se reinstalará."
                    ));
                }
                return Err(format!("'{name}' ya está instalada."));
            }
            if st.installed {
                installed_at = st
                    .install_location
                    .clone()
                    .filter(|location| !location.trim().is_empty())
                    .or_else(|| Some(st.install_path.clone()))
                    .filter(|location| !location.trim().is_empty());
                installed_identity = st.install_path.clone();
                installed_folder = st.install_location.clone();
                Some(st.version.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    if matches!(app_entry.get("source_type").and_then(Value::as_str), Some("choco" | "winget")) {
        let _source = STATUS_SOURCE_LOCK.lock();
        let mut entries = state.repo_entries.lock();
        let mut updated = entries.clone();
        let mut persisted = app_entry.clone();
        persisted.as_object_mut().map(|entry| entry.remove("_portable_data_policy"));
        updated.insert(app_id.clone(), persisted);
        store::save_repo_entries(&updated)?;
        *entries = updated;
        mark_status_sources_changed();
    }
    let flags = {
        let mut dl = state.downloads.lock();
        if SELF_UPDATE.available_permits() == 0 {
            return Err("Espera a que termine la actualización de WinSlimCenter.".into());
        }
        dl.begin(&app_id, &name, accent)
            .ok_or_else(|| format!("'{name}' ya está en la cola de descargas."))?
    };
    emit_dl(&app, &state);

    let app_handle = app.clone();

    let app_entry_for_task = app_entry.clone();
    let app_id_for_task = app_id.clone();
    let name_for_task = name.clone();
    let force_for_task = force;
    let flags_for_task = flags.clone();
    // Lo que ya estaba en el equipo se actualiza, y una actualización deja el
    // escritorio como lo tenía el usuario: ni la tienda ni el instalador vuelven
    // a poner el icono que él quitó.
    let was_installed = current_version.is_some();
    let previous_location = installed_at.clone();

    async_runtime::spawn(async move {
        let app_state = app_handle.state::<AppState>();
        let downloads = app_state.downloads.clone();
        let had_center_install = app_state.installed.lock().contains_key(&app_id_for_task);
        let operation_started = std::time::Instant::now();
        let mut last_logged_progress: Option<u32> = None;
        let mut last_progress_log = std::time::Instant::now();

        // Before anything is downloaded. Windows decides whether it can apply a
        // package the moment WinGet hands it over, so closing the application
        // afterwards would be too late for this operation and would only help
        // the next one. An ordinary installer is no more forgiving: it cannot
        // overwrite files the running copy holds open, and rolls back instead.
        if close_running.unwrap_or(false) && !installed_identity.is_empty() {
            let identity = installed_identity.clone();
            let location = installed_folder.clone();
            let closing_name = name_for_task.clone();
            {
                let mut dl = downloads.lock();
                dl.update(
                    &app_id_for_task,
                    Some(TaskState::Installing),
                    Some(0),
                    Some(format!("Cerrando {closing_name}...")),
                    None,
                );
            }
            emit_dl(&app_handle, &app_state);
            if let Err(error) = async_runtime::spawn_blocking(move || {
                close_running_app(&identity, location.as_deref(), &closing_name)
            })
            .await
            {
                logger::warn(
                    "install",
                    format!("No se pudo esperar el cierre de {app_id_for_task}: {error}"),
                );
            }
        }

        let mut desktop_before: Option<Arc<desktop::Snapshot>> = None;
        let result = match acquire_download_slot(&flags_for_task).await {
            Ok(download_permit) => {
                {
                    let mut dl = downloads.lock();
                    // A queue item has no transfer semantics yet. Keep pause
                    // disabled until the downloader's progress callback
                    // explicitly reports that the current source supports it.
                    dl.update_pausable(&app_id_for_task, false);
                    dl.update(
                        &app_id_for_task,
                        Some(TaskState::Downloading),
                        Some(0),
                        Some("Iniciando...".into()),
                        None,
                    );
                }
                emit_dl(&app_handle, &app_state);
                // La foto se toma justo antes de que empiece la actualización:
                // lo que aparezca en el escritorio a partir de aquí no lo tenía
                // el usuario.
                if was_installed {
                    desktop_before = async_runtime::spawn_blocking(desktop::Snapshot::take)
                        .await
                        .ok()
                        .map(Arc::new);
                }
                let result = installer::do_install(
                    &app_entry_for_task,
                    &flags_for_task,
                    force_for_task,
                    current_version,
                    installed_at,
                    Some(download_permit),
                    installer::InstallCallbacks::new(
                        |progress: u32, status: String, is_pausable: bool| {
                            if last_logged_progress != Some(progress)
                                || last_progress_log.elapsed()
                                    >= std::time::Duration::from_secs(1)
                            {
                                logger::debug(
                                    "install-progress",
                                    format!(
                                        "app_id={app_id_for_task}, progreso={progress}%, pausable={is_pausable}, estado={status}"
                                    ),
                                );
                                last_logged_progress = Some(progress);
                                last_progress_log = std::time::Instant::now();
                            }
                            let st = if status.to_lowercase().contains("extray")
                                || status.to_lowercase().contains("registr")
                                || status.to_lowercase().contains("instal")
                                || status.to_lowercase().contains("winget")
                            {
                                TaskState::Installing
                            } else if flags_for_task.pause.load(Ordering::SeqCst) && is_pausable {
                                TaskState::Paused
                            } else {
                                TaskState::Downloading
                            };
                            {
                                let mut dl = downloads.lock();
                                dl.update_pausable(&app_id_for_task, is_pausable);
                                dl.update(
                                    &app_id_for_task,
                                    Some(st),
                                    Some(progress),
                                    Some(status),
                                    None,
                                );
                            }
                            emit_dl(&app_handle, &app_state);
                        },
                        |is_cancelable: bool| {
                            {
                                let mut dl = downloads.lock();
                                dl.update_cancelable(&app_id_for_task, is_cancelable);
                            }
                            // This action transition guards a UAC boundary and is
                            // acknowledged by the installer worker. Deliver it now
                            // so the elevated child is never started while the GUI
                            // still advertises a cancellation it cannot guarantee.
                            emit_dl_now(&app_handle, &app_state);
                        },
                    ),
                )
                .await;
                result
            }
            Err(error) => Err(error),
        };

        // Kept out of the match so the completion below can tell a finished
        // update from one Windows is holding until the application is closed.
        let mut staged_version: Option<String> = None;
        let result = match result {
            Ok(outcome) => {
                staged_version = outcome.pending_restart.clone();
                // Apply the registration under the lock and persist from the live
                // map, so a second installation finishing in parallel cannot
                // overwrite this entry with its own stale snapshot.
                if let Some((registered_id, info)) = outcome.registered {
                    // A command-line tool the store extracted itself is reachable
                    // from nowhere until its folder is on the PATH: the archive
                    // brought no installer to register anything. Done here, where
                    // the install path is known and the folder is already on disk,
                    // and only for the entries that ask for it — see
                    // `env_path::requested_entries` for why it is never inferred.
                    let path_entries =
                        env_path::requested_entries(&app_entry_for_task, &info.install_path);
                    if !path_entries.is_empty() {
                        match async_runtime::spawn_blocking(move || {
                            env_path::add_entries(&path_entries)
                        })
                        .await
                        {
                            Ok(added) if !added.is_empty() => logger::info(
                                "install",
                                format!(
                                    "PATH ampliado para {app_id_for_task}: {}",
                                    added.join(", ")
                                ),
                            ),
                            Ok(_) => logger::debug(
                                "install",
                                format!("{app_id_for_task} ya era accesible desde el PATH."),
                            ),
                            Err(error) => logger::warn(
                                "install",
                                format!(
                                    "No se pudo esperar la actualización del PATH de {app_id_for_task}: {error}"
                                ),
                            ),
                        }
                    }
                    let registration_handle = app_handle.clone();
                    match async_runtime::spawn_blocking(move || {
                        let state = registration_handle.state::<AppState>();
                        let _source = STATUS_SOURCE_LOCK.lock();
                        let mut installed = state.installed.lock();
                        installed.insert(registered_id, info);
                        mark_status_sources_changed();
                        store::save_installed(&installed)
                    })
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => logger::error(
                            "install",
                            format!("No se pudo guardar installed.json: {error}"),
                        ),
                        Err(error) => logger::error(
                            "install",
                            format!("No se pudo esperar el guardado de installed.json: {error}"),
                        ),
                    }
                }
                if outcome.changed
                    || matches!(
                        app_entry_for_task.get("source_type").and_then(Value::as_str),
                        Some("choco" | "winget")
                    )
                {
                    let downloads_while_checking = downloads.clone();
                    let handle_while_checking = app_handle.clone();
                    let id_while_checking = app_id_for_task.clone();
                    let report = move |message: &str| {
                        {
                            let mut dl = downloads_while_checking.lock();
                            dl.update(
                                &id_while_checking,
                                Some(TaskState::Installing),
                                Some(100),
                                Some(message.to_string()),
                                None,
                            );
                        }
                        let state = handle_while_checking.state::<AppState>();
                        emit_dl(&handle_while_checking, &state);
                    };
                    match confirm_installed(
                        &app_handle,
                        &app_id_for_task,
                        &name_for_task,
                        &flags_for_task,
                        report,
                    )
                    .await
                    {
                        Ok(_) => Ok(outcome.changed),
                        // Already worded and marked for the interface: a
                        // cancellation, or the user's own cancel request.
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(outcome.changed)
                }
            }
            Err(error) => Err(error),
        };

        match result {
            Ok(changed) => {
                if matches!(
                    app_entry_for_task.get("source_type").and_then(Value::as_str),
                    Some("choco" | "winget")
                ) {
                    // Also refresh the curated card for the same application.
                    // The per-package probe only commits the repository ID.
                    if let Err(error) = rebuild_statuses_async(app_handle.clone(), false).await {
                        logger::warn("post-install-status", error);
                    }
                }
                logger::info(
                    "install",
                    format!(
                        "Operación completada: app_id={app_id_for_task}, cambió={changed}, duración={} ms",
                        operation_started.elapsed().as_millis()
                    ),
                );
                let cleanup_id = app_id_for_task.clone();
                match async_runtime::spawn_blocking(move || {
                    installer::cleanup_package_download(&cleanup_id)
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => logger::warn(
                        "cleanup",
                        format!("Limpieza post-instalación de {app_id_for_task}: {error}"),
                    ),
                    Err(error) => logger::warn(
                        "cleanup",
                        format!(
                            "No se pudo esperar la limpieza post-instalación de {app_id_for_task}: {error}"
                        ),
                    ),
                }

                // El icono que el instalador volvió a poner al actualizar se
                // retira; el que el usuario ya tenía se queda. Las carpetas de
                // antes y de después dicen qué accesos son de esta aplicación.
                if let Some(before) = desktop_before.clone() {
                    let mut folders: Vec<PathBuf> =
                        previous_location.iter().map(PathBuf::from).collect();
                    if let Some(info) = app_state.installed.lock().get(&app_id_for_task) {
                        folders.push(PathBuf::from(&info.install_path));
                        folders.extend(info.launch_path.iter().map(PathBuf::from));
                    }
                    if let Some(status) = app_state.statuses.lock().get(&app_id_for_task) {
                        folders.push(PathBuf::from(&status.install_path));
                        folders.extend(status.install_location.iter().map(PathBuf::from));
                    }
                    match async_runtime::spawn_blocking(move || before.remove_added_for(&folders))
                        .await
                    {
                        Ok(removed) => {
                            for link in removed {
                                logger::info(
                                    "desktop-shortcut",
                                    format!(
                                        "Retirado el acceso que la actualización de {name_for_task} volvió a poner en el escritorio: {}",
                                        link.display()
                                    ),
                                );
                            }
                        }
                        Err(error) => logger::warn(
                            "desktop-shortcut",
                            format!(
                                "No se pudo revisar el escritorio tras actualizar {app_id_for_task}: {error}"
                            ),
                        ),
                    }
                }

                // Una suite deja sus programas instalados pero el escritorio
                // vacío: Office publica en el menú Inicio y nada más. Los
                // accesos directos de Word, Excel y compañía se crean aquí, uno
                // por cada componente que de verdad quedó en el disco.
                let shortcut_handle = app_handle.clone();
                let shortcut_suite_id = app_id_for_task.clone();
                let shortcut_before = desktop_before.clone();
                if let Err(error) = async_runtime::spawn_blocking(move || {
                    let state = shortcut_handle.state::<AppState>();
                    publish_component_shortcuts(
                        &state,
                        &shortcut_suite_id,
                        shortcut_before.as_deref(),
                    );
                })
                .await
                {
                    logger::warn(
                        "component-shortcuts",
                        format!(
                            "No se pudo esperar la publicación de accesos de {app_id_for_task}: {error}"
                        ),
                    );
                }

                // The terminal's setup publishes its own Start Menu entry. The
                // one the store wrote for the unpacked copy goes: installing the
                // setup over that copy has just deleted the folder it pointed
                // into, and leaving it would list the terminal twice.
                if app_id_for_task == TERMINAL_APP_ID {
                    start_menu::withdraw(LEGACY_TERMINAL_SHORTCUT, LEGACY_TERMINAL_SHORTCUT);
                }

                // Lo instalado tiene que poder abrirse sin la tienda: tras una
                // instalación nueva se crean el acceso del escritorio y el del
                // menú Inicio que falten, apuntando a lo mismo que abre "Abrir".
                // Una actualización solo repara los accesos con el nombre de la
                // ficha cuyo ejecutable cambió de sitio (`shortcuts`).
                match shortcut_plan(&app_state, &app_entry_for_task) {
                    Some(plan) => {
                        let fresh = !was_installed;
                        std::thread::spawn(move || {
                            if fresh {
                                shortcuts::ensure(&plan);
                            } else {
                                shortcuts::repair(&plan);
                            }
                        });
                    }
                    None => logger::debug(
                        "shortcuts",
                        format!("{app_id_for_task}: sin ejecutable que publicar en el escritorio ni en Inicio"),
                    ),
                }

                // Only a fresh install opens the app. Doing it after an update
                // meant every "Actualizar" press reopened a program the user had
                // not asked to launch.
                let is_winget = app_entry_for_task
                    .get("source_type")
                    .and_then(|v| v.as_str())
                    == Some("winget");
                if is_winget && !force_for_task && changed {
                    logger::info(
                        "install",
                        format!("Ejecutando automáticamente tras instalación WinGet: app_id={app_id_for_task}"),
                    );
                    let launch_handle = app_handle.clone();
                    let launch_id = app_id_for_task.clone();
                    // Opening the application is a courtesy; the installation
                    // does not depend on it and neither does the dialog. Waited
                    // for, it made the end of the operation hostage to whatever
                    // the launcher decided to do — Windows raises its own
                    // message boxes from inside the call that starts a process —
                    // and the interface sat on "Comprobando la instalación..."
                    // for as long as one of them went unanswered.
                    async_runtime::spawn_blocking(move || {
                        let state = launch_handle.state::<AppState>();
                        match launch_app_internal(&state, &launch_id) {
                            Ok(message) => logger::info(
                                "install",
                                format!("Aplicación {launch_id} iniciada correctamente tras WinGet: {message}"),
                            ),
                            Err(error) => logger::warn(
                                "install",
                                format!("No se pudo iniciar automáticamente {launch_id} tras WinGet: {error}"),
                            ),
                        }
                    });
                }
                // Windows staged the package instead of applying it, because the
                // application was open. Recorded on the status so the card stops
                // offering an update that is already downloaded and installed,
                // and so the next check knows what version it is waiting for.
                if let Some(version) = staged_version.as_deref() {
                    let mut statuses = app_state.statuses.lock();
                    if let Some(status) = statuses.get_mut(&app_id_for_task) {
                        status.pending_restart = true;
                        status.update_available = false;
                        if !version.trim().is_empty() {
                            status.latest_version = Some(version.to_string());
                        }
                    }
                    logger::info(
                        "install",
                        format!(
                            "{app_id_for_task} quedó pendiente de reinicio de la aplicación para aplicar la versión {version}."
                        ),
                    );
                }

                let completion = if staged_version.is_some() {
                    format!("{name_for_task} actualizado · falta cerrarlo y volver a abrirlo")
                } else if force_for_task {
                    if changed {
                        format!("{name_for_task} actualizado correctamente")
                    } else {
                        format!("{name_for_task} ya estaba actualizado")
                    }
                } else {
                    format!("{name_for_task} instalado correctamente")
                };
                {
                    let mut dl = downloads.lock();
                    dl.update(
                        &app_id_for_task,
                        Some(TaskState::Done),
                        Some(100),
                        Some(completion),
                        None,
                    );
                }
                emit_dl(&app_handle, &app_state);
                let _ = app_handle.emit(
                    "install-finished",
                    serde_json::json!({
                        "app_id": app_id_for_task,
                        "ok": true,
                        "changed": changed,
                        "is_update": force_for_task,
                        "pending_restart": staged_version.is_some()
                    }),
                );
            }
            Err(e) => {
                logger::error(
                    "install",
                    format!(
                        "Operación fallida: app_id={app_id_for_task}, duración={} ms, error={e}",
                        operation_started.elapsed().as_millis()
                    ),
                );
                // Only wipe the installation folder when there was nothing there
                // to begin with. On a failed update `do_install` has already put
                // the previous version back, and deleting it here would undo
                // exactly the recovery that just happened.
                let failed_cleanup_id = app_id_for_task.clone();
                let cleanup_error = match async_runtime::spawn_blocking(move || {
                    installer::cleanup_failed_install(&failed_cleanup_id, !had_center_install)
                })
                .await
                {
                    Ok(result) => result.err(),
                    Err(error) => Some(format!(
                        "No se pudo esperar la limpieza de la instalación fallida: {error}"
                    )),
                };
                if let Err(error) =
                    probe_app_status_async(app_handle.clone(), app_id_for_task.clone()).await
                {
                    logger::warn(
                        "status-probe",
                        format!("No se pudo actualizar {app_id_for_task} tras el fallo: {error}"),
                    );
                }
                let installation_cancelled = installer::is_install_cancelled(&e);
                let download_cancelled =
                    e == installer::CANCELLED_MARKER || e.starts_with("Descarga cancelada");
                let cancelled = installation_cancelled || download_cancelled;
                let interrupted = installer::is_install_interrupted(&e);
                let mut display_error = installer::display_install_error(&e);
                if let Some(cleanup_error) = cleanup_error {
                    logger::error("cleanup", &cleanup_error);
                    display_error.push_str(&format!("\n\n{cleanup_error}"));
                } else {
                    logger::info(
                        "cleanup",
                        format!("Restos del paquete eliminados: app_id={app_id_for_task}"),
                    );
                }
                {
                    let mut dl = downloads.lock();
                    if cancelled {
                        dl.update(
                            &app_id_for_task,
                            Some(TaskState::Cancelled),
                            Some(0),
                            Some(if installation_cancelled {
                                "Instalación cancelada".into()
                            } else {
                                "Descarga cancelada".into()
                            }),
                            None,
                        );
                    } else {
                        let task_message = if interrupted {
                            "Instalación interrumpida".to_string()
                        } else {
                            let summary: String = display_error.chars().take(60).collect();
                            format!("Error: {summary}")
                        };
                        dl.update(
                            &app_id_for_task,
                            Some(TaskState::Error),
                            None,
                            Some(task_message),
                            Some(display_error.clone()),
                        );
                    }
                }
                emit_dl(&app_handle, &app_state);
                let _ = app_handle.emit(
                    "install-finished",
                    serde_json::json!({
                        "app_id": app_id_for_task,
                        "ok": false,
                        "cancelled": cancelled,
                        "cancellation_kind": if installation_cancelled { "installation" } else if download_cancelled { "download" } else { "" },
                        "interrupted": interrupted,
                        "error": display_error
                    }),
                );
            }
        }
    });

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Shows the main window, which is created hidden (`visible: false`): while
/// WebView2 starts there is nothing to paint, and the window used to sit there
/// empty for about a second. The page asks for it as soon as its start-up
/// screen exists, so that screen is the first thing on display.
fn reveal_window(window: &tauri::WebviewWindow) {
    // show() despacha al hilo de interfaz: is_visible() puede seguir siendo
    // false al llegar otra solicitud. Evitar dos aperturas durante el arranque.
    static REVEAL_REQUESTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if REVEAL_REQUESTED.swap(true, Ordering::AcqRel) {
        return;
    }
    if window.is_visible().unwrap_or(false) {
        return;
    }
    // La superficie nativa y el controlador de WebView2 deben recibir el mismo
    // gris opaco antes de mostrarse; no basta con el fondo CSS del documento.
    if let Err(error) = window.set_background_color(Some(tauri::window::Color(24, 24, 24, 255))) {
        logger::warn("startup", format!("No se pudo fijar el fondo de arranque: {error}"));
    }
    if let Err(error) = window.show() {
        REVEAL_REQUESTED.store(false, Ordering::Release);
        logger::warn("startup", format!("No se pudo mostrar la ventana: {error}"));
        return;
    }
    let _ = window.set_focus();
}

#[tauri::command]
fn show_main_window(window: tauri::WebviewWindow) {
    reveal_window(&window);
}

pub fn run() {
    let application = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        // El frontend es quien revela la ventana con la página preparada.
        // PageLoadEvent::Finished no garantiza un primer dibujo: mostrar aquí
        // competía con esa señal y dejaba ver el cambio de superficie de WebView2.
        // El temporizador conserva una salida si el frontend no llega a pedirla.
        .setup(|app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                if let Some(window) = handle.get_webview_window("main") {
                    reveal_window(&window);
                }
            });
            let setup_started = std::time::Instant::now();
            // Before the logger: it opens its file in the data folder, and a move
            // queued from the settings has to happen while nothing holds it.
            let data_move_report = paths::settle_pending_data_move();
            let log_path = logger::init()?;
            let default_panic_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |panic_info| {
                logger::error("panic", panic_info.to_string());
                default_panic_hook(panic_info);
            }));
            logger::info("startup", format!("Registro iniciado en {}", log_path.display()));
            for line in data_move_report {
                logger::info("startup", line);
            }
            // Los iconos del catálogo viajan con la interfaz dentro del
            // ejecutable, y los accesos directos de las aplicaciones web los
            // necesitan: esta es la única puerta a esos recursos.
            webapp::remember_application(app.handle().clone());
            // The folders the user chose live in the settings, so they are read
            // before anything creates, empties or installs into one.
            let settings = store::load_settings();
            paths::apply_storage_settings(&settings);
            paths::ensure_dirs().map_err(|e| e.to_string())?;
            let resource_dir = app.path().resource_dir().ok();
            let catalog_path = paths::resolve_apps_json(resource_dir);
            let catalog = store::load_catalog(&catalog_path);
            let installed = store::load_installed();
            // Keep the first window responsive. The complete Windows, Start Apps and
            // Winget scan starts from the frontend once the start-up screen is gone.
            let repo_entries = store::load_repo_entries();
            let mut detection_catalog = catalog.clone();
            for entry in repo_entries.values() {
                if !detection_catalog.iter().any(|item| item.get("id") == entry.get("id")) {
                    detection_catalog.push(entry.clone());
                }
            }
            let mut statuses = detect::build_statuses(&detection_catalog, &installed, &[], &[], "");
            let snapshot = store::load_status_snapshot();
            let status_pending =
                seed_statuses_from_snapshot(&detection_catalog, &mut statuses, &snapshot);
            logger::info(
                "startup",
                format!(
                    "Carga inicial rápida: catálogo={}, instaladas_centro={}, estados_provisionales={}, instantánea={}, pendientes={}, duración={} ms",
                    catalog.len(),
                    installed.len(),
                    statuses.len(),
                    snapshot.len(),
                    status_pending.len(),
                    setup_started.elapsed().as_millis()
                ),
            );
            logger::info("startup", format!("Catálogo: {}", catalog_path.display()));
            logger::info("startup", format!("Datos de la tienda: {}", paths::app_dir().display()));
            logger::info("startup", format!("Carpeta de aplicaciones: {}", paths::apps_root().display()));
            logger::info("startup", format!("Carpeta de descargas: {}", paths::downloads_dir().display()));

            app.manage(AppState {
                catalog_path: Mutex::new(catalog_path),
                catalog: Mutex::new(catalog),
                repo_entries: Mutex::new(repo_entries),
                installed: Mutex::new(installed),
                statuses: Mutex::new(statuses),
                status_pending: Mutex::new(status_pending),
                settings: Mutex::new(settings),
                downloads: Arc::new(Mutex::new(download::DownloadManager::new())),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            show_main_window,
            get_bootstrap,
            check_connection,
            refresh_statuses,
            check_updates,
            check_store_update,
            get_release_notes,
            update_center_app,
            get_tasks,
            reload_catalog,
            save_catalog,
            get_templates,
            save_settings,
            open_apps_dir,
            open_portable_backups,
            portable_data_info,
            open_logs,
            write_log,
            run_woa,
            open_url,
            uninstall_app,
            running_blocker,
            msstore_running_blocker,
            running_blockers,
            launch_app,
            launch_app_elevated,
            install_app,
            pause_download,
            resume_download,
            cancel_download,
            pause_all,
            resume_all,
            cancel_all,
            msstore_options,
            msstore_search,
            msstore_details,
            msstore_install,
            msstore_installed,
            msstore_check_updates,
            msstore_uninstall,
            msstore_launch,
            winget_search,
            choco_search,
            choco_status,
            web_browsers,
            set_web_browser,
            get_storage_locations,
            open_storage_location,
            choose_folder,
            set_storage_location,
            set_language,
            set_accent,
            set_check_updates_on_startup,
            clean_downloads,
            restart_store,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    application.run(|_app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            logger::shutdown();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_status(version: &str, update_available: bool, latest: Option<&str>) -> AppStatus {
        AppStatus {
            installed: true,
            version: version.into(),
            origin: "system".into(),
            install_path: String::new(),
            update_available,
            latest_version: latest.map(str::to_string),
            pending_restart: false,
            can_uninstall: true,
            can_launch: false,
            uninstall_command: None,
            uninstall_command_full: None,
            install_location: None,
        }
    }

    #[test]
    fn catalog_sections_match_the_sections_the_store_can_render() {
        for section in VISIBLE_CATALOG_SECTIONS {
            assert!(is_visible_catalog_section(section));
        }
        assert!(!is_visible_catalog_section("Destacados"));
        assert!(!is_visible_catalog_section(" Juegos"));
        assert!(!is_visible_catalog_section("Juegos "));
        assert!(!is_visible_catalog_section(""));
    }

    #[test]
    fn a_late_update_check_is_preserved_when_detection_commits() {
        let previous = HashMap::from([("demo".to_string(), test_status("1.0", true, Some("2.0")))]);
        let mut rebuilt = HashMap::from([("demo".to_string(), test_status("1.0", false, None))]);

        preserve_update_metadata(&previous, &mut rebuilt);

        assert!(rebuilt["demo"].update_available);
        assert_eq!(rebuilt["demo"].latest_version.as_deref(), Some("2.0"));

        rebuilt.insert("demo".into(), test_status("2.0", false, None));
        preserve_update_metadata(&previous, &mut rebuilt);
        assert!(!rebuilt["demo"].update_available);
        assert_eq!(rebuilt["demo"].latest_version, None);
    }

    #[test]
    fn start_up_opens_with_the_last_snapshot_and_flags_what_nobody_answered_for() {
        let not_installed = AppStatus {
            installed: false,
            origin: "none".into(),
            can_uninstall: false,
            ..test_status("latest", false, None)
        };
        let center = AppStatus {
            origin: "center".into(),
            ..test_status("1.0", false, None)
        };
        let catalog = ["system", "center", "gone", "absent", "new", "web"]
            .map(|id| serde_json::json!({ "id": id, "source_type": if id == "web" { "webapp" } else { "direct" } }));
        let mut statuses = HashMap::from([
            ("system".to_string(), not_installed.clone()),
            ("center".to_string(), center.clone()),
            ("gone".to_string(), not_installed.clone()),
            ("absent".to_string(), not_installed.clone()),
            ("new".to_string(), not_installed.clone()),
            ("web".to_string(), not_installed.clone()),
        ]);
        let snapshot = HashMap::from([
            // Windows had it last time: shown as installed straight away.
            ("system".to_string(), test_status("3.1", true, Some("3.2"))),
            // The store's own installation, unchanged: keeps its update notice.
            ("center".to_string(), AppStatus { update_available: true, latest_version: Some("1.1".into()), ..center.clone() }),
            // The store installed it, but installed.json no longer lists it.
            ("gone".to_string(), center.clone()),
            // Not there last time either.
            ("absent".to_string(), not_installed.clone()),
        ]);

        let pending = seed_statuses_from_snapshot(&catalog, &mut statuses, &snapshot);

        assert!(statuses["system"].installed);
        assert_eq!(statuses["system"].version, "3.1");
        assert!(statuses["system"].update_available);
        assert!(statuses["center"].update_available);
        assert_eq!(statuses["center"].latest_version.as_deref(), Some("1.1"));
        assert!(!statuses["gone"].installed);
        assert!(!statuses["absent"].installed);
        // A web app's shortcut is the whole answer, snapshot or not.
        assert_eq!(
            pending,
            HashSet::from(["gone".to_string(), "new".to_string()])
        );
    }

    #[test]
    fn update_check_coalescing_requires_the_same_source_generation() {
        assert!(completed_update_check_covers(5, 4, 12, 12));
        assert!(!completed_update_check_covers(3, 4, 12, 12));
        assert!(!completed_update_check_covers(5, 4, 11, 12));
    }

    #[test]
    fn the_version_is_read_from_the_notes_a_release_actually_carries() {
        // The published release, verbatim: the tag says nothing, the heading
        // does, and the screenshot that follows is full of bare numbers.
        let published = concat!(
            "latest\nlatest\n",
            "<h1>### WinSlimCenter 1.6.0 ###</h1>\r\n\r\n- Primera Release Estable.\r\n\r\n",
            "<img width=\"1490\" height=\"999\" alt=\"image\" src=\"https://example.invalid/a.png\">"
        );
        assert_eq!(version_in_release_text(published).as_deref(), Some("1.6.0"));
    }

    #[test]
    fn a_release_that_never_names_a_version_is_not_mistaken_for_one() {
        assert_eq!(
            version_in_release_text("latest\nlatest\nCorrecciones varias"),
            None
        );
        // Bare numbers are not versions, however many of them there are.
        assert_eq!(version_in_release_text("build 20260814 · 1490x999"), None);
    }

    #[test]
    fn the_version_is_also_read_from_the_releases_feed() {
        // The feed carries the notes XML-escaped and wrapped in entry metadata.
        // Nothing needs unescaping: the number sits right after the product name
        // either way.
        let feed = concat!(
            "<entry><id>tag:github.com,2008:Repository/1/latest</id>",
            "<link rel=\"alternate\" href=\"https://github.com/x/y/releases/tag/latest\"/>",
            "<title>latest</title>",
            "<content type=\"html\">&lt;h1&gt;### WinSlimCenter 1.7.1 ###&lt;/h1&gt;\n",
            "&lt;ul&gt;\n&lt;li&gt;Primera Release Estable.&lt;/li&gt;\n&lt;/ul&gt;</content></entry>"
        );
        assert_eq!(version_in_release_text(feed).as_deref(), Some("1.7.1"));
    }

    #[test]
    fn the_number_beside_the_product_name_wins_over_any_other_in_the_notes() {
        // Anything written above the heading — a requirement, a link, a date —
        // must not be taken for the version of the release.
        let notes = "latest\nlatest\nRequiere .NET 8.0 y Windows 10 21H2.\n\
                     <h1>### WinSlimCenter 1.7.2 ###</h1>\n- Cambios varios.";
        assert_eq!(version_in_release_text(notes).as_deref(), Some("1.7.2"));
    }

    #[test]
    fn only_a_higher_number_counts_as_an_update() {
        assert_eq!(detect::is_newer("1.6.1", "1.6.0"), Some(true));
        assert_eq!(detect::is_newer("1.6.0", "1.6.0"), Some(false));
        assert_eq!(detect::is_newer("1.5.9", "1.6.0"), Some(false));
    }

    #[test]
    fn an_unknown_installed_version_is_never_behind_a_release() {
        // Detected from the Start Menu alone, SCSKiller had no version and the
        // store offered 1.3.0 over the 1.3.0 already installed.
        assert!(!github_release_is_update("v1.3.0", "latest"));
        assert!(!github_release_is_update("v1.3.0", ""));
        assert!(!github_release_is_update("v1.3.0", "1.3.0"));
        assert!(github_release_is_update("v1.3.1", "1.3.0"));
        // A fixed "latest" tag carries no version to compare with Windows'.
        assert!(!github_release_is_update("latest", "15.0.0.4574"));
        // Tags without numbers are still told apart by spelling.
        assert!(github_release_is_update("nightly", "stable"));
    }

    #[test]
    fn epic_discards_the_cached_msi_offer_and_only_updates_from_eglv2() {
        let catalog = store::load_catalog(Path::new("/definitely/does/not/exist/apps.json"));
        let epic = catalog.iter().find(|app| app["id"] == "epic_games").unwrap();
        let (url, prefix) = redirect_version_source(epic).unwrap();
        assert_eq!(epic["source_type"], "wget");
        assert!(url.ends_with("/EpicGamesLauncherSetup-x86_64.exe"));
        assert_eq!(prefix, "/Builds/EGLv2/");
        assert!(epic.get("winget_id").is_none());

        let catalog = std::slice::from_ref(epic);
        let mut statuses = detect::build_statuses(catalog, &HashMap::new(), &[], &[], "");
        let snapshot = HashMap::from([(
            "epic_games".to_string(),
            test_status("0.137.0", true, Some("1.3.210.0")),
        )]);
        seed_statuses_from_snapshot(catalog, &mut statuses, &snapshot);
        let status = statuses.get_mut("epic_games").unwrap();
        assert!(status.installed);
        assert_eq!(status.version, "0.137.0");
        assert!(!status.update_available);
        assert_eq!(status.latest_version, None);

        apply_redirect_version(status, Some("0.138.0"));
        assert!(status.update_available);
        assert_eq!(status.latest_version.as_deref(), Some("0.138.0"));
        for published in [Some("0.137.0"), Some("0.136.0"), None] {
            apply_redirect_version(status, published);
            assert!(!status.update_available);
        }
        status.version = "latest".into();
        apply_redirect_version(status, Some("0.138.0"));
        assert!(!status.update_available);
    }

    #[test]
    fn winget_does_not_reoffer_a_detected_side_by_side_upgrade() {
        let audacity = serde_json::json!({ "version": "latest" });
        let upgrade = installer::WingetUpgrade {
            id: "Audacity.Audacity".into(),
            installed: "3.7.9".into(),
            available: "4.0.2".into(),
            source: "winget".into(),
            id_truncated: false,
        };
        let mut current = test_status("4.0.2.263060742", true, Some(&upgrade.available));
        apply_winget_upgrade(&audacity, &mut current, Some(&upgrade));
        assert!(!current.update_available);
        assert!(current.latest_version.is_none());

        let mut previous = test_status(&upgrade.installed, false, None);
        apply_winget_upgrade(&audacity, &mut previous, Some(&upgrade));
        assert!(previous.update_available);
        assert_eq!(previous.latest_version.as_deref(), Some(upgrade.available.as_str()));

        let fixed_version = serde_json::json!({ "version": &current.version });
        apply_winget_upgrade(&fixed_version, &mut current, Some(&upgrade));
        assert!(current.update_available);

        let mut different_release = test_status("4.0.20", false, None);
        apply_winget_upgrade(&audacity, &mut different_release, Some(&upgrade));
        assert!(different_release.update_available);
    }

    #[test]
    fn winget_versions_are_normalized_when_used_to_fill_status() {
        let brave = serde_json::json!({ "version": "latest", "registered_version_prefix": 1 });
        let upgrade = installer::WingetUpgrade {
            id: "Brave.Brave".into(),
            installed: "159.1.101.63".into(),
            available: "160.1.102.5".into(),
            source: "winget".into(),
            id_truncated: false,
        };
        let mut status = test_status("latest", false, None);
        apply_winget_upgrade(&brave, &mut status, Some(&upgrade));
        assert!(status.update_available);
        assert_eq!(status.version, "1.101.63");
        assert_eq!(status.latest_version.as_deref(), Some("1.102.5"));
    }

    #[test]
    fn a_folder_every_program_lives_in_is_never_swept_for_processes() {
        // An install location recorded as one of these would put every running
        // program on the list of things to close before an update.
        assert!(!is_specific_enough_to_sweep(Path::new(r"C:\")));
        assert!(!is_specific_enough_to_sweep(Path::new(r"C:\Program Files")));
        assert!(!is_specific_enough_to_sweep(Path::new(r"C:\Program Files (x86)")));
        assert!(!is_specific_enough_to_sweep(Path::new(r"C:\Windows")));
        assert!(!is_specific_enough_to_sweep(Path::new(r"C:\Users\ana\AppData\Local")));

        // An application's own folder is exactly what this is for.
        assert!(is_specific_enough_to_sweep(Path::new(r"C:\Program Files\Ejemplo")));
        assert!(is_specific_enough_to_sweep(Path::new(
            r"C:\Users\ana\AppData\Local\Programs\Ejemplo"
        )));
    }

    #[test]
    fn a_launch_target_that_is_not_a_folder_gives_up_no_folder_of_its_own() {
        // Neither of these exists on the machine running the test, so the check
        // that the folder is real is what rejects them. What matters is that
        // nothing invents a folder to sweep out of a Start Menu identifier.
        assert!(running_folder_of(r"shell:AppsFolder\Sin.Paquete", None).is_none());
        assert!(running_folder_of("", None).is_none());
    }
}
