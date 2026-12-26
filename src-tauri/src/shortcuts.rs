//! Los accesos directos que la tienda garantiza a cada programa que instala.
//!
//! Lo instalado tiene que poder abrirse sin pasar por la tienda: desde el menú
//! Inicio y desde el escritorio. Casi todos los instaladores publican lo suyo,
//! pero no todos: un portable no trae instalador, un paquete portable de WinGet
//! solo deja un alias en el PATH y bastantes setups en modo silencioso se saltan
//! el icono del escritorio. Tras una instalación nueva la tienda crea el que
//! falte, apuntando al mismo ejecutable que abre "Abrir".
//!
//! Lo que ya existe no se duplica: cuenta un acceso con el nombre de la
//! aplicación o uno que apunte dentro de su carpeta, lo haya dejado el
//! instalador o el usuario. Una actualización no crea nada —quien quitó un
//! icono no lo quiere de vuelta—; solo vuelve a apuntar los accesos con el
//! nombre de la ficha cuyo ejecutable cambió de sitio.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::start_menu::{write_shell_shortcut, write_shortcut, Extras};

/// Lo que abre el acceso.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Un ejecutable, con los argumentos de `launch_args` ya resueltos.
    Program {
        executable: PathBuf,
        arguments: Option<String>,
        /// El de `launch_icon`: un `.bat` no trae icono propio y Windows le
        /// pondría el genérico de los scripts.
        icon: Option<PathBuf>,
    },
    /// Una aplicación empaquetada (`shell:AppsFolder\…`). Windows ya la lista
    /// en el menú Inicio por su cuenta: solo puede faltar en el escritorio.
    Packaged(String),
}

/// Todo lo necesario para decidir y escribir los accesos de una aplicación.
pub struct Plan {
    /// El nombre de la ficha, que es también el del acceso.
    pub name: String,
    /// Nombres con los que un acceso que ya existe cuenta como suyo.
    pub names: Vec<String>,
    pub target: Target,
    /// Carpetas de la aplicación: un acceso que apunte dentro ya es suyo.
    pub folders: Vec<PathBuf>,
}

/// El plan de una ficha instalada, o nada si no hay qué publicar: una
/// aplicación web ya deja los suyos (`webapp::install`) y una suite no se abre
/// (sus componentes tienen los suyos).
///
/// El destino es el mismo que elige "Abrir" (`launch_app_internal`): la ruta
/// conocida del catálogo, el ejecutable que guardó la tienda o el que resuelve
/// la detección, con los `launch_args` de la ficha.
pub fn plan_for(
    entry: &Value,
    installed: Option<&crate::store::InstalledInfo>,
    status: Option<&crate::detect::AppStatus>,
) -> Option<Plan> {
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    if matches!(
        entry.get("source_type").and_then(Value::as_str),
        Some("webapp" | "web" | "component")
    ) || entry.get("launchable").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }
    let strings = |field: &str| -> Vec<String> {
        entry
            .get(field)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let mut folders = Vec::new();
    if let Some(info) = installed {
        folders.push(PathBuf::from(&info.install_path));
    }
    if let Some(location) = status.and_then(|status| status.install_location.as_deref()) {
        folders.push(PathBuf::from(location));
    }
    let names = [strings("detect_names"), strings("start_app_names")].concat();

    let stored = installed
        .and_then(|info| info.launch_path.as_deref())
        .map(PathBuf::from)
        .filter(|path| path.is_file());
    let executable = match crate::detect::known_launch_path(entry).or(stored) {
        Some(path) => path,
        None => {
            let status = status.filter(|status| status.installed && status.can_launch)?;
            if status.install_path.starts_with(r"shell:AppsFolder\") {
                return Some(Plan {
                    name: name.to_string(),
                    names,
                    target: Target::Packaged(status.install_path.clone()),
                    folders,
                });
            }
            crate::installer::resolve_launchable_path(
                Path::new(&status.install_path),
                entry.get("launch_executable").and_then(Value::as_str),
            )?
        }
    };
    let arguments = crate::installer::expanded_launch_args(&executable, &strings("launch_args"))
        .iter()
        .map(|argument| {
            if argument.contains(' ') && !argument.starts_with('"') {
                format!("\"{argument}\"")
            } else {
                argument.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let icon = launch_icon(entry, &executable);
    Some(Plan {
        name: name.to_string(),
        names,
        target: Target::Program {
            executable,
            arguments: (!arguments.is_empty()).then_some(arguments),
            icon,
        },
        folders,
    })
}

/// El icono que declara `launch_icon`, relativo a la carpeta del ejecutable
/// (`support\ghidra.ico` junto a `ghidraRun.bat`), si existe y no sale de ella.
fn launch_icon(entry: &Value, executable: &Path) -> Option<PathBuf> {
    let relative = Path::new(entry.get("launch_icon").and_then(Value::as_str)?.trim());
    let stays_inside = relative
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)));
    if !stays_inside {
        return None;
    }
    Some(executable.parent()?.join(relative)).filter(|icon| icon.is_file())
}

/// Dónde se buscan y dónde se escriben los accesos. Aparte para que las pruebas
/// no toquen el escritorio ni el menú Inicio de quien las ejecuta.
struct Places {
    /// Escritorios en los que un acceso ya cuenta: el del usuario y el público.
    desktops: Vec<PathBuf>,
    /// El escritorio del usuario, donde la tienda deja el suyo.
    desktop: Option<PathBuf>,
    /// Las dos carpetas `Programs` del menú Inicio: la del usuario y la común.
    menus: Vec<PathBuf>,
    /// La del usuario, donde la tienda publica.
    programs: Option<PathBuf>,
}

impl Places {
    fn of_this_user() -> Self {
        let menus = ["APPDATA", "PROGRAMDATA"]
            .iter()
            .filter_map(|variable| std::env::var_os(variable))
            .map(|base| PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs"))
            .filter(|path| path.is_dir())
            .collect();
        Self {
            desktops: crate::desktop::roots(),
            desktop: dirs::desktop_dir(),
            menus,
            programs: crate::start_menu::programs_dir(),
        }
    }
}

/// El nombre de archivo de un acceso: el de la ficha sin lo que Windows no
/// admite en un nombre de archivo («Erlang/OTP»).
pub fn file_stem(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_control() || r#"<>:"/\|?*"#.contains(character) {
                ' '
            } else {
                character
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// El acceso del escritorio que pone la tienda para `name`.
pub fn desktop_link(name: &str) -> Option<PathBuf> {
    desktop_link_in(dirs::desktop_dir()?.as_path(), name)
}

fn desktop_link_in(desktop: &Path, name: &str) -> Option<PathBuf> {
    Some(desktop.join(format!("{}.lnk", file_stem(name)?)))
}

/// El del menú Inicio, en una carpeta con su nombre como haría un instalador.
fn start_link_in(programs: &Path, name: &str) -> Option<PathBuf> {
    let stem = file_stem(name)?;
    Some(programs.join(&stem).join(format!("{stem}.lnk")))
}

fn comparable(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_alphanumeric() || matches!(character, '+' | '#'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn links_under(folder: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                links_under(&path, depth - 1, out);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
}

/// Un programa dentro de una carpeta que se llama como su versión
/// (`app-1.0.9`, `134.0.1.0`) cambia de sitio cada vez que se actualiza solo:
/// Squirrel o Google Drive lo hacen sin pasar por la tienda, y un acceso que
/// apuntara ahí moriría con la primera actualización.
fn in_versioned_folder(executable: &Path) -> bool {
    let Some(folder) = executable
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let lower = folder.to_ascii_lowercase();
    let bare = lower
        .strip_prefix("app-")
        .or_else(|| lower.strip_prefix('v'))
        .unwrap_or(&lower);
    bare.contains('.')
        && bare
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

impl Plan {
    fn known_names(&self) -> HashSet<String> {
        std::iter::once(self.name.as_str())
            .chain(self.names.iter().map(String::as_str))
            .map(comparable)
            .filter(|name| !name.is_empty())
            .collect()
    }

    fn named_link(&self, links: &[PathBuf]) -> bool {
        let names = self.known_names();
        links.iter().any(|link| {
            link.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| names.contains(&comparable(stem)))
        })
    }

    fn owned_folders(&self, desktops: &[PathBuf]) -> Vec<String> {
        let mut folders = self.folders.clone();
        if let Target::Program { executable, .. } = &self.target {
            folders.push(executable.clone());
        }
        crate::desktop::owned_folders(&folders, desktops)
    }

    fn write(&self, link: &Path) -> Result<(), String> {
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("No se pudo crear {}: {error}", parent.display()))?;
        }
        match &self.target {
            Target::Program {
                executable,
                arguments,
                icon,
            } => write_shortcut(
                link,
                executable,
                &self.name,
                &Extras {
                    arguments: arguments.as_deref(),
                    icon: icon.as_deref(),
                },
            ),
            Target::Packaged(moniker) => write_shell_shortcut(link, moniker, &self.name),
        }
    }
}

/// Tras una instalación nueva: crea el acceso del escritorio y el del menú
/// Inicio que la aplicación no tenga ya.
pub fn ensure(plan: &Plan) {
    ensure_at(plan, &Places::of_this_user());
}

fn ensure_at(plan: &Plan, places: &Places) {
    for link in missing_at(plan, places) {
        match plan.write(&link) {
            Ok(()) => crate::logger::info(
                "shortcuts",
                format!("Acceso directo creado: {}", link.display()),
            ),
            Err(error) => crate::logger::warn(
                "shortcuts",
                format!(
                    "No se pudo crear el acceso directo de {}: {error}",
                    plan.name
                ),
            ),
        }
    }
}

/// Los accesos que le faltan a la aplicación, sin escribir nada.
fn missing_at(plan: &Plan, places: &Places) -> Vec<PathBuf> {
    let is_program = matches!(plan.target, Target::Program { .. });
    let mut desktop_links = Vec::new();
    for desktop in &places.desktops {
        links_under(desktop, 0, &mut desktop_links);
    }
    let mut menu_links = Vec::new();
    if is_program {
        for menu in &places.menus {
            links_under(menu, 4, &mut menu_links);
        }
    }

    let mut has_desktop = plan.named_link(&desktop_links);
    // Windows lista por su cuenta las aplicaciones empaquetadas en Inicio.
    let mut has_menu = !is_program || plan.named_link(&menu_links);

    // Por el destino solo si el nombre no lo resolvió: leer un `.lnk` cuesta
    // abrir PowerShell, y casi siempre el instalador lo llamó como la ficha.
    if is_program && !(has_desktop && has_menu) {
        let owned = plan.owned_folders(&places.desktops);
        if !owned.is_empty() {
            let mut pending = Vec::new();
            if !has_desktop {
                pending.extend(desktop_links.iter().cloned());
            }
            if !has_menu {
                pending.extend(menu_links.iter().cloned());
            }
            let desktop_set: HashSet<PathBuf> = desktop_links.iter().cloned().collect();
            for (link, target) in crate::desktop::resolve_targets(&pending) {
                if !crate::desktop::inside_any(&target, &owned) {
                    continue;
                }
                if desktop_set.contains(&link) {
                    has_desktop = true;
                } else {
                    has_menu = true;
                }
            }
        }
    }

    if has_desktop && has_menu {
        crate::logger::debug(
            "shortcuts",
            format!(
                "{} ya tiene acceso en el escritorio y en el menú Inicio",
                plan.name
            ),
        );
        return Vec::new();
    }
    if let Target::Program { executable, .. } = &plan.target {
        if in_versioned_folder(executable) {
            crate::logger::info(
                "shortcuts",
                format!(
                    "No se crea acceso para {}: {} cambia de carpeta con cada versión",
                    plan.name,
                    executable.display()
                ),
            );
            return Vec::new();
        }
    }

    [
        (!has_desktop)
            .then(|| {
                places
                    .desktop
                    .as_deref()
                    .and_then(|desktop| desktop_link_in(desktop, &plan.name))
            })
            .flatten(),
        (!has_menu)
            .then(|| {
                places
                    .programs
                    .as_deref()
                    .and_then(|programs| start_link_in(programs, &plan.name))
            })
            .flatten(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Tras una actualización: los accesos con el nombre de la ficha cuyo
/// ejecutable ya no existe vuelven a apuntar al nuevo. Nada más: lo que el
/// usuario quitó sigue quitado.
pub fn repair(plan: &Plan) {
    repair_at(plan, &Places::of_this_user());
}

fn repair_at(plan: &Plan, places: &Places) {
    if !matches!(plan.target, Target::Program { .. }) {
        return;
    }
    let own: Vec<PathBuf> = [
        places
            .desktop
            .as_deref()
            .and_then(|desktop| desktop_link_in(desktop, &plan.name)),
        places
            .programs
            .as_deref()
            .and_then(|programs| start_link_in(programs, &plan.name)),
    ]
    .into_iter()
    .flatten()
    .filter(|link| link.is_file())
    .collect();
    if own.is_empty() {
        return;
    }
    for (link, target) in crate::desktop::resolve_targets(&own) {
        if target.exists() {
            continue;
        }
        match plan.write(&link) {
            Ok(()) => crate::logger::info(
                "shortcuts",
                format!(
                    "Acceso directo actualizado tras cambiar de sitio el ejecutable: {}",
                    link.display()
                ),
            ),
            Err(error) => crate::logger::warn(
                "shortcuts",
                format!("No se pudo actualizar {}: {error}", link.display()),
            ),
        }
    }
}

/// Al desinstalar: retira los accesos con el nombre de la ficha que ya no
/// llevan a ninguna parte. `packaged` dice que la aplicación era empaquetada,
/// cuyo acceso no tiene ruta de destino que comprobar.
pub fn withdraw_dead(name: &str, packaged: bool) {
    withdraw_dead_at(name, packaged, &Places::of_this_user());
}

fn withdraw_dead_at(name: &str, packaged: bool, places: &Places) {
    let own: Vec<PathBuf> = [
        places
            .desktop
            .as_deref()
            .and_then(|desktop| desktop_link_in(desktop, name)),
        places
            .programs
            .as_deref()
            .and_then(|programs| start_link_in(programs, name)),
    ]
    .into_iter()
    .flatten()
    .filter(|link| link.is_file())
    .collect();
    if own.is_empty() {
        return;
    }
    let resolved = crate::desktop::resolve_targets(&own);
    for link in &own {
        let dead = match resolved.iter().find(|(known, _)| known == link) {
            Some((_, target)) => !target.exists(),
            // Sin ruta de destino: el acceso a una aplicación empaquetada.
            None => packaged,
        };
        if !dead {
            continue;
        }
        match std::fs::remove_file(link) {
            Ok(()) => {
                crate::logger::info(
                    "shortcuts",
                    format!("Acceso directo retirado: {}", link.display()),
                );
                // La carpeta del menú Inicio que se creó para él, si quedó vacía.
                if let Some(folder) = link.parent().filter(|folder| {
                    places
                        .programs
                        .as_deref()
                        .is_some_and(|programs| folder.parent() == Some(programs))
                }) {
                    let _ = std::fs::remove_dir(folder);
                }
            }
            Err(error) => crate::logger::warn(
                "shortcuts",
                format!("No se pudo retirar {}: {error}", link.display()),
            ),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    struct Sandbox {
        root: PathBuf,
        places: Places,
        app: PathBuf,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Un escritorio, un menú Inicio y una aplicación de pega.
    fn sandbox(label: &str) -> Sandbox {
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-shortcuts-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let desktop = root.join("Desktop");
        let programs = root.join("Programs");
        let app = root.join("Aplicacion");
        for folder in [&desktop, &programs, &app] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::copy(r"C:\Windows\System32\cmd.exe", app.join("App.exe")).unwrap();
        Sandbox {
            places: Places {
                desktops: vec![desktop.clone()],
                desktop: Some(desktop),
                menus: vec![programs.clone()],
                programs: Some(programs),
            },
            root,
            app,
        }
    }

    fn plan(app: &Path, name: &str) -> Plan {
        Plan {
            name: name.into(),
            names: Vec::new(),
            target: Target::Program {
                executable: app.join("App.exe"),
                arguments: None,
                icon: None,
            },
            folders: vec![app.to_path_buf()],
        }
    }

    #[test]
    fn a_launcher_script_carries_the_icon_its_entry_declares() {
        let sandbox = sandbox("icon");
        let script = sandbox.app.join("ghidraRun.bat");
        std::fs::write(&script, "@echo off\r\n").unwrap();
        std::fs::create_dir_all(sandbox.app.join("support")).unwrap();
        let icon = sandbox.app.join(r"support\ghidra.ico");
        std::fs::copy(r"C:\Windows\System32\cmd.exe", &icon).unwrap();

        let entry = serde_json::json!({ "launch_icon": "support/ghidra.ico" });
        assert_eq!(launch_icon(&entry, &script), Some(icon.clone()));
        // Nunca fuera de la carpeta del programa, ni algo que no existe.
        let outside = serde_json::json!({ "launch_icon": r"..\Desktop\x.ico" });
        assert_eq!(launch_icon(&outside, &script), None);
        let missing = serde_json::json!({ "launch_icon": "support/otro.ico" });
        assert_eq!(launch_icon(&missing, &script), None);

        let plan = Plan {
            target: Target::Program {
                executable: script,
                arguments: None,
                icon: Some(icon),
            },
            ..plan(&sandbox.app, "Ghidra")
        };
        ensure_at(&plan, &sandbox.places);
        let desktop = sandbox.places.desktop.as_ref().unwrap().join("Ghidra.lnk");
        assert!(desktop.is_file());
    }

    #[test]
    fn a_program_without_shortcuts_gets_both() {
        let sandbox = sandbox("both");
        let plan = plan(&sandbox.app, "Mi App");
        ensure_at(&plan, &sandbox.places);
        let desktop = sandbox.places.desktop.as_ref().unwrap().join("Mi App.lnk");
        let start = sandbox
            .places
            .programs
            .as_ref()
            .unwrap()
            .join("Mi App")
            .join("Mi App.lnk");
        assert!(desktop.is_file());
        assert!(start.is_file());
        let targets = crate::desktop::resolve_targets(&[desktop.clone(), start.clone()]);
        assert_eq!(targets.len(), 2);
        assert!(targets
            .iter()
            .all(|(_, target)| target == &sandbox.app.join("App.exe")));
    }

    #[test]
    fn what_the_installer_left_is_not_duplicated() {
        let sandbox = sandbox("kept");
        let desktop = sandbox.places.desktop.clone().unwrap();
        let programs = sandbox.places.programs.clone().unwrap();
        // El instalador lo llamó de otra forma, pero apunta a la aplicación.
        let installer_link = desktop.join("Mi App (64 bits).lnk");
        write_shortcut(
            &installer_link,
            &sandbox.app.join("App.exe"),
            "x",
            &Extras::default(),
        )
        .unwrap();
        // En el menú Inicio basta con el nombre.
        std::fs::create_dir_all(programs.join("Fabricante")).unwrap();
        std::fs::write(programs.join("Fabricante").join("Mi App.lnk"), b"").unwrap();

        ensure_at(&plan(&sandbox.app, "Mi App"), &sandbox.places);

        assert!(!desktop.join("Mi App.lnk").exists());
        assert!(!programs.join("Mi App").exists());
    }

    #[test]
    fn an_update_only_repoints_the_shortcuts_whose_program_moved() {
        let sandbox = sandbox("repair");
        let old_plan = plan(&sandbox.app, "Mi App");
        ensure_at(&old_plan, &sandbox.places);
        let start = sandbox
            .places
            .programs
            .as_ref()
            .unwrap()
            .join("Mi App")
            .join("Mi App.lnk");
        std::fs::remove_file(&start).unwrap();

        // La versión nueva trae otro ejecutable y la vieja desaparece.
        std::fs::copy(r"C:\Windows\System32\cmd.exe", sandbox.app.join("App2.exe")).unwrap();
        std::fs::remove_file(sandbox.app.join("App.exe")).unwrap();
        let new_plan = Plan {
            target: Target::Program {
                executable: sandbox.app.join("App2.exe"),
                arguments: None,
                icon: None,
            },
            ..old_plan
        };
        repair_at(&new_plan, &sandbox.places);

        let desktop = sandbox.places.desktop.as_ref().unwrap().join("Mi App.lnk");
        let targets = crate::desktop::resolve_targets(&[desktop]);
        assert_eq!(targets[0].1, sandbox.app.join("App2.exe"));
        // El que el usuario quitó no vuelve.
        assert!(!start.exists());
    }

    #[test]
    fn uninstalling_takes_only_the_dead_shortcuts() {
        let sandbox = sandbox("withdraw");
        ensure_at(&plan(&sandbox.app, "Mi App"), &sandbox.places);
        let desktop = sandbox.places.desktop.as_ref().unwrap().join("Mi App.lnk");
        let start_folder = sandbox.places.programs.as_ref().unwrap().join("Mi App");

        withdraw_dead_at("Mi App", false, &sandbox.places);
        assert!(desktop.is_file(), "el programa sigue ahí");

        std::fs::remove_file(sandbox.app.join("App.exe")).unwrap();
        withdraw_dead_at("Mi App", false, &sandbox.places);
        assert!(!desktop.exists());
        assert!(!start_folder.exists());
    }

    #[test]
    fn a_name_windows_cannot_store_is_cleaned_and_versioned_folders_are_spotted() {
        assert_eq!(file_stem("Erlang/OTP").as_deref(), Some("Erlang OTP"));
        assert_eq!(file_stem("Notepad++").as_deref(), Some("Notepad++"));
        assert_eq!(file_stem(" ?* ").as_deref(), None);
        assert!(in_versioned_folder(Path::new(
            r"C:\Users\u\AppData\Local\Discord\app-1.0.9\Discord.exe"
        )));
        assert!(in_versioned_folder(Path::new(
            r"C:\Program Files\Google\Drive File Stream\134.0.1.0\GoogleDriveFS.exe"
        )));
        assert!(!in_versioned_folder(Path::new(
            r"C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\devenv.exe"
        )));
        assert!(!in_versioned_folder(Path::new(
            r"C:\Program Files\Git\git-bash.exe"
        )));
    }

    /// Sonda de solo lectura: qué accesos crearía la tienda si cada ficha
    /// instalada en este equipo se acabara de instalar. No escribe nada.
    /// `scratch/test_rust.ps1 sonda_accesos_directos --ignored --nocapture`
    #[test]
    #[ignore]
    fn sonda_accesos_directos() {
        let (system, start_apps, winget) = std::thread::scope(|scope| {
            let system = scope.spawn(crate::detect::scan_installed_programs);
            let start = scope.spawn(crate::detect::scan_start_apps);
            let winget = scope.spawn(crate::detect::scan_winget_packages);
            (
                system.join().unwrap(),
                start.join().unwrap(),
                winget.join().unwrap(),
            )
        });
        let catalog = crate::store::load_catalog(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("apps.json"),
        );
        let installed = crate::store::load_installed();
        let statuses =
            crate::detect::build_statuses(&catalog, &installed, &system, &start_apps, &winget);
        let places = Places::of_this_user();
        for entry in &catalog {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("?");
            let Some(status) = statuses.get(id).filter(|status| status.installed) else {
                continue;
            };
            let Some(plan) = plan_for(entry, installed.get(id), Some(status)) else {
                println!("{id}\tsin plan");
                continue;
            };
            let missing = missing_at(&plan, &places);
            let target = match &plan.target {
                Target::Program {
                    executable,
                    arguments,
                    ..
                } => format!(
                    "{}{}",
                    executable.display(),
                    arguments
                        .as_deref()
                        .map(|value| format!(" {value}"))
                        .unwrap_or_default()
                ),
                Target::Packaged(moniker) => moniker.clone(),
            };
            let verdict = if missing.is_empty() {
                "ya tiene".to_string()
            } else {
                missing
                    .iter()
                    .map(|link| link.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" + ")
            };
            println!("{id}\t{verdict}\t-> {target}");
        }
    }
}
