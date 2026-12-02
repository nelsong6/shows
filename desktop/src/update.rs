//! `shows-desktop update <current>`: at-update's hand-off (`at-app.json`), run from the
//! new release once at-update has switched `current` to it, on every PC it installs on.
//!
//! It moves this PC onto the release in `current`:
//!
//! 1. A player running from a release (at-update's, or the retired launcher's) is asked
//!    to close the way its own close button closes it, which commits the resume position,
//!    and is waited for. A development copy, or one already on this release, is left.
//! 2. The retired launcher's install, `%LOCALAPPDATA%\shows` (its copied versions, channel
//!    junctions and script), is removed once nothing runs from it.
//! 3. A desktop shortcut that started that launcher is pointed at `current`'s player.
//! 4. A player that was closed in step 1 is started again from `current`, and opens paused
//!    on the database's place like any launch. A closed player stays closed.
//!
//! Each step's outcome goes to `shows.log`; at-update runs this in the background and reads
//! no exit code.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, IPersistFile, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, IShellLinkW, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};
use windows::core::{HSTRING, Interface, PWSTR, w};

const ENTRY: &str = "shows-desktop.exe";
/// How long a closing player has to save its place and exit.
const CLOSE_WAIT: Duration = Duration::from_secs(15);
/// How long the new copy has to open its round.
const START_WAIT: Duration = Duration::from_secs(30);

type Error = Box<dyn std::error::Error>;

pub fn run(args: &[String]) -> Result<(), Error> {
    let [current] = args else {
        return Err("usage: shows-desktop update <at-update's current folder>".into());
    };
    let result = update(Path::new(current));
    if let Err(e) = &result {
        log::error!("update: {e}");
    }
    result
}

fn update(current: &Path) -> Result<(), Error> {
    let entry = current.join(ENTRY);
    let release = std::fs::canonicalize(&entry)
        .map_err(|e| format!("{} can't be read: {e}", entry.display()))?;
    let launcher = launcher_install();
    log::info!("update: moving this PC onto {}", release.display());

    // A player an earlier update closed and couldn't reopen is reopened now.
    let reopen = launcher.join(REOPEN);
    let mut restart = false;
    if let Some(running) = running_player()? {
        match classify(&running.image, &release, &launcher) {
            Copy::ThisRelease => log::info!("update: the open player already runs this release"),
            Copy::Development => log::info!(
                "update: the open player is a development copy ({}); left open",
                running.image.display()
            ),
            Copy::Release => {
                log::info!(
                    "update: closing the open player ({})",
                    running.image.display()
                );
                std::fs::create_dir_all(&launcher)
                    .and_then(|()| std::fs::write(&reopen, ""))
                    .map_err(|e| format!("{} wasn't written: {e}", reopen.display()))?;
                running.close()?;
                restart = true;
            }
        }
    } else if reopen.exists() {
        log::info!("update: an earlier update closed the player and didn't reopen it");
        restart = true;
    }

    // A failure here is logged and the rest goes on: the player still moves.
    if let Err(e) = retire_launcher(&launcher) {
        log::error!("update: {e}");
    }
    if let Err(e) = repoint_shortcut(&entry) {
        log::error!("update: {e}");
    }

    if restart {
        let mut player = std::process::Command::new(&entry);
        player.current_dir(current);
        start(player, &shows_control::control_addr()?)?;
        if let Err(e) = std::fs::remove_file(&reopen) {
            log::error!("update: {} wasn't removed: {e}", reopen.display());
        }
    }
    Ok(())
}

/// In the player's local folder: an update closed the player and hasn't yet seen it
/// open again, so the next update starts it.
const REOPEN: &str = "reopen-after-update";

/// The retired launcher's install folder (`scripts/launch-shows.ps1` until at-update).
fn launcher_install() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").unwrap_or_default();
    Path::new(&base).join("shows")
}

#[derive(Debug, PartialEq)]
enum Copy {
    /// The release being moved to: nothing to move.
    ThisRelease,
    /// An installed release (under one of `installs`): moved.
    Release,
    /// Anything else, such as `dev-shows.ps1 desktop`'s build: not the update's.
    Development,
}

/// What the running player's image is. Every at-update release of the app sits
/// beside `release`, in the app's folder. Paths compare in their plain form, so a
/// canonical (`\\?\`) image matches a plain launcher folder.
fn classify(image: &Path, release: &Path, launcher: &Path) -> Copy {
    if same_path(image, release) {
        return Copy::ThisRelease;
    }
    let app = release.parent().and_then(Path::parent);
    if app.is_some_and(|app| under(image, app)) || under(image, launcher) {
        Copy::Release
    } else {
        Copy::Development
    }
}

/// A path without the verbatim prefix `std::fs::canonicalize` gives on Windows.
fn plain(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_string()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    plain(a).eq_ignore_ascii_case(&plain(b))
}

fn under(path: &Path, root: &Path) -> bool {
    let (path, root) = (plain(path), plain(root));
    let root = root.trim_end_matches('\\');
    path.len() > root.len() + 1
        && path.is_char_boundary(root.len())
        && path[..root.len()].eq_ignore_ascii_case(root)
        && path[root.len()..].starts_with('\\')
}

struct Running {
    hwnd: windows::Win32::Foundation::HWND,
    process: HANDLE,
    image: PathBuf,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.process) };
    }
}

impl Running {
    /// Closes the window as its close button does, and waits for the process to end.
    fn close(&self) -> Result<(), Error> {
        unsafe { PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .map_err(|e| format!("couldn't ask the open player to close: {e}"))?;
        let waited = unsafe { WaitForSingleObject(self.process, CLOSE_WAIT.as_millis() as u32) };
        if waited != WAIT_OBJECT_0 {
            return Err(format!(
                "the open player didn't close within {}s; it was left on {}",
                CLOSE_WAIT.as_secs(),
                self.image.display()
            )
            .into());
        }
        log::info!("update: the open player closed");
        Ok(())
    }
}

/// The player window this session has open, found by its window class.
fn running_player() -> Result<Option<Running>, Error> {
    let Ok(hwnd) = (unsafe { FindWindowW(w!("shows-desktop"), None) }) else {
        log::info!("update: no player is open");
        return Ok(None);
    };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return Ok(None);
    }
    let process = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }
    .map_err(|e| format!("the open player (process {pid}) can't be read: {e}"))?;
    let mut buffer = [0u16; 32768];
    let mut size = buffer.len() as u32;
    let named = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    };
    // Owned from here, so the handle closes on every return.
    let mut running = Running {
        hwnd,
        process,
        image: PathBuf::new(),
    };
    named.map_err(|e| format!("the open player's program can't be read: {e}"))?;
    let image = PathBuf::from(String::from_utf16_lossy(&buffer[..size as usize]));
    running.image = std::fs::canonicalize(&image).unwrap_or(image);
    Ok(Some(running))
}

/// Removes what the retired launcher put in `install`: its copied versions, channel
/// junctions, retired agents folder, script, state and staging folders. The rest of
/// the folder is the player's (its WebView2 data) and stays.
fn retire_launcher(install: &Path) -> Result<(), Error> {
    let Ok(entries) = std::fs::read_dir(install) else {
        return Ok(());
    };
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !launcher_owns(&name) {
            continue;
        }
        let path = entry.path();
        // remove_dir_all removes a junction (the launcher's channels) without entering it.
        let gone = match entry.file_type() {
            Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        match gone {
            Ok(()) => removed.push(name),
            Err(e) => failed.push(format!("{name}: {e}")),
        }
    }
    if !removed.is_empty() {
        log::info!(
            "update: removed the retired launcher's {} from {}",
            removed.join(", "),
            install.display()
        );
    }
    if !failed.is_empty() {
        return Err(format!(
            "the retired launcher's files in {} weren't all removed: {}",
            install.display(),
            failed.join("; ")
        )
        .into());
    }
    Ok(())
}

/// Whether a name in `%LOCALAPPDATA%\shows` is the retired launcher's.
fn launcher_owns(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "versions" | "channels" | "agents" | "launch-shows.ps1"
    ) || (name.starts_with("launcher-state-") && name.ends_with(".json"))
        || name.starts_with(".staging-")
}

/// Whether a shortcut's arguments start the retired launcher.
fn starts_launcher(arguments: &str) -> bool {
    arguments.to_ascii_lowercase().contains("launch-shows.ps1")
}

/// Points the desktop's Shows shortcut, when it starts the retired launcher, at `entry`.
fn repoint_shortcut(entry: &Path) -> Result<(), Error> {
    let desktop = unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KNOWN_FOLDER_FLAG(0), None)
            .map_err(|e| format!("the desktop folder can't be found: {e}"))?;
        let desktop = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        PathBuf::from(desktop.map_err(|e| format!("the desktop folder's name: {e}"))?)
    };
    let shortcut = desktop.join("Shows.lnk");
    if !shortcut.exists() {
        return Ok(());
    }
    if repoint(&shortcut, entry)? {
        log::info!(
            "update: {} now starts {}",
            shortcut.display(),
            entry.display()
        );
    }
    Ok(())
}

/// Opens a shortcut for reading or rewriting.
unsafe fn open_shortcut(
    shortcut: &Path,
) -> windows::core::Result<(IShellLinkW, IPersistFile, HSTRING)> {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    let file: IPersistFile = link.cast()?;
    let name = HSTRING::from(shortcut.as_os_str());
    file.Load(&name, STGM_READ)?;
    Ok((link, file, name))
}

/// The shortcut's arguments.
unsafe fn arguments(link: &IShellLinkW) -> windows::core::Result<String> {
    let mut arguments = [0u16; 4096];
    link.GetArguments(&mut arguments)?;
    let end = arguments
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(arguments.len());
    Ok(String::from_utf16_lossy(&arguments[..end]))
}

/// Points `shortcut` at `entry` when it starts the retired launcher; says whether it did.
fn repoint(shortcut: &Path, entry: &Path) -> Result<bool, Error> {
    let fail = |e: windows::core::Error| format!("{} wasn't repointed: {e}", shortcut.display());
    unsafe {
        let (link, file, name) = open_shortcut(shortcut).map_err(fail)?;
        if !starts_launcher(&arguments(&link).map_err(fail)?) {
            return Ok(false);
        }
        let folder = entry.parent().unwrap_or(entry);
        link.SetPath(&HSTRING::from(entry.as_os_str()))
            .map_err(fail)?;
        link.SetArguments(&HSTRING::new()).map_err(fail)?;
        link.SetWorkingDirectory(&HSTRING::from(folder.as_os_str()))
            .map_err(fail)?;
        link.SetIconLocation(&HSTRING::from(entry.as_os_str()), 0)
            .map_err(fail)?;
        file.Save(&name, true).map_err(fail)?;
    }
    Ok(true)
}

/// Starts the player (from `current`) and waits for it to open its round, paused.
fn start(mut player: std::process::Command, control: &str) -> Result<(), Error> {
    let mut child = player
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("the player wasn't started again: {e}"))?;
    // What the player says as it fails (main.rs writes its error there). Read on a
    // thread: a process the player started may hold the pipe open past its exit.
    let said = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
            let _ = tx.send(text);
        });
        rx
    });
    let deadline = Instant::now() + START_WAIT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let text = said
                .and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok())
                .unwrap_or_default();
            return Err(exited(status, &text).into());
        }
        if let Ok(status) = shows_control::Client::connect_to(control)
            .and_then(|c| c.execute(&shows_control::Command::Status {}))
            && let Some(opened) = opened(&status)
        {
            let opened = opened?;
            log::info!("update: the player is open again on this release, {opened}");
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the started player didn't answer on {control} within {}s",
                START_WAIT.as_secs()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Whether a started player's status shows it open: `None` while it is still loading
/// its round into playback, `Some(Ok(what it is doing))` once it is open, and
/// `Some(Err(..))` when it opened into an error or opened playing. A player whose round
/// isn't cached copies the round's files first, which can take minutes; it is open
/// while it does.
fn opened(status: &serde_json::Value) -> Option<Result<String, String>> {
    let message = status["message"].as_str().unwrap_or_default();
    match status["phase"].as_str()? {
        "error" => Some(Err(format!(
            "the started player opened with an error: {message}"
        ))),
        "playing" if shows_control::playback_ready(status) => {
            Some(if status["playback"]["paused"].as_bool() == Some(true) {
                Ok("paused".to_string())
            } else {
                Err("the started player opened playing; it must open paused".to_string())
            })
        }
        "playing" => None,
        phase => Some(Ok(format!("{phase}: {message}"))),
    }
}

/// The update's message for a started player that exited as it opened: what the
/// player said, else that it said nothing.
fn exited(status: std::process::ExitStatus, said: &str) -> String {
    let said = said.trim();
    if said.is_empty() {
        format!("the started player exited ({status}) as it opened, saying nothing")
    } else {
        format!("the started player didn't open: {said} ({status})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELEASE: &str = r"C:\Program Files\at-home\shows\v0.1.40\shows-desktop.exe";

    fn classify_image(image: &str) -> Copy {
        classify(
            Path::new(image),
            Path::new(RELEASE),
            Path::new(r"C:\Users\n\AppData\Local\shows"),
        )
    }

    #[test]
    fn the_release_being_moved_to_is_left_running() {
        assert_eq!(classify_image(&RELEASE.to_uppercase()), Copy::ThisRelease);
    }

    #[test]
    fn an_older_at_update_release_and_a_launcher_copy_are_moved() {
        assert_eq!(
            classify_image(r"C:\Program Files\at-home\shows\v0.1.39\shows-desktop.exe"),
            Copy::Release
        );
        assert_eq!(
            classify_image(r"C:\Users\n\AppData\Local\shows\versions\v0.1.30\shows-desktop.exe"),
            Copy::Release
        );
    }

    /// The running image as `running_player` gives it: canonical, so verbatim. The
    /// launcher folder comes from `%LOCALAPPDATA%` and is plain.
    #[test]
    fn a_canonical_image_matches_the_plain_launcher_and_release_paths() {
        assert_eq!(
            classify_image(
                r"\\?\C:\Users\n\AppData\Local\shows\versions\v0.1.19\shows-desktop.exe"
            ),
            Copy::Release
        );
        assert_eq!(
            classify(
                Path::new(r"\\?\C:\Program Files\at-home\shows\v0.1.39\shows-desktop.exe"),
                Path::new(&format!(r"\\?\{RELEASE}")),
                Path::new(r"C:\Users\n\AppData\Local\shows"),
            ),
            Copy::Release
        );
        assert_eq!(
            classify(
                Path::new(&format!(r"\\?\{RELEASE}")),
                Path::new(RELEASE),
                Path::new(r"C:\Users\n\AppData\Local\shows"),
            ),
            Copy::ThisRelease
        );
        assert_eq!(
            classify_image(r"\\?\D:\agents\build\shows\cargo\debug\shows-desktop.exe"),
            Copy::Development
        );
    }

    #[test]
    fn a_development_build_is_not_the_updates() {
        assert_eq!(
            classify_image(r"D:\agents\build\shows\cargo\debug\shows-desktop.exe"),
            Copy::Development
        );
        // A sibling folder that merely starts with the install's name is outside it.
        assert_eq!(
            classify_image(r"C:\Users\n\AppData\Local\shows-dev\shows-desktop.exe"),
            Copy::Development
        );
    }

    /// Writes a shortcut to `program` with `args`, as the launcher's installer did.
    fn write_shortcut(path: &Path, program: &str, args: &str) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.SetPath(&HSTRING::from(program)).unwrap();
            link.SetArguments(&HSTRING::from(args)).unwrap();
            link.SetWorkingDirectory(&HSTRING::from(r"C:\Windows"))
                .unwrap();
            let file: IPersistFile = link.cast().unwrap();
            file.Save(&HSTRING::from(path.as_os_str()), true).unwrap();
        }
    }

    fn read_shortcut(path: &Path) -> (String, String, String) {
        unsafe {
            let (link, _, _) = open_shortcut(path).unwrap();
            let mut folder = [0u16; 1024];
            link.GetWorkingDirectory(&mut folder).unwrap();
            let mut icon = [0u16; 1024];
            let mut index = 0;
            link.GetIconLocation(&mut icon, &mut index).unwrap();
            let text =
                |s: &[u16]| String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap()]);
            (arguments(&link).unwrap(), text(&folder), text(&icon))
        }
    }

    #[test]
    fn the_launchers_desktop_shortcut_is_pointed_at_the_release() {
        let dir = std::env::temp_dir().join(format!("shows-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("current").join(ENTRY);
        let launcher = dir.join("Shows.lnk");
        write_shortcut(
            &launcher,
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r#"-NoProfile -ExecutionPolicy Bypass -File "C:\Users\n\AppData\Local\shows\launch-shows.ps1" -Channel stable -NasRoot "S:\shows-app""#,
        );
        let other = dir.join("Other.lnk");
        let other_args = "-File other.ps1";
        write_shortcut(&other, r"C:\Windows\notepad.exe", other_args);

        assert!(repoint(&launcher, &entry).unwrap());
        let (args, folder, icon) = read_shortcut(&launcher);
        assert_eq!(args, "");
        assert!(
            same_path(Path::new(&folder), &dir.join("current")),
            "{folder}"
        );
        assert!(same_path(Path::new(&icon), &entry), "{icon}");
        // Already repointed: nothing more to do.
        assert!(!repoint(&launcher, &entry).unwrap());

        assert!(!repoint(&other, &entry).unwrap());
        assert_eq!(read_shortcut(&other).0, other_args);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn retiring_the_launcher_keeps_the_players_own_data() {
        let dir = std::env::temp_dir().join(format!("shows-retire-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for folder in [
            "versions/v0.1.19",
            "agents",
            "WebView2/EBWebView",
            ".staging-ab12",
        ] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        for file in [
            "launch-shows.ps1",
            "launcher-state-stable.json",
            "WebView2/EBWebView/Local State",
        ] {
            std::fs::write(dir.join(file), "x").unwrap();
        }
        retire_launcher(&dir).unwrap();
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["WebView2"]);
        assert!(dir.join("WebView2/EBWebView/Local State").exists());
        // Nothing left to retire: nothing to do.
        retire_launcher(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A control address no player can answer on. This PC's real port may have a
    /// player open behind it: the Windows CI runner is upstairspc, the TV.
    const NO_PLAYER: &str = "127.0.0.1:0";

    /// SHOWS-32: the treadmill's player was open and copying its round's files when
    /// the update, waiting only for playback, called it a failure after 30 seconds.
    #[test]
    fn a_player_copying_its_round_is_open() {
        use serde_json::json;
        let fetching = json!({"phase": "fetching", "message": "copying 3 of 7 files"});
        assert_eq!(
            opened(&fetching),
            Some(Ok("fetching: copying 3 of 7 files".into()))
        );
        let loading = json!({"phase": "playing", "round_pos": 0, "round": [], "playback": {}});
        assert_eq!(opened(&loading), None);
        let paused = json!({"phase": "playing", "round_pos": 0,
            "round": [{"episode_id": "e1"}], "playback": {"time_pos": 1.0, "paused": true}});
        assert_eq!(opened(&paused), Some(Ok("paused".into())));
        let playing = json!({"phase": "playing", "round_pos": 0,
            "round": [{"episode_id": "e1"}], "playback": {"time_pos": 1.0, "paused": false}});
        assert!(matches!(opened(&playing), Some(Err(_))));
        let failed = json!({"phase": "error", "message": "S:\\shows.db can't be opened"});
        assert_eq!(
            opened(&failed),
            Some(Err(
                "the started player opened with an error: S:\\shows.db can't be opened".into()
            ))
        );
    }

    /// A player that dies as it opens: what it said is in the update's error, not
    /// just its exit code (SHOWS-32: v0.1.21 died with Access is denied, and the
    /// update recorded only "exit code: 1").
    #[test]
    fn a_player_that_fails_to_open_is_quoted() {
        let mut failing = std::process::Command::new("cmd.exe");
        failing.args([
            "/d",
            "/c",
            "echo the overlay's browser (WebView2) didn't start: Access is denied. 1>&2 & exit /b 1",
        ]);
        let error = start(failing, NO_PLAYER).unwrap_err().to_string();
        assert!(
            error.starts_with(
                "the started player didn't open: the overlay's browser (WebView2) didn't start: Access is denied."
            ),
            "{error}"
        );
        assert!(error.ends_with("(exit code: 1)"), "{error}");

        let mut silent = std::process::Command::new("cmd.exe");
        silent.args(["/d", "/c", "exit /b 1"]);
        assert_eq!(
            start(silent, NO_PLAYER).unwrap_err().to_string(),
            "the started player exited (exit code: 1) as it opened, saying nothing"
        );
    }

    #[test]
    fn only_a_shortcut_that_starts_the_launcher_is_repointed() {
        assert!(starts_launcher(
            r#"-NoProfile -ExecutionPolicy Bypass -File "C:\Users\n\AppData\Local\shows\Launch-Shows.ps1" -Channel stable"#
        ));
        assert!(!starts_launcher(""));
    }
}
