use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize)]
pub struct SystemApp {
    pub display_name: String,
    pub version: String,
    pub install_location: String,
    pub publisher: String,
    pub display_icon: String,
    pub uninstall_string: Option<String>,
    /// The plain `UninstallString`, kept apart when it differs from the one
    /// above. A vendor's quiet switch is a claim, not a fact: Rockstar
    /// advertises `uninstall.exe /S` and that exits zero in half a second
    /// having removed nothing, while the full command beside it works.
    pub full_uninstall_string: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StartApp {
    pub name: String,
    #[serde(rename = "AppID")]
    pub app_id: String,
}

/// Start Menu entries barely ever change and the PowerShell query behind them
/// costs one to two seconds. Installation and uninstallation flows poll the
/// status repeatedly, so without this cache a single install would spawn dozens
/// of PowerShell processes. `clear_detection_caches` invalidates it whenever a
/// package operation may have changed the result.
static START_APPS_CACHE: parking_lot::Mutex<Option<(std::time::Instant, Vec<StartApp>)>> =
    parking_lot::Mutex::new(None);
static START_APPS_SCAN_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static DETECTION_CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

const START_APPS_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const START_APPS_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Invalidate every detection cache. Called before confirming that an install
/// or uninstall actually took effect.
pub fn clear_detection_caches() {
    DETECTION_CACHE_GENERATION.fetch_add(1, Ordering::AcqRel);
    *WINGET_CACHE.lock() = None;
    *START_APPS_CACHE.lock() = None;
}

#[cfg(windows)]
pub fn scan_start_apps() -> Vec<StartApp> {
    {
        let cache = START_APPS_CACHE.lock();
        if let Some((timestamp, apps)) = cache.as_ref() {
            if timestamp.elapsed() < START_APPS_TTL {
                return apps.clone();
            }
        }
    }
    let _single_flight = START_APPS_SCAN_LOCK.lock();
    loop {
        // A second caller may have filled it while this one waited.
        if let Some((timestamp, apps)) = START_APPS_CACHE.lock().as_ref() {
            if timestamp.elapsed() < START_APPS_TTL {
                return apps.clone();
            }
        }
        let generation = DETECTION_CACHE_GENERATION.load(Ordering::Acquire);
        let apps = scan_start_apps_uncached();
        if generation == DETECTION_CACHE_GENERATION.load(Ordering::Acquire) {
            *START_APPS_CACHE.lock() = Some((std::time::Instant::now(), apps.clone()));
            return apps;
        }
    }
}

#[cfg(windows)]
fn scan_start_apps_uncached() -> Vec<StartApp> {
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Get-StartApps | Select-Object Name,AppID | ConvertTo-Json -Compress",
    ];
    let Ok(output) =
        crate::process::hidden_output_timeout("powershell.exe", &args, START_APPS_SCAN_TIMEOUT)
    else {
        crate::logger::warn("detect-appx", "No se pudo consultar Get-StartApps.");
        return Vec::new();
    };
    if !output.success() {
        crate::logger::warn(
            "detect-appx",
            format!(
                "Get-StartApps terminó con código {:?}: {}",
                output.code,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        );
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
        return Vec::new();
    };
    let values = value.as_array().cloned().unwrap_or_else(|| vec![value]);
    let apps = values
        .into_iter()
        .filter_map(|item| serde_json::from_value::<StartApp>(item).ok())
        .filter(|item| !item.name.trim().is_empty() && !item.app_id.trim().is_empty())
        .collect::<Vec<_>>();
    crate::logger::debug(
        "detect-appx",
        format!("Aplicaciones del menú Inicio detectadas: {}", apps.len()),
    );
    apps
}

static WINGET_CACHE: parking_lot::Mutex<Option<(std::time::Instant, String)>> =
    parking_lot::Mutex::new(None);
static WINGET_SCAN_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

const WINGET_LIST_TTL: std::time::Duration = std::time::Duration::from_secs(10);
const WINGET_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(windows)]
pub fn scan_winget_packages() -> String {
    {
        let cache = WINGET_CACHE.lock();
        if let Some((timestamp, text)) = cache.as_ref() {
            if timestamp.elapsed() < WINGET_LIST_TTL {
                return text.clone();
            }
        }
    }
    let _single_flight = WINGET_SCAN_LOCK.lock();
    loop {
        if let Some((timestamp, text)) = WINGET_CACHE.lock().as_ref() {
            if timestamp.elapsed() < WINGET_LIST_TTL {
                return text.clone();
            }
        }
        let generation = DETECTION_CACHE_GENERATION.load(Ordering::Acquire);
        let args = [
            "list",
            "--accept-source-agreements",
            "--disable-interactivity",
        ];
        let result = match crate::process::hidden_winget_output_timeout(&args, WINGET_LIST_TIMEOUT)
        {
            Ok(output) if output.success() => String::from_utf8_lossy(&output.stdout).to_string(),
            Ok(output) => {
                crate::logger::warn(
                    "detect-winget",
                    format!(
                        "winget list terminó con código {:?}: {}",
                        output.code,
                        String::from_utf8_lossy(&output.stderr).trim()
                    ),
                );
                String::new()
            }
            Err(error) => {
                crate::logger::warn(
                    "detect-winget",
                    format!("No se pudo ejecutar winget list: {error}"),
                );
                String::new()
            }
        };
        if generation == DETECTION_CACHE_GENERATION.load(Ordering::Acquire) {
            *WINGET_CACHE.lock() = Some((std::time::Instant::now(), result.clone()));
            return result;
        }
    }
}

#[cfg(not(windows))]
pub fn scan_winget_packages() -> String {
    String::new()
}

#[cfg(not(windows))]
pub fn scan_start_apps() -> Vec<StartApp> {
    Vec::new()
}

/// Switches that only decide whether the uninstaller shows a window.
const SILENT_SWITCHES: [&str; 12] = [
    "/s",
    "/silent",
    "/verysilent",
    "/quiet",
    "/qn",
    "/qb",
    "-s",
    "-silent",
    "-quiet",
    "--silent",
    "--quiet",
    "/norestart",
];

/// The command with nothing left in it but what it actually does.
fn normalized_command(command: &str) -> String {
    command
        .split_whitespace()
        .map(|token| token.trim_matches('"').to_ascii_lowercase())
        .filter(|token| !SILENT_SWITCHES.contains(&token.as_str()))
        // The two entries are written by hand often enough to disagree on
        // quoting and on which slash separates a folder: Ubisoft registers the
        // same uninstaller as `"…Ubisoft Game Launcher/Uninstall.exe" /S` and as
        // `C:\…\Uninstall.exe`.
        .map(|token| token.replace('/', "\\"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether Windows registered two genuinely different ways of uninstalling,
/// rather than the same one with and without its window.
///
/// Worth knowing because a command that runs without error and removes nothing
/// is only worth following up when there is something else to run: Rockstar's
/// `/S` does nothing and its `-enableFullMode -uninstall=launcher` works, while
/// Winamp's two entries are one uninstaller, and running it twice puts a second
/// window on top of the one already waiting for the user.
fn is_a_different_operation(quiet: &str, full: &str) -> bool {
    normalized_command(quiet) != normalized_command(full)
}

/// The registered uninstall command with the catalog's `uninstall_args` added.
///
/// Some setups register no `QuietUninstallString` at all: Tauri's NSIS template
/// writes only `"…\uninstall.exe"`, which opens the uninstaller's wizard — and
/// an NSIS uninstaller relaunches itself from %TEMP% at once, so the store saw
/// it exit before the user had clicked anything. The card states the switches
/// that make it silent. A switch the command already carries is not added
/// again, so a future version that registers its own quiet command keeps it.
fn with_catalog_uninstall_args(command: &str, entry: &Value) -> String {
    let declared: Vec<String> = match entry.get("uninstall_args") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::String(raw)) => raw.split_whitespace().map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let present: Vec<String> = command
        .split_whitespace()
        .map(|token| token.trim_matches('"').to_ascii_lowercase())
        .collect();
    let mut result = command.trim().to_string();
    for argument in declared {
        let argument = argument.trim();
        if argument.is_empty() || present.contains(&argument.to_ascii_lowercase()) {
            continue;
        }
        result.push(' ');
        result.push_str(argument);
    }
    result
}

fn executable_from_display_icon(value: &str) -> Option<PathBuf> {
    let cleaned = value.trim();
    if cleaned.is_empty() {
        return None;
    }

    // DisplayIcon normally contains `"C:\\Path\\app.exe",0`.  Do not split
    // on spaces: paths are allowed to be unquoted and frequently contain them.
    let without_index = cleaned
        .rsplit_once(',')
        .filter(|(_, suffix)| suffix.trim().parse::<i32>().is_ok())
        .map(|(path, _)| path)
        .unwrap_or(cleaned)
        .trim()
        .trim_matches('"');
    let path = PathBuf::from(without_index);
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("exe"))
        .unwrap_or(false)
        && path.exists()
    {
        Some(path)
    } else {
        None
    }
}

fn is_launchable_executable(path: &std::path::Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ![
        "uninstall",
        "unins",
        "setup",
        "installer",
        "update",
        "crash",
        "helper",
        "service",
    ]
    .iter()
    .any(|blocked| name.contains(blocked))
}

/// A program that installs or removes something rather than being it. Narrower
/// than [`is_launchable_executable`]: a Start Menu entry may well open the app
/// through its `Update.exe`, as Squirrel's do.
fn is_setup_program(path: &std::path::Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ["setup", "installer", "unins"]
        .iter()
        .any(|marker| name.contains(marker))
}

/// Every place the registry hints the application might be, best first.
///
/// All of them are worth trying, not just the first that exists. EA App points
/// DisplayIcon at the installer WiX left in the package cache — a real folder
/// with nothing openable in it — and names the folder that does hold the
/// program only inside its uninstall command. Stopping at the first candidate
/// meant reaching a dead end and calling it the answer.
fn system_launch_candidates(app: &SystemApp) -> Vec<PathBuf> {
    let icon_path = executable_from_display_icon(&app.display_icon);
    let mut candidates = Vec::new();

    if let Some(path) = icon_path
        .as_ref()
        .filter(|path| is_launchable_executable(path))
    {
        candidates.push(path.clone());
    }

    let location = PathBuf::from(app.install_location.trim().trim_matches('"'));
    if !app.install_location.trim().is_empty() && location.is_dir() {
        candidates.push(location);
    }

    // Steam and a few other installers register uninstall.exe as DisplayIcon
    // and leave InstallLocation empty, which makes the folder holding it worth
    // a look even though the icon itself is not.
    if let Some(parent) = icon_path
        .as_ref()
        .and_then(|path| path.parent())
        .filter(|parent| parent.is_dir())
    {
        candidates.push(parent.to_path_buf());
    }

    // InnoSetup and NSIS register unins000.exe as UninstallString while leaving
    // the other two fields empty, and EA App names its folder here and nowhere
    // else. An MSI command — `MsiExec.exe /X{…}` — has no folder to offer and
    // drops out on its own.
    if let Some(command) = app.uninstall_string.as_deref() {
        if let Ok((executable, _)) = crate::installer::split_registered_command(command) {
            if let Some(parent) = executable.parent().filter(|parent| parent.is_dir()) {
                candidates.push(parent.to_path_buf());
            }
        }
    }

    candidates.dedup();
    // A folder every program shares names none of them. NVIDIA App uninstalls
    // through `C:\Windows\SysWOW64\RunDll32.EXE`, so the folder of its
    // uninstaller was SysWOW64 and "Abrir" ran whatever scored best in there:
    // MS-DOS `edit.exe`. The roots of Program Files or the profile are no
    // better, only slower to walk. Nothing under Windows is a catalog program
    // either: an MSI's DisplayIcon there is the icon it cached in `Installer`.
    candidates.retain(|candidate| !crate::installer::is_protected_installation_root(candidate));
    candidates
}

// Deserialize is for `store::load_status_snapshot`: the next start-up opens
// with what the last scan committed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppStatus {
    pub installed: bool,
    pub version: String,
    pub origin: String,
    pub install_path: String,
    pub update_available: bool,
    pub latest_version: Option<String>,
    /// The new version is installed but Windows has not applied it, and will not
    /// until the application is closed. A packaged application updated while it
    /// was running sits here: reporting that as "update available" sent the user
    /// to download a package that was already on the disk.
    #[serde(default)]
    pub pending_restart: bool,
    pub can_uninstall: bool,
    pub can_launch: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uninstall_command: Option<String>,
    /// What Windows registered besides the quiet command, when the two differ.
    /// Tried when the quiet one runs without error and changes nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uninstall_command_full: Option<String>,
    /// The folder Windows itself recorded as the application's, which is not the
    /// same as `install_path`: that one doubles as the launch target and can be
    /// any executable deep inside the tree. Removing anything must start here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_location: Option<String>,
}

/// Whether a character belongs to a name rather than separating its words.
///
/// `+` and `#` are part of names such as "Notepad++" or "C#". Dropping them
/// reduced "Notepad++" to "notepad", which is exactly what an English Windows
/// calls its own Notepad in the Start Menu: on first boot the store took
/// `Microsoft.WindowsNotepad` for Notepad++, offered to update it and installed
/// Notepad++ on a machine that never had it.
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '+' | '#')
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| is_name_char(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_generic_word(s: &str) -> bool {
    matches!(
        s,
        "uninstall"
            | "uninstaller"
            | "setup"
            | "installer"
            | "install"
            | "launcher"
            | "manager"
            | "utility"
            | "tool"
            | "tools"
            | "app"
            | "application"
            | "desinstalador"
            | "desinstalar"
            // What a program is, never which one it is. Windows lists its own
            // Terminal under exactly this name, and the store read that as
            // WinSlimTerminal being installed: the card offered to open it and
            // opened Microsoft's, and offered no uninstall because a packaged
            // application it had never installed had nothing to remove.
            | "terminal"
            | "console"
            | "consola"
            | "shell"
            | "editor"
            | "browser"
            | "navegador"
            | "player"
            | "reproductor"
            | "client"
            | "cliente"
    )
}

/// The words of a name, lowercased and stripped of everything that only
/// separates them.
///
/// Only what the text itself separates counts as a break: a space, a dash, a
/// dot. Capitals do not, because a vendor writing `CrystalDiskInfo` as a single
/// word is naming one product, not two.
fn words(value: &str) -> Vec<String> {
    value
        .split(|c: char| !is_name_char(c))
        .filter(|word| !word.is_empty())
        .map(|word| word.to_lowercase())
        .collect()
}

/// Whether `needle` — a name already reduced to letters and digits — covers a
/// run of whole words of `words`.
///
/// `anchored` requires the run to start at the first word, which is what the
/// prefix rule needs. A version number stuck to the end of the last word is
/// allowed to be left over, because `Anaconda3` is still Anaconda; leftover
/// letters are not, because they are the rest of another product's name.
fn covers_whole_words(words: &[String], needle: &str, anchored: bool) -> bool {
    if needle.is_empty() || words.is_empty() {
        return false;
    }
    let last_start = if anchored { 0 } else { words.len() - 1 };
    for start in 0..=last_start {
        let mut joined = String::new();
        for word in &words[start..] {
            joined.push_str(word);
            if joined.len() < needle.len() {
                continue;
            }
            if let Some(rest) = joined.strip_prefix(needle) {
                if rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
            // Anything joined from here on is longer still, so it cannot be
            // the name either.
            break;
        }
    }
    false
}

pub fn names_match(catalog_name: &str, display_name: &str) -> bool {
    let a = norm(catalog_name);
    let b = norm(display_name);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if is_generic_word(&a) || is_generic_word(&b) {
        return false;
    }
    let catalog_words = words(catalog_name);
    let display_words = words(display_name);
    // Permit version/product suffixes, but never match a short name in the
    // middle of another product (for example "Code" inside "OpenCode"), and
    // never part of a word: "Crystal" opens "CrystalDiskInfo" and the two are
    // unrelated programs from unrelated vendors.
    if a.len() >= 4 && covers_whole_words(&display_words, &a, true) {
        return true;
    }
    if a.len().min(b.len()) >= 6
        && (covers_whole_words(&display_words, &a, false)
            || covers_whole_words(&catalog_words, &b, false))
    {
        return true;
    }
    false
}

/// Git for Windows tags its releases `v2.56.0.windows.1`, while its installer,
/// the Windows registry and WinGet call that same release `2.56.0`. A second
/// build on the same Git base is tagged `v2.56.0.windows.2` and installs as
/// `2.56.0.2`. Read literally, the suffix looked like a fourth component, so
/// `2.56.0.windows.1` always beat the installed `2.56.0` and the update never
/// went away after installing it.
fn without_platform_revision(version: &str) -> String {
    match version.split_once(".windows.") {
        Some((base, "1")) => base.to_string(),
        Some((base, revision)) => format!("{base}.{revision}"),
        None => version.to_string(),
    }
}

/// The numbers of a version, in order: `v2.0.1-beta3` is `[2, 0, 1, 3]`.
fn version_numbers(version: &str) -> Vec<u64> {
    version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// A key that orders installed versions the way `is_newer` compares them.
///
/// Trailing zeros are dropped so that `4.0` and `4.0.0` tie, which is what
/// `is_newer` says about them too; a version without numbers ranks lowest.
fn version_rank(version: &str) -> Vec<u64> {
    let mut numbers = version_numbers(&without_platform_revision(&version.trim().to_lowercase()));
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    numbers
}

/// The version an application calls its own, from the one Windows or WinGet
/// report for it.
///
/// Brave registers `159.1.101.63`: the major version of the Chromium it is
/// built on, then its own `1.101.63`, which is what its releases (`v1.101.63`)
/// and its About page call it. Compared as registered, the installed copy was
/// ahead of every release: the store never offered Brave an update, and an
/// update asked for some other way stopped at "ya está en la versión más
/// reciente". `registered_version_prefix` says how many leading numbers to drop.
/// Only for versions read from those sources, once: applied again it would eat
/// into the application's own version. Anything that is not plain dotted
/// numbers, or that would keep fewer than three of them, is left as it is.
pub fn published_version(entry: &Value, reported: &str) -> String {
    let prefix = entry
        .get("registered_version_prefix")
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(0);
    if prefix == 0 {
        return reported.to_string();
    }
    let parts: Vec<&str> = reported.trim().split('.').collect();
    let all_numbers = parts
        .iter()
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    if !all_numbers || parts.len().saturating_sub(prefix) < 3 {
        return reported.to_string();
    }
    parts[prefix..].join(".")
}

/// Compare dotted versions. Returns Some(true) if remote > local.
pub fn is_newer(remote: &str, local: &str) -> Option<bool> {
    let r = remote.trim();
    let l = local.trim();
    if r.is_empty() || l.is_empty() {
        return None;
    }
    let rl = without_platform_revision(&r.to_lowercase());
    let ll = without_platform_revision(&l.to_lowercase());
    if matches!(rl.as_str(), "latest" | "lastest") || matches!(ll.as_str(), "latest" | "lastest") {
        return None;
    }
    if rl == ll {
        return Some(false);
    }

    let rv = version_numbers(&rl);
    let lv = version_numbers(&ll);
    // A tag with no numbers at all ("nightly", "LTS", "stable") carries no
    // ordering information. Reporting "newer" just because the two strings
    // differ invented updates that never existed, so the answer is "unknown"
    // and each caller decides what to do with it.
    if rv.is_empty() || lv.is_empty() {
        return None;
    }
    let n = rv.len().max(lv.len());
    for i in 0..n {
        let a = rv.get(i).copied().unwrap_or(0);
        let b = lv.get(i).copied().unwrap_or(0);
        if a > b {
            return Some(true);
        }
        if a < b {
            return Some(false);
        }
    }
    Some(false)
}

/// Whether the catalog's `version` field is precise enough to be compared with
/// what Windows reports for an installed program.
///
/// Most entries carry a marketing label rather than a release number: `latest`,
/// `LTS`, `nightly`, or a product year such as `2022`. Comparing those against a
/// real version produced nonsense — `2022` parses as a single component and beat
/// Visual Studio's `17.14`, flagging a permanent phantom update. Only a dotted
/// number with at least two components describes an actual release.
fn catalog_version_is_comparable(catalog_version: &str) -> bool {
    let numbers = catalog_version
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .count();
    catalog_version.contains('.') && numbers >= 2
}

/// The version an application installed by the store writes in its own folder
/// (`version_file`, relative to it): JSON with a `version` key or plain text.
///
/// Tor Browser updates itself in place. What the store recorded on installing
/// it goes stale with the first of those updates, and comparing it with the
/// published version would announce an update already applied.
fn version_in_file(install_dir: &Path, entry: &Value) -> Option<String> {
    let relative = entry.get("version_file")?.as_str()?.trim();
    if relative.is_empty() || !Path::new(relative).is_relative() || relative.contains("..") {
        return None;
    }
    let raw = std::fs::read_to_string(install_dir.join(relative)).ok()?;
    let raw = raw.trim_start_matches('\u{feff}');
    let version = match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(fields)) => fields.get("version")?.as_str()?.trim().to_string(),
        _ => raw.trim().to_string(),
    };
    (!version.is_empty() && version.len() <= 64).then_some(version)
}

/// Update flag derived purely from the catalog, used while the authoritative
/// WinGet / GitHub check has not run yet. It stays silent unless the catalog
/// really pins a release number newer than the installed one.
fn catalog_update_available(catalog_version: &str, installed_version: &str) -> bool {
    catalog_version_is_comparable(catalog_version)
        && is_newer(catalog_version, installed_version).unwrap_or(false)
}

#[cfg(windows)]
pub fn scan_installed_programs() -> Vec<SystemApp> {
    use winreg::enums::*;
    use winreg::RegKey;

    let mut out = Vec::new();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut keys = Vec::new();
    for (root, path) in [
        (
            &hklm,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            &hklm,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
        (
            &hkcu,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ] {
        if let Ok(key) = root.open_subkey(path) {
            keys.push(key);
        }
    }

    for key in keys {
        for sub in key.enum_keys().filter_map(|r| r.ok()) {
            let Ok(app_key) = key.open_subkey(&sub) else {
                continue;
            };
            let display_name: String = app_key.get_value("DisplayName").unwrap_or_default();
            if display_name.trim().is_empty() {
                continue;
            }
            let system_component: u32 = app_key.get_value("SystemComponent").unwrap_or(0);
            if system_component == 1 {
                continue;
            }
            let version: String = app_key
                .get_value("DisplayVersion")
                .unwrap_or_else(|_| String::new());
            let install_location: String = app_key
                .get_value("InstallLocation")
                .unwrap_or_else(|_| String::new());
            let publisher: String = app_key
                .get_value("Publisher")
                .unwrap_or_else(|_| String::new());
            let display_icon: String = app_key
                .get_value("DisplayIcon")
                .unwrap_or_else(|_| String::new());
            let stated = |name: &str| -> Option<String> {
                app_key
                    .get_value::<String, _>(name)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            };
            let quiet = stated("QuietUninstallString");
            let plain = stated("UninstallString");
            let chosen = quiet.clone().or_else(|| plain.clone());
            let plain = plain.filter(|full| {
                chosen
                    .as_deref()
                    .is_some_and(|current| is_a_different_operation(current, full))
            });
            out.push(SystemApp {
                display_name,
                version,
                install_location,
                publisher,
                display_icon,
                full_uninstall_string: plain
                    .filter(|value| Some(value.as_str()) != chosen.as_deref()),
                uninstall_string: chosen,
            });
        }
    }
    out
}

#[cfg(not(windows))]
pub fn scan_installed_programs() -> Vec<SystemApp> {
    Vec::new()
}

/// `true` when the entry describes a payload the store unpacks into a folder of
/// its own.
///
/// Such a program cannot be a packaged application: it arrives as an archive
/// with an executable in it, and nothing ever registers it with Windows as a
/// package. So a packaged Start Menu entry is never it, whatever the two are
/// called — which is the guard that would have kept `WinSlimTerminal` away from
/// `Microsoft.WindowsTerminal_8wekyb3d8bbwe!App` without anyone having to
/// anticipate that "Terminal" names a product of Microsoft's too.
fn is_unpackaged_payload(entry: &Value) -> bool {
    let unpacks_its_own = entry
        .get("launch_executable")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let managed_by_winget = entry
        .get("winget_id")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    unpacks_its_own && !managed_by_winget
}

/// How well a registry entry matches one of the catalog names. Higher is better;
/// `None` means the names are unrelated.
fn match_quality(candidate: &str, display_name: &str) -> Option<i32> {
    if !names_match(candidate, display_name) {
        return None;
    }
    let a = norm(candidate);
    let b = norm(display_name);
    Some(if a == b {
        1_000
    } else if b.starts_with(&a) {
        500
    } else {
        100
    })
}

/// `true` when a name the entry declares is *not* its own explains this record
/// at least as well as the entry's own names do.
///
/// Two products of the same vendor installed side by side can name themselves so
/// that the shorter name is a prefix of the longer one: "Antigravity" and
/// "Antigravity IDE" are both Google's, and the IDE's record matched the plain
/// entry just as well as its own — better, in fact, because it is the one that
/// records an install location. The entry that lists its sibling then steps
/// aside from every record the sibling describes at least as well, and keeps
/// only the ones that are unmistakably its own.
fn an_excluded_sibling_explains(
    display_name: &str,
    quality: i32,
    exclude_names: &[String],
) -> bool {
    exclude_names
        .iter()
        .filter_map(|name| match_quality(name, display_name))
        .any(|excluded| excluded >= quality)
}

/// Whether the record is the WebView2 runtime and the entry does not ask for it
/// by name.
///
/// Every copy of Windows 10 and 11 carries the runtime, and its name holds the
/// whole of "Microsoft Edge" in each language it is published in — "Microsoft
/// Edge WebView2 Runtime", "WebView2 Runtime de Microsoft Edge" — so on a system
/// without Edge the store took it for the browser: the card offered to open
/// `msedgewebview2.exe`, the engine other programs draw their windows with, and
/// to uninstall it. Its name changes with the language, which rules out an
/// exclusion list in the catalog; the word WebView does not.
fn is_webview_runtime_of_another_entry(display_name: &str, candidates: &[&str]) -> bool {
    let mentions_webview =
        |name: &str| words(name).iter().any(|word| word.starts_with("webview"));
    mentions_webview(display_name) && !candidates.iter().any(|candidate| mentions_webview(candidate))
}

/// Picks the registry entry that best matches the catalog names.
///
/// Windows routinely registers the same product several times (per-user and
/// per-machine, or with an extra bundled component). Returning the first hit in
/// registry enumeration order made the chosen `UninstallString` depend on
/// arbitrary key ordering, so the best match wins instead, and among equally
/// good matches the one that actually carries an uninstall command.
///
/// After that, the newest version. A new major release can install beside the
/// old one instead of over it: Audacity 4 is an MSI named "Audacity 4.0" in
/// `Program Files\Audacity 4` and leaves the Inno Setup "Audacity 3.7.9" where
/// it was. Both read as "Audacity" equally well, but this MSI did not register a
/// `DisplayIcon`, so the old copy won the tie: the store went on reporting
/// 3.7.9 after a successful update, and offering the same update again.
pub fn match_system_app(
    catalog_name: &str,
    detect_names: &[String],
    exclude_names: &[String],
    system: &[SystemApp],
) -> Option<SystemApp> {
    let mut candidates: Vec<&str> = vec![catalog_name];
    for n in detect_names {
        candidates.push(n.as_str());
    }
    system
        .iter()
        .filter(|app| !is_webview_runtime_of_another_entry(&app.display_name, &candidates))
        .filter_map(|app| {
            candidates
                .iter()
                .filter_map(|candidate| match_quality(candidate, &app.display_name))
                .max()
                .filter(|quality| {
                    !an_excluded_sibling_explains(&app.display_name, *quality, exclude_names)
                })
                .map(|quality| (app, quality))
        })
        .max_by_key(|(app, quality)| {
            (
                *quality,
                i32::from(app.uninstall_string.is_some()),
                version_rank(&app.version),
                i32::from(!app.install_location.trim().is_empty()),
                i32::from(!app.display_icon.trim().is_empty()),
            )
        })
        .map(|(app, _)| app.clone())
}

/// Whether the entry offers anything to open at all.
///
/// `"launchable": false` is for the applications that are really a bundle of
/// others: what the user opens is Word or Excel, never "Microsoft 365".
fn is_launchable(entry: &Value) -> bool {
    entry
        .get("launchable")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// The first of the entry's `known_launch_paths` that is on the disk.
///
/// A plain look rather than a search: Word is Word because `WINWORD.EXE` is
/// where Office puts it. `%VAR%` placeholders are expanded, which per-user
/// installs need (`%LOCALAPPDATA%\Programs\VSCodium\VSCodium.exe`); read as a
/// literal path they never existed and the catalog's answer went unused.
pub fn known_launch_path(entry: &Value) -> Option<PathBuf> {
    entry
        .get("known_launch_paths")?
        .as_array()?
        .iter()
        .filter_map(|item| item.as_str())
        .map(|path| PathBuf::from(crate::residue::expand_environment(path)))
        .find(|path| path.is_file())
}

/// The applications the catalog says come inside `suite_id`.
pub fn components_of<'a>(catalog: &'a [Value], suite_id: &str) -> Vec<&'a Value> {
    catalog
        .iter()
        .filter(|entry| {
            entry.get("source_type").and_then(Value::as_str) == Some("component")
                && entry.get("component_of").and_then(Value::as_str) == Some(suite_id)
        })
        .collect()
}

pub fn detect_names_from_entry(entry: &serde_json::Value) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(arr) = entry.get("detect_names").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                names.push(s.to_string());
            }
        }
    }
    if let Some(s) = entry.get("detect_name").and_then(|v| v.as_str()) {
        names.push(s.to_string());
    }
    names
}

/// The names the entry says belong to a different program, however much they
/// read like its own. See `an_excluded_sibling_explains`.
pub fn detect_exclude_names_from_entry(entry: &serde_json::Value) -> Vec<String> {
    entry
        .get("detect_exclude_names")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::to_string)
        .collect()
}

/// What Velopack itself records about an installation it made.
///
/// Velopack installs per user into `%LOCALAPPDATA%\<id>`, keeps the exact
/// version it put there in `current\sq.version` and removes it with the
/// `Update.exe` beside that folder. Its setup is also meant to register an
/// uninstall entry, but SCSKiller 1.3.0's was seen to stop right after creating
/// its shortcuts and never write one. The Start Menu was then the only trace
/// left: no version, so the store offered 1.3.0 over 1.3.0, and no uninstaller,
/// so removing it would have deleted the folder without running SCSKiller's own
/// cleanup of the game folders. The manifest and `Update.exe` are what Velopack
/// relies on itself, so they answer both questions whatever the registry says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VelopackInstall {
    root: PathBuf,
    version: String,
    main_exe: Option<String>,
}

/// The installation the entry names with `velopack_id`, if it is there.
fn velopack_install(entry: &Value) -> Option<VelopackInstall> {
    let id = entry.get("velopack_id")?.as_str()?.trim();
    // An identifier, never a path: the catalog is editable.
    if id.is_empty() || id.contains(['\\', '/', ':']) || id.starts_with('.') {
        return None;
    }
    velopack_install_at(&dirs::data_local_dir()?.join(id))
}

fn velopack_install_at(root: &Path) -> Option<VelopackInstall> {
    // Uninstalling leaves `Update.exe` behind for a few seconds while it
    // deletes itself, but `current` goes first: no manifest, no installation.
    let manifest = std::fs::read_to_string(root.join("current").join("sq.version")).ok()?;
    if !root.join("Update.exe").is_file() {
        return None;
    }
    Some(VelopackInstall {
        root: root.to_path_buf(),
        version: nuspec_value(&manifest, "version")?,
        main_exe: nuspec_value(&manifest, "mainExe"),
    })
}

/// The text of one element of the NuGet manifest Velopack writes.
fn nuspec_value(manifest: &str, element: &str) -> Option<String> {
    let open = format!("<{element}>");
    let start = manifest.find(&open)? + open.len();
    let end = start + manifest[start..].find(&format!("</{element}>"))?;
    Some(manifest[start..end].trim().to_string()).filter(|value| !value.is_empty())
}

fn velopack_status(entry: &Value, catalog_version: &str, install: VelopackInstall) -> AppStatus {
    // Velopack's own shortcuts open `current\<mainExe>`, so the store does too.
    let executable = install
        .main_exe
        .as_deref()
        .or_else(|| entry.get("launch_executable").and_then(Value::as_str))
        .map(|name| install.root.join("current").join(name))
        .filter(|path| path.is_file());
    let update = catalog_update_available(catalog_version, &install.version);
    let root = install.root.to_string_lossy().to_string();
    AppStatus {
        installed: true,
        version: install.version,
        origin: "system".into(),
        install_path: executable
            .as_ref()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|| root.clone()),
        update_available: update,
        pending_restart: false,
        latest_version: update.then(|| catalog_version.to_string()),
        can_uninstall: true,
        can_launch: executable.is_some(),
        // The same command Velopack registers as `QuietUninstallString`.
        uninstall_command: Some(format!(
            "\"{}\" --uninstall --silent",
            install.root.join("Update.exe").display()
        )),
        uninstall_command_full: None,
        install_location: Some(root),
    }
}

/// The status of every catalog entry.
///
/// Each entry is answered on its own, and on the first scan after the store
/// updates (its launch cache belongs to the previous build) answering one means
/// walking its installation and opening executables, time spent waiting on the
/// disk and the antivirus rather than computing. A few threads take slices of
/// the catalog in turn so those waits overlap. Every slice builds its own
/// indexes, which only memoize, and the slices are merged in catalog order: the
/// map is the one a single pass produces.
pub fn build_statuses(
    catalog: &[serde_json::Value],
    center_installed: &HashMap<String, crate::store::InstalledInfo>,
    system: &[SystemApp],
    start_apps: &[StartApp],
    winget_packages: &str,
) -> HashMap<String, AppStatus> {
    const SLICE: usize = 16;
    let slices = catalog.chunks(SLICE).collect::<Vec<_>>();
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(4)
        .min(slices.len());
    if workers <= 1 {
        return statuses_for(catalog, center_installed, system, start_apps, winget_packages);
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut answered = std::thread::scope(|scope| {
        let handles = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(slice) = slices.get(index) else {
                            break done;
                        };
                        done.push((index, statuses_for(slice, center_installed, system, start_apps, winget_packages)));
                    }
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect::<Vec<_>>()
    });
    answered.sort_by_key(|(index, _)| *index);
    let mut map = HashMap::with_capacity(catalog.len());
    for (_, statuses) in answered {
        map.extend(statuses);
    }
    map
}

/// The single pass `build_statuses` splits, for the probe that compares both on
/// the programs of a real machine.
#[cfg(test)]
pub(crate) fn build_statuses_in_one_pass(
    catalog: &[serde_json::Value],
    center_installed: &HashMap<String, crate::store::InstalledInfo>,
    system: &[SystemApp],
    start_apps: &[StartApp],
    winget_packages: &str,
) -> HashMap<String, AppStatus> {
    statuses_for(catalog, center_installed, system, start_apps, winget_packages)
}

fn statuses_for(
    catalog: &[serde_json::Value],
    center_installed: &HashMap<String, crate::store::InstalledInfo>,
    system: &[SystemApp],
    start_apps: &[StartApp],
    winget_packages: &str,
) -> HashMap<String, AppStatus> {
    let mut map = HashMap::new();
    // Both sources are shared by every catalog entry. Building their cheap
    // indexes once avoids reparsing WinGet output and, more importantly,
    // avoids probing every Start Menu path for every application.
    let mut start_app_index = StartAppIndex::new(start_apps);
    let winget_index = WingetPackageIndex::new(winget_packages);

    for entry in catalog {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or(id);
        let catalog_version = entry
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("latest");
        let detect_names = detect_names_from_entry(entry);
        let exclude_names = detect_exclude_names_from_entry(entry);
        // Un componente no se instala ni se desinstala por su cuenta: llega con
        // otra aplicación — Word con Microsoft 365 — y lo único que se puede
        // hacer con él es abrirlo, cuando su ejecutable está donde debe.
        if entry.get("source_type").and_then(Value::as_str) == Some("component") {
            let executable = known_launch_path(entry);
            let installed = executable.is_some();
            map.insert(
                id.to_string(),
                AppStatus {
                    installed,
                    version: catalog_version.to_string(),
                    origin: if installed { "system" } else { "none" }.into(),
                    install_path: executable
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    update_available: false,
                    pending_restart: false,
                    latest_version: None,
                    can_uninstall: false,
                    can_launch: installed,
                    uninstall_command: None,
                    uninstall_command_full: None,
                    install_location: None,
                },
            );
            continue;
        }
        // Una aplicación web no deja nada en el registro ni en el menú Inicio de
        // Windows salvo el acceso directo que escribió la tienda: ese archivo es
        // la instalación entera, y su presencia es la única respuesta honesta.
        if entry.get("source_type").and_then(Value::as_str) == Some("webapp") {
            let shortcut = crate::webapp::shortcut_of(entry);
            let installed = shortcut.is_some();
            map.insert(
                id.to_string(),
                AppStatus {
                    installed,
                    version: catalog_version.to_string(),
                    origin: if installed { "center" } else { "none" }.into(),
                    install_path: shortcut
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    update_available: false,
                    pending_restart: false,
                    latest_version: None,
                    can_uninstall: installed,
                    can_launch: installed,
                    uninstall_command: None,
                    uninstall_command_full: None,
                    install_location: None,
                },
            );
            continue;
        }
        if let Some(info) = center_installed.get(id) {
            let install_path = PathBuf::from(&info.install_path);
            if !info.install_path.is_empty() && install_path.exists() {
                let resolved_launch = info
                    .launch_path
                    .as_deref()
                    .map(PathBuf::from)
                    .filter(|path| path.is_file())
                    .and_then(|path| crate::installer::prefer_x64_executable(&path))
                    .or_else(|| crate::installer::resolve_launchable_path(&install_path, None));
                let version = version_in_file(&install_path, entry)
                    .unwrap_or_else(|| info.version.clone());
                let update = catalog_update_available(catalog_version, &version);
                map.insert(
                    id.to_string(),
                    AppStatus {
                        installed: true,
                        version,
                        origin: "center".into(),
                        install_path: info.install_path.clone(),
                        update_available: update,
                        pending_restart: false,
                        latest_version: if update {
                            Some(catalog_version.to_string())
                        } else {
                            None
                        },
                        can_uninstall: true,
                        can_launch: resolved_launch.is_some(),
                        uninstall_command: None,
                        uninstall_command_full: None,
                        install_location: Some(info.install_path.clone()),
                    },
                );
                continue;
            }
        }

        // Ahead of the registry: Velopack's manifest is the version that is on
        // disk, and its uninstall entry may be missing altogether.
        if let Some(install) = velopack_install(entry) {
            map.insert(id.to_string(), velopack_status(entry, catalog_version, install));
            continue;
        }

        if let Some(sys) = match_system_app(name, &detect_names, &exclude_names, system) {
            let ver = if sys.version.is_empty() {
                catalog_version.to_string()
            } else {
                published_version(entry, &sys.version)
            };
            let update = catalog_update_available(catalog_version, &ver);
            let launchable = is_launchable(entry);
            let launch_path = if !launchable {
                // A suite is never opened itself. Keep its recorded root as the
                // cleanup target, but skip recursive executable resolution,
                // indexed searches and Start Menu probing entirely.
                sys.install_location.trim().to_string()
            } else {
                let preferred_executable = entry
                    .get("launch_executable")
                    .and_then(|value| value.as_str());
                let known_path =
                    known_launch_path(entry).map(|path| path.to_string_lossy().to_string());
                let resolved = known_path.unwrap_or_else(|| {
                    system_launch_candidates(&sys)
                        .into_iter()
                        .find_map(|path| {
                            crate::installer::resolve_launchable_path(&path, preferred_executable)
                        })
                        .or_else(|| {
                            crate::residue::find_indexed_executable(
                                &crate::residue::AppIdentity::from_catalog(entry, None),
                            )
                        })
                        .or_else(|| {
                            let mut folder_names = vec![name.to_string()];
                            folder_names.extend(detect_names.iter().cloned());
                            program_folder_named_after(&folder_names).and_then(|folder| {
                                crate::installer::resolve_launchable_path(
                                    &folder,
                                    preferred_executable,
                                )
                            })
                        })
                        .map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_default()
                });
                // An installer can register a program without a usable location;
                // the Start Menu then provides its launch target.
                if resolved.is_empty() {
                    start_menu_launch_path_indexed(entry, name, &mut start_app_index)
                } else {
                    resolved
                }
            };
            map.insert(
                id.to_string(),
                AppStatus {
                    installed: true,
                    version: ver,
                    origin: "system".into(),
                    install_path: launch_path.clone(),
                    update_available: update,
                    pending_restart: false,
                    latest_version: if update {
                        Some(catalog_version.to_string())
                    } else {
                        None
                    },
                    // Offering "uninstall" for an entry that has neither a
                    // registered uninstaller nor a WinGet package would leave
                    // deleting the folder as the only option, which is not a
                    // safe thing to do behind the user's back.
                    can_uninstall: sys.uninstall_string.is_some()
                        || entry
                            .get("winget_id")
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.trim().is_empty()),
                    // Una suite no se abre: se abren los programas que trae, y
                    // el catálogo los lista aparte. Microsoft 365 registra como
                    // icono su servicio de actualización, así que "Abrir" no
                    // llevaba a ninguna parte visible.
                    can_launch: !launch_path.is_empty() && launchable,
                    uninstall_command: sys
                        .uninstall_string
                        .as_deref()
                        .map(|command| with_catalog_uninstall_args(command, entry)),
                    uninstall_command_full: sys.full_uninstall_string.clone(),
                    install_location: Some(sys.install_location.trim().to_string())
                        .filter(|location| !location.is_empty()),
                },
            );
        } else if let Some(status) = crate::choco::portable_status(entry) {
            // Chocolatey conoce la versión y el ejecutable de sus portables,
            // aunque Windows no publique ninguna entrada para ellos.
            map.insert(id.to_string(), status);
        } else if let Some(matched_index) = start_app_index.matching_index(entry, name) {
            let start_app = &start_apps[matched_index];
            let launch_target = start_app_index
                .launch_target(matched_index)
                .unwrap_or_default();
            map.insert(
                id.to_string(),
                AppStatus {
                    installed: true,
                    version: catalog_version.to_string(),
                    origin: "system".into(),
                    install_path: launch_target,
                    update_available: false,
                    pending_restart: false,
                    latest_version: None,
                    // A desktop program listed in the Start Menu is held there by
                    // a shortcut and its own folder, both of which the store can
                    // remove. Refusing used to leave the only visible trace of a
                    // half-finished uninstall with no way to clear it, and sent
                    // the user to a Control Panel entry that no longer existed.
                    can_uninstall: !is_packaged_start_app(&start_app.app_id)
                        || entry
                            .get("winget_id")
                            .and_then(|value| value.as_str())
                            .is_some(),
                    can_launch: true,
                    uninstall_command: None,
                    uninstall_command_full: None,
                    install_location: None,
                },
            );
        } else if let Some(version) = winget_index.installed_version(entry) {
            // WinGet knowing the package is proof that it is installed, not a
            // hint of where. The Start Menu is asked for the path rather than
            // leaving the application listed with no way to open it.
            let launch_path = start_menu_launch_path_indexed(entry, name, &mut start_app_index);
            map.insert(
                id.to_string(),
                AppStatus {
                    installed: true,
                    version: published_version(entry, &version),
                    origin: "system".into(),
                    install_path: launch_path.clone(),
                    update_available: false,
                    pending_restart: false,
                    latest_version: None,
                    can_uninstall: true,
                    can_launch: !launch_path.is_empty(),
                    uninstall_command: None,
                    uninstall_command_full: None,
                    install_location: None,
                },
            );
        } else {
            map.insert(
                id.to_string(),
                AppStatus {
                    installed: false,
                    version: catalog_version.to_string(),
                    origin: "none".into(),
                    install_path: String::new(),
                    update_available: false,
                    pending_restart: false,
                    latest_version: None,
                    can_uninstall: false,
                    can_launch: false,
                    uninstall_command: None,
                    uninstall_command_full: None,
                    install_location: None,
                },
            );
        }
    }

    map
}

struct WingetPackageIndex {
    versions: HashMap<String, String>,
}

impl WingetPackageIndex {
    fn new(output: &str) -> Self {
        let mut versions = HashMap::new();
        for line in output.lines() {
            let columns = line.split_whitespace().collect::<Vec<_>>();
            // Package identifiers are the only stable column in WinGet's
            // human-readable table. Record every token together with the token
            // following it; catalog lookups then select only known identifiers.
            for (index, column) in columns.iter().enumerate() {
                versions
                    .entry(column.to_ascii_lowercase())
                    .or_insert_with(|| {
                        columns
                            .get(index + 1)
                            .copied()
                            .unwrap_or("latest")
                            .to_string()
                    });
            }
        }
        Self { versions }
    }

    fn installed_version(&self, entry: &serde_json::Value) -> Option<String> {
        let package_id = entry.get("winget_id").and_then(Value::as_str)?;
        self.versions.get(&package_id.to_ascii_lowercase()).cloned()
    }
}

#[cfg(test)]
fn installed_winget_version(entry: &serde_json::Value, output: &str) -> Option<String> {
    WingetPackageIndex::new(output).installed_version(entry)
}

/// The Start Menu lists entries whose identifier is a plain path, and it keeps
/// listing them after the file is gone — several of this machine's entries point
/// into the recycle bin. Such an entry describes something Windows can no longer
/// open, so it cannot be evidence that a program is installed.
/// `true` when the Start Menu entry belongs to a packaged application, which
/// only Windows can remove.
///
/// Those are identified by an AUMID — `Package_publisher!App`, or a bare
/// identifier such as `com.electron.notion`. An ordinary desktop program is
/// listed under the path of its executable instead, either absolute or relative
/// to a known folder (`{6D809377-…}\vendor\app.exe`), so what keeps it in the
/// Start Menu is a shortcut: a leftover the store can clean up like any other.
pub fn is_packaged_start_app(app_id: &str) -> bool {
    let trimmed = app_id.trim();
    let desktop_entry = (trimmed.starts_with('{') || std::path::Path::new(trimmed).is_absolute())
        && trimmed.to_ascii_lowercase().ends_with(".exe");
    !desktop_entry
}

/// The folder a program of this name would have where programs are kept.
///
/// Some installers record that the application is here without saying where:
/// 7-Zip's MSI leaves both InstallLocation and DisplayIcon empty. Its Start Menu
/// entry does know the path, but Windows rebuilds that index on its own
/// schedule and took over a minute to list it, so a program that had just been
/// installed sat there with no way to open it. Meanwhile its folder was in
/// Program Files under its own name, which is where an installer puts one.
///
/// The name is joined rather than searched for: an exact folder is the
/// application's, whereas anything looser starts guessing.
fn program_folder_named_after(names: &[String]) -> Option<PathBuf> {
    let mut roots = Vec::new();
    for variable in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(value) = std::env::var(variable) {
            roots.push(PathBuf::from(value));
        }
    }
    if let Ok(value) = std::env::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(value).join("Programs"));
    }
    roots.iter().find_map(|root| {
        names
            .iter()
            .map(|name| root.join(name.trim()))
            .find(|candidate| candidate.is_dir())
    })
}

/// The folder a KNOWNFOLDERID stands for, as Windows writes it in a Start Menu
/// AppID.
///
/// `Get-StartApps` reports an ordinary program as `{GUID}\vendor\app.exe`, where
/// the GUID names the root the rest of the path hangs from. Only the roots an
/// installer can actually target are translated; anything else is left for
/// Explorer to open by identifier.
fn known_folder(guid: &str) -> Option<PathBuf> {
    let from_env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
    };
    match guid.trim().to_ascii_uppercase().as_str() {
        // FOLDERID_ProgramFiles — the 64-bit one on 64-bit Windows, which is
        // what %ProgramW6432% names from a process of either width.
        "6D809377-6AF0-444B-8957-A3773F02200E" => {
            from_env("ProgramW6432").or_else(|| from_env("ProgramFiles"))
        }
        "7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E" => from_env("ProgramFiles(x86)"),
        "F7F1ED05-9F6D-47A2-AAAE-29D317C6F066" => from_env("CommonProgramW6432"),
        "1AC14E77-02E7-4E5D-B744-2EB1AE5198B7" => {
            from_env("SystemRoot").map(|root| root.join("System32"))
        }
        "D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27" => {
            from_env("SystemRoot").map(|root| root.join("SysWOW64"))
        }
        "F38BF404-1D43-42F2-9305-67DE0B28FC23" => from_env("SystemRoot"),
        "F1B32785-6FBA-4FCF-9D55-7B8E7F157091" => from_env("LOCALAPPDATA"),
        "3EB685DB-65F9-4CF6-A03A-E3EF65729F3D" => from_env("APPDATA"),
        "62AB5D82-FDC1-4DC3-A9DD-070D1D495D97" => from_env("ProgramData"),
        "5E6C858F-0E22-4760-9AFE-EA3317B67173" => from_env("USERPROFILE"),
        _ => None,
    }
}

/// The path a Start Menu AppID names, when it names one at all.
///
/// `None` covers the identifiers that are not paths: the AUMID of a packaged
/// application, the web address behind an "About …" entry, and a known folder
/// this build does not translate.
fn start_app_path(app_id: &str) -> Option<PathBuf> {
    let trimmed = app_id.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return None;
    }
    let direct = PathBuf::from(trimmed);
    if direct.is_absolute() {
        return Some(direct);
    }
    let (guid, relative) = trimmed.strip_prefix('{')?.split_once('}')?;
    Some(known_folder(guid)?.join(relative.trim_start_matches('\\')))
}

/// The executable behind a Start Menu entry, if it is there.
#[cfg(test)]
fn start_app_executable(app_id: &str) -> Option<PathBuf> {
    start_app_path(app_id).filter(|path| path.is_file())
}

/// How a Start Menu entry is opened: its own executable when Windows named one,
/// and otherwise the identifier, left for Explorer to resolve.
///
/// Prefixing `shell:AppsFolder\` unconditionally produced targets such as
/// `shell:AppsFolder\C:\Modding\MO2\ModOrganizer.exe` for every program listed
/// by path, which names nothing: Explorer cannot open it and the store could not
/// recognise it as a folder either, so uninstalling never found the application
/// it had just been pointed at.
#[cfg(test)]
fn start_app_launch_target(start_app: &StartApp) -> String {
    match start_app_executable(&start_app.app_id) {
        Some(executable) => executable.to_string_lossy().to_string(),
        None => format!(r"shell:AppsFolder\{}", start_app.app_id),
    }
}

/// Per-scan view of the Start Menu.
///
/// Names are indexed eagerly because they live in memory and are cheap. Paths
/// are deliberately resolved lazily, after a name has matched, and their result
/// is cached. On a normal catalog this turns tens of thousands of `is_file`
/// calls (including calls to disconnected drives) into one call for the handful
/// of Start Menu entries that can actually belong to a catalog application.
struct StartAppIndex<'a> {
    apps: &'a [StartApp],
    exact_names: HashMap<String, Vec<usize>>,
    /// `None` means not inspected; `Some(None)` means stale/unusable; the inner
    /// string is the already resolved launch target.
    launch_targets: Vec<Option<Option<String>>>,
}

impl<'a> StartAppIndex<'a> {
    fn new(apps: &'a [StartApp]) -> Self {
        let mut exact_names: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, app) in apps.iter().enumerate() {
            exact_names.entry(norm(&app.name)).or_default().push(index);
        }
        Self {
            apps,
            exact_names,
            launch_targets: vec![None; apps.len()],
        }
    }

    fn resolve_launch_target(app: &StartApp) -> Option<String> {
        let trimmed = app.app_id.trim();
        // Vendor web links are often published beside the real program. They
        // cannot prove installation and `shell:AppsFolder` cannot open them.
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return None;
        }
        match start_app_path(trimmed) {
            // A shortcut to a setup proves only that the setup is on the disk.
            // One the user made to `NVCleanstall_NVIDIA_…_Setup.exe`, the driver
            // package NVCleanstall builds, passed for NVCleanstall itself.
            Some(path) if is_setup_program(&path) => None,
            Some(path) if path.is_file() => Some(path.to_string_lossy().to_string()),
            Some(_) => None,
            // A packaged identifier has no filesystem representation; Windows
            // resolves it through AppsFolder just as before.
            None => Some(format!(r"shell:AppsFolder\{}", app.app_id)),
        }
    }

    fn launch_target(&mut self, index: usize) -> Option<String> {
        if self.launch_targets[index].is_none() {
            self.launch_targets[index] = Some(Self::resolve_launch_target(&self.apps[index]));
        }
        self.launch_targets[index].clone().flatten()
    }

    fn is_real(&mut self, index: usize) -> bool {
        self.launch_target(index).is_some()
    }

    fn matching_index(&mut self, entry: &Value, catalog_name: &str) -> Option<usize> {
        let explicit = entry
            .get("start_app_names")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        if !explicit.is_empty() {
            // Preserve the original Start Menu order even when several aliases
            // name the same program.
            let mut indexes = explicit
                .iter()
                .filter_map(|candidate| self.exact_names.get(&norm(candidate)))
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            indexes.sort_unstable();
            indexes.dedup();
            return indexes.into_iter().find(|index| self.is_real(*index));
        }

        let mut candidates = vec![catalog_name.to_string()];
        candidates.extend(detect_names_from_entry(entry));
        let exclude_names = detect_exclude_names_from_entry(entry);
        let never_packaged = is_unpackaged_payload(entry);
        // Read out of the shared slice so that naming a candidate holds no
        // borrow of the index itself, which `is_real` needs mutably.
        let apps = self.apps;
        (0..apps.len()).find(|&index| {
            // The ordering here is intentional: a path can be slow or can wake
            // a disconnected drive. It is inspected only after the in-memory
            // name comparison says this entry is a real candidate.
            // Settled before any name is compared: this one cannot be the
            // entry no matter how well the two read together.
            if never_packaged && crate::msix::is_packaged(&apps[index].app_id) {
                return false;
            }
            let listed = apps[index].name.as_str();
            candidates
                .iter()
                .filter_map(|candidate| match_quality(candidate, listed))
                .max()
                .is_some_and(|quality| {
                    !an_excluded_sibling_explains(listed, quality, &exclude_names)
                })
                && self.is_real(index)
        })
    }
}

/// Where the Start Menu says an application can be opened, for the entries whose
/// proof of being installed carries no usable path of its own.
fn start_menu_launch_path_indexed(
    entry: &Value,
    catalog_name: &str,
    start_apps: &mut StartAppIndex<'_>,
) -> String {
    start_apps
        .matching_index(entry, catalog_name)
        .and_then(|index| start_apps.launch_target(index))
        .unwrap_or_default()
}

#[cfg(test)]
fn match_start_app<'a>(
    entry: &serde_json::Value,
    catalog_name: &str,
    start_apps: &'a [StartApp],
) -> Option<&'a StartApp> {
    let mut index = StartAppIndex::new(start_apps);
    index
        .matching_index(entry, catalog_name)
        .map(|matched| &start_apps[matched])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_self_updating_app_reports_the_version_its_own_folder_states() {
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-version-file-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Browser")).unwrap();
        std::fs::write(
            root.join("Browser").join("tbb_version.json"),
            r#"{"version":"16.0.1","architecture":"windows-x86_64","channel":"release"}"#,
        )
        .unwrap();
        std::fs::write(root.join("VERSION"), "\u{feff}2.4.0\r\n").unwrap();
        let tor = serde_json::json!({ "version_file": r"Browser\tbb_version.json" });
        assert_eq!(version_in_file(&root, &tor).as_deref(), Some("16.0.1"));
        let plain = serde_json::json!({ "version_file": "VERSION" });
        assert_eq!(version_in_file(&root, &plain).as_deref(), Some("2.4.0"));
        // Sin campo, sin archivo o fuera de la carpeta: manda lo registrado.
        assert_eq!(version_in_file(&root, &serde_json::json!({})), None);
        let missing = serde_json::json!({ "version_file": "nada.json" });
        assert_eq!(version_in_file(&root, &missing), None);
        let outside = serde_json::json!({ "version_file": r"..\VERSION" });
        assert_eq!(version_in_file(&root.join("Browser"), &outside), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn version_compare() {
        assert_eq!(is_newer("2.0", "1.9"), Some(true));
        assert_eq!(is_newer("1.0", "1.0.0"), Some(false));
        assert_eq!(is_newer("24.08", "24.07"), Some(true));
        assert_eq!(is_newer("latest", "1.0"), None);
    }

    #[test]
    fn a_velopack_install_answers_from_its_own_manifest() {
        let root = std::env::temp_dir().join(format!("winslim-velopack-{}", std::process::id()));
        let current = root.join("current");
        std::fs::create_dir_all(&current).unwrap();
        assert_eq!(velopack_install_at(&root), None);
        std::fs::write(
            current.join("sq.version"),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<package><metadata>\n<id>SCSKiller.App</id>\n\
             <version>1.3.0</version>\n<mainExe>SCSKiller.exe</mainExe>\n</metadata></package>",
        )
        .unwrap();
        // A manifest without the updater beside it is not something Velopack
        // could update or remove.
        assert_eq!(velopack_install_at(&root), None);
        std::fs::write(root.join("Update.exe"), b"").unwrap();
        std::fs::write(current.join("SCSKiller.exe"), b"").unwrap();

        let install = velopack_install_at(&root).expect("instalación Velopack completa");
        assert_eq!(install.version, "1.3.0");
        let status = velopack_status(&serde_json::json!({ "id": "scskiller" }), "latest", install);
        assert!(status.installed && status.can_uninstall && status.can_launch);
        assert_eq!(status.version, "1.3.0");
        assert!(!status.update_available);
        assert_eq!(
            status.install_path,
            current.join("SCSKiller.exe").to_string_lossy()
        );
        assert_eq!(
            status.uninstall_command,
            Some(format!(
                "\"{}\" --uninstall --silent",
                root.join("Update.exe").display()
            ))
        );
        assert_eq!(
            status.install_location.as_deref(),
            Some(root.to_string_lossy().as_ref())
        );

        // Uninstalling removes `current` first and leaves Update.exe deleting
        // itself for a few seconds: that is no longer an installation.
        std::fs::remove_dir_all(&current).unwrap();
        assert_eq!(velopack_install_at(&root), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_velopack_id_is_never_read_as_a_path() {
        for id in ["", " ", r"..\Windows", r"C:\Windows", "a/b", ".hidden"] {
            assert_eq!(
                velopack_install(&serde_json::json!({ "velopack_id": id })),
                None,
                "{id}"
            );
        }
    }

    #[test]
    fn a_git_for_windows_tag_matches_the_version_its_installer_registers() {
        // v2.56.0.windows.1 is what Windows registers as 2.56.0.
        assert_eq!(is_newer("v2.56.0.windows.1", "2.56.0"), Some(false));
        assert_eq!(is_newer("v2.57.0.windows.1", "2.56.0"), Some(true));
        // A second build on the same base installs as 2.56.0.2.
        assert_eq!(is_newer("v2.56.0.windows.2", "2.56.0"), Some(true));
        assert_eq!(is_newer("v2.56.0.windows.2", "2.56.0.2"), Some(false));
        assert_eq!(is_newer("v2.56.0.windows.1", "2.56.0.2"), Some(false));
    }

    #[test]
    fn a_category_word_never_names_a_product() {
        // Windows lists its own Terminal as, simply, "Terminal". The store read
        // that as WinSlimTerminal: the card said "Ya instalado", "Abrir" opened
        // Microsoft's terminal on a bare PowerShell, and "Desinstalar" refused
        // because a packaged application nobody had installed had nothing to
        // remove.
        assert!(!names_match("WinSlim Terminal", "Terminal"));
        assert!(!names_match("WinSlimTerminal", "Terminal"));
        // The product itself still answers to its own name.
        assert!(names_match("WinSlimTerminal", "WinSlimTerminal"));
        assert!(names_match("WinSlim Terminal", "WinSlimTerminal"));
        // And a name that happens to be the category word exactly is still
        // itself: this rule is about one name explaining another, not about
        // banning the word.
        assert!(names_match("Terminal", "Terminal"));
    }

    #[test]
    fn a_trailing_brand_still_explains_the_whole_name() {
        // The suffix rule is why these are found at all, and the fix above must
        // not take them with it: a brand is not a category word.
        assert!(names_match("Google Chrome", "Chrome"));
        assert!(names_match("Mozilla Firefox", "Firefox"));
        assert!(names_match("Microsoft Visual Studio Code", "Visual Studio Code"));
    }

    #[test]
    fn an_unpacked_payload_is_never_a_packaged_application() {
        // WinSlimTerminal is a plain Win32 program with a known executable, so
        // nothing ever registers it with Windows as a package: a packaged Start
        // Menu entry cannot be it, whatever the two are called.
        let terminal = serde_json::json!({
            "launch_executable": "wterminal.exe",
            "detect_names": ["WinSlimTerminal", "WinSlim Terminal"]
        });
        assert!(is_unpackaged_payload(&terminal));
        // An application WinGet installs may perfectly well be packaged —
        // Anthropic's Claude is — and must stay detectable through its package.
        let claude = serde_json::json!({ "winget_id": "Anthropic.Claude" });
        assert!(!is_unpackaged_payload(&claude));
        // Both declared: WinGet owns it, so the package is fair game.
        let both = serde_json::json!({
            "launch_executable": "app.exe",
            "winget_id": "Vendor.App"
        });
        assert!(!is_unpackaged_payload(&both));
    }

    #[test]
    fn the_terminal_does_not_match_the_one_windows_ships() {
        let entry = serde_json::json!({
            "launch_executable": "wterminal.exe",
            "detect_names": ["WinSlimTerminal", "WinSlim Terminal", "WTerminal"]
        });
        let apps = vec![StartApp {
            name: "Terminal".into(),
            app_id: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
        }];
        assert!(match_start_app(&entry, "WinSlimTerminal", &apps).is_none());
        // Its setup registers it as «WTerminal»; neither Microsoft's name for
        // its own terminal nor the bare word may pass for it.
        assert!(names_match("WTerminal", "WTerminal"));
        assert!(!names_match("WTerminal", "Windows Terminal"));
        assert!(!names_match("WTerminal", "Terminal"));
    }

    #[test]
    fn a_tauri_uninstaller_gets_the_silent_switch_its_card_declares() {
        // Tauri's NSIS template registers only `UninstallString`; run as is, it
        // opens the uninstaller's wizard.
        let terminal = serde_json::json!({ "uninstall_args": ["/S"] });
        let registered = r#""C:\Program Files\WTerminal\uninstall.exe""#;
        assert_eq!(
            with_catalog_uninstall_args(registered, &terminal),
            r#""C:\Program Files\WTerminal\uninstall.exe" /S"#
        );
        // A command that already carries the switch is left as Windows has it.
        let quiet = r#""C:\Program Files\WTerminal\uninstall.exe" /s"#;
        assert_eq!(with_catalog_uninstall_args(quiet, &terminal), quiet);
        // Written as text, the same as `installer_args`.
        let as_text = serde_json::json!({ "uninstall_args": "/S /NORESTART" });
        assert_eq!(
            with_catalog_uninstall_args(registered, &as_text),
            r#""C:\Program Files\WTerminal\uninstall.exe" /S /NORESTART"#
        );
        // Cards without the field keep the registered command untouched.
        assert_eq!(
            with_catalog_uninstall_args(registered, &serde_json::json!({})),
            registered
        );
    }

    #[test]
    fn notepad_plus_plus_is_not_the_notepad_windows_ships() {
        // En el primer arranque, con Windows aún en inglés, el menú Inicio llama
        // «Notepad» al Bloc de notas: la tienda lo daba por Notepad++, ofrecía
        // actualizarlo e instalaba Notepad++ en un equipo que no lo tenía.
        assert!(!names_match("Notepad++", "Notepad"));
        assert!(!names_match("Notepad++", "Windows Notepad"));
        assert!(!names_match("C#", "C"));
        let entry = serde_json::json!({ "winget_id": "Notepad++.Notepad++" });
        let apps = vec![StartApp {
            name: "Notepad".into(),
            app_id: "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into(),
        }];
        assert!(match_start_app(&entry, "Notepad++", &apps).is_none());
        // El de verdad se sigue reconociendo, en el registro y en el menú Inicio.
        assert!(names_match("Notepad++", "Notepad++ (64-bit x64)"));
        assert!(names_match("Notepad++", "Notepad++"));
    }

    #[test]
    fn name_match_steam() {
        assert!(names_match("Steam", "Steam"));
        assert!(names_match("Discord", "Discord"));
        assert!(names_match("7-Zip", "7-Zip 24.08 (x64)"));
        assert!(!names_match("Code", "OpenCode"));
        assert!(!names_match("Visual Studio Code", "OpenCode"));
    }

    #[cfg(windows)]
    #[test]
    fn a_suite_is_not_opened_and_the_programs_it_brings_are_not_uninstalled() {
        // La forma de Microsoft 365: lo que se abre es Word, no la suite, y lo
        // que se desinstala es la suite, no Word.
        let system_root = std::env::var("SystemRoot").unwrap();
        let programa = format!(r"{system_root}\System32\cmd.exe");
        let suite = serde_json::json!({
            "id": "suite", "name": "Suite Ejemplo", "launchable": false
        });
        let componente = serde_json::json!({
            "id": "programa", "name": "Programa", "source_type": "component",
            "component_of": "suite",
            "known_launch_paths": [programa, r"C:\no\existe\jamas.exe"]
        });
        let system = vec![SystemApp {
            display_name: "Suite Ejemplo".into(),
            version: "1.0".into(),
            install_location: system_root.clone(),
            publisher: "Ejemplo".into(),
            display_icon: programa.clone(),
            uninstall_string: Some(r"C:\Ejemplo\unins000.exe".into()),
            full_uninstall_string: None,
        }];

        let entradas = vec![suite, componente];
        let statuses = build_statuses(&entradas, &HashMap::new(), &system, &[], "");

        let suite = &statuses["suite"];
        assert!(suite.installed, "la suite se detecta como instalada");
        assert!(suite.can_uninstall, "y se puede desinstalar");
        assert!(!suite.can_launch, "pero no se abre");

        let componente = &statuses["programa"];
        assert!(componente.installed);
        assert!(componente.can_launch, "el programa sí se abre");
        assert!(
            !componente.can_uninstall,
            "y no se desinstala por su cuenta"
        );
        assert!(componente
            .install_path
            .to_lowercase()
            .ends_with(r"\cmd.exe"));

        // La suite conoce los suyos, que es lo que usa el escritorio.
        assert_eq!(components_of(&entradas, "suite").len(), 1);

        // Un programa cuyo ejecutable no está no cuenta como instalado, así que
        // la tienda no lo muestra.
        let ausente = serde_json::json!({
            "id": "ausente", "name": "Ausente", "source_type": "component",
            "component_of": "suite", "known_launch_paths": [r"C:\no\existe\jamas.exe"]
        });
        let statuses = build_statuses(&[ausente], &HashMap::new(), &[], &[], "");
        assert!(!statuses["ausente"].installed);
        assert!(!statuses["ausente"].can_launch);
    }

    #[test]
    fn a_name_that_only_opens_another_is_a_different_program() {
        // Instalar CrystalDiskInfo daba por instalado el lenguaje Crystal, con
        // la versión del otro y abriendo su ejecutable al pulsar «Abrir».
        assert!(!names_match("Crystal", "CrystalDiskInfo 9.9.2"));
        assert!(!names_match("Crystal", "CrystalDiskInfo"));
        assert!(names_match("CrystalDiskInfo", "CrystalDiskInfo 9.9.2"));
        assert!(!names_match("Rust", "Rustdesk"));
        // Lo que sí es el mismo programa sigue reconociéndose: sufijos de
        // versión y de edición, un número pegado al nombre, y el nombre del
        // fabricante por delante.
        assert!(names_match("7-Zip", "7-Zip 24.08 (x64)"));
        assert!(names_match("Anaconda", "Anaconda3 2024.02"));
        assert!(names_match("Epic Games", "Epic Games Launcher"));
        assert!(names_match(
            "Visual Studio Code",
            "Microsoft Visual Studio Code"
        ));
    }

    #[test]
    fn a_neighbouring_product_does_not_become_the_installed_one() {
        // Las dos pruebas de la tienda: la entrada del registro y la del menú
        // Inicio que CrystalDiskInfo deja, ninguna de las cuales es Crystal.
        let entry = serde_json::json!({
            "id": "crystal",
            "name": "Crystal",
            "detect_names": ["Crystal"],
            "winget_id": "CrystalLang.Crystal"
        });
        let system = vec![SystemApp {
            display_name: "CrystalDiskInfo 9.9.2".into(),
            version: "9.9.2".into(),
            install_location: r"C:\Program Files\CrystalDiskInfo\".into(),
            publisher: "Crystal Dew World".into(),
            display_icon: r"C:\Program Files\CrystalDiskInfo\DiskInfo64.exe".into(),
            uninstall_string: Some(r#""C:\Program Files\CrystalDiskInfo\unins000.exe""#.into()),
            full_uninstall_string: None,
        }];
        let start_apps = vec![StartApp {
            name: "CrystalDiskInfo".into(),
            app_id: r"{6D809377-6AF0-444B-8957-A3773F02200E}\CrystalDiskInfo\DiskInfo64.exe".into(),
        }];

        assert!(match_system_app("Crystal", &["Crystal".to_string()], &[], &system).is_none());
        assert!(match_start_app(&entry, "Crystal", &start_apps).is_none());

        let statuses = build_statuses(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &system,
            &start_apps,
            "CrystalDiskInfo  CrystalDewWorld.CrystalDiskInfo  9.9.2  winget",
        );
        let status = &statuses["crystal"];
        assert!(!status.installed);
        assert!(!status.can_launch);
        assert!(status.install_path.is_empty());
    }

    #[test]
    fn display_icon_parser_keeps_paths_with_spaces() {
        let missing = executable_from_display_icon(
            r#""C:\WinSlimCenter Missing Test Path\Example App\missing.exe",0"#,
        );
        // The parser must reject missing files, but it must not panic or mistake
        // the icon index for part of the path.
        assert!(missing.is_none());
    }

    #[test]
    fn a_tag_without_numbers_cannot_be_ordered() {
        // "Node.js LTS" against the installed 24.19.0 used to answer "newer",
        // which lit up the Updates badge for an app that had nothing pending.
        assert_eq!(is_newer("LTS", "24.19.0"), None);
        assert_eq!(is_newer("nightly", "1.2.3"), None);
    }

    #[test]
    fn only_a_real_release_number_drives_the_catalog_update_flag() {
        // Product years and marketing labels describe an edition, not a release.
        assert!(!catalog_update_available("2022", "17.14.0"));
        assert!(!catalog_update_available("LTS", "24.19.0"));
        assert!(!catalog_update_available("latest", "1.0.0"));
        assert!(!catalog_update_available("nightly", "0.9"));
        // A pinned release number is still honoured in both directions.
        assert!(catalog_update_available("2.1.0", "2.0.9"));
        assert!(!catalog_update_available("2.1.0", "2.1.0"));
        assert!(!catalog_update_available("2.1.0", "3.0.0"));
    }

    #[test]
    fn the_catalog_detect_names_also_identify_the_start_menu_entry() {
        // Windows calls Moonshot's assistant "Kimi" and the catalog calls it
        // "Kimi AI": too far apart to match on their own, which left it listed
        // as installed with no way to open it and nothing to uninstall it with.
        let apps = vec![StartApp {
            name: "Kimi".into(),
            app_id: "Kimi.Kimi_8wekyb3d8bbwe!App".into(),
        }];
        let bare = serde_json::json!({ "name": "Kimi AI" });
        assert!(match_start_app(&bare, "Kimi AI", &apps).is_none());
        let named = serde_json::json!({ "name": "Kimi AI", "detect_names": ["Kimi"] });
        assert!(match_start_app(&named, "Kimi AI", &apps).is_some());
    }

    #[test]
    fn only_a_genuinely_different_uninstall_command_is_worth_keeping() {
        // Rockstar's quiet command is another operation entirely, and the one
        // that works is the other: worth following up when the first does
        // nothing.
        assert!(is_a_different_operation(
            r#""C:\RGL\uninstall.exe" /S"#,
            r#""C:\RGL\uninstall.exe" -enableFullMode -uninstall=launcher"#
        ));
        // Everything else on a real machine is one uninstaller with and without
        // its window. Running it twice puts a second Winamp dialog on top of the
        // one already waiting for the user.
        for (quiet, full) in [
            (r#""C:\P\unins000.exe" /SILENT"#, r#""C:\P\unins000.exe""#),
            (
                r#""C:\P\Uninstall Kimi.exe" /currentuser /S"#,
                r#""C:\P\Uninstall Kimi.exe" /currentuser"#,
            ),
            (
                r"C:\D\Update.exe --uninstall -s",
                r"C:\D\Update.exe --uninstall",
            ),
            // Velopack (SCSKiller) spells the quiet switch out in full.
            (
                r#""C:\U\AppData\Local\SCSKiller.App\Update.exe" --uninstall --silent"#,
                r#""C:\U\AppData\Local\SCSKiller.App\Update.exe" --uninstall"#,
            ),
            (
                r#""C:\C\VC_redist.x64.exe" /uninstall /quiet"#,
                r#""C:\C\VC_redist.x64.exe"  /uninstall"#,
            ),
            // Ubisoft writes the same path quoted with a forward slash in one
            // entry and bare with a backslash in the other.
            (
                r#""C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher/Uninstall.exe" /S"#,
                r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\Uninstall.exe",
            ),
        ] {
            assert!(
                !is_a_different_operation(quiet, full),
                "no deberían ser distintos: {quiet} / {full}"
            );
        }
    }

    #[test]
    fn the_full_uninstall_command_travels_beside_the_quiet_one() {
        // Rockstar's quiet command is a different operation, not the same one
        // with the window hidden, and it removes nothing. The uninstall chain
        // needs both to be able to fall through to the one that works.
        let entry = serde_json::json!({ "id": "rockstar", "name": "Rockstar Games Launcher" });
        let system = vec![SystemApp {
            display_name: "Rockstar Games Launcher".into(),
            version: "1.0".into(),
            install_location: String::new(),
            publisher: "Rockstar Games".into(),
            display_icon: String::new(),
            uninstall_string: Some(r#""C:\RGL\uninstall.exe" /S"#.into()),
            full_uninstall_string: Some(
                r#""C:\RGL\uninstall.exe" -enableFullMode -uninstall=launcher"#.into(),
            ),
        }];

        let statuses = build_statuses(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &system,
            &[],
            "",
        );
        let status = &statuses["rockstar"];
        assert_eq!(
            status.uninstall_command.as_deref(),
            Some(r#""C:\RGL\uninstall.exe" /S"#)
        );
        assert_eq!(
            status.uninstall_command_full.as_deref(),
            Some(r#""C:\RGL\uninstall.exe" -enableFullMode -uninstall=launcher"#)
        );
    }

    #[test]
    fn an_about_entry_pointing_at_a_website_is_not_the_program() {
        // Maxima publishes "About Maxima" beside itself. Taking that for the
        // program made the store offer to open `shell:AppsFolder\https://…`.
        let apps = vec![StartApp {
            name: "Maxima".into(),
            app_id: "https://maxima.sourceforge.io".into(),
        }];
        let entry = serde_json::json!({});
        assert!(match_start_app(&entry, "Maxima", &apps).is_none());
        assert!(start_app_path("https://maxima.sourceforge.io").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_dead_end_in_the_registry_does_not_hide_the_folder_behind_it() {
        // EA App's shape: DisplayIcon points at the installer WiX cached, which
        // is a real folder with nothing openable in it, and the only mention of
        // the folder holding the program is inside the uninstall command.
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-dead-end-{}",
            std::process::id()
        ));
        let cache = root.join("Package Cache");
        let program = root.join("Ejemplo");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&program).unwrap();
        std::fs::write(cache.join("EjemploInstaller.exe"), b"MZ").unwrap();
        let app = SystemApp {
            display_name: "Ejemplo".into(),
            version: "1.0".into(),
            install_location: String::new(),
            publisher: "Ejemplo".into(),
            display_icon: format!("{}\\EjemploInstaller.exe,0", cache.display()),
            uninstall_string: Some(format!(
                r#""{}\Uninstall.exe" /uninstall"#,
                program.display()
            )),
            full_uninstall_string: None,
        };

        let candidates = system_launch_candidates(&app);
        // The icon itself is an installer and is never offered as something to
        // open; the folder that only the uninstall command knows about is.
        assert!(!candidates
            .iter()
            .any(|path| path.ends_with("EjemploInstaller.exe")));
        assert!(candidates.contains(&program));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn a_shared_system_folder_is_never_where_an_application_opens() {
        // NVIDIA App's shape: an icon that is a DLL, a location holding only the
        // installer's cache, and an uninstall command run by Windows' own
        // RunDll32. Its folder used to be a candidate and "Abrir" ran edit.exe.
        let system_root = std::env::var("SystemRoot").unwrap();
        let app = SystemApp {
            display_name: "NVIDIA App 11.0.9.585".into(),
            version: "11.0.9.585".into(),
            install_location: system_root.clone(),
            publisher: "NVIDIA Corporation".into(),
            display_icon: format!(r"{system_root}\System32\notepad.exe,0"),
            uninstall_string: Some(format!(
                r#""{system_root}\SysWOW64\RunDll32.EXE" "C:\NVIDIA\NVI2.DLL",UninstallPackage Display.NvApp"#
            )),
            full_uninstall_string: None,
        };
        assert_eq!(system_launch_candidates(&app), Vec::<PathBuf>::new());

        let program_files = std::env::var("ProgramFiles").unwrap();
        let shared = SystemApp {
            install_location: program_files,
            display_icon: String::new(),
            uninstall_string: None,
            ..app
        };
        assert_eq!(system_launch_candidates(&shared), Vec::<PathBuf>::new());
    }

    #[cfg(windows)]
    #[test]
    fn known_launch_paths_expand_the_variables_of_a_per_user_install() {
        let entry = serde_json::json!({
            "known_launch_paths": [r"C:\no\existe\jamas.exe", r"%SystemRoot%\System32\cmd.exe"]
        });
        let system_root = std::env::var("SystemRoot").unwrap();
        assert_eq!(
            known_launch_path(&entry),
            Some(PathBuf::from(format!(r"{system_root}\System32\cmd.exe")))
        );
    }

    #[test]
    fn a_start_menu_shortcut_to_a_setup_is_not_the_application() {
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-start-setup-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let package = root.join("NVCleanstall_NVIDIA_621.24_x64_dch_Desktop_Setup.exe");
        std::fs::write(&package, b"MZ").unwrap();
        let apps = vec![StartApp {
            name: "NVCleanstall_NVIDIA_621.24_x64_dch_Desktop_Setup".into(),
            app_id: package.to_string_lossy().to_string(),
        }];
        let entry = serde_json::json!({ "detect_names": ["NVCleanstall"] });
        assert!(match_start_app(&entry, "NVCleanstall", &apps).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn the_application_folder_is_found_where_programs_live() {
        // 7-Zip's MSI registers no location at all and its Start Menu entry took
        // Windows over a minute to publish, but `C:\Program Files\7-Zip` was
        // there from the moment the installer finished.
        let program_files = std::env::var("ProgramW6432")
            .or_else(|_| std::env::var("ProgramFiles"))
            .unwrap();
        let root = PathBuf::from(&program_files);
        let folder = root.join("WinSlimCenter Prueba Carpeta");
        std::fs::create_dir_all(&folder).ok();
        if folder.is_dir() {
            assert_eq!(
                program_folder_named_after(&["WinSlimCenter Prueba Carpeta".to_string()]),
                Some(folder.clone())
            );
            let _ = std::fs::remove_dir(&folder);
        }
        // A name nothing is called finds nothing, rather than the nearest thing.
        assert!(
            program_folder_named_after(&["No Existe Este Programa Jamas".to_string()]).is_none()
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_known_folder_identifier_resolves_to_the_path_windows_means() {
        // FOLDERID_ProgramFiles, the root Windows names in the Start Menu entry
        // of any ordinary 64-bit program.
        let resolved =
            start_app_path(r"{6D809377-6AF0-444B-8957-A3773F02200E}\Example\Example.exe").unwrap();
        let expected = std::env::var("ProgramW6432")
            .or_else(|_| std::env::var("ProgramFiles"))
            .unwrap();
        assert_eq!(
            resolved,
            PathBuf::from(expected).join(r"Example\Example.exe")
        );
        // An identifier that is not a path stays one: only Windows can open it.
        assert!(start_app_path("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_start_menu_entry_listed_by_path_is_opened_by_that_path() {
        // Mod Organizer 2 lives wherever its user put it, and Windows lists it
        // by absolute path. Wrapping that in `shell:AppsFolder\` named nothing
        // at all: neither Explorer nor the uninstaller could act on it.
        let start_app = StartApp {
            name: "Ejemplo".into(),
            app_id: r"C:\Windows\System32\cmd.exe".into(),
        };
        assert_eq!(
            start_app_launch_target(&start_app),
            r"C:\Windows\System32\cmd.exe"
        );
        // A packaged application really does need Explorer to open it.
        let packaged = StartApp {
            name: "Ejemplo".into(),
            app_id: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
        };
        assert_eq!(
            start_app_launch_target(&packaged),
            r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_start_menu_answers_when_the_registry_entry_carries_no_path() {
        // What Moonlight, 7-Zip and every other WiX bundle or MSI leave behind:
        // an uninstall entry with no location, no icon and a cached setup as
        // its uninstall command.
        let entry = serde_json::json!({ "id": "example", "name": "Example" });
        // FOLDERID_System, so that the entry points at something every Windows
        // has: what matters is that the path comes from the Start Menu.
        let start_apps = vec![StartApp {
            name: "Example".into(),
            app_id: r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\cmd.exe".into(),
        }];
        let system = vec![SystemApp {
            display_name: "Example".into(),
            version: "1.0.0.0".into(),
            install_location: String::new(),
            publisher: "Example".into(),
            display_icon: String::new(),
            uninstall_string: Some(
                r#""C:\ProgramData\Package Cache\{0}\Setup.exe" /uninstall"#.into(),
            ),
            full_uninstall_string: None,
        }];

        let statuses = build_statuses(
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &system,
            &start_apps,
            "",
        );
        let status = &statuses["example"];
        assert!(status.installed);
        assert_eq!(status.origin, "system");
        assert!(status.can_launch);
        assert!(status.install_path.to_lowercase().ends_with(r"\cmd.exe"));
    }

    #[test]
    fn a_start_menu_entry_whose_file_is_gone_is_not_an_installed_program() {
        let apps = vec![
            StartApp {
                name: "Ejemplo".into(),
                app_id: r"D:\Borrado\Ejemplo.exe".into(),
            },
            StartApp {
                name: "Xbox".into(),
                app_id: "xbox!App".into(),
            },
        ];
        let entry = serde_json::json!({});
        assert!(match_start_app(&entry, "Ejemplo", &apps).is_none());
        // A packaged identifier is not a path and stays trusted.
        assert!(match_start_app(&entry, "Xbox", &apps).is_some());
    }

    #[test]
    fn explicit_start_app_names_do_not_confuse_xbox_with_game_bar() {
        let apps = vec![
            StartApp {
                name: "Game Bar".into(),
                app_id: "gamebar!App".into(),
            },
            StartApp {
                name: "Xbox".into(),
                app_id: "xbox!App".into(),
            },
        ];
        let entry = serde_json::json!({ "start_app_names": ["Xbox"] });
        assert_eq!(
            match_start_app(&entry, "Xbox", &apps).unwrap().app_id,
            "xbox!App"
        );
    }

    #[test]
    fn an_explicit_start_app_alias_skips_a_stale_earlier_path() {
        let apps = vec![
            StartApp {
                name: "Ejemplo".into(),
                app_id: r"D:\Borrado\Ejemplo.exe".into(),
            },
            StartApp {
                name: "Ejemplo".into(),
                app_id: "example.package!App".into(),
            },
        ];
        let entry = serde_json::json!({ "start_app_names": ["Ejemplo"] });
        assert_eq!(
            match_start_app(&entry, "Ejemplo", &apps).unwrap().app_id,
            "example.package!App"
        );
    }

    #[test]
    fn the_start_menu_entry_of_a_named_sibling_is_not_proof_of_this_one() {
        // Only the Claude desktop application is installed. Its shortcut reads
        // like the terminal tool's name, so the catalog entry for the CLI used
        // to report itself installed on the strength of somebody else's icon.
        let apps = vec![StartApp {
            name: "Claude".into(),
            app_id: "Claude_pzs8sxrjxfjjc!Claude".into(),
        }];
        let cli = serde_json::json!({
            "detect_names": ["Claude Code"],
            "detect_exclude_names": ["Claude"],
        });
        assert!(match_start_app(&cli, "Claude Code (CLI)", &apps).is_none());

        // The desktop application still recognises the shortcut as its own.
        let desktop = serde_json::json!({ "detect_exclude_names": ["Claude Code"] });
        assert_eq!(
            match_start_app(&desktop, "Claude", &apps).unwrap().app_id,
            "Claude_pzs8sxrjxfjjc!Claude"
        );
    }

    #[test]
    fn a_named_sibling_does_not_answer_for_the_shorter_entry() {
        // Antigravity and Antigravity IDE are both Google's and install side by
        // side. The IDE's record matched the plain entry just as well as its
        // own, and won it, because it is the one that records a location.
        let mut ide = system_app("Antigravity IDE (User)", Some("unins000.exe"));
        ide.install_location = r"C:\Programs\Antigravity IDE".into();
        let system = vec![system_app("Antigravity 2.8.1", Some("uninstall.exe")), ide];

        assert_eq!(
            match_system_app("Antigravity", &[], &["Antigravity IDE".into()], &system)
                .unwrap()
                .display_name,
            "Antigravity 2.8.1"
        );
        assert_eq!(
            match_system_app("Antigravity IDE", &[], &[], &system)
                .unwrap()
                .display_name,
            "Antigravity IDE (User)"
        );
    }

    #[test]
    fn an_exclusion_never_hides_the_entrys_own_record() {
        let system = vec![system_app("Claude Code", Some("unins000.exe"))];
        // "Claude" describes this record too, but "Claude Code" names it whole.
        assert!(match_system_app(
            "Claude Code (CLI)",
            &["Claude Code".into()],
            &["Claude".into()],
            &system
        )
        .is_some());
        // The desktop application, whose own name is the shorter one, steps aside.
        assert!(match_system_app("Claude", &[], &["Claude Code".into()], &system).is_none());
    }

    fn system_app(display_name: &str, uninstall_string: Option<&str>) -> SystemApp {
        SystemApp {
            display_name: display_name.into(),
            version: String::new(),
            install_location: String::new(),
            publisher: String::new(),
            display_icon: String::new(),
            uninstall_string: uninstall_string.map(str::to_string),
            full_uninstall_string: None,
        }
    }

    #[test]
    fn statuses_built_in_slices_are_the_ones_a_single_pass_gives() {
        let catalog = (0..70)
            .map(|index| {
                serde_json::json!({
                    "id": format!("app{index}"),
                    "name": format!("Programa {index}"),
                    "source_type": if index % 11 == 0 { "web" } else { "winget" },
                    "winget_id": format!("Vendor.App{index}"),
                })
            })
            .collect::<Vec<_>>();
        let system = (0..70)
            .step_by(3)
            .map(|index| system_app(&format!("Programa {index}"), Some("uninstall.exe")))
            .collect::<Vec<_>>();
        let start_apps = (1..70)
            .step_by(5)
            .map(|index| StartApp {
                name: format!("Programa {index}"),
                app_id: format!("Vendor.App{index}_abc!App"),
            })
            .collect::<Vec<_>>();
        let installed = HashMap::new();
        let sliced = build_statuses(&catalog, &installed, &system, &start_apps, "");
        let single = statuses_for(&catalog, &installed, &system, &start_apps, "");
        assert_eq!(sliced.len(), catalog.len());
        assert_eq!(serde_json::to_value(&sliced).unwrap(), serde_json::to_value(&single).unwrap());
    }

    #[test]
    fn exact_registry_match_wins_over_a_longer_earlier_entry() {
        let system = vec![
            system_app("7-Zip 24.08 (x64) Extra Tools", Some("a.exe")),
            system_app("7-Zip", Some("b.exe")),
        ];
        let chosen = match_system_app("7-Zip", &[], &[], &system).unwrap();
        assert_eq!(chosen.display_name, "7-Zip");
    }

    #[test]
    fn a_sibling_product_of_the_same_vendor_is_not_the_application() {
        // Checked after WinGet claims to have uninstalled something: mistaking
        // the vendor's other entry for the application would report it as still
        // installed for ever and keep the uninstall chain running against
        // nothing.
        let system = vec![system_app("Rockstar Games SDK", Some("a.exe"))];
        assert!(match_system_app("Rockstar Games Launcher", &[], &[], &system).is_none());

        let system = vec![system_app("Rockstar Games Launcher", Some("b.exe"))];
        assert!(match_system_app("Rockstar Games Launcher", &[], &[], &system).is_some());
    }

    #[test]
    fn the_webview2_runtime_is_not_microsoft_edge() {
        let edge = serde_json::json!({
            "id": "microsoft_edge",
            "name": "Microsoft Edge",
            "source_type": "winget",
            "winget_id": "Microsoft.Edge",
        });
        // Un Windows sin Edge: lo único con «Microsoft Edge» en el nombre es el
        // motor WebView2, en español o en inglés.
        for runtime in ["WebView2 Runtime de Microsoft Edge", "Microsoft Edge WebView2 Runtime"] {
            let system = vec![system_app(runtime, Some("setup.exe --uninstall --msedgewebview"))];
            assert!(
                match_system_app("Microsoft Edge", &[], &[], &system).is_none(),
                "{runtime} no es Edge"
            );
            let statuses = build_statuses(&[edge.clone()], &HashMap::new(), &system, &[], "");
            assert!(!statuses["microsoft_edge"].installed, "{runtime}");
            // Una ficha que lo nombra sí lo reconoce.
            assert!(match_system_app(runtime, &[], &[], &system).is_some());
        }

        // Con Edge instalado, responde su propio registro.
        let system = vec![
            system_app("WebView2 Runtime de Microsoft Edge", Some("setup.exe --msedgewebview")),
            system_app("Microsoft Edge", Some("setup.exe --uninstall --msedge")),
        ];
        assert_eq!(
            match_system_app("Microsoft Edge", &[], &[], &system)
                .unwrap()
                .display_name,
            "Microsoft Edge"
        );
    }

    #[test]
    fn entry_with_an_uninstaller_wins_over_an_equally_named_one_without() {
        let system = vec![
            system_app("Example App", None),
            system_app("Example App", Some("unins000.exe")),
        ];
        let chosen = match_system_app("Example App", &[], &[], &system).unwrap();
        assert_eq!(chosen.uninstall_string.as_deref(), Some("unins000.exe"));
    }

    #[test]
    fn a_new_major_version_installed_beside_the_old_one_is_the_one_reported() {
        // Lo que deja actualizar Audacity 3.7.9 (Inno Setup) con el MSI de la
        // 4.0.2: dos entradas, y la del MSI sin DisplayIcon.
        let old = SystemApp {
            version: "3.7.9".into(),
            install_location: r"C:\Program Files\Audacity\".into(),
            display_icon: r"C:\Program Files\Audacity\Audacity.exe".into(),
            ..system_app("Audacity 3.7.9", Some(r#""C:\Program Files\Audacity\unins000.exe" /SILENT"#))
        };
        let new = SystemApp {
            version: "4.0.2.263060742".into(),
            install_location: r"C:\Program Files\Audacity 4\".into(),
            ..system_app("Audacity 4.0", Some("MsiExec.exe /X{6CECECEA-CC25-46AF-AACE-DD7EA6FB83D3}"))
        };
        for system in [vec![old.clone(), new.clone()], vec![new.clone(), old.clone()]] {
            let chosen = match_system_app("Audacity", &[], &[], &system).unwrap();
            assert_eq!(chosen.display_name, "Audacity 4.0");

            let audacity = serde_json::json!({
                "id": "audacity",
                "name": "Audacity",
                "version": "latest",
                "source_type": "github_release",
                "github_repo": "audacity/audacity",
                "winget_id": "Audacity.Audacity",
            });
            let statuses = build_statuses(&[audacity], &HashMap::new(), &system, &[], "");
            let version = &statuses["audacity"].version;
            assert_eq!(version, "4.0.2.263060742");
            // La release que se acaba de instalar ya no es una actualización.
            assert_eq!(is_newer("Audacity-4.0.2", version), Some(false));
        }

        // La misma versión registrada dos veces sigue desempatando como antes.
        let plain = SystemApp { version: "1.0".into(), ..system_app("Example App", Some("a.exe")) };
        let complete = SystemApp {
            version: "1.0.0".into(),
            install_location: r"C:\Program Files\Example".into(),
            ..system_app("Example App", Some("b.exe"))
        };
        for system in [vec![plain.clone(), complete.clone()], vec![complete.clone(), plain.clone()]] {
            let chosen = match_system_app("Example App", &[], &[], &system).unwrap();
            assert_eq!(chosen.uninstall_string.as_deref(), Some("b.exe"));
        }
    }

    #[test]
    fn brave_is_compared_by_its_own_version_not_the_chromium_one_windows_prepends() {
        let brave = serde_json::json!({
            "id": "brave",
            "name": "Brave Browser",
            "version": "latest",
            "source_type": "github_release",
            "github_repo": "brave/brave-browser",
            "registered_version_prefix": 1,
            "winget_id": "Brave.Brave",
            "detect_names": ["Brave"],
        });
        assert_eq!(published_version(&brave, "159.1.101.63"), "1.101.63");
        // Lo que no es una versión registrada con su prefijo queda igual.
        for untouched in ["", "latest", "1.2", "1.101.63", "159.1.101-beta", "Unknown"] {
            assert_eq!(published_version(&brave, untouched), untouched);
        }
        let oversized = serde_json::json!({ "registered_version_prefix": u64::MAX });
        assert_eq!(published_version(&oversized, "159.1.101.63"), "159.1.101.63");
        // Sin el campo, ninguna ficha cambia.
        let plain = serde_json::json!({ "id": "x", "name": "X" });
        assert_eq!(published_version(&plain, "159.1.101.63"), "159.1.101.63");

        // Por el registro (HKCU, setup silencioso por usuario) y por `winget list`.
        let registry = vec![SystemApp {
            version: "159.1.101.63".into(),
            ..system_app("Brave", Some(r#""C:\Users\u\AppData\Local\BraveSoftware\Brave-Browser\Application\159.1.101.63\Installer\setup.exe" --uninstall"#))
        }];
        let by_registry = build_statuses(&[brave.clone()], &HashMap::new(), &registry, &[], "");
        let by_winget = build_statuses(
            &[brave.clone()],
            &HashMap::new(),
            &[],
            &[],
            "Brave  Brave.Brave  159.1.101.63  winget",
        );
        for statuses in [by_registry, by_winget] {
            let version = &statuses["brave"].version;
            assert_eq!(version, "1.101.63");
            assert_eq!(is_newer("v1.101.63", version), Some(false));
            assert_eq!(is_newer("v1.102.5", version), Some(true));
        }
    }

    #[test]
    fn a_desktop_program_left_in_the_start_menu_can_still_be_cleaned_up() {
        // What Get-StartApps reports for an ordinary program: a path under a
        // known folder, not the AUMID of something Windows owns.
        assert!(!is_packaged_start_app(
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\LGHUB\system_tray\lghub_system_tray.exe"
        ));
        assert!(is_packaged_start_app(
            "Microsoft.WindowsStore_8wekyb3d8bbwe!App"
        ));
    }

    #[test]
    fn winget_list_detection_matches_the_exact_package_id() {
        let entry = serde_json::json!({ "winget_id": "Google.PlatformTools" });
        let output = "Android SDK Platform-Tools  Google.PlatformTools  37.0.1  winget";
        assert_eq!(
            installed_winget_version(&entry, output).as_deref(),
            Some("37.0.1")
        );
    }
}
