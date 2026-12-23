use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use wildmatch::WildMatch;

const USER_AGENT: &str = "CenterAppStore/5.0";
const HTTP_METADATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const DOWNLOAD_HEADERS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DOWNLOAD_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Seconds to wait before each attempt to carry on a transfer whose connection
/// dropped. About half a minute in all: enough for a VPN being shut down or a
/// Wi-Fi hand-over, short enough that a network that is really gone still ends
/// in an error the user gets to see.
const DOWNLOAD_RESUME_DELAYS: [u64; 5] = [1, 2, 4, 8, 15];

/// One connection pool for every HTTP operation performed by the store.
///
/// Constructing a client for every icon, HEAD request and GitHub lookup threw
/// away DNS/TCP/TLS sessions just before the next request to the same host. A
/// `reqwest::Client` is designed to be shared and is safe to use concurrently.
static HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

pub fn http_client() -> Result<&'static reqwest::Client, String> {
    HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                // Los paquetes de la Microsoft Store se descargan del dominio de
                // Windows Update, firmado por la PKI propia de Microsoft y no
                // por una autoridad pública. Ver `msstore::MICROSOFT_UPDATE_ROOT`.
                .add_root_certificate(crate::msstore::microsoft_update_root()?)
                .connect_timeout(std::time::Duration::from_secs(10))
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .pool_max_idle_per_host(8)
                .tcp_keepalive(std::time::Duration::from_secs(30))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Downloading,
    Paused,
    Installing,
    Cancelling,
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskSnapshot {
    pub app_id: String,
    pub name: String,
    pub state: TaskState,
    pub progress: u32,
    pub status: String,
    pub error: Option<String>,
    pub can_pause: bool,
    pub can_resume: bool,
    pub can_cancel: bool,
    pub is_pausable: bool,
    pub accent: Option<String>,
}

pub struct DownloadFlags {
    pub cancel: AtomicBool,
    pub pause: AtomicBool,
}

impl DownloadFlags {
    pub fn new() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            pause: AtomicBool::new(false),
        }
    }
}

pub struct DownloadTask {
    pub app_id: String,
    pub name: String,
    pub accent: Option<String>,
    pub state: TaskState,
    pub progress: u32,
    pub status: String,
    pub error: Option<String>,
    pub is_pausable: bool,
    /// Some Windows stages run above this process' integrity level. During
    /// those stages WinSlimCenter cannot truthfully promise that it can stop
    /// the child, so cancellation is temporarily unavailable.
    pub is_cancelable: bool,
    pub flags: Arc<DownloadFlags>,
}

impl DownloadTask {
    pub fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            app_id: self.app_id.clone(),
            name: self.name.clone(),
            state: self.state,
            progress: self.progress,
            status: self.status.clone(),
            error: self.error.clone(),
            can_pause: self.is_pausable && self.state == TaskState::Downloading,
            can_resume: self.state == TaskState::Paused,
            can_cancel: self.is_cancelable
                && matches!(
                    self.state,
                    TaskState::Queued
                        | TaskState::Downloading
                        | TaskState::Paused
                        | TaskState::Installing
                ),
            is_pausable: self.is_pausable,
            accent: self.accent.clone(),
        }
    }
}

pub struct DownloadManager {
    pub(crate) tasks: HashMap<String, DownloadTask>,
    order: Vec<String>,
    cleanup_timers: HashMap<String, std::time::Instant>,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            order: Vec::new(),
            cleanup_timers: HashMap::new(),
        }
    }

    pub fn is_active(&self, app_id: &str) -> bool {
        self.tasks.get(app_id).is_some_and(|t| {
            !matches!(
                t.state,
                TaskState::Done | TaskState::Error | TaskState::Cancelled
            )
        })
    }

    pub fn has_active_tasks(&self) -> bool {
        self.tasks.values().any(|task| {
            !matches!(
                task.state,
                TaskState::Done | TaskState::Error | TaskState::Cancelled
            )
        })
    }

    pub fn begin(
        &mut self,
        app_id: &str,
        name: &str,
        accent: Option<String>,
    ) -> Option<Arc<DownloadFlags>> {
        if self.is_active(app_id) {
            return None;
        }
        let flags = Arc::new(DownloadFlags::new());
        self.tasks.insert(
            app_id.to_string(),
            DownloadTask {
                app_id: app_id.to_string(),
                name: name.to_string(),
                accent,
                state: TaskState::Queued,
                progress: 0,
                status: "En cola...".into(),
                error: None,
                is_pausable: true,
                is_cancelable: true,
                flags: flags.clone(),
            },
        );
        self.cleanup_timers.remove(app_id);
        if !self.order.iter().any(|item| item == app_id) {
            self.order.push(app_id.to_string());
        }
        Some(flags)
    }

    pub fn update_pausable(&mut self, app_id: &str, is_pausable: bool) {
        if let Some(t) = self.tasks.get_mut(app_id) {
            // A pause request only makes sense while the active transfer knows
            // how to observe it. Moving from a resumable HTTP download to an
            // installer/WinGet stage must not leave a stale pause bit behind:
            // `update` would otherwise keep presenting the task as Paused even
            // though that stage cannot consume the request.
            if !is_pausable {
                t.flags.pause.store(false, Ordering::SeqCst);
                if t.state == TaskState::Paused {
                    t.state = TaskState::Downloading;
                    t.status = "Reanudando...".into();
                }
            }
            t.is_pausable = is_pausable;
        }
    }

    pub fn update_cancelable(&mut self, app_id: &str, is_cancelable: bool) {
        if let Some(task) = self.tasks.get_mut(app_id) {
            task.is_cancelable = is_cancelable;
        }
    }

    pub fn update(
        &mut self,
        app_id: &str,
        state: Option<TaskState>,
        progress: Option<u32>,
        status: Option<String>,
        error: Option<String>,
    ) {
        if let Some(t) = self.tasks.get_mut(app_id) {
            if matches!(
                t.state,
                TaskState::Cancelled | TaskState::Done | TaskState::Error
            ) {
                return;
            }
            if t.flags.cancel.load(Ordering::SeqCst) {
                if matches!(
                    state,
                    Some(TaskState::Done | TaskState::Error | TaskState::Cancelled)
                ) {
                    t.state = state.expect("terminal state was checked");
                    if let Some(st) = status {
                        t.status = st;
                    }
                    if let Some(e) = error {
                        t.error = Some(e);
                    }
                    self.schedule_cleanup(app_id);
                    return;
                }
                t.state = TaskState::Cancelling;
                t.status = status.unwrap_or_else(|| "Cancelando operación...".into());
                if let Some(p) = progress {
                    t.progress = p;
                }
                return;
            }
            if let Some(p) = progress {
                t.progress = p;
            }
            if let Some(st) = status {
                t.status = st;
            }
            if let Some(e) = error {
                t.error = Some(e);
            }
            if t.is_pausable && t.flags.pause.load(Ordering::SeqCst) {
                t.state = TaskState::Paused;
            } else if let Some(s) = state {
                t.state = s;
            }

            if matches!(
                t.state,
                TaskState::Done | TaskState::Error | TaskState::Cancelled
            ) {
                self.schedule_cleanup(app_id);
            } else {
                self.cleanup_timers.remove(app_id);
            }
        }
    }

    fn schedule_cleanup(&mut self, app_id: &str) {
        self.cleanup_timers
            .insert(app_id.to_string(), std::time::Instant::now());
    }

    pub fn has_cleanup_pending(&self) -> bool {
        !self.cleanup_timers.is_empty()
    }

    pub fn prune_finished(&mut self) {
        let now = std::time::Instant::now();
        let mut expired = HashSet::new();
        self.cleanup_timers.retain(|id, started| {
            let keep = now.duration_since(*started) < std::time::Duration::from_secs(2);
            if !keep {
                expired.insert(id.clone());
            }
            keep
        });
        if !expired.is_empty() {
            self.tasks.retain(|id, _| !expired.contains(id));
            self.order.retain(|id| !expired.contains(id));
        }
    }

    pub fn pause(&mut self, app_id: &str) {
        if let Some(t) = self.tasks.get_mut(app_id) {
            if t.state == TaskState::Downloading {
                if !t.is_pausable {
                    t.status = "⚠️ Servidor no admite pausa".into();
                    return;
                }
                t.flags.pause.store(true, Ordering::SeqCst);
                t.state = TaskState::Paused;
                t.status = format!("Pausado: {}%", t.progress);
            }
        }
    }

    pub fn resume(&mut self, app_id: &str) {
        if let Some(t) = self.tasks.get_mut(app_id) {
            if t.state == TaskState::Paused {
                t.flags.pause.store(false, Ordering::SeqCst);
                t.state = TaskState::Downloading;
                t.status = "Reanudando...".into();
            }
        }
    }

    pub fn cancel(&mut self, app_id: &str) {
        if let Some(t) = self.tasks.get_mut(app_id) {
            if !t.is_cancelable {
                return;
            }
            if matches!(
                t.state,
                TaskState::Queued
                    | TaskState::Downloading
                    | TaskState::Paused
                    | TaskState::Installing
            ) {
                let was_installing = t.state == TaskState::Installing;
                t.flags.cancel.store(true, Ordering::SeqCst);
                t.flags.pause.store(false, Ordering::SeqCst);
                t.state = TaskState::Cancelling;
                t.status = if was_installing {
                    "Cancelando instalación en Windows...".into()
                } else {
                    "Cancelando descarga...".into()
                };
            }
        }
    }

    pub fn pause_all(&mut self) {
        let ids: Vec<_> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.pause(&id);
        }
    }

    pub fn resume_all(&mut self) {
        let ids: Vec<_> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.resume(&id);
        }
    }

    pub fn cancel_all(&mut self) {
        let ids: Vec<_> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.cancel(&id);
        }
    }

    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        self.order
            .iter()
            .filter_map(|id| self.tasks.get(id).map(|t| t.snapshot()))
            .collect()
    }
}

pub type SharedDownloads = Arc<Mutex<DownloadManager>>;

#[cfg(test)]
mod tests {
    use super::*;

    /// La forma de la página de descargas de Cheat Engine: el instalador de
    /// Windows va en un enlace de una CDN cuyo nombre cambia en cada carga, y
    /// alrededor hay enlaces a otras plataformas, a la publicidad y a las
    /// traducciones.
    const CHEAT_ENGINE_PAGE: &str = concat!(
        r#"<script async src="//pagead2.googlesyndication.com/pagead/js/adsbygoogle.js"></script>"#,
        r#"<a href="https://www.patreon.com/cheatengine">Check it out</a>"#,
        r#"<a class="download_link" href="https://d3gpt2g9zwv61d.cloudfront.net/CvFxuBB0Z.exe">"#,
        r#"<img src="download.gif">Download Cheat Engine 7.7</a>"#,
        r#"<a href="https://cheatengine.org/download/CheatEngineLinux771.zip">Linux</a>"#,
        r#"<a href="https://cheatengine.org/download/mac/CheatEngine77.zip">Mac</a>"#,
    );

    fn first_link(pattern: &str) -> Option<String> {
        let matcher = WildMatch::new(&pattern.to_ascii_lowercase());
        links_in(CHEAT_ENGINE_PAGE)
            .into_iter()
            .find(|link| matcher.matches(&link.to_ascii_lowercase()))
    }

    #[test]
    fn the_windows_installer_is_picked_out_of_the_whole_page() {
        assert_eq!(
            first_link("https://*cloudfront.net/*.exe").as_deref(),
            Some("https://d3gpt2g9zwv61d.cloudfront.net/CvFxuBB0Z.exe")
        );
    }

    #[test]
    fn a_pattern_that_matches_nothing_finds_nothing() {
        assert_eq!(first_link("https://example.invalid/*.exe"), None);
    }

    /// Los enlaces relativos de la página —`download.gif`, `downloads.php`— no
    /// son direcciones y no pueden colarse como la descarga.
    #[test]
    fn relative_references_are_not_links() {
        assert!(links_in(CHEAT_ENGINE_PAGE)
            .iter()
            .all(|link| link.starts_with("http")));
    }

    #[test]
    fn single_quoted_attributes_are_read_too() {
        let html = "<a href='https://example.com/setup.exe'>x</a>";
        assert_eq!(links_in(html), vec!["https://example.com/setup.exe"]);
    }

    #[test]
    fn wiztree_uses_the_published_setup_for_installation_and_updates() {
        let catalog = crate::store::load_catalog(Path::new("/definitely/does/not/exist/apps.json"));
        let app = catalog.iter().find(|app| app["id"] == "wiztree").unwrap();
        assert_eq!(app["source_type"], "wget");
        assert_eq!(app["version_from_download_link"], true);
        let page = url::Url::parse(app["download_page"].as_str().unwrap()).unwrap();
        let pattern = app["download_link_pattern"].as_str().unwrap();
        let html = r#"<a href="files/wiztree_4_35_portable.zip">Portable</a>
            <a href="files/wiztree_4_35_setup.exe">Installer</a>"#;
        let link = page_download_link(&page, html, pattern).unwrap();
        assert_eq!(
            link,
            "https://diskanalyzer.com/files/wiztree_4_35_setup.exe"
        );
        let version = version_in_link(&link).unwrap();
        assert_eq!(version, "4.35");
        assert_eq!(crate::detect::is_newer(&version, "4.34"), Some(true));
        assert_eq!(crate::detect::is_newer(&version, "4.35.0"), Some(false));
        assert_eq!(crate::detect::is_newer(&version, "4.36"), Some(false));
        assert_eq!(version_in_link("wiztree_4_beta_setup.exe"), None);
        assert_eq!(version_in_link("setup-x86_64.exe"), None);
        let foreign = r#"<a href="//example.org/files/wiztree_9_99_setup.exe">Otro</a>"#;
        assert!(page_download_link(&page, foreign, "https://*/files/*.exe").is_none());
    }

    /// El JSON con el que la web de Tor anuncia su descarga para Windows: la
    /// firma `.asc` va al lado y no puede pasar por el instalador.
    const TOR_DOWNLOAD_JSON: &str = concat!(
        r#"{"binary" : "https://dist.torproject.org/torbrowser/16.0.1/tor-browser-windows-x86_64-portable-16.0.1.exe","#,
        r#""git_tag" : "tbb-16.0.1-build1","#,
        r#""sig" : "https://dist.torproject.org/torbrowser/16.0.1/tor-browser-windows-x86_64-portable-16.0.1.exe.asc","#,
        r#""version" : "16.0.1"}"#,
    );

    #[test]
    fn the_version_of_a_published_download_comes_from_its_file_name() {
        let matcher = WildMatch::new(
            "https://dist.torproject.org/torbrowser/*/tor-browser-windows-x86_64-portable-*.exe",
        );
        let link = links_in(TOR_DOWNLOAD_JSON)
            .into_iter()
            .find(|link| matcher.matches(&link.to_ascii_lowercase()))
            .expect("el JSON publica el instalador");
        assert!(link.ends_with("-16.0.1.exe"));
        assert_eq!(version_in_link(&link).as_deref(), Some("16.0.1"));
        // "x86_64" no es una versión, y una ruta con números no manda sobre el nombre.
        assert_eq!(
            version_in_link("https://example.com/v9.9/setup-x86_64-2.4.exe?build=1.2").as_deref(),
            Some("2.4")
        );
        assert_eq!(version_in_link("https://example.com/1.0/setup.exe"), None);
    }

    #[test]
    fn a_redirect_only_identifies_a_release_in_the_configured_channel() {
        let prefix = "/Builds/EGLv2/";
        assert_eq!(
            version_in_redirect_path("/Builds/EGLv2/0.137.0+gee72a20/Windows/setup.exe", prefix)
                .as_deref(),
            Some("0.137.0")
        );
        for path in [
            "/Builds/EGL/1.3.210.0/Windows/setup.msi",
            "/Builds/EGLv2/latest/Windows/setup-1.3.210.0.exe",
            "/Builds/EGLv2/0..137/Windows/setup.exe",
        ] {
            assert_eq!(version_in_redirect_path(path, prefix), None);
        }
    }

    #[test]
    fn completed_tasks_enter_cleanup_window() {
        let mut manager = DownloadManager::new();
        manager.begin("demo", "Demo", None);
        manager.update(
            "demo",
            Some(TaskState::Done),
            Some(100),
            Some("Listo".into()),
            None,
        );

        assert!(manager.has_cleanup_pending());
    }

    #[test]
    fn cancellation_stays_active_until_the_worker_confirms_it() {
        let mut manager = DownloadManager::new();
        manager.begin("demo", "Demo", None);
        manager.update(
            "demo",
            Some(TaskState::Installing),
            Some(90),
            Some("Instalando".into()),
            None,
        );
        manager.cancel("demo");

        let cancelling = manager.snapshots().remove(0);
        assert_eq!(cancelling.state, TaskState::Cancelling);
        assert!(manager.is_active("demo"));
        assert!(!manager.has_cleanup_pending());

        manager.update(
            "demo",
            Some(TaskState::Cancelled),
            Some(0),
            Some("Instalación cancelada".into()),
            None,
        );
        assert_eq!(manager.snapshots()[0].state, TaskState::Cancelled);
        assert!(manager.has_cleanup_pending());
    }

    #[test]
    fn a_non_pausable_stage_clears_a_stale_pause_request() {
        let mut manager = DownloadManager::new();
        let flags = manager.begin("demo", "Demo", None).unwrap();
        manager.update(
            "demo",
            Some(TaskState::Downloading),
            Some(25),
            Some("Descargando".into()),
            None,
        );
        manager.pause("demo");
        assert!(flags.pause.load(Ordering::SeqCst));
        assert_eq!(manager.snapshots()[0].state, TaskState::Paused);

        manager.update_pausable("demo", false);
        manager.update(
            "demo",
            Some(TaskState::Installing),
            Some(30),
            Some("Instalando".into()),
            None,
        );

        let snapshot = &manager.snapshots()[0];
        assert!(!flags.pause.load(Ordering::SeqCst));
        assert!(!snapshot.is_pausable);
        assert!(!snapshot.can_pause);
        assert!(!snapshot.can_resume);
        assert_eq!(snapshot.state, TaskState::Installing);
    }

    #[test]
    fn an_elevated_stage_rejects_cancel_until_it_is_safe_again() {
        let mut manager = DownloadManager::new();
        let flags = manager.begin("demo", "Demo", None).unwrap();
        manager.update(
            "demo",
            Some(TaskState::Installing),
            Some(90),
            Some("Instalando".into()),
            None,
        );

        manager.update_cancelable("demo", false);
        assert!(!manager.snapshots()[0].can_cancel);
        manager.cancel("demo");
        assert!(!flags.cancel.load(Ordering::SeqCst));
        assert_eq!(manager.snapshots()[0].state, TaskState::Installing);

        manager.update_cancelable("demo", true);
        assert!(manager.snapshots()[0].can_cancel);
        manager.cancel("demo");
        assert!(flags.cancel.load(Ordering::SeqCst));
        assert_eq!(manager.snapshots()[0].state, TaskState::Cancelling);
    }

    #[test]
    fn curl_args_include_output_and_failure_flags() {
        let dest = PathBuf::from("downloads/app.exe");
        let args = curl_args_for_url("https://example.com/app.exe", &dest);

        assert!(args.contains(&"--fail".to_string()));
        assert!(args.contains(&"--location".to_string()));
        assert!(args.contains(&"--output".to_string()));
        assert!(args.contains(&"downloads/app.exe".to_string()));
        assert!(args.contains(&"-A".to_string()));
        assert!(args.contains(&USER_AGENT.to_string()));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--connect-timeout" && pair[1] == "10"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--speed-limit" && pair[1] == "1"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--speed-time" && pair[1] == "60"));
    }

    #[test]
    fn github_release_prefers_installer_over_repo_archive() {
        let assets = vec![
            GhAsset {
                name: "Source code (zip)".into(),
                browser_download_url: "https://example.com/repo.zip".into(),
            },
            GhAsset {
                name: "App-Windows-x64-Setup.exe".into(),
                browser_download_url: "https://example.com/setup.exe".into(),
            },
        ];

        let selected = select_github_asset_url(&assets, None);
        assert_eq!(selected, Some("https://example.com/setup.exe".into()));
    }

    #[test]
    fn github_release_prefers_x64_over_arm_and_x86() {
        let assets = vec![
            GhAsset {
                name: "App-Windows-ARM64-Setup.exe".into(),
                browser_download_url: "https://example.com/arm64.exe".into(),
            },
            GhAsset {
                name: "App-Windows-Win32-Setup.exe".into(),
                browser_download_url: "https://example.com/win32.exe".into(),
            },
            GhAsset {
                name: "App-Windows-x64-Setup.exe".into(),
                browser_download_url: "https://example.com/x64.exe".into(),
            },
        ];

        assert_eq!(
            select_github_asset_url(&assets, Some("App-Windows-*-Setup.exe")),
            Some("https://example.com/x64.exe".into())
        );
    }

    #[test]
    fn a_bare_x86_build_never_beats_the_unmarked_64_bit_one() {
        let asset = |name: &str| GhAsset {
            name: name.into(),
            browser_download_url: format!("https://example.com/{name}"),
        };
        // GitHub's order, with the 32-bit build last: a tie used to pick it.
        let assets = vec![
            asset("rufus-4.16.exe"),
            asset("rufus-4.16_arm64.exe"),
            asset("rufus-4.16_x86.exe"),
        ];
        assert_eq!(
            select_github_asset_url(&assets, Some("rufus-*.exe")),
            Some("https://example.com/rufus-4.16.exe".into())
        );
        assert_eq!(asset_architecture_score("FS-UAE_3.2.35_Windows_x86-64.exe"), 300);
        assert_eq!(asset_architecture_score("audacity-win-4.0.2-x86_64.msi"), 300);
    }

    #[test]
    fn a_release_with_nothing_for_windows_offers_no_asset() {
        let asset = |name: &str| GhAsset {
            name: name.into(),
            browser_download_url: format!("https://example.com/{name}"),
        };
        // Nim's newest nightly before its Windows build is uploaded: returning
        // nothing is what sends the lookup on to the previous releases.
        let nightly = || {
            vec![
                asset("nim-2.4.3-linux_x64.tar.xz"),
                asset("nim-2.4.3-macosx_x64.tar.xz"),
                asset("nim-2.4.3.tar.xz"),
            ]
        };
        assert_eq!(select_github_asset_url(&nightly(), Some("*windows_x64.zip")), None);
        let mut complete = nightly();
        complete.push(asset("nim-2.4.3-windows_x64.zip"));
        assert_eq!(
            select_github_asset_url(&complete, Some("*windows_x64.zip")),
            Some("https://example.com/nim-2.4.3-windows_x64.zip".into())
        );
        // Without a pattern, a zip for another system is not a Windows build.
        let mixed = vec![asset("app-macos-x64.zip"), asset("app-win64.zip")];
        assert_eq!(
            select_github_asset_url(&mixed, None),
            Some("https://example.com/app-win64.zip".into())
        );
    }

    #[test]
    fn the_last_linked_github_release_is_the_download_source() {
        let notes = concat!(
            "Code: https://github.com/gz83/thorium/tree/M156-LTS\n",
            "Issues: https://github.com/Alex313031/thorium/issues\n",
            "Download: https://github.com/gz83/thorium/releases/tag/M156.0.8078.28"
        );
        assert_eq!(
            linked_github_release(notes),
            Some(("gz83/thorium".into(), "M156.0.8078.28".into()))
        );
        assert_eq!(linked_github_release("No download here"), None);
    }

    const NOTES_FEED: &str = concat!(
        "<feed><title>Release notes from notepad-plus-plus</title>",
        "<entry><id>tag:github.com,2008:Repository/1/v8.9.8.1</id>",
        "<updated>2026-09-24T10:00:00Z</updated>",
        "<link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/o/r/releases/tag/v8.9.8.1\"/>",
        "<title>Notepad++ 8.9.8.1</title>",
        "<content type=\"html\">&lt;p&gt;R&amp;amp;D &amp;#39;fix&amp;#39;&lt;/p&gt;</content></entry>",
        "<entry><id>tag:github.com,2008:Repository/1/v8.9.8</id>",
        "<updated>2026-09-01T10:00:00Z</updated>",
        "<link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/o/r/releases/tag/v8.9.8\"/>",
        "<title>Notepad++ 8.9.8</title>",
        "<content type=\"html\">&lt;p&gt;anterior&lt;/p&gt;</content></entry></feed>"
    );

    #[test]
    fn release_notes_come_from_the_newest_entry_of_the_feed() {
        let notes = release_notes_from_feed(NOTES_FEED, None).expect("newest entry");
        assert_eq!(notes.tag, "v8.9.8.1");
        assert_eq!(notes.title, "Notepad++ 8.9.8.1");
        assert_eq!(notes.updated, "2026-09-24T10:00:00Z");
        assert_eq!(notes.url, "https://github.com/o/r/releases/tag/v8.9.8.1");
        // Decoded exactly once: what the author escaped stays escaped.
        assert_eq!(notes.html, "<p>R&amp;D &#39;fix&#39;</p>");
    }

    #[test]
    fn release_notes_are_found_by_the_version_whoever_spells_it() {
        // GitHub says `v8.9.8`, WinGet says `8.9.8`: the same release.
        let notes = release_notes_from_feed(NOTES_FEED, Some("8.9.8")).expect("same version");
        assert_eq!(notes.html, "<p>anterior</p>");
        assert_eq!(
            release_notes_from_feed(NOTES_FEED, Some("v8.9.8.1")).map(|notes| notes.tag),
            Some("v8.9.8.1".into())
        );
        // A release the feed does not list is not replaced by another one.
        assert!(release_notes_from_feed(NOTES_FEED, Some("9.0")).is_none());
        assert!(release_notes_from_feed("<feed></feed>", None).is_none());
    }

    fn vmware_release(body: Option<&str>) -> GhRelease {
        GhRelease {
            tag_name: "latest".into(),
            name: Some("VMWare".into()),
            body: body.map(str::to_string),
            assets: vec![GhAsset {
                name: "VMware-Workstation-Full-26H1u1-25688693.exe".into(),
                browser_download_url: "https://example.com/vmware.exe".into(),
            }],
        }
    }

    #[test]
    fn a_release_under_a_fixed_tag_takes_its_version_from_the_description() {
        // Windows registers 26H1u1 as 26.0.1; the description says so.
        let release = vmware_release(Some("### 26H1u1 · v26.0.1 ###"));
        assert_eq!(release_version(&release, true), "26.0.1");
        // Only the entries that ask for it: BSG Launcher keeps "latest".
        assert_eq!(release_version(&release, false), "latest");
        // "26H1u1" alone, or a bare build number, is no version to compare.
        assert_eq!(release_version(&vmware_release(Some("### 26H1u1 ###")), true), "latest");
        assert_eq!(release_version(&vmware_release(Some("build 25688693")), true), "latest");
        assert_eq!(release_version(&vmware_release(None), true), "latest");
        assert_eq!(dotted_version("BsgLauncher.15.0.0.4574.exe").as_deref(), Some("15.0.0.4574"));
    }

    #[test]
    fn the_notes_of_a_release_under_a_fixed_tag_are_found_by_the_version_they_state() {
        let feed = concat!(
            "<feed><entry><id>tag:github.com,2008:Repository/1/latest</id>",
            "<updated>2026-10-23T10:00:00Z</updated>",
            "<link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/o/r/releases/tag/latest\"/>",
            "<title>VMWare</title>",
            "<content type=\"html\">&lt;h3&gt;26H1u1 · v26.0.1&lt;/h3&gt;</content></entry></feed>"
        );
        assert_eq!(
            release_notes_from_feed(feed, Some("26.0.1")).map(|notes| notes.tag),
            Some("latest".into())
        );
        assert!(release_notes_from_feed(feed, Some("26.0.2")).is_none());
    }

    /// The shape of the file list a release page loads on github.com: one link
    /// per asset, each with its checksum siblings, and the source archives.
    const EXPANDED_ASSETS: &str = concat!(
        r#"<a href="/VSCodium/vscodium/releases/download/1.143.17232/VSCodiumUserSetup-x64-1.143.17232.exe" rel="nofollow" data-turbo="false" class="wb-break-all">"#,
        r#"<span class="text-bold">VSCodiumUserSetup-x64-1.143.17232.exe</span>"#,
        r#"<clipboard-copy value="sha256:969c878c" aria-label="Copy to clipboard digest for VSCodiumUserSetup-x64-1.143.17232.exe">"#,
        r#"<a href="/VSCodium/vscodium/releases/download/1.143.17232/VSCodiumUserSetup-x64-1.143.17232.exe.sha256" rel="nofollow">"#,
        r#"<a href="/VSCodium/vscodium/releases/download/1.143.17232/VSCodiumUserSetup-arm64-1.143.17232.exe" rel="nofollow">"#,
        r#"<a href="/o/r/releases/download/v1%2B2/My%20App%20Setup.exe" rel="nofollow">"#,
        r#"<a href="/VSCodium/vscodium/archive/refs/tags/1.143.17232.zip" rel="nofollow">"#,
        r#"<a href="https://docs.github.com/repositories/releasing-projects-on-github">"#,
    );

    #[test]
    fn the_web_file_list_of_a_release_reads_like_its_api_assets() {
        let assets = release_assets_in(EXPANDED_ASSETS);
        let names: Vec<&str> = assets.iter().map(|asset| asset.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "VSCodiumUserSetup-x64-1.143.17232.exe",
                "VSCodiumUserSetup-x64-1.143.17232.exe.sha256",
                "VSCodiumUserSetup-arm64-1.143.17232.exe",
                "My App Setup.exe",
            ]
        );
        assert_eq!(
            select_github_asset_url(&assets, Some("vscodiumusersetup-x64-*.exe")).as_deref(),
            Some("https://github.com/VSCodium/vscodium/releases/download/1.143.17232/VSCodiumUserSetup-x64-1.143.17232.exe")
        );
        assert!(release_assets_in("<p>Sin archivos</p>").is_empty());
    }

    #[test]
    fn web_tags_and_names_read_as_the_release_spells_them() {
        assert_eq!(percent_decoded("v1%2B2"), "v1+2");
        assert_eq!(percent_decoded("My%20App.exe"), "My App.exe");
        // A stray percent sign is left as it was.
        assert_eq!(percent_decoded("100%"), "100%");
        assert_eq!(percent_decoded("%zz%2"), "%zz%2");
        assert_eq!(feed_release_tags(NOTES_FEED), vec!["v8.9.8.1", "v8.9.8"]);
    }

    #[test]
    fn a_release_found_on_the_web_has_the_version_the_api_would_give() {
        let feed = concat!(
            "<feed><entry><id>tag:github.com,2008:Repository/1/latest</id>",
            "<link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/o/r/releases/tag/latest\"/>",
            "<content type=\"html\">&lt;h3 dir=&quot;auto&quot;&gt;26H1u1 · v26.0.1&lt;/h3&gt;</content></entry></feed>"
        );
        assert_eq!(web_release_version(Some(feed), "latest", true), "26.0.1");
        assert_eq!(web_release_version(Some(feed), "latest", false), "latest");
        assert_eq!(web_release_version(None, "v1%2B2", false), "v1+2");
    }

    #[test]
    fn a_linked_release_is_found_in_the_rendered_notes_too() {
        let html = concat!(
            "<p>Download: <a href=\"https://github.com/gz83/thorium/releases/tag/M156.0.8078.28\">",
            "https://github.com/gz83/thorium/releases/tag/M156.0.8078.28</a></p>"
        );
        assert_eq!(
            linked_github_release(&html.replace(['"', '<', '>'], " ")),
            Some(("gz83/thorium".into(), "M156.0.8078.28".into()))
        );
    }

    #[test]
    fn a_resumed_answer_says_where_it_starts() {
        assert_eq!(content_range_start("bytes 1048576-2097151/2097152"), Some(1_048_576));
        assert_eq!(content_range_start(" bytes 0-9/10 "), Some(0));
        assert_eq!(content_range_start("bytes */2097152"), None);
        assert_eq!(content_range_start("items 5-9/10"), None);
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut data = Vec::new();
        let mut byte = [0_u8; 1];
        while !data.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            data.push(byte[0]);
        }
        String::from_utf8_lossy(&data).to_ascii_lowercase()
    }

    #[tokio::test]
    async fn a_version_check_follows_the_epic_redirect_without_downloading_the_setup() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/setup.exe", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for response in [
                "303 See Other\r\nLocation: /Builds/EGLv2/0.137.0%2Bgee72a20/Windows/EpicGamesLauncherSetup.exe?x=1.3.210.0",
                "200 OK\r\nContent-Length: 215229736",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(read_request(&mut stream).starts_with("head "));
                write!(stream, "HTTP/1.1 {response}\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let version = version_from_redirect(&url, "/Builds/EGLv2/").await.unwrap();
        assert_eq!(version.as_deref(), Some("0.137.0"));
        server.join().unwrap();
    }

    /// Un servidor local que anuncia el archivo entero, corta la conexión a
    /// mitad y, en la segunda petición, atiende el `Range` o lo ignora y manda
    /// el archivo completo otra vez. Devuelve la segunda petición recibida.
    fn serve_with_a_cut(
        body: Vec<u8>,
        cut_at: usize,
        honour_range: bool,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/paquete.msix", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            read_request(&mut first);
            write!(
                first,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n\
                 Content-Type: application/octet-stream\r\n\r\n",
                body.len()
            )
            .unwrap();
            first.write_all(&body[..cut_at]).unwrap();
            first.flush().unwrap();
            drop(first);

            let (mut second, _) = listener.accept().unwrap();
            let request = read_request(&mut second);
            let start = if honour_range { cut_at } else { 0 };
            let head = if honour_range {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\n",
                    body.len() - 1,
                    body.len()
                )
            } else {
                "HTTP/1.1 200 OK\r\n".to_string()
            };
            write!(
                second,
                "{head}Content-Length: {}\r\nContent-Type: application/octet-stream\r\n\
                 Connection: close\r\n\r\n",
                body.len() - start
            )
            .unwrap();
            second.write_all(&body[start..]).unwrap();
            second.flush().unwrap();
            request
        });
        (url, server)
    }

    fn download_cut_once(honour_range: bool) -> (Vec<u8>, Vec<u8>, String) {
        let body: Vec<u8> = (0..200_000_u32).map(|index| (index % 251) as u8).collect();
        let (url, server) = serve_with_a_cut(body.clone(), 70_000, honour_range);
        let dest = std::env::temp_dir().join(format!(
            "winslimcenter-reanudar-{}-{honour_range}.msix",
            std::process::id()
        ));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(download_url(&url, &dest, &DownloadFlags::new(), |_, _, _| {}));
        let written = std::fs::read(&dest).unwrap_or_default();
        let _ = std::fs::remove_file(&dest);
        result.unwrap();
        (body, written, server.join().unwrap())
    }

    #[test]
    fn a_download_cut_midway_carries_on_from_where_it_stopped() {
        let (body, written, second_request) = download_cut_once(true);
        assert!(second_request.contains("range: bytes=70000-"), "{second_request}");
        assert_eq!(written.len(), body.len());
        assert!(written == body, "lo reanudado no casa con el original");
    }

    #[test]
    fn a_server_that_ignores_range_restarts_the_file_instead_of_doubling_it() {
        let (body, written, _) = download_cut_once(false);
        assert_eq!(written.len(), body.len());
        assert!(written == body, "lo descargado de nuevo no casa con el original");
    }

    /// Sonda de red, solo lectura: cada `download_page` del catálogo leída con
    /// el mismo cliente que usa la tienda. Las webs tras Cloudflare responden
    /// según la huella TLS de quien pregunta, así que ni un navegador ni otro
    /// cliente sirven para saber si la tienda llega al enlace.
    /// `scratch/test_rust.ps1 sonda_paginas_de_descarga --ignored --nocapture`
    #[test]
    #[ignore]
    fn sonda_paginas_de_descarga() {
        let catalog = crate::store::load_catalog(
            &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("apps.json"),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut failures = Vec::new();
        for entry in &catalog {
            let id = entry.get("id").and_then(serde_json::Value::as_str).unwrap_or("?");
            let (Some(page), Some(pattern)) = (
                entry.get("download_page").and_then(serde_json::Value::as_str),
                entry.get("download_link_pattern").and_then(serde_json::Value::as_str),
            ) else {
                continue;
            };
            match runtime.block_on(link_on_page(page, pattern)) {
                Ok(link) => println!("  [{id}] {link}"),
                Err(error) => {
                    println!("  [{id}] FALLO: {error}");
                    failures.push(id.to_string());
                }
            }
        }
        assert!(failures.is_empty(), "páginas sin enlace: {failures:?}");
    }
}

fn fmt_size(mut size: f64) -> String {
    for unit in ["B", "KB", "MB", "GB"] {
        if size < 1024.0 {
            return format!("{size:.1} {unit}");
        }
        size /= 1024.0;
    }
    format!("{size:.1} TB")
}

/// A remaining time written the way a person would say it.
fn fmt_eta(seconds: f64) -> String {
    let seconds = seconds.max(0.0).round() as u64;
    if seconds < 60 {
        return format!("{seconds} s");
    }
    if seconds < 3_600 {
        let (minutes, rest) = (seconds / 60, seconds % 60);
        return if rest == 0 {
            format!("{minutes} min")
        } else {
            format!("{minutes} min {rest} s")
        };
    }
    let (hours, rest) = (seconds / 3_600, (seconds % 3_600) / 60);
    if rest == 0 {
        format!("{hours} h")
    } else {
        format!("{hours} h {rest} min")
    }
}

/// How fast a transfer is going, measured over a short trailing window.
///
/// An average taken over the whole transfer keeps reporting the speed of the
/// first seconds long after the connection has changed, so what the user reads
/// stops matching what the bar does. Samples older than the window are dropped
/// instead.
pub struct TransferRate {
    samples: std::collections::VecDeque<(std::time::Instant, u64)>,
}

impl TransferRate {
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
    /// Below this the two samples are too close together for the division to
    /// say anything, and the number jumps around instead of settling.
    const MINIMUM_SPAN: f64 = 0.35;

    pub fn new() -> Self {
        Self {
            samples: std::collections::VecDeque::new(),
        }
    }

    /// Records how much has arrived so far and answers with the current speed in
    /// bytes per second, or `None` while there is not yet a window to divide by.
    pub fn sample(&mut self, downloaded: u64) -> Option<f64> {
        let now = std::time::Instant::now();
        self.samples.push_back((now, downloaded));
        while self.samples.front().is_some_and(|(seen, _)| {
            self.samples.len() > 1 && now.duration_since(*seen) > Self::WINDOW
        }) {
            self.samples.pop_front();
        }
        let (started, first) = *self.samples.front()?;
        let span = now.duration_since(started).as_secs_f64();
        (span >= Self::MINIMUM_SPAN && downloaded > first)
            .then(|| (downloaded - first) as f64 / span)
    }
}

impl Default for TransferRate {
    fn default() -> Self {
        Self::new()
    }
}

/// The line the store shows while something is coming down, in one shape for
/// every source so a WinGet package and a direct download read alike.
///
/// A `total` of zero means nobody announced the size: what has arrived and how
/// fast are still worth showing, a percentage and a remaining time are not.
pub fn transfer_status(label: &str, downloaded: u64, total: u64, speed: Option<f64>) -> String {
    let mut text = match downloaded
        .saturating_mul(100)
        .checked_div(total)
        .map(|percent| percent.min(100))
    {
        Some(percent) => format!(
            "{label}: {percent}% ({} / {})",
            fmt_size(downloaded as f64),
            fmt_size(total as f64)
        ),
        None => format!("{label}: {}", fmt_size(downloaded as f64)),
    };
    if let Some(speed) = speed.filter(|value| *value > 0.0) {
        text.push_str(&format!(" · {}/s", fmt_size(speed)));
        if total > downloaded {
            text.push_str(&format!(
                " · faltan {}",
                fmt_eta((total - downloaded) as f64 / speed)
            ));
        }
    }
    text
}

/// The size the server announces for a URL, without downloading it.
///
/// Used for the sources that hand the download to somebody else — WinGet writes
/// the installer to its own temporary folder and says nothing about how big it
/// is — so that the bar can still show a percentage and a remaining time.
pub async fn content_length(url: &str) -> Option<u64> {
    let client = http_client().ok()?;
    let response = client
        .head(url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    response
        .status()
        .is_success()
        .then(|| response.content_length())
        .flatten()
}

async fn wait_if_paused(flags: &DownloadFlags) -> Result<(), String> {
    while flags.pause.load(Ordering::SeqCst) {
        if flags.cancel.load(Ordering::SeqCst) {
            return Err("Descarga cancelada mientras estaba en pausa".into());
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
    }
    Ok(())
}

fn curl_args_for_url(url: &str, dest: &Path) -> Vec<String> {
    vec![
        "--fail".into(),
        "--location".into(),
        "--silent".into(),
        "--show-error".into(),
        "--connect-timeout".into(),
        "10".into(),
        // Abort only a truly idle transfer. Large downloads remain unbounded as
        // long as at least one byte per second keeps arriving.
        "--speed-limit".into(),
        "1".into(),
        "--speed-time".into(),
        "60".into(),
        "-A".into(),
        USER_AGENT.into(),
        "--output".into(),
        dest.to_string_lossy().to_string(),
        url.into(),
    ]
}

/// The size the server announces for the file, or zero when it will not say.
///
/// curl writes nothing this program can read while it works, so the total the
/// progress bar divides by has to be asked for separately. One HEAD is the whole
/// cost, and a failure here is not a failure of anything: it only means a bar
/// that counts megabytes instead of a percentage.
async fn announced_size(url: &str) -> u64 {
    let Ok(client) = http_client() else {
        return 0;
    };
    match client
        .head(url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        // The header is read by hand on purpose: `content_length()` answers from
        // the body, and a HEAD has none, so it reports nothing for every server
        // that did announce the size.
        Ok(response) if response.status().is_success() => response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

pub async fn download_with_curl(
    url: &str,
    dest: &Path,
    flags: &DownloadFlags,
    mut on_progress: impl FnMut(u32, String, bool),
) -> Result<PathBuf, String> {
    crate::logger::info(
        "download",
        format!(
            "Inicio mediante curl: url={}, destino={}",
            crate::logger::safe_url(url),
            dest.display()
        ),
    );
    if flags.cancel.load(Ordering::SeqCst) {
        return Err("Descarga cancelada".into());
    }

    // Which downloader is doing the work is the store's business: the user gets
    // the same line, the same figures and the same bar whichever one runs.
    on_progress(0, "Iniciando descarga...".into(), false);
    let total = announced_size(url).await;

    let mut command = Command::new("curl");
    crate::process::background(&mut command);
    let mut child = command
        .args(curl_args_for_url(url, dest))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl no disponible: {e}"))?;
    let pid = child.id();
    let mut rate = TransferRate::new();
    loop {
        if flags.cancel.load(Ordering::SeqCst) {
            let _ = crate::process::terminate_process_tree(pid);
            let _ = child.wait();
            let _ = tokio::fs::remove_file(dest).await;
            return Err("Descarga cancelada".into());
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = crate::process::terminate_process_tree(pid);
                let _ = child.wait();
                let _ = tokio::fs::remove_file(dest).await;
                return Err(format!("No se pudo consultar curl (pid={pid}): {error}"));
            }
        };
        match status {
            Some(_) => break,
            None => {
                // curl writes into the file as it goes, so how far it has got is
                // simply how big that file is by now. Pausing is not offered:
                // the transfer belongs to another process.
                let downloaded = tokio::fs::metadata(dest)
                    .await
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if downloaded > 0 {
                    let percent = downloaded
                        .saturating_mul(100)
                        .checked_div(total)
                        .map(|value| value.min(100) as u32)
                        .unwrap_or(0);
                    on_progress(
                        percent,
                        transfer_status("Descargando", downloaded, total, rate.sample(downloaded)),
                        false,
                    );
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
            }
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(format!("No se pudo recoger la salida de curl: {error}"));
        }
    };

    if flags.cancel.load(Ordering::SeqCst) {
        let _ = tokio::fs::remove_file(dest).await;
        return Err("Descarga cancelada".into());
    }

    if output.status.success() {
        let size = tokio::fs::metadata(dest)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if size == 0 {
            let _ = tokio::fs::remove_file(dest).await;
            return Err("curl terminó sin descargar datos".into());
        }
        if file_looks_like_html(dest).await {
            let _ = tokio::fs::remove_file(dest).await;
            return Err("El servidor devolvió una página HTML en lugar del instalador".into());
        }
        on_progress(
            100,
            transfer_status("Descargando", size, size.max(total), None),
            false,
        );
        crate::logger::info(
            "download",
            format!(
                "curl completado: destino={}, bytes={size}, código={:?}",
                dest.display(),
                output.status.code()
            ),
        );
        return Ok(dest.to_path_buf());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|s| !s.is_empty());
    let error = format!(
        "curl falló{}",
        detail.map(|d| format!(": {d}")).unwrap_or_default()
    );
    let _ = tokio::fs::remove_file(dest).await;
    crate::logger::error("download", &error);
    Err(error)
}

async fn file_looks_like_html(path: &Path) -> bool {
    use tokio::io::AsyncReadExt;

    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut prefix = vec![0_u8; 1024];
    let Ok(read) = file.read(&mut prefix).await else {
        return false;
    };
    let text = String::from_utf8_lossy(&prefix[..read]).to_ascii_lowercase();
    let trimmed = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || trimmed.contains("<head>") && trimmed.contains("<body")
}

fn is_html_response(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"))
}

/// What went wrong with a connection, in words worth showing.
///
/// reqwest reports any failure while reading a body as "error decoding response
/// body", even when nothing was being decoded and the connection simply dropped.
/// The real cause sits at the bottom of the source chain (on Windows, the
/// system's own localized message, such as error 10054).
fn connection_error_detail(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "tiempo de espera agotado".into();
    }
    let mut cause: &dyn std::error::Error = error;
    let mut depth = 0;
    while let Some(next) = cause.source() {
        cause = next;
        depth += 1;
    }
    if depth == 0 && (error.is_body() || error.is_decode()) {
        return "conexión interrumpida".into();
    }
    cause.to_string()
}

/// The first byte a `Content-Range: bytes START-END/TOTAL` answer starts at.
fn content_range_start(value: &str) -> Option<u64> {
    value
        .trim()
        .strip_prefix("bytes")?
        .trim_start()
        .split('-')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// A transfer picked up again after its connection dropped: from where it
/// stopped when the server honours `Range`, or from the first byte when it
/// answers with the whole file.
struct Reopened {
    response: reqwest::Response,
    from_start: bool,
}

/// Asks again for a transfer that was cut after `offset` bytes.
async fn reopen_from(
    client: &reqwest::Client,
    url: &str,
    offset: u64,
) -> Result<Reopened, String> {
    let mut request = client.get(url);
    if offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    let response = match tokio::time::timeout(DOWNLOAD_HEADERS_TIMEOUT, request.send()).await {
        Err(_) => return Err("el servidor no respondió en 30 segundos".into()),
        Ok(Err(error)) => return Err(connection_error_detail(&error)),
        Ok(Ok(response)) => response,
    };
    let status = response.status();
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let start = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_range_start);
        // Appending bytes from anywhere else would corrupt the file silently.
        return if offset > 0 && start == Some(offset) {
            Ok(Reopened { response, from_start: false })
        } else {
            Err(format!("el servidor reanudó en un punto distinto del byte {offset}"))
        };
    }
    if !status.is_success() {
        return Err(format!("el servidor respondió HTTP {status}"));
    }
    if is_html_response(&response) {
        return Err("el enlace devolvió una página web en lugar del archivo".into());
    }
    Ok(Reopened { response, from_start: true })
}

/// The pause before reconnecting. A cancellation ends it at once, and a
/// download the user paused in the meantime stays paused until resumed.
async fn wait_before_resume(
    flags: &DownloadFlags,
    delay_secs: u64,
    pausable: bool,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(delay_secs);
    while tokio::time::Instant::now() < deadline {
        if flags.cancel.load(Ordering::SeqCst) {
            return Err("Descarga cancelada".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    if pausable {
        wait_if_paused(flags).await?;
    }
    Ok(())
}

/// Empties a partly written download so it can start over from the first byte.
async fn rewind(file: &mut tokio::io::BufWriter<tokio::fs::File>) -> std::io::Result<()> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    file.flush().await?;
    let inner = file.get_mut();
    inner.set_len(0).await?;
    inner.seek(std::io::SeekFrom::Start(0)).await?;
    Ok(())
}

pub async fn download_url(
    url: &str,
    dest: &Path,
    flags: &DownloadFlags,
    mut on_progress: impl FnMut(u32, String, bool),
) -> Result<PathBuf, String> {
    crate::logger::info(
        "download",
        format!(
            "Inicio HTTP: url={}, destino={}",
            crate::logger::safe_url(url),
            dest.display()
        ),
    );
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }

    // Whether pause is valid is learned from the response headers. Do not
    // expose it while DNS/connect/header negotiation is still in progress.
    on_progress(0, "Iniciando descarga...".into(), false);

    let client = http_client()?;

    // Bound only DNS/connect/response-header latency. A RequestBuilder timeout
    // would also cap the streamed body and break legitimately large downloads.
    let request = client.get(url).send();
    tokio::pin!(request);
    let header_deadline = tokio::time::sleep(DOWNLOAD_HEADERS_TIMEOUT);
    tokio::pin!(header_deadline);
    let response = loop {
        tokio::select! {
            response = &mut request => break Some(response),
            _ = &mut header_deadline => break None,
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {
                if flags.cancel.load(Ordering::SeqCst) {
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err("Descarga cancelada".into());
                }
            }
        }
    };
    let resp = match response {
        Some(Ok(resp)) => resp,
        Some(Err(err)) => {
            // Written down even when curl goes on to succeed: a fallback that
            // works silently hides why the first attempt did not, and the log is
            // the only place left to find out.
            crate::logger::warn(
                "download",
                format!("El cliente HTTP no pudo con la descarga ({err}); continúa curl."),
            );
            return download_with_curl(url, dest, flags, on_progress)
                .await
                .map_err(|curl_err| format!("Error de red: {err}; {curl_err}"));
        }
        None => {
            crate::logger::warn(
                "download",
                "El servidor no envió las cabeceras HTTP en 30 segundos; continúa curl.",
            );
            return download_with_curl(url, dest, flags, on_progress)
                .await
                .map_err(|curl_err| {
                    format!("Tiempo de espera agotado al iniciar la descarga; {curl_err}")
                });
        }
    };

    let resp = match resp.error_for_status() {
        Ok(resp) => resp,
        Err(err) => {
            crate::logger::warn(
                "download",
                format!("El servidor respondió con error ({err}); continúa curl."),
            );
            return download_with_curl(url, dest, flags, on_progress)
                .await
                .map_err(|curl_err| format!("HTTP: {err}; {curl_err}"));
        }
    };

    if is_html_response(&resp) {
        return Err("El enlace devolvió una página web en lugar de un archivo descargable".into());
    }

    let mut total = resp.content_length().unwrap_or(0);
    crate::logger::info(
        "download",
        format!("Respuesta HTTP aceptada: tamaño_esperado={total} bytes"),
    );

    let accept_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase());

    let is_pausable = match accept_ranges {
        Some(ref v) if v == "none" => false,
        Some(ref v) if v == "bytes" => true,
        _ => total > 0,
    };
    on_progress(0, "Iniciando descarga...".into(), is_pausable);

    let mut stream = resp.bytes_stream();
    let file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| e.to_string())?;
    // Network chunks are commonly only a few KiB. Buffering them avoids a
    // Tokio filesystem submission for every chunk without changing the bytes
    // that eventually reach disk.
    let mut file = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut downloaded: u64 = 0;
    let mut rate = TransferRate::new();
    // A chunk arrives every few hundred microseconds on a fast link, and
    // reporting each one rewrote the status bar — and wrote a line to the
    // diagnostic log — thousands of times a second for a number nobody can read
    // that fast.
    let mut last_report: Option<std::time::Instant> = None;
    const REPORT_EVERY: std::time::Duration = std::time::Duration::from_millis(200);
    // Reconnections spent on this download. Not refilled after a successful
    // resume, so a link that keeps dropping still ends.
    let mut resumes = 0_usize;

    use tokio::io::AsyncWriteExt;

    loop {
        // Keep one `Stream::next` future alive while polling the atomic control
        // flags. Cancellation must not wait for a stalled server's 60-second
        // idle deadline, and time spent deliberately paused is not network idle.
        let next_chunk = {
            let next = stream.next();
            tokio::pin!(next);
            let idle = tokio::time::sleep(DOWNLOAD_IDLE_TIMEOUT);
            tokio::pin!(idle);
            loop {
                tokio::select! {
                    chunk = &mut next => break chunk,
                    _ = &mut idle => {
                        if flags.cancel.load(Ordering::SeqCst) {
                            drop(file);
                            let _ = tokio::fs::remove_file(dest).await;
                            return Err("Descarga cancelada".into());
                        }
                        if is_pausable && flags.pause.load(Ordering::SeqCst) {
                            if let Err(error) = wait_if_paused(flags).await {
                                drop(file);
                                let _ = tokio::fs::remove_file(dest).await;
                                return Err(error);
                            }
                            idle.as_mut().reset(tokio::time::Instant::now() + DOWNLOAD_IDLE_TIMEOUT);
                            continue;
                        }
                        drop(file);
                        let _ = tokio::fs::remove_file(dest).await;
                        return Err(
                            "La descarga se detuvo porque el servidor no envió datos durante 60 segundos"
                                .into(),
                        );
                    }
                    _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => {
                        if flags.cancel.load(Ordering::SeqCst) {
                            drop(file);
                            let _ = tokio::fs::remove_file(dest).await;
                            return Err("Descarga cancelada".into());
                        }
                        if is_pausable && flags.pause.load(Ordering::SeqCst) {
                            if let Err(error) = wait_if_paused(flags).await {
                                drop(file);
                                let _ = tokio::fs::remove_file(dest).await;
                                return Err(error);
                            }
                            idle.as_mut().reset(tokio::time::Instant::now() + DOWNLOAD_IDLE_TIMEOUT);
                        }
                    }
                }
            }
        };
        if flags.cancel.load(Ordering::SeqCst) {
            drop(file);
            let _ = tokio::fs::remove_file(dest).await;
            return Err("Descarga cancelada".into());
        }
        // A dropped connection is not the end of the download. Shutting down a
        // VPN, a Wi-Fi hand-over or a server recycling its connections cuts
        // every transfer in flight at once, and the network is usually back
        // within seconds: a batch update lost two Store packages that way when
        // Cloudflare WARP was closed for its own update.
        let cut = match next_chunk {
            Some(Ok(chunk)) => Ok(chunk),
            // Everything announced has arrived; a reset while closing costs
            // nothing, and the size, HTML and digest checks still run.
            Some(Err(_)) if total > 0 && downloaded == total => break,
            Some(Err(error)) => Err(connection_error_detail(&error)),
            None if total > 0 && downloaded < total => Err(format!(
                "el servidor cerró la conexión con {downloaded} de {total} bytes"
            )),
            None => break,
        };
        let chunk = match cut {
            Ok(chunk) => chunk,
            Err(mut detail) => {
                let reopened = loop {
                    let Some(&delay) = DOWNLOAD_RESUME_DELAYS.get(resumes) else {
                        drop(file);
                        let _ = tokio::fs::remove_file(dest).await;
                        return Err(format!(
                            "La conexión se cortó durante la descarga y no se pudo reanudar \
                             tras {} intentos: {detail}",
                            DOWNLOAD_RESUME_DELAYS.len()
                        ));
                    };
                    resumes += 1;
                    crate::logger::warn(
                        "download",
                        format!(
                            "Conexión cortada con {downloaded} de {total} bytes ({detail}); \
                             reintento {resumes}/{} en {delay} s: destino={}",
                            DOWNLOAD_RESUME_DELAYS.len(),
                            dest.display()
                        ),
                    );
                    let percent = downloaded
                        .saturating_mul(100)
                        .checked_div(total)
                        .map(|value| value.min(100) as u32)
                        .unwrap_or(0);
                    on_progress(
                        percent,
                        transfer_status(
                            &format!("Reconectando ({resumes}/{})", DOWNLOAD_RESUME_DELAYS.len()),
                            downloaded,
                            total,
                            None,
                        ),
                        is_pausable,
                    );
                    if let Err(error) = wait_before_resume(flags, delay, is_pausable).await {
                        drop(file);
                        let _ = tokio::fs::remove_file(dest).await;
                        return Err(error);
                    }
                    match reopen_from(client, url, downloaded).await {
                        Ok(reopened) => break reopened,
                        Err(error) => detail = error,
                    }
                };
                if reopened.from_start {
                    // The server ignored `Range` and is sending the whole file
                    // again: keeping what had arrived would store it twice.
                    if let Err(error) = rewind(&mut file).await {
                        drop(file);
                        let _ = tokio::fs::remove_file(dest).await;
                        return Err(error.to_string());
                    }
                    downloaded = 0;
                    total = reopened.response.content_length().unwrap_or(0);
                }
                crate::logger::info(
                    "download",
                    if reopened.from_start {
                        format!("Descarga reiniciada desde el principio: destino={}", dest.display())
                    } else {
                        format!(
                            "Descarga reanudada en el byte {downloaded}: destino={}",
                            dest.display()
                        )
                    },
                );
                // The speed window would otherwise average across the outage, or
                // see the count go backwards after a restart.
                rate = TransferRate::new();
                last_report = None;
                stream = reopened.response.bytes_stream();
                continue;
            }
        };
        if is_pausable {
            if let Err(error) = wait_if_paused(flags).await {
                drop(file);
                let _ = tokio::fs::remove_file(dest).await;
                return Err(error);
            }
        }
        if let Err(error) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(dest).await;
            return Err(error.to_string());
        }
        downloaded += chunk.len() as u64;

        let due = last_report.is_none_or(|last| last.elapsed() >= REPORT_EVERY);
        if !due {
            continue;
        }
        last_report = Some(std::time::Instant::now());
        // Sampling only when a human-readable update is due keeps this path
        // independent of the server's (often thousands-per-second) chunk rate.
        let speed = rate.sample(downloaded);

        let percent = downloaded
            .saturating_mul(100)
            .checked_div(total)
            .map(|value| value.min(100) as u32)
            .unwrap_or(0);
        let paused = flags.pause.load(Ordering::SeqCst) && is_pausable;
        let msg = if paused {
            // A speed and a remaining time for a transfer that is not moving
            // would both be zero, which reads as a stall rather than a pause.
            transfer_status("⏸ Pausado", downloaded, total, None)
        } else {
            transfer_status("Descargando", downloaded, total, speed)
        };
        on_progress(percent, msg, is_pausable);
    }

    if flags.cancel.load(Ordering::SeqCst) {
        drop(file);
        let _ = tokio::fs::remove_file(dest).await;
        return Err("Descarga cancelada".into());
    }
    if let Err(error) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(dest).await;
        return Err(error.to_string());
    }
    drop(file);
    if downloaded == 0 {
        let _ = tokio::fs::remove_file(dest).await;
        return Err("El servidor respondió sin contenido descargable".into());
    }
    if total > 0 && downloaded != total {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(format!(
            "La descarga quedó incompleta: se esperaban {total} bytes y se recibieron {downloaded}"
        ));
    }
    if file_looks_like_html(dest).await {
        let _ = tokio::fs::remove_file(dest).await;
        return Err("El servidor devolvió una página HTML en lugar del instalador".into());
    }
    crate::logger::info(
        "download",
        format!(
            "Descarga HTTP completada: destino={}, bytes={downloaded}",
            dest.display()
        ),
    );
    on_progress(100, "Descarga completada".into(), is_pausable);
    Ok(dest.to_path_buf())
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

use serde::Deserialize;

fn is_direct_setup_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let has_installer_hint = lower.contains("setup")
        || lower.contains("installer")
        || lower.contains("install")
        || lower.contains("win64")
        || lower.contains("x64")
        || lower.contains("amd64");
    let is_exec_like = lower.ends_with(".exe")
        || lower.ends_with(".msi")
        || lower.ends_with(".msix")
        || lower.ends_with(".msixbundle");
    // The hint alone used to be enough, and `x64` is in every 64-bit build of
    // every system: with Nim's newest nightly carrying no Windows files yet, a
    // `nim-2.4.3-macosx_x64.tar.xz` was taken for the setup instead of looking
    // at the releases before it.
    let windows_package = is_exec_like || has_archive_extension(&lower);
    windows_package
        && (is_exec_like || has_installer_hint)
        && !lower.contains("source")
        && !lower.contains("archive")
        && !names_another_system(&lower)
}

fn is_archive_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    has_archive_extension(&lower)
        && !lower.contains("source")
        && !lower.contains("archive")
        && !lower.contains("repo")
        && !names_another_system(&lower)
}

fn has_archive_extension(lower: &str) -> bool {
    lower.ends_with(".zip") || lower.ends_with(".7z") || lower.ends_with(".rar")
}

/// A build for macOS or Linux, which a zip can be as well. Only the automatic
/// choice asks: an `asset_pattern` already says which file is wanted.
fn names_another_system(lower: &str) -> bool {
    ["linux", "macos", "darwin", "osx"]
        .iter()
        .any(|system| lower.contains(system))
}

fn asset_architecture_score(name: &str) -> i32 {
    let lower = name.to_ascii_lowercase();
    if [
        "x86_64", "x86-64", "x64", "amd64", "win64", "64-bit", "64bit",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        300
    } else if ["arm64", "aarch64", "arm32", "_arm", "-arm"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        -1_000
    } else if [
        // A bare `x86` is 32-bit: `x86_64` and `x86-64` already returned above.
        // Rufus publishes `rufus-4.16.exe` beside `rufus-4.16_x86.exe`; both
        // scored zero and the tie went to whichever GitHub listed last.
        "win32", "x32", "x86", "i386", "ia32", "32-bit", "32bit", "_32", "-32",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        // Brave names its builds BraveBrowserStandaloneSetup.exe and
        // BraveBrowserStandaloneSetup32.exe: the width is a bare 32 glued to
        // the end of the name, with no separator for the markers above to catch.
        // Both scored zero, the tie went to whichever GitHub listed last, and
        // the store installed the 32-bit browser on a 64-bit machine.
        || lower
            .strip_suffix(".exe")
            .or_else(|| lower.strip_suffix(".msi"))
            .unwrap_or(&lower)
            .ends_with("32")
    {
        -500
    } else {
        0
    }
}

fn best_x64_asset<'a>(assets: impl Iterator<Item = &'a GhAsset>) -> Option<&'a GhAsset> {
    let candidates: Vec<&GhAsset> = assets.collect();
    candidates
        .iter()
        .copied()
        .filter(|asset| asset_architecture_score(&asset.name) >= 0)
        .max_by_key(|asset| asset_architecture_score(&asset.name))
        // A project that publishes nothing but a 32-bit or ARM build still has
        // to be installable: the width is a preference between candidates, not
        // a requirement each one has to meet on its own.
        .or_else(|| {
            candidates
                .into_iter()
                .max_by_key(|asset| asset_architecture_score(&asset.name))
        })
}

fn select_github_asset_url(assets: &[GhAsset], asset_pattern: Option<&str>) -> Option<String> {
    if let Some(pat) = asset_pattern {
        let wm = WildMatch::new(&pat.to_ascii_lowercase());
        if let Some(asset) = best_x64_asset(
            assets
                .iter()
                .filter(|asset| wm.matches(&asset.name.to_ascii_lowercase())),
        ) {
            return Some(asset.browser_download_url.clone());
        }
    }

    if let Some(asset) = best_x64_asset(
        assets
            .iter()
            .filter(|asset| is_direct_setup_asset(&asset.name)),
    ) {
        return Some(asset.browser_download_url.clone());
    }

    if let Some(asset) = best_x64_asset(assets.iter().filter(|asset| is_archive_asset(&asset.name)))
    {
        return Some(asset.browser_download_url.clone());
    }

    None
}

/// Marks an error caused by GitHub's unauthenticated API quota rather than by a
/// problem with the package itself, so callers can explain it properly instead
/// of showing a raw `403 rate limit exceeded`.
pub const GITHUB_RATE_LIMIT_MARKER: &str = "__WINSLIM_GITHUB_RATE_LIMIT__";

pub fn is_github_rate_limit(error: &str) -> bool {
    error.contains(GITHUB_RATE_LIMIT_MARKER)
}

/// Release lookups are cached because the unauthenticated GitHub API allows only
/// 60 requests per hour per IP. Checking updates for every installed
/// `github_release` app at startup and again on every refresh used to burn that
/// quota, after which perfectly valid installations failed with a 403.
/// Cached lookup: when it was resolved, the asset URL and the release version.
type CachedRelease = (std::time::Instant, String, String);

static RELEASE_CACHE: Mutex<Option<HashMap<String, CachedRelease>>> = Mutex::new(None);

const RELEASE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(900);

/// Reads the cache. With `allow_stale` the age check is skipped, which is how an
/// expired entry can still rescue a lookup once GitHub starts refusing requests:
/// a slightly old release URL is far more useful than a hard failure.
fn cached_release(key: &str, allow_stale: bool) -> Option<(String, String)> {
    let cache = RELEASE_CACHE.lock();
    let entries = cache.as_ref()?;
    let (stored_at, url, tag) = entries.get(key)?;
    (allow_stale || stored_at.elapsed() < RELEASE_CACHE_TTL).then(|| (url.clone(), tag.clone()))
}

fn store_release(key: &str, url: &str, tag: &str) {
    let mut cache = RELEASE_CACHE.lock();
    cache.get_or_insert_with(HashMap::new).insert(
        key.to_string(),
        (std::time::Instant::now(), url.to_string(), tag.to_string()),
    );
}

/// Turns a GitHub response into a readable error, flagging quota exhaustion.
fn github_response_error(response: &reqwest::Response) -> Option<String> {
    let status = response.status();
    if status.is_success() {
        return None;
    }
    let exhausted = response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == "0");
    if (status == reqwest::StatusCode::FORBIDDEN
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS)
        && exhausted
    {
        let minutes = response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .and_then(|reset| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|now| reset.saturating_sub(now.as_secs()).div_ceil(60))
            })
            .unwrap_or(60);
        return Some(format!(
            "{GITHUB_RATE_LIMIT_MARKER}Se alcanzó el límite de consultas de la API pública de GitHub. \
             Vuelve a intentarlo en unos {minutes} min, o instala esta aplicación desde su web oficial."
        ));
    }
    Some(format!("GitHub respondió {status}"))
}

async fn fetch_github_json<T: for<'de> Deserialize<'de>>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github.v3+json")
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if let Some(error) = github_response_error(&response) {
        return Err(error);
    }
    response.json().await.map_err(|e| e.to_string())
}

/// Everything a repository's newest release says about itself, as one piece of
/// text: tag, name and notes.
///
/// The store publishes every build under the same `latest` tag, so its version
/// is never in the tag — it is written in the name or in the notes. Handing them
/// back joined lets the caller look for it wherever the author put it.
///
/// The releases feed is read first and the API only as a fallback. The API
/// allows sixty requests an hour per address, and a single scan of this catalog
/// spends forty-nine of them checking its GitHub-hosted applications; the
/// store's own version check ran last and was the one that always found the
/// quota gone. The feed is served by the web host, does not count against that
/// budget, and carries the same notes.
pub async fn github_release_text(repo: &str) -> Result<String, String> {
    let client = http_client()?;

    match github_releases_feed(client, repo).await {
        Ok(feed) => Ok(feed),
        Err(feed_error) => {
            crate::logger::warn(
                "github",
                format!(
                    "El feed de versiones de {repo} no respondió ({feed_error}); se consulta la API"
                ),
            );
            let release = fetch_github_json::<GhRelease>(
                client,
                &format!("https://api.github.com/repos/{repo}/releases/latest"),
            )
            .await?;
            Ok([
                release.tag_name,
                release.name.unwrap_or_default(),
                release.body.unwrap_or_default(),
            ]
            .join("\n"))
        }
    }
}

/// The public Atom feed of a repository's releases, newest entry first.
///
/// GitHub serves the feed through a CDN that will hand back a copy minutes old,
/// and a release published a moment ago is exactly the one this gets asked
/// about. The request therefore declines every cache on the way: the header for
/// the well-behaved ones, and a parameter nobody has seen before for the rest.
async fn github_releases_feed(client: &reqwest::Client, repo: &str) -> Result<String, String> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let response = client
        .get(format!("https://github.com/{repo}/releases.atom?_={nonce}"))
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .header(reqwest::header::PRAGMA, "no-cache")
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("respondió {}", response.status()));
    }
    let body = response.text().await.map_err(|error| error.to_string())?;
    if body.trim().is_empty() {
        return Err("llegó vacío".into());
    }
    Ok(body)
}

/// What a release says about itself, ready to be shown: the notes its author
/// wrote when publishing it, as GitHub renders them on the release page.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReleaseNotes {
    pub tag: String,
    pub title: String,
    /// Rendered by GitHub, but still the author's markup: the interface keeps a
    /// short list of harmless elements and drops the rest before showing it.
    pub html: String,
    /// When the release was last published or edited, as the feed states it.
    pub updated: String,
    pub url: String,
}

/// The notes of the release published under `tag`, or of the newest one.
///
/// Read from the releases feed for the reason `github_release_text` gives: the
/// API allows sixty requests an hour and the update check already spends them,
/// so opening an update dialog must not be what runs them out.
pub async fn github_release_notes(repo: &str, tag: Option<&str>) -> Result<ReleaseNotes, String> {
    let feed = github_releases_feed(http_client()?, repo).await?;
    release_notes_from_feed(&feed, tag).ok_or_else(|| match tag {
        Some(tag) => format!("la release {tag} no aparece en el feed de {repo}"),
        None => format!("el feed de {repo} no tiene ninguna release"),
    })
}

/// One entry of a GitHub releases feed: the one for `tag`, or the newest.
///
/// The tag the store knows may not be spelled like the release's: WinGet
/// reports `8.9.8.1` for the release tagged `v8.9.8.1`. A tag therefore names
/// an entry when the two are the same version, not only the same text.
///
/// The feed is GitHub's own, fixed Atom, so the few elements needed are picked
/// out directly rather than bringing in an XML parser for them.
pub fn release_notes_from_feed(feed: &str, tag: Option<&str>) -> Option<ReleaseNotes> {
    let same_release = |listed: &str, wanted: &str| {
        let (listed, wanted) = (listed.trim(), wanted.trim());
        listed.eq_ignore_ascii_case(wanted)
            || (crate::detect::is_newer(listed, wanted) == Some(false)
                && crate::detect::is_newer(wanted, listed) == Some(false))
    };
    feed.split("<entry>")
        .skip(1)
        .map(|chunk| chunk.split("</entry>").next().unwrap_or(chunk))
        .filter_map(|entry| {
            let url = element_attribute(entry, "link", "href")?;
            let entry_tag = url.rsplit_once("/releases/tag/")?.1.to_string();
            Some(ReleaseNotes {
                title: element_text(entry, "title").unwrap_or_else(|| entry_tag.clone()),
                // An entry without notes is still a release; it just has nothing to say.
                html: element_text(entry, "content").unwrap_or_default(),
                updated: element_text(entry, "updated").unwrap_or_default(),
                tag: entry_tag,
                url,
            })
        })
        .find(|notes| match tag {
            Some(wanted) => {
                same_release(&notes.tag, wanted)
                    // A release republished under the fixed tag `latest` is
                    // known by the version written in its notes (`release_version`).
                    || (matches!(notes.tag.to_ascii_lowercase().as_str(), "latest" | "lastest")
                        && dotted_version(&notes.html)
                            .is_some_and(|version| same_release(&version, wanted)))
            }
            None => true,
        })
}

/// The text inside the first `<name …>…</name>` of `xml`, entities decoded.
fn element_text(xml: &str, name: &str) -> Option<String> {
    let open = xml.find(&format!("<{name}"))?;
    let after_open = &xml[open..];
    let start_tag_end = after_open.find('>')?;
    if after_open[..start_tag_end].ends_with('/') {
        return Some(String::new());
    }
    let body = &after_open[start_tag_end + 1..];
    let end = body.find(&format!("</{name}>"))?;
    Some(decode_xml_entities(&body[..end]))
}

/// The value of `attribute` on the first `<name …>` start tag of `xml`.
fn element_attribute(xml: &str, name: &str, attribute: &str) -> Option<String> {
    let open = xml.find(&format!("<{name}"))?;
    let start_tag = &xml[open..open + xml[open..].find('>')?];
    let key = format!(" {attribute}=\"");
    let value_start = start_tag.find(&key)? + key.len();
    let value_len = start_tag[value_start..].find('"')?;
    Some(decode_xml_entities(
        &start_tag[value_start..value_start + value_len],
    ))
}

/// Undoes XML escaping once: the feed carries the rendered notes as escaped
/// text, and decoding twice would turn the author's own `&lt;` into markup.
fn decode_xml_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        decoded.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let entity = rest
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| {
                let character = match &rest[1..end] {
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "amp" => Some('&'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    numeric => numeric
                        .strip_prefix("#x")
                        .or_else(|| numeric.strip_prefix("#X"))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .or_else(|| numeric.strip_prefix('#')?.parse().ok())
                        .and_then(char::from_u32),
                };
                character.map(|character| (character, end))
            });
        match entity {
            Some((character, end)) => {
                decoded.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded
}

/// The version a release stands for: its tag or, with `version_from_notes`, the
/// version written in its description. VMware is republished under the fixed
/// tag `latest` with a new setup each time, so only the description can say
/// which version it is ("26H1u1 · v26.0.1", as Windows registers it). Without
/// one there, the tag stands.
fn release_version(release: &GhRelease, version_from_notes: bool) -> String {
    release
        .body
        .as_deref()
        .filter(|_| version_from_notes)
        .and_then(dotted_version)
        .unwrap_or_else(|| release.tag_name.clone())
}

/// The last GitHub release linked by the author. Some projects publish an
/// announcement in their main repository and put the actual binaries in a
/// collaborator's release, so the catalog must not guess that repository.
fn linked_github_release(notes: &str) -> Option<(String, String)> {
    const PREFIX: &str = "https://github.com/";
    const RELEASE_MARKER: &str = "/releases/tag/";

    notes
        .split_whitespace()
        .filter_map(|word| {
            let start = word.find(PREFIX)?;
            let url = word[start..].trim_end_matches(|character: char| {
                matches!(character, ')' | ']' | '>' | ',' | '.' | ';')
            });
            let path = url.strip_prefix(PREFIX)?;
            let (repo, tag) = path.split_once(RELEASE_MARKER)?;
            let (owner, name) = repo.split_once('/')?;
            let tag = tag.split(['?', '#']).next()?;
            if owner.is_empty()
                || name.is_empty()
                || name.contains('/')
                || tag.is_empty()
                || tag.contains('/')
            {
                return None;
            }
            Some((format!("{owner}/{name}"), tag.to_string()))
        })
        .last()
}

/// The first dotted version in `text`: "26.0.1" in "26H1u1 · v26.0.1". A lone
/// number does not count: a build number such as 25688693 would read as a
/// version far ahead of anything installed, and the update would never go away.
fn dotted_version(text: &str) -> Option<String> {
    for chunk in text.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let mut run: Vec<&str> = Vec::new();
        for part in chunk.split('.').chain(std::iter::once("")) {
            if !part.is_empty() {
                run.push(part);
            } else if run.len() >= 2 {
                return Some(run.join("."));
            } else {
                run.clear();
            }
        }
    }
    None
}

/// The asset to download from the newest release that has one, and that
/// release's version (see `release_version`).
pub async fn github_latest_release_asset(
    repo: &str,
    asset_pattern: Option<&str>,
    version_from_notes: bool,
    asset_release_from_notes: bool,
) -> Result<(String, String), String> {
    let cache_key = format!(
        "{repo}|{}|{version_from_notes}|{asset_release_from_notes}",
        asset_pattern.unwrap_or_default()
    );
    if let Some((url, tag)) = cached_release(&cache_key, false) {
        crate::logger::debug(
            "github",
            format!("Versión servida desde caché: repositorio={repo}, versión={tag}"),
        );
        return Ok((url, tag));
    }

    crate::logger::info(
        "github",
        format!("Consultando última versión: repositorio={repo}, patrón={asset_pattern:?}"),
    );
    let client = http_client()?;

    let rescue = |error: String| {
        release_lookup_rescue(
            &cache_key,
            repo,
            asset_pattern,
            version_from_notes,
            asset_release_from_notes,
            error,
        )
    };

    let latest = fetch_github_json::<GhRelease>(
        client,
        &format!("https://api.github.com/repos/{repo}/releases/latest"),
    )
    .await;

    let mut release = match latest {
        Ok(release) => release,
        Err(error) => return rescue(error).await,
    };

    if asset_release_from_notes {
        let (linked_repo, linked_tag) = release
            .body
            .as_deref()
            .and_then(linked_github_release)
            .ok_or_else(|| {
                format!(
                    "La última release de {repo} no indica otra release de GitHub con los instaladores."
                )
            })?;
        crate::logger::info(
            "github",
            format!("La descripción remite los instaladores a {linked_repo}, versión={linked_tag}"),
        );
        release = match fetch_github_json::<GhRelease>(
            client,
            &format!("https://api.github.com/repos/{linked_repo}/releases/tags/{linked_tag}"),
        )
        .await
        {
            Ok(release) => release,
            Err(error) => return rescue(error).await,
        };
    }

    if let Some(url) = select_github_asset_url(&release.assets, asset_pattern) {
        let version = release_version(&release, version_from_notes);
        crate::logger::info(
            "github",
            format!(
                "Recurso seleccionado: repositorio={repo}, versión={version}, url={}",
                crate::logger::safe_url(&url)
            ),
        );
        store_release(&cache_key, &url, &version);
        return Ok((url, version));
    }

    if asset_release_from_notes {
        return Err(format!(
            "La release enlazada desde {repo} no contiene el instalador solicitado."
        ));
    }

    // Some projects publish platform-specific releases independently. If the
    // newest global release has no Windows asset, use the newest release that
    // actually contains the requested Windows package. This costs a second
    // request, so it only runs when the first one genuinely had no match.
    let releases: Vec<GhRelease> = match fetch_github_json(
        client,
        &format!("https://api.github.com/repos/{repo}/releases?per_page=20"),
    )
    .await
    {
        Ok(releases) => releases,
        Err(error) => return rescue(error).await,
    };

    for candidate in releases {
        if let Some(url) = select_github_asset_url(&candidate.assets, asset_pattern) {
            let version = release_version(&candidate, version_from_notes);
            store_release(&cache_key, &url, &version);
            return Ok((url, version));
        }
    }

    Err(format!(
        "No se encontró un paquete de Windows compatible en las 20 releases más recientes de {repo}."
    ))
}

/// What a release lookup falls back on when the API does not answer: the web
/// host first, and the last answer known after that.
///
/// The API allows sixty requests an hour per address. A few restarts of the
/// store, or a network shared with other people, are enough to spend them, and
/// from then on every update of a GitHub-hosted application failed until the
/// hour turned, even after WinGet had already reported the new version. The
/// pages github.com serves to a browser list the same releases and files, and
/// they do not count against that budget.
async fn release_lookup_rescue(
    cache_key: &str,
    repo: &str,
    asset_pattern: Option<&str>,
    version_from_notes: bool,
    asset_release_from_notes: bool,
    error: String,
) -> Result<(String, String), String> {
    let reason = error.replace(GITHUB_RATE_LIMIT_MARKER, "");
    match github_web_release_asset(repo, asset_pattern, version_from_notes, asset_release_from_notes)
        .await
    {
        Ok((url, version)) => {
            crate::logger::warn(
                "github",
                format!(
                    "La API de GitHub no respondió para {repo} ({reason}); versión leída de la web: {version}, url={}",
                    crate::logger::safe_url(&url)
                ),
            );
            store_release(cache_key, &url, &version);
            return Ok((url, version));
        }
        Err(web_error) => crate::logger::warn(
            "github",
            format!("La API de GitHub no respondió para {repo} ({reason}) y la web tampoco: {web_error}"),
        ),
    }
    if let Some((url, tag)) = cached_release(cache_key, true) {
        crate::logger::warn(
            "github",
            format!("Se reutiliza la última versión conocida de {repo}: {tag}"),
        );
        return Ok((url, tag));
    }
    Err(error)
}

/// The asset and version `github_latest_release_asset` resolves through the
/// API, read from the web host instead.
///
/// `releases/latest` redirects to the tag of the release GitHub calls the
/// latest, and the fragment that release's page loads its files from links
/// every asset. Notes, when the catalog needs them, come from the releases
/// feed, looked up by that tag: the feed is ordered by creation date, so its
/// first entry is not necessarily the latest release (Thorium's is not).
async fn github_web_release_asset(
    repo: &str,
    asset_pattern: Option<&str>,
    version_from_notes: bool,
    asset_release_from_notes: bool,
) -> Result<(String, String), String> {
    let client = http_client()?;
    let tag = github_web_latest_tag(client, repo).await?;
    let feed = if version_from_notes || asset_release_from_notes {
        Some(github_releases_feed(client, repo).await?)
    } else {
        None
    };

    if asset_release_from_notes {
        // The feed carries the notes rendered, so the link sits inside an
        // attribute rather than between spaces.
        let (linked_repo, linked_tag) = feed
            .as_deref()
            .and_then(|feed| release_notes_from_feed(feed, Some(&percent_decoded(&tag))))
            .map(|notes| notes.html.replace(['"', '<', '>'], " "))
            .as_deref()
            .and_then(linked_github_release)
            .ok_or_else(|| {
                format!(
                    "La última release de {repo} no indica otra release de GitHub con los instaladores."
                )
            })?;
        let assets = github_web_release_assets(client, &linked_repo, &linked_tag).await?;
        return select_github_asset_url(&assets, asset_pattern)
            .map(|url| (url, percent_decoded(&linked_tag)))
            .ok_or_else(|| {
                format!("La release enlazada desde {repo} no contiene el instalador solicitado.")
            });
    }

    let assets = github_web_release_assets(client, repo, &tag).await?;
    if let Some(url) = select_github_asset_url(&assets, asset_pattern) {
        let version = web_release_version(feed.as_deref(), &tag, version_from_notes);
        return Ok((url, version));
    }

    // The same second chance as through the API: the newest release that does
    // carry the Windows package. Each one costs a request here, so this only
    // runs when the latest genuinely had none.
    let feed = match feed {
        Some(feed) => feed,
        None => github_releases_feed(client, repo).await?,
    };
    let latest = percent_decoded(&tag);
    for older in feed_release_tags(&feed)
        .into_iter()
        .filter(|older| percent_decoded(older) != latest)
    {
        let assets = github_web_release_assets(client, repo, &older).await?;
        if let Some(url) = select_github_asset_url(&assets, asset_pattern) {
            let version = web_release_version(Some(&feed), &older, version_from_notes);
            return Ok((url, version));
        }
    }
    Err(format!(
        "No se encontró un paquete de Windows compatible en las releases recientes de {repo}."
    ))
}

/// The tag GitHub's `releases/latest` redirects to, spelled as in the address.
/// A HEAD request is enough: the page itself is not needed.
async fn github_web_latest_tag(client: &reqwest::Client, repo: &str) -> Result<String, String> {
    let response = client
        .head(format!("https://github.com/{repo}/releases/latest"))
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("la última release de {repo} respondió {}", response.status()));
    }
    // A repository without releases lands on its release list, with no tag.
    response
        .url()
        .path()
        .rsplit_once("/releases/tag/")
        .map(|(_, tag)| tag.to_string())
        .filter(|tag| !tag.is_empty() && !tag.contains('/'))
        .ok_or_else(|| format!("{repo} no tiene ninguna release publicada"))
}

/// The files of a release, from the fragment its page on github.com loads its
/// asset list from.
async fn github_web_release_assets(
    client: &reqwest::Client,
    repo: &str,
    tag: &str,
) -> Result<Vec<GhAsset>, String> {
    let response = client
        .get(format!(
            "https://github.com/{repo}/releases/expanded_assets/{tag}"
        ))
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "los archivos de la release {tag} de {repo} respondieron {}",
            response.status()
        ));
    }
    let html = response.text().await.map_err(|error| error.to_string())?;
    Ok(release_assets_in(&html))
}

/// The assets a release's file list links to, named as the API names them.
///
/// Every asset is an `href` to `/<owner>/<repo>/releases/download/<tag>/<file>`;
/// the source archives GitHub adds to every release live under `/archive/` and
/// are left out, as the API leaves them out of `assets`.
fn release_assets_in(html: &str) -> Vec<GhAsset> {
    let mut assets: Vec<GhAsset> = Vec::new();
    for path in html
        .split("href=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|path| path.starts_with('/') && path.contains("/releases/download/"))
    {
        let name = percent_decoded(path.rsplit('/').next().unwrap_or_default());
        if name.is_empty() || assets.iter().any(|asset| asset.name == name) {
            continue;
        }
        assets.push(GhAsset {
            name,
            browser_download_url: format!("https://github.com{path}"),
        });
    }
    assets
}

/// The tags of the releases in a feed, newest first, spelled as in the address.
fn feed_release_tags(feed: &str) -> Vec<String> {
    feed.split("<entry>")
        .skip(1)
        .filter_map(|entry| {
            let url = element_attribute(entry, "link", "href")?;
            Some(url.rsplit_once("/releases/tag/")?.1.to_string())
        })
        .collect()
}

/// `release_version` for a release known only by its tag: the version its
/// notes in the feed state, with `version_from_notes`, or the tag itself.
fn web_release_version(feed: Option<&str>, tag: &str, version_from_notes: bool) -> String {
    let tag = percent_decoded(tag);
    feed.filter(|_| version_from_notes)
        .and_then(|feed| release_notes_from_feed(feed, Some(&tag)))
        .and_then(|notes| dotted_version(&notes.html))
        .unwrap_or(tag)
}

/// Undoes the `%XX` escapes of an address segment, such as a tag or a file
/// name, so it reads as the release spells it.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub fn github_repo_archive(repo: &str, branch: &str) -> String {
    format!("https://github.com/{repo}/archive/refs/heads/{branch}.zip")
}

/// Las direcciones que una página publica en sus enlaces, en el orden en que
/// aparecen.
///
/// Se leen a mano y no con un analizador de HTML porque lo que se busca es una
/// dirección completa dentro de un atributo, y para eso sobra con recorrer las
/// comillas: cualquier `href` o `src` es un valor entrecomillado, y una
/// dirección absoluta empieza por `http`.
fn links_in(html: &str) -> Vec<String> {
    let mut links = Vec::new();
    for quote in ['"', '\''] {
        for chunk in html.split(quote).skip(1).step_by(2) {
            let value = chunk.trim();
            if value.starts_with("http://") || value.starts_with("https://") {
                links.push(value.to_string());
            }
        }
    }
    links
}

fn page_download_link(page: &url::Url, body: &str, pattern: &str) -> Option<String> {
    let matcher = WildMatch::new(&pattern.to_ascii_lowercase());
    let matches = |link: &str| matcher.matches(&link.to_ascii_lowercase());
    if let Some(link) = links_in(body).into_iter().find(|link| matches(link)) {
        return Some(link);
    }

    // WizTree publica href="files/...". Solo se resuelven enlaces del mismo
    // origen y el patrón de la ficha se sigue aplicando a la URL completa.
    body.split("href=").skip(1).find_map(|attr| {
        let attr = attr.trim_start();
        let quote = attr.chars().next().filter(|&c| matches!(c, '"' | '\''))?;
        let (href, _) = attr[1..].split_once(quote)?;
        let url = page.join(href.trim()).ok()?;
        (url.origin() == page.origin() && matches(url.as_str())).then(|| url.to_string())
    })
}

/// La descarga que una página anuncia ahora mismo.
///
/// Hay sitios que no publican una dirección fija: la de Cheat Engine sirve el
/// instalador desde una CDN con un nombre distinto en cada carga de la página.
/// Fijar uno en el catálogo funciona hasta que deja de funcionar, y sin aviso;
/// leer la página en el momento de descargar da siempre el que la web está
/// ofreciendo, que es exactamente lo que obtendría quien lo hiciera a mano.
///
/// `pattern` acota qué enlace de la página es la descarga —el resto son avisos
/// legales, otras plataformas y publicidad— y se compara sin distinguir
/// mayúsculas.
pub async fn link_on_page(page_url: &str, pattern: &str) -> Result<String, String> {
    let client = http_client()?;
    let response = client
        .get(page_url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .map_err(|error| format!("no se pudo abrir {page_url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("{page_url} respondió {}", response.status()));
    }
    let page = response.url().clone();
    let body = response
        .text()
        .await
        .map_err(|error| format!("{page_url} llegó ilegible: {error}"))?;

    page_download_link(&page, &body, pattern)
        .ok_or_else(|| format!("{page_url} ya no publica ningún enlace como «{pattern}»"))
}

/// La versión que una descarga lleva en el nombre de su archivo: "16.0" en
/// `.../torbrowser/16.0/tor-browser-windows-x86_64-portable-16.0.exe`.
///
/// Solo cuenta el nombre, no la ruta: el servidor de la carpeta o un parámetro
/// de la dirección pueden traer otros números con puntos. Es lo que tienen las
/// fichas `version_from_download_link`, cuyo proveedor no ofrece otro sitio del
/// que leer la última versión que la página que publica la descarga.
pub fn version_in_link(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or(path);
    // Solo WizTree usa guiones bajos para la versión. En otros archivos
    // forman parte de la arquitectura, por ejemplo x86_64.
    if let Some(version) = name
        .strip_prefix("wiztree_")
        .and_then(|rest| rest.strip_suffix("_setup.exe"))
    {
        return numeric_version(&version.replace('_', "."));
    }
    dotted_version(name)
}

/// Epic publica el mismo nombre de archivo en cada versión. Solo la carpeta
/// inmediatamente posterior a /Builds/EGLv2/ identifica la versión de esa rama.
fn version_in_redirect_path(path: &str, prefix: &str) -> Option<String> {
    let (folder, _) = path.strip_prefix(prefix)?.split_once('/')?;
    // El CDN añade el identificador de compilación con un + (a veces %2B).
    let folder = folder.replace("%2B", "+").replace("%2b", "+");
    numeric_version(folder.split('+').next()?)
}

fn numeric_version(version: &str) -> Option<String> {
    (version.contains('.')
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    .then(|| version.to_string())
}

/// HEAD sigue la misma redirección que la descarga sin transferir el instalador.
pub async fn version_from_redirect(url: &str, prefix: &str) -> Result<Option<String>, String> {
    let response = http_client()?
        .head(url)
        .timeout(HTTP_METADATA_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.without_url().to_string())?;
    Ok(version_in_redirect_path(response.url().path(), prefix))
}
