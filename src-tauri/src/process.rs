use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct CapturedOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: Option<i32>,
}

impl CapturedOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Prevents background CLI helpers from flashing a console window on Windows.
/// GUI applications launched intentionally by the user are not routed through
/// this helper, so their normal windows remain visible.
pub fn background(command: &mut Command) -> &mut Command {
    hidden(command, Priority::Normal)
}

/// How much of the processor a hidden helper may take from everything else on
/// the computer, the store's own window included.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Priority {
    Normal,
    /// Below normal, for the read-only probes (`*_timeout`): the Start Menu,
    /// WinGet and Store package listings nobody waits for with the window
    /// frozen. With the computer just switched on, two PowerShell processes and
    /// WinGet at normal priority — plus the antivirus examining them — took the
    /// processor from WebView2 exactly while the start-up animation ran. Below
    /// normal they only give way when something else needs the CPU; on an idle
    /// one they take as long as before. Their children (cmd and WinGet behind
    /// Windows Script Host) inherit the class.
    Probe,
}

fn hidden(command: &mut Command, priority: Priority) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(match priority {
            Priority::Normal => CREATE_NO_WINDOW,
            Priority::Probe => CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS,
        });
    }
    #[cfg(not(windows))]
    let _ = priority;
    command
}

/// Whether this process can write where only an administrator can.
///
/// Asked by opening `HKLM\SOFTWARE` for writing, which is the permission the
/// question is really about: a program that can write there is running with the
/// administrator token, and one that cannot will be refused by everything else
/// that needs it. It is a read of the process token in practice, and it costs a
/// registry open — no extra dependency, no new process.
///
/// The store's manifest asks Windows for `requireAdministrator`, so this is
/// `true` for every installed copy. It can be `false` while developing, where
/// the binary runs straight from `cargo`, and that is exactly the case worth
/// naming instead of letting a helper fail with a permissions error nobody can
/// place.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};
    use winreg::RegKey;

    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags("SOFTWARE", KEY_READ | KEY_WRITE)
        .is_ok()
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    true
}

/// Requests elevation through Windows UAC while keeping the PowerShell helper
/// hidden. The target path has already been resolved by the backend.
pub fn launch_elevated(executable: &Path, arguments: &[String]) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::logger::info(
            "process",
            format!("Solicitando elevación para {}", executable.display()),
        );
        let escaped_path = executable.to_string_lossy().replace('\'', "''");
        let escaped_arguments = arguments
            .iter()
            .map(|argument| format!("'{}'", argument.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        let argument_clause = if arguments.is_empty() {
            String::new()
        } else {
            format!(" -ArgumentList @({escaped_arguments})")
        };
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ Start-Process -FilePath '{escaped_path}'{argument_clause} -Verb RunAs }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
        );
        let mut command = Command::new("powershell.exe");
        background(&mut command);
        let output = command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .output()
            .map_err(|error| {
                format!(
                    "Windows no pudo iniciar la solicitud de elevación para '{}': {error}",
                    executable.display()
                )
            })?;

        if output.status.success() {
            return Ok(());
        }

        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lowered = detail.to_lowercase();
        if lowered.contains("cancel") || lowered.contains("1223") {
            return Err("La solicitud de permisos de administrador fue cancelada por el usuario; Windows no inició la aplicación.".into());
        }
        Err(format!(
            "Windows rechazó la ejecución con permisos de administrador{}",
            if detail.is_empty() {
                ". No se recibió información adicional del sistema.".to_string()
            } else {
                format!(": {detail}")
            }
        ))
    }

    #[cfg(not(windows))]
    {
        let _ = executable;
        let _ = arguments;
        Err("La ejecución elevada solo está disponible en Windows.".into())
    }
}

/// Starts a command through the already-running Explorer shell. On Windows,
/// Explorer normally owns the interactive user's medium-integrity token, so
/// this is the appropriate fallback for per-user uninstallers rejected when
/// WinSlimCenter itself is running elevated. Launcher scripts go this way too:
/// Explorer also holds the current environment, PATH changes included.
pub fn launch_as_interactive_user(
    executable: &Path,
    arguments: &str,
    working_directory: Option<&Path>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let escape = |value: &str| value.replace('\'', "''");
        let executable_text = executable.to_string_lossy();
        let working_text = working_directory
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        crate::logger::info(
            "process-user",
            format!(
                "Solicitando ejecución con el usuario interactivo: ejecutable={}, argumentos={arguments}, carpeta={working_text}",
                executable.display()
            ),
        );
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ $shell = New-Object -ComObject Shell.Application; $shell.ShellExecute('{}', '{}', '{}', 'open', 1) }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}",
            escape(&executable_text),
            escape(arguments),
            escape(&working_text),
        );
        let mut command = Command::new("powershell.exe");
        background(&mut command);
        let output = command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .output()
            .map_err(|error| {
                format!(
                    "Windows no pudo contactar con el shell del usuario para ejecutar '{}': {error}",
                    executable.display()
                )
            })?;
        if output.status.success() {
            crate::logger::info(
                "process-user",
                format!("Solicitud aceptada por Explorer: {}", executable.display()),
            );
            return Ok(());
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if detail.is_empty() {
            format!(
                "Explorer no pudo iniciar '{}' con el usuario interactivo.",
                executable.display()
            )
        } else {
            format!(
                "Explorer no pudo iniciar '{}': {detail}",
                executable.display()
            )
        })
    }

    #[cfg(not(windows))]
    {
        let _ = (executable, arguments, working_directory);
        Err("La ejecución con el usuario interactivo solo está disponible en Windows.".into())
    }
}

/// How a program started by [`run_unelevated_and_wait`] came to an end.
pub enum UnelevatedExit {
    /// It finished on its own with this exit code.
    Finished(Option<i32>),
    /// `cancel` was raised first and its process tree was terminated.
    Cancelled(std::io::Result<()>),
}

/// Runs a program with the user's standard (non-elevated) rights and waits for
/// it, returning its real exit code.
///
/// WinSlimCenter always runs elevated and every process it spawns inherits that
/// token. A few setups refuse it outright: Spotify's stops with "Please install
/// Spotify using a normal account instead of an Administrator account" (its
/// WinGet manifest says `ElevationRequirement: elevationProhibited`). Explorer's
/// token is the one a double click would use, so it goes first. When there is
/// no Explorer, Explorer is elevated itself (built-in Administrator without
/// Admin Approval Mode) or the Secondary Logon service is off, a SAFER "normal
/// user" copy of the store's own token at medium integrity is used, which is
/// what `runas /trustlevel:0x20000` does. Both keep the same user, so HKCU and
/// `%APPDATA%` are the ones the store sees.
///
/// Unlike [`launch_as_interactive_user`], the process handle stays here: the
/// wait ends with the program itself and the exit code is its own.
pub fn run_unelevated_and_wait(
    executable: &Path,
    arguments: &str,
    working_directory: Option<&Path>,
    hidden: bool,
    cancel: &AtomicBool,
) -> Result<UnelevatedExit, String> {
    #[cfg(windows)]
    {
        let started = unelevated::start(executable, arguments, working_directory, hidden)?;
        crate::logger::info(
            "process-user",
            format!(
                "Proceso iniciado sin permisos de administrador ({}): ejecutable={}, argumentos={arguments}, pid={}",
                started.how,
                executable.display(),
                started.pid
            ),
        );
        loop {
            if cancel.load(Ordering::SeqCst) {
                crate::logger::warn(
                    "process-user",
                    format!(
                        "Cancelación solicitada: ejecutable={}, pid={}",
                        executable.display(),
                        started.pid
                    ),
                );
                let termination = terminate_process_tree(started.pid);
                let _ = unelevated::wait(&started, 5_000);
                return Ok(UnelevatedExit::Cancelled(termination));
            }
            if let Some(code) = unelevated::wait(&started, 150)? {
                return Ok(UnelevatedExit::Finished(Some(code)));
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (executable, arguments, working_directory, hidden, cancel);
        Err("La ejecución sin permisos de administrador solo está disponible en Windows.".into())
    }
}

#[cfg(windows)]
mod unelevated {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Security::AppLocker::{
        SaferCloseLevel, SaferComputeTokenFromLevel, SaferCreateLevel,
        SAFER_COMPUTE_TOKEN_FROM_LEVEL_FLAGS, SAFER_LEVELID_NORMALUSER, SAFER_LEVEL_OPEN,
        SAFER_SCOPEID_USER,
    };
    use windows::Win32::Security::{
        AllocateAndInitializeSid, DuplicateTokenEx, FreeSid, GetLengthSid, GetTokenInformation,
        SecurityImpersonation, SetTokenInformation, TokenElevation, TokenIntegrityLevel,
        TokenPrimary, PSID, SAFER_LEVEL_HANDLE, SECURITY_MANDATORY_LABEL_AUTHORITY,
        SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, CreateProcessWithTokenW, GetExitCodeProcess, OpenProcess,
        OpenProcessToken, WaitForSingleObject, CREATE_PROCESS_LOGON_FLAGS,
        PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
        STARTF_USESHOWWINDOW, STARTUPINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetShellWindow, GetWindowThreadProcessId, SW_HIDE,
    };

    // winnt.h: SECURITY_MANDATORY_MEDIUM_RID and SE_GROUP_INTEGRITY. Spelled
    // out to avoid pulling in the whole SystemServices module for two numbers.
    const MEDIUM_INTEGRITY_RID: u32 = 0x2000;
    const SE_GROUP_INTEGRITY: u32 = 0x20;

    pub struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub struct Started {
        process: Owned,
        pub pid: u32,
        pub how: &'static str,
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn is_elevated(token: HANDLE) -> bool {
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned = 0u32;
        unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        }
        // A token whose state cannot be read is not trusted to be standard.
        .map(|()| elevation.TokenIsElevated != 0)
        .unwrap_or(true)
    }

    /// A primary copy of the token of the process that owns the desktop:
    /// Explorer, with the user's filtered rights under UAC.
    fn shell_token() -> Result<Owned, String> {
        let shell = unsafe { GetShellWindow() };
        if shell.is_invalid() {
            return Err("no hay escritorio de Explorer en esta sesión".into());
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(shell, Some(&mut pid)) };
        if pid == 0 {
            return Err("no se pudo identificar el proceso de Explorer".into());
        }
        let process = Owned(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .map_err(|error| format!("no se pudo abrir Explorer (pid {pid}): {error}"))?,
        );
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut token) }
            .map_err(|error| format!("no se pudo leer el token de Explorer: {error}"))?;
        let token = Owned(token);
        if is_elevated(token.0) {
            return Err("Explorer también se ejecuta con permisos de administrador".into());
        }
        let mut primary = HANDLE::default();
        unsafe {
            DuplicateTokenEx(
                token.0,
                TOKEN_QUERY
                    | TOKEN_DUPLICATE
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            )
        }
        .map_err(|error| format!("no se pudo duplicar el token de Explorer: {error}"))?;
        Ok(Owned(primary))
    }

    /// The store's own token as a SAFER "normal user": the Administrators group
    /// left deny-only and the admin privileges removed. The integrity label is
    /// set to medium explicitly instead of trusting SAFER to lower it.
    fn standard_user_token() -> Result<Owned, String> {
        let mut level = SAFER_LEVEL_HANDLE::default();
        unsafe {
            SaferCreateLevel(
                SAFER_SCOPEID_USER,
                SAFER_LEVELID_NORMALUSER,
                SAFER_LEVEL_OPEN,
                &mut level,
                None,
            )
        }
        .map_err(|error| format!("SAFER no pudo crear el nivel de usuario estándar: {error}"))?;
        let mut token = HANDLE::default();
        let computed = unsafe {
            SaferComputeTokenFromLevel(
                level,
                None,
                &mut token,
                SAFER_COMPUTE_TOKEN_FROM_LEVEL_FLAGS(0),
                None,
            )
        };
        unsafe {
            let _ = SaferCloseLevel(level);
        }
        computed.map_err(|error| {
            format!("SAFER no pudo calcular el token de usuario estándar: {error}")
        })?;
        let token = Owned(token);

        let mut medium = PSID::default();
        unsafe {
            AllocateAndInitializeSid(
                &SECURITY_MANDATORY_LABEL_AUTHORITY,
                1,
                MEDIUM_INTEGRITY_RID,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut medium,
            )
        }
        .map_err(|error| format!("no se pudo crear la etiqueta de integridad media: {error}"))?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: medium,
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        let size =
            std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(medium) };
        let labelled = unsafe {
            SetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                &label as *const TOKEN_MANDATORY_LABEL as *const c_void,
                size,
            )
        };
        unsafe {
            FreeSid(medium);
        }
        labelled
            .map_err(|error| format!("no se pudo bajar el token a integridad media: {error}"))?;
        Ok(token)
    }

    fn started(info: PROCESS_INFORMATION, how: &'static str) -> Started {
        unsafe {
            let _ = CloseHandle(info.hThread);
        }
        Started {
            process: Owned(info.hProcess),
            pid: info.dwProcessId,
            how,
        }
    }

    pub fn start(
        executable: &Path,
        arguments: &str,
        working_directory: Option<&Path>,
        hidden: bool,
    ) -> Result<Started, String> {
        // No application name: Windows then resolves a bare `msiexec.exe` the
        // usual way (system folders, PATH) instead of only in the working folder.
        let mut line = format!("\"{}\"", executable.display());
        if !arguments.trim().is_empty() {
            line.push(' ');
            line.push_str(arguments.trim());
        }
        let directory: Option<Vec<u16>> = working_directory
            .filter(|path| path.is_dir())
            .map(|path| path.as_os_str().encode_wide().chain(Some(0)).collect());
        let directory_ptr = directory
            .as_ref()
            .map(|wide| PCWSTR(wide.as_ptr()))
            .unwrap_or(PCWSTR::null());
        // Secondary Logon does not take CREATE_NO_WINDOW, so a hidden program is
        // hidden through its first ShowWindow, which also covers a console.
        let mut desktop = wide("winsta0\\default");
        let mut startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        if hidden {
            startup.dwFlags |= STARTF_USESHOWWINDOW;
            startup.wShowWindow = SW_HIDE.0 as u16;
        }

        let mut failures = Vec::new();
        match shell_token() {
            Ok(token) => {
                let mut command_line = wide(&line);
                let mut info = PROCESS_INFORMATION::default();
                match unsafe {
                    CreateProcessWithTokenW(
                        token.0,
                        CREATE_PROCESS_LOGON_FLAGS(0),
                        PCWSTR::null(),
                        Some(PWSTR(command_line.as_mut_ptr())),
                        PROCESS_CREATION_FLAGS(0),
                        None,
                        directory_ptr,
                        &startup,
                        &mut info,
                    )
                } {
                    Ok(()) => return Ok(started(info, "token de Explorer")),
                    Err(error) => failures.push(format!("con el token de Explorer: {error}")),
                }
            }
            Err(error) => failures.push(error),
        }

        crate::logger::warn(
            "process-user",
            format!(
                "Sin el token de Explorer ({}); se usa un token de usuario estándar",
                failures.join("; ")
            ),
        );
        let token = standard_user_token().map_err(|error| {
            failures.push(error);
            failures.join("; ")
        })?;
        let mut command_line = wide(&line);
        let mut info = PROCESS_INFORMATION::default();
        match unsafe {
            CreateProcessAsUserW(
                Some(token.0),
                PCWSTR::null(),
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                false,
                PROCESS_CREATION_FLAGS(0),
                None,
                directory_ptr,
                &startup,
                &mut info,
            )
        } {
            Ok(()) => Ok(started(info, "token de usuario estándar")),
            Err(error) => {
                failures.push(format!("con el token de usuario estándar: {error}"));
                Err(failures.join("; "))
            }
        }
    }

    /// Waits up to `milliseconds` and returns the exit code once it has ended.
    pub fn wait(started: &Started, milliseconds: u32) -> Result<Option<i32>, String> {
        let event = unsafe { WaitForSingleObject(started.process.0, milliseconds) };
        if event == WAIT_TIMEOUT {
            return Ok(None);
        }
        if event != WAIT_OBJECT_0 {
            return Err(format!(
                "No se pudo esperar al proceso {}: {}",
                started.pid,
                windows::core::Error::from_win32()
            ));
        }
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(started.process.0, &mut code) }.map_err(|error| {
            format!(
                "No se pudo leer el código de salida del proceso {}: {error}",
                started.pid
            )
        })?;
        Ok(Some(code as i32))
    }
}

/// Programs that keep opening a console window despite CREATE_NO_WINDOW because
/// Windows resolves them through a Store app execution alias. Only these need
/// the much slower Windows Script Host detour; everything else is spawned
/// directly, which avoids five temporary files and two extra processes per call.
const APP_EXECUTION_ALIASES: [&str; 1] = ["winget.exe"];

/// WinGet shares source/package state across invocations. Running catalog
/// detection, update checks and an installation at the same time adds heavy
/// contention and has produced inconsistent results, so every in-process
/// invocation goes through this gate.
static WINGET_EXECUTION_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn needs_script_host(program: &str) -> bool {
    let name = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    APP_EXECUTION_ALIASES.contains(&name.as_str())
}

/// Runs a console program without showing a window and captures its output.
///
/// Store app execution aliases (winget.exe) go through Windows Script Host with
/// window style 0, because CREATE_NO_WINDOW alone still lets them pop up Windows
/// Terminal. Every other program is spawned directly with CREATE_NO_WINDOW.
pub fn hidden_output(program: &str, args: &[&str]) -> std::io::Result<CapturedOutput> {
    hidden_output_impl(program, args, None, None, Priority::Normal)
}

pub fn hidden_output_cancelable(
    program: &str,
    args: &[&str],
    cancel: &AtomicBool,
) -> std::io::Result<CapturedOutput> {
    hidden_output_impl(program, args, Some(cancel), None, Priority::Normal)
}

/// Runs a read-only helper with a hard upper bound. This is intended for
/// discovery/metadata probes; installers and uninstallers have their own
/// cancellation and waiting semantics and must not be routed through it.
pub fn hidden_output_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<CapturedOutput> {
    hidden_output_impl(program, args, None, Some(timeout), Priority::Probe)
}

pub fn hidden_winget_output(args: &[&str]) -> std::io::Result<CapturedOutput> {
    let _guard = WINGET_EXECUTION_LOCK.lock();
    hidden_output_impl("winget.exe", args, None, None, Priority::Normal)
}

pub fn hidden_winget_output_cancelable(
    args: &[&str],
    cancel: &AtomicBool,
) -> std::io::Result<CapturedOutput> {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(CapturedOutput {
                stdout: Vec::new(),
                stderr: b"Operation cancelled by the user".to_vec(),
                code: Some(1223),
            });
        }
        if let Some(_guard) = WINGET_EXECUTION_LOCK.try_lock_for(Duration::from_millis(100)) {
            // Avoid launching a process if cancellation raced with acquisition.
            if cancel.load(Ordering::SeqCst) {
                return Ok(CapturedOutput {
                    stdout: Vec::new(),
                    stderr: b"Operation cancelled by the user".to_vec(),
                    code: Some(1223),
                });
            }
            return hidden_output_impl("winget.exe", args, Some(cancel), None, Priority::Normal);
        }
    }
}

/// The deadline covers both waiting for the serialized WinGet slot and the
/// probe itself. Read-only metadata work therefore remains bounded even while
/// another operation owns WinGet.
pub fn hidden_winget_output_timeout(
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<CapturedOutput> {
    let started = Instant::now();
    let Some(_guard) = WINGET_EXECUTION_LOCK.try_lock_for(timeout) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "WinGet no quedó disponible durante {} segundos",
                timeout.as_secs()
            ),
        ));
    };
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "WinGet no quedó disponible durante {} segundos",
                timeout.as_secs()
            ),
        ));
    }
    hidden_output_impl("winget.exe", args, None, Some(remaining), Priority::Probe)
}

/// Runs an elevated command through UAC and waits for it to finish, returning
/// the real exit code. Required by uninstallers registered per-machine, which
/// fail with ERROR_ELEVATION_REQUIRED / ERROR_ACCESS_DENIED when WinSlimCenter
/// itself is not elevated.
pub fn run_elevated_and_wait(
    executable: &Path,
    arguments: &str,
    working_directory: Option<&Path>,
) -> Result<Option<i32>, String> {
    #[cfg(windows)]
    {
        let escape = |value: &str| value.replace('\'', "''");
        let mut start_process = format!(
            "Start-Process -FilePath '{}' -Verb RunAs -Wait -PassThru",
            escape(&executable.to_string_lossy())
        );
        if !arguments.trim().is_empty() {
            start_process.push_str(&format!(" -ArgumentList '{}'", escape(arguments.trim())));
        }
        // A bare program name such as `MsiExec.exe` has an empty parent, and
        // PowerShell rejects an empty -WorkingDirectory.
        if let Some(directory) = working_directory.filter(|path| path.is_dir()) {
            start_process.push_str(&format!(
                " -WorkingDirectory '{}'",
                escape(&directory.to_string_lossy())
            ));
        }
        crate::logger::info(
            "process-elevated",
            format!(
                "Ejecutando con elevación y espera: ejecutable={}, argumentos={arguments}",
                executable.display()
            ),
        );
        let script = format!(
            "$ErrorActionPreference='Stop'; try {{ $process = {start_process}; exit $process.ExitCode }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1223 }}"
        );
        let mut command = Command::new("powershell.exe");
        background(&mut command);
        let output = command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .output()
            .map_err(|error| {
                format!(
                    "Windows no pudo iniciar la solicitud de elevación para '{}': {error}",
                    executable.display()
                )
            })?;
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let code = output.status.code();
        crate::logger::info(
            "process-elevated",
            format!(
                "Elevación finalizada: ejecutable={}, código={code:?}, detalle={detail}",
                executable.display()
            ),
        );
        if code == Some(1223) {
            return Err(
                "La solicitud de permisos de administrador fue cancelada o rechazada por el usuario."
                    .into(),
            );
        }
        Ok(code)
    }

    #[cfg(not(windows))]
    {
        let _ = (executable, arguments, working_directory);
        Err("La ejecución elevada solo está disponible en Windows.".into())
    }
}

/// Runs a program registered by Windows and waits for it, without a console
/// window and without a shell in the middle.
///
/// The argument tail is handed to Windows verbatim because the registry stores
/// it already quoted the way Windows expects. Routing it through `cmd /C` used
/// to corrupt it: Rust escapes an inner quote as `\"`, which is C runtime
/// syntax that the `cmd` parser does not understand, so every uninstaller whose
/// path contains a space died instantly with "no se reconoce como un comando
/// interno o externo".
///
/// Neither stream is piped, so the wait ends when the program itself ends: a
/// setup that leaves a helper running in the background can no longer hold the
/// call open by keeping an inherited pipe alive.
pub fn run_hidden_and_wait(
    executable: &Path,
    arguments: &str,
    working_directory: Option<&Path>,
) -> std::io::Result<Option<i32>> {
    let mut command = Command::new(executable);
    background(&mut command);
    let arguments = arguments.trim();
    if !arguments.is_empty() {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.raw_arg(arguments);
        }
        #[cfg(not(windows))]
        command.args(arguments.split_whitespace());
    }
    // A bare program name such as `MsiExec.exe` has an empty parent.
    if let Some(directory) = working_directory.filter(|path| path.is_dir()) {
        command.current_dir(directory);
    }
    let status = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(status.code())
}

/// What was running inside an application's folder before its installer ran, so
/// that it can be put back afterwards.
#[derive(Debug, Default, Clone)]
pub struct StoppedApplication {
    /// Windows services whose binary lives in the folder and were running.
    pub services: Vec<String>,
    /// Whether any ordinary process of the application was running.
    pub had_processes: bool,
}

impl StoppedApplication {
    pub fn was_running(&self) -> bool {
        self.had_processes || !self.services.is_empty()
    }
}

/// Stops everything running out of an application's own folder.
///
/// Windows Installer cannot replace a file another process holds open, and run
/// silently it has no way to ask: it works for seventeen seconds and rolls the
/// whole thing back with error 1603, which is what an Epic Games Launcher
/// update did. An installer with a window would have offered to close the
/// program; this is the store making the same offer on its behalf.
///
/// Only what lives inside the folder is touched, matched by the executable's
/// real path rather than by name, so a program that merely shares a name with
/// the one being updated is never in the line of fire.
#[cfg(windows)]
pub fn stop_application_at(folder: &Path) -> StoppedApplication {
    let mut stopped = StoppedApplication::default();
    let folder_text = folder.to_string_lossy().trim_end_matches('\\').to_string();
    if folder_text.len() < 4 {
        return stopped;
    }
    let quoted = folder_text.replace('\'', "''");
    // The prefix is compared against the folder plus its separator, so that
    // `…\Epic Games` cannot match `…\Epic Games Extra`.
    let script = format!(
        r#"$ErrorActionPreference='SilentlyContinue';
$prefix = '{quoted}' + '\';
$services = Get-CimInstance Win32_Service | Where-Object {{ $_.PathName -and ($_.PathName -replace '^"','') -like ($prefix + '*') -and $_.State -eq 'Running' }};
foreach ($service in $services) {{ Stop-Service -Name $service.Name -Force; [Console]::Out.WriteLine('SERVICE:' + $service.Name) }};
$processes = Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -and $_.ExecutablePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) }};
foreach ($process in $processes) {{ Stop-Process -Id $process.ProcessId -Force; [Console]::Out.WriteLine('PROCESS:' + $process.Name) }};"#
    );
    let Ok(output) = hidden_output(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script.as_str(),
        ],
    ) else {
        return stopped;
    };
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        match line.trim().split_once(':') {
            Some(("SERVICE", name)) => stopped.services.push(name.to_string()),
            Some(("PROCESS", _)) => stopped.had_processes = true,
            _ => {}
        }
    }
    if stopped.was_running() {
        crate::logger::info(
            "process-stop",
            format!(
                "Detenido lo que corría en {}: servicios={:?}, procesos={}",
                folder.display(),
                stopped.services,
                stopped.had_processes
            ),
        );
    }
    stopped
}

#[cfg(not(windows))]
pub fn stop_application_at(_folder: &Path) -> StoppedApplication {
    StoppedApplication::default()
}

/// How many processes are running out of a folder, without touching any of them.
///
/// Asked before an operation rather than during it: a packaged application that
/// is open turns an update into something Windows will only finish later, and
/// the user deserves to be told that before the download starts, not after.
pub fn processes_running_at(folder: &Path) -> usize {
    processes_running_in(&[folder.to_path_buf()])
        .first()
        .copied()
        .unwrap_or(0)
}

/// `processes_running_at` for several folders, reading the process list once.
///
/// An update of everything asks about every application in it, and a
/// PowerShell per application kept the confirmation waiting for seconds. The
/// counts come back in the order of `folders`; a folder too short to be an
/// installation, or a PowerShell that does not answer, counts as nothing
/// running, exactly as the single question always did.
#[cfg(windows)]
pub fn processes_running_in(folders: &[PathBuf]) -> Vec<usize> {
    let mut counts = vec![0; folders.len()];
    // The comparison stays inside PowerShell, as it always did: only digits
    // travel back, so no console code page can mangle a path on the way.
    let prefixes: Vec<(usize, String)> = folders
        .iter()
        .enumerate()
        .filter_map(|(index, folder)| {
            let text = folder.to_string_lossy().trim_end_matches('\\').to_string();
            (text.len() >= 4).then(|| (index, text.replace('\'', "''")))
        })
        .collect();
    if prefixes.is_empty() {
        return counts;
    }
    // The prefix is compared against the folder plus its separator, so that
    // `…\Epic Games` cannot match `…\Epic Games Extra`.
    let list = prefixes
        .iter()
        .map(|(_, quoted)| format!("('{quoted}' + '\\')"))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        r#"$ErrorActionPreference='SilentlyContinue';
$paths = @(Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath }} | ForEach-Object {{ $_.ExecutablePath }});
foreach ($prefix in @({list})) {{ [Console]::Out.WriteLine(@($paths | Where-Object {{ $_.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) }}).Count) }};"#
    );
    let Ok(output) = hidden_output(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script.as_str(),
        ],
    ) else {
        return counts;
    };
    let answers: Vec<usize> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    // One answer per folder or none at all: a partial answer cannot be matched
    // back to its folders with any confidence.
    if answers.len() == prefixes.len() {
        for ((index, _), count) in prefixes.iter().zip(answers) {
            counts[*index] = count;
        }
    }
    counts
}

#[cfg(not(windows))]
pub fn processes_running_in(folders: &[PathBuf]) -> Vec<usize> {
    vec![0; folders.len()]
}

/// Closes what runs out of a folder, asking before insisting.
///
/// `stop_application_at` kills outright, which is the right answer for an
/// installer about to overwrite files nobody may hold open. This one is for the
/// application the user is looking at: it closes the window first and gives the
/// program a few seconds to put its own house in order, because the alternative
/// is taking a half-written message away from somebody who only wanted to
/// install an update. Anything still there when the grace period ends is
/// stopped, since the operation cannot proceed while it runs.
#[cfg(windows)]
pub fn close_application_at(folder: &Path, grace: std::time::Duration) -> StoppedApplication {
    let mut stopped = StoppedApplication::default();
    let folder_text = folder.to_string_lossy().trim_end_matches('\\').to_string();
    if folder_text.len() < 4 {
        return stopped;
    }
    let quoted = folder_text.replace('\'', "''");
    let grace_ms = grace.as_millis().min(30_000).max(500);
    let script = format!(
        r#"$ErrorActionPreference='SilentlyContinue';
$prefix = '{quoted}' + '\';
function Ours {{ Get-Process | Where-Object {{ $_.Path -and $_.Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) }} }};
$running = @(Ours);
if ($running.Count -eq 0) {{ return }};
[Console]::Out.WriteLine('RUNNING:' + $running.Count);
foreach ($process in $running) {{ $null = $process.CloseMainWindow() }};
$deadline = (Get-Date).AddMilliseconds({grace_ms});
while ((Get-Date) -lt $deadline -and @(Ours).Count -gt 0) {{ Start-Sleep -Milliseconds 250 }};
foreach ($process in @(Ours)) {{ Stop-Process -Id $process.Id -Force; [Console]::Out.WriteLine('FORCED:' + $process.Name) }};"#
    );
    let Ok(output) = hidden_output(
        "powershell.exe",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script.as_str(),
        ],
    ) else {
        return stopped;
    };
    let mut forced: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        match line.trim().split_once(':') {
            Some(("RUNNING", _)) => stopped.had_processes = true,
            Some(("FORCED", name)) => forced.push(name.to_string()),
            _ => {}
        }
    }
    if stopped.had_processes {
        crate::logger::info(
            "process-close",
            if forced.is_empty() {
                format!("Cerrado lo que corría en {}.", folder.display())
            } else {
                format!(
                    "Cerrado lo que corría en {}; hubo que forzar: {}.",
                    folder.display(),
                    forced.join(", ")
                )
            },
        );
    }
    stopped
}

#[cfg(not(windows))]
pub fn close_application_at(_folder: &Path, _grace: std::time::Duration) -> StoppedApplication {
    StoppedApplication::default()
}

/// Starts the services stopped above, once the installer has finished with
/// them. A service the new version renamed or removed simply fails to start and
/// is reported, never treated as a failed installation.
#[cfg(windows)]
pub fn start_services(services: &[String]) {
    for name in services {
        let script = format!("Start-Service -Name '{}'", name.replace('\'', "''"));
        let started = hidden_output(
            "powershell.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script.as_str(),
            ],
        );
        match started {
            Ok(output) if output.success() => {
                crate::logger::info("process-stop", format!("Servicio reiniciado: {name}"))
            }
            _ => crate::logger::warn(
                "process-stop",
                format!("No se pudo reiniciar el servicio {name}; puede que ya no exista."),
            ),
        }
    }
}

#[cfg(not(windows))]
pub fn start_services(_services: &[String]) {}

pub fn terminate_process_tree(pid: u32) -> std::io::Result<()> {
    crate::logger::warn(
        "process",
        format!("Terminando árbol de procesos: pid={pid}"),
    );
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill.exe");
        background(&mut command);
        let output = command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()?;
        crate::logger::debug(
            "process",
            format!(
                "taskkill finalizó: pid={pid}, código={:?}, stdout={}, stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        );
        if output.status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "taskkill terminó con código {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }
    #[cfg(not(windows))]
    {
        let status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other("kill no pudo terminar el proceso"))
        }
    }
}

/// Spawns the program straight away with CREATE_NO_WINDOW and captures its
/// output. Cancellation terminates the whole process tree so child installers
/// do not survive the parent.
///
/// Both pipes are drained by their own thread from the moment the process
/// starts. A Windows pipe holds about 4 KB, and a program that fills it blocks
/// on its next write: waiting for the process to exit before reading deadlocked
/// WinSlimCenter for ever against anything talkative — the Start Menu shortcut
/// sweep alone writes some 70 KB, which is why every uninstall that reached the
/// cleanup stage hung with the spinner still turning.
fn direct_hidden_output(
    program: &str,
    args: &[&str],
    cancel: Option<&AtomicBool>,
    timeout: Option<Duration>,
    priority: Priority,
) -> std::io::Result<CapturedOutput> {
    use std::io::Read;

    let mut command = Command::new(program);
    hidden(&mut command, priority);
    let mut child = command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let drain = |stream: Option<Box<dyn Read + Send>>| {
        stream.map(|mut stream| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = stream.read_to_end(&mut buffer);
                buffer
            })
        })
    };
    let stdout_reader = drain(
        child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
    );
    let stderr_reader = drain(
        child
            .stderr
            .take()
            .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
    );

    let started = Instant::now();
    let mut cancelled = false;
    let mut timed_out = false;
    let status = if cancel.is_some() || timeout.is_some() {
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                cancelled = true;
                if terminate_process_tree(child.id()).is_err() {
                    let _ = child.kill();
                }
                break child.wait()?;
            }
            if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                timed_out = true;
                if terminate_process_tree(child.id()).is_err() {
                    let _ = child.kill();
                }
                break child.wait()?;
            }
            match child.try_wait()? {
                Some(status) => break status,
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    } else {
        // Most probes are not cancellable. Let the OS wake this thread when
        // they finish instead of polling every 100 ms for their whole lifetime.
        child.wait()?
    };
    // The readers end on their own once the process closes its side of the pipe,
    // which killing the tree also guarantees.
    let collect = |reader: Option<std::thread::JoinHandle<Vec<u8>>>| {
        reader
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default()
    };
    let output = CapturedOutput {
        stdout: collect(stdout_reader),
        stderr: collect(stderr_reader),
        code: status.code(),
    };
    let mut stderr = output.stderr;
    let mut code = output.code;
    if cancelled {
        code = Some(1223);
        stderr.extend_from_slice(b"Operation cancelled by the user");
    }
    crate::logger::debug(
        "process",
        format!(
            "Proceso oculto terminado: programa={program}, código={code:?}, stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout)
                .chars()
                .take(4000)
                .collect::<String>(),
            String::from_utf8_lossy(&stderr)
                .chars()
                .take(4000)
                .collect::<String>()
        ),
    );
    if timed_out {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "El proceso {program} superó el tiempo límite de {} segundos",
                timeout.unwrap_or_default().as_secs()
            ),
        ));
    }
    Ok(CapturedOutput {
        stdout: output.stdout,
        stderr,
        code,
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn system32(program: &str) -> PathBuf {
        PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
            .join("System32")
            .join(program)
    }

    fn system_cmd() -> PathBuf {
        system32("cmd.exe")
    }

    #[test]
    fn an_unelevated_program_returns_its_own_exit_code() {
        let cancel = AtomicBool::new(false);
        let outcome = run_unelevated_and_wait(&system_cmd(), "/c exit 7", None, true, &cancel)
            .expect("no se pudo iniciar cmd sin permisos de administrador");
        assert!(matches!(outcome, UnelevatedExit::Finished(Some(7))));
    }

    #[test]
    fn an_unelevated_program_runs_at_medium_integrity() {
        // findstr exits with 0 when the label is among the token's groups and
        // with 1 when it is not. S-1-16-8192 is medium, S-1-16-12288 the label
        // of an elevated token: the meaningful check when the tests run
        // elevated, like the store. Full paths, because a PATH with Git's
        // `usr\bin` first hands cmd a `whoami` that does not know `/groups`.
        let label_present = |label: &str| {
            let cancel = AtomicBool::new(false);
            let arguments = format!(
                "/c {} /groups | {} {label} >nul",
                system32("whoami.exe").display(),
                system32("findstr.exe").display()
            );
            match run_unelevated_and_wait(&system_cmd(), &arguments, None, true, &cancel)
                .expect("no se pudo iniciar cmd sin permisos de administrador")
            {
                UnelevatedExit::Finished(Some(0)) => true,
                UnelevatedExit::Finished(Some(1)) => false,
                UnelevatedExit::Finished(code) => panic!("whoami/findstr terminó con {code:?}"),
                UnelevatedExit::Cancelled(_) => panic!("nadie canceló la comprobación"),
            }
        };
        assert!(label_present("S-1-16-8192"), "el proceso no corre con integridad media");
        assert!(!label_present("S-1-16-12288"), "el proceso conserva la integridad alta");
    }

    #[test]
    fn a_cancelled_unelevated_program_is_terminated() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            trigger.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let outcome = run_unelevated_and_wait(
            &system_cmd(),
            "/c ping -n 30 127.0.0.1 >nul",
            None,
            true,
            &cancel,
        )
        .expect("no se pudo iniciar cmd sin permisos de administrador");
        assert!(matches!(outcome, UnelevatedExit::Cancelled(Ok(()))));
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "el proceso cancelado siguió vivo"
        );
    }

    #[test]
    fn a_talkative_hidden_process_does_not_deadlock_on_its_own_output() {
        // Far more than the ~4 KB a Windows pipe holds: this is the shape of the
        // Start Menu sweep that used to freeze every uninstall.
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let captured = hidden_output(
                "powershell.exe",
                &[
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "1..4000 | ForEach-Object { 'x' * 40 }",
                ],
            );
            let _ = sender.send(captured.map(|output| output.stdout.len()));
        });

        let captured = receiver
            .recv_timeout(Duration::from_secs(120))
            .expect("la captura se quedó bloqueada esperando a un proceso que no puede escribir")
            .expect("no se pudo ejecutar powershell");
        assert!(captured > 100_000, "solo se capturaron {captured} bytes");
    }

    #[test]
    fn a_read_only_probe_is_terminated_when_its_deadline_expires() {
        let started = Instant::now();
        let error = hidden_output_timeout(
            "powershell.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ],
            Duration::from_millis(300),
        )
        .err()
        .expect("el proceso debió superar el tiempo límite");

        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "el proceso de prueba no fue terminado a tiempo"
        );
    }

    #[test]
    fn a_read_only_probe_yields_the_processor_and_other_helpers_do_not() {
        let class_of = |output: std::io::Result<CapturedOutput>| {
            String::from_utf8_lossy(&output.expect("no se pudo ejecutar powershell").stdout)
                .trim()
                .to_string()
        };
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Process -Id $PID).PriorityClass",
        ];
        assert_eq!(
            class_of(hidden_output_timeout("powershell.exe", &args, Duration::from_secs(60))),
            "BelowNormal"
        );
        assert_eq!(class_of(hidden_output("powershell.exe", &args)), "Normal");
    }

    #[test]
    fn a_registered_uninstaller_whose_path_has_spaces_really_runs() {
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-uninstall-test-{}",
            std::process::id()
        ));
        let directory = root.join("carpeta con espacios");
        std::fs::create_dir_all(&directory).unwrap();
        // A real executable, because Windows resolves batch files by other rules.
        let uninstaller = directory.join("unins000.exe");
        std::fs::copy(r"C:\Windows\System32\cmd.exe", &uninstaller).unwrap();

        let code = run_hidden_and_wait(&uninstaller, "/C exit 7", uninstaller.parent()).unwrap();

        assert_eq!(
            code,
            Some(7),
            "el desinstalador registrado no llegó a ejecutarse"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn processes_are_counted_per_folder_in_a_single_look() {
        let root = std::env::temp_dir().join(format!(
            "winslimcenter-running-test-{}",
            std::process::id()
        ));
        // An apostrophe and an accent: the folder travels inside a quoted
        // PowerShell string, and a user profile is where these turn up. The
        // process runs in the longer name, so the shorter one, which begins
        // the same, must not be credited with it.
        let folder = root.join("carpeta d'Ána");
        let lookalike = root.join("carpeta d'Ána gemela");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&lookalike).unwrap();
        let program = lookalike.join("abierta.exe");
        std::fs::copy(r"C:\Windows\System32\cmd.exe", &program).unwrap();
        let mut running = Command::new(&program)
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let counts = processes_running_in(&[
            PathBuf::from(r"C:\"),
            folder.clone(),
            lookalike.clone(),
            root.join("no existe"),
        ]);
        let single = processes_running_at(&lookalike);
        let _ = running.kill();
        let _ = running.wait();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(counts.len(), 4);
        assert_eq!(counts[0], 0, "una raíz de disco nunca se barre");
        assert_eq!(counts[1], 0, "una carpeta con el mismo comienzo no es la misma");
        assert_eq!(counts[2], 1, "no se vio el proceso que corre en la carpeta");
        assert_eq!(counts[3], 0);
        assert_eq!(single, 1, "la pregunta suelta debe contar lo mismo");
        assert!(processes_running_in(&[]).is_empty());
    }
}

fn hidden_output_impl(
    program: &str,
    args: &[&str],
    cancel: Option<&AtomicBool>,
    timeout: Option<Duration>,
    priority: Priority,
) -> std::io::Result<CapturedOutput> {
    #[cfg(windows)]
    {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        crate::logger::debug(
            "process",
            format!("Ejecutando proceso oculto: programa={program}, argumentos={args:?}"),
        );

        if !needs_script_host(program) {
            return direct_hidden_output(program, args, cancel, timeout, priority);
        }

        let unique = format!(
            "winslim-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        // A private per-call directory keeps the generated script out of the
        // shared %TEMP% namespace, where any other process could swap it between
        // being written and being executed.
        let temp = std::env::temp_dir().join(&unique);
        fs::create_dir_all(&temp)?;
        let cmd_path = temp.join("run.cmd");
        let vbs_path = temp.join("run.vbs");
        let stdout_path = temp.join("run.out");
        let stderr_path = temp.join("run.err");
        let code_path = temp.join("run.code");

        // `cmd.exe` expands %VAR% inside a batch file, so every literal percent
        // sign coming from data has to be doubled or the argument is corrupted.
        let quote = |value: &str| format!("\"{}\"", value.replace('"', "\"\"").replace('%', "%%"));
        let mut invocation = quote(program);
        for arg in args {
            invocation.push(' ');
            invocation.push_str(&quote(arg));
        }
        let cmd_script = format!(
            "@echo off\r\n{invocation} 1>{} 2>{}\r\n>{} echo %errorlevel%\r\n",
            quote(&stdout_path.to_string_lossy()),
            quote(&stderr_path.to_string_lossy()),
            quote(&code_path.to_string_lossy())
        );
        let escaped_cmd_path = cmd_path.to_string_lossy().replace('"', "\"\"");
        let vbs_script = format!(
            "Set shell = CreateObject(\"WScript.Shell\")\r\nresult = shell.Run(Chr(34) & \"{escaped_cmd_path}\" & Chr(34), 0, True)\r\nWScript.Quit result\r\n"
        );
        fs::write(&cmd_path, cmd_script)?;
        fs::write(&vbs_path, vbs_script)?;

        let mut wscript = Command::new("wscript.exe");
        hidden(&mut wscript, priority);
        let mut child = wscript
            .args(["//B", "//NoLogo", &vbs_path.to_string_lossy()])
            .spawn()?;
        crate::logger::debug(
            "process",
            format!(
                "Proceso oculto iniciado: programa={program}, pid={}",
                child.id()
            ),
        );
        let started = Instant::now();
        let mut timed_out = false;
        let run_result: std::io::Result<()> = if cancel.is_some() || timeout.is_some() {
            loop {
                if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    if terminate_process_tree(child.id()).is_err() {
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                    break Ok(());
                }
                if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                    timed_out = true;
                    if terminate_process_tree(child.id()).is_err() {
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                    break Ok(());
                }
                match child.try_wait()? {
                    Some(_) => break Ok(()),
                    None => std::thread::sleep(Duration::from_millis(150)),
                }
            }
        } else {
            child.wait().map(|_| ())
        };
        let stdout = fs::read(&stdout_path).unwrap_or_default();
        let mut stderr = fs::read(&stderr_path).unwrap_or_default();
        let mut code = fs::read_to_string(&code_path)
            .ok()
            .and_then(|value| value.trim().parse::<i32>().ok());
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            code = Some(1223);
            stderr.extend_from_slice(b"Operation cancelled by the user");
        }

        let _ = fs::remove_dir_all(&temp);
        run_result?;
        if timed_out {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "El proceso {program} superó el tiempo límite de {} segundos",
                    timeout.unwrap_or_default().as_secs()
                ),
            ));
        }
        crate::logger::debug(
            "process",
            format!(
                "Proceso oculto terminado: programa={program}, código={code:?}, stdout={}, stderr={}",
                String::from_utf8_lossy(&stdout).chars().take(4000).collect::<String>(),
                String::from_utf8_lossy(&stderr).chars().take(4000).collect::<String>()
            ),
        );
        Ok(CapturedOutput {
            stdout,
            stderr,
            code,
        })
    }

    #[cfg(not(windows))]
    {
        direct_hidden_output(program, args, cancel, timeout, priority)
    }
}
