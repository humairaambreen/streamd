//! Makes streamd the program that opens `.streamd` files, `.torrent` files and `magnet:` links.
//!
//! macOS reads this from the app bundle's Info.plist, so nothing is done there. On Windows it is
//! written under the current user's own registry hive (no administrator rights), and on Linux as
//! a desktop entry and MIME type in the user's own data folder.

use std::sync::Mutex;

static RESULT: Mutex<Option<String>> = Mutex::new(None);

/// What the last attempt reported, if there was one.
pub fn last_result() -> Option<String> {
    RESULT.lock().ok().and_then(|r| r.clone())
}

/// Whether this platform needs the button at all.
pub fn needed() -> bool {
    cfg!(any(windows, all(unix, not(target_os = "macos"))))
}

pub fn register() {
    let r = register_impl();
    if let Ok(mut g) = RESULT.lock() {
        *g = Some(match r {
            Ok(()) => "Done. .streamd files, .torrent files and magnet links now open in streamd.".to_string(),
            Err(e) => format!("Couldn't set that up: {e}"),
        });
    }
}

#[cfg(windows)]
fn register_impl() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy().to_string();
    let cmd = format!("\"{exe}\" \"%1\"");
    let icon = format!("{exe},0");
    let reg = |args: &[&str]| -> Result<(), String> {
        let st = Command::new("reg")
            .arg("add")
            .args(args)
            .arg("/f")
            .creation_flags(0x0800_0000) // no console window
            .output()
            .map_err(|e| e.to_string())?;
        if st.status.success() { Ok(()) } else { Err("the registry refused the change".into()) }
    };
    let c = "HKCU\\Software\\Classes";
    // Our own file types.
    reg(&[&format!("{c}\\.streamd"), "/ve", "/d", "streamd.archive"])?;
    reg(&[&format!("{c}\\streamd.archive"), "/ve", "/d", "streamd locked folder"])?;
    reg(&[&format!("{c}\\streamd.archive\\DefaultIcon"), "/ve", "/d", &icon])?;
    reg(&[&format!("{c}\\streamd.archive\\shell\\open\\command"), "/ve", "/d", &cmd])?;
    // .torrent: offered in "Open with", and the default when nothing else claims it.
    reg(&[&format!("{c}\\streamd.torrent"), "/ve", "/d", "Torrent file"])?;
    reg(&[&format!("{c}\\streamd.torrent\\DefaultIcon"), "/ve", "/d", &icon])?;
    reg(&[&format!("{c}\\streamd.torrent\\shell\\open\\command"), "/ve", "/d", &cmd])?;
    reg(&[&format!("{c}\\.torrent\\OpenWithProgids"), "/v", "streamd.torrent", "/t", "REG_NONE", "/d", ""])?;
    reg(&[&format!("{c}\\.torrent"), "/ve", "/d", "streamd.torrent"])?;
    // magnet: links.
    reg(&[&format!("{c}\\magnet"), "/ve", "/d", "URL:Magnet link"])?;
    reg(&[&format!("{c}\\magnet"), "/v", "URL Protocol", "/d", ""])?;
    reg(&[&format!("{c}\\magnet\\shell\\open\\command"), "/ve", "/d", &cmd])?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn register_impl() -> Result<(), String> {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("no home folder")?;
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".local/share"));

    // Desktop-entry quoting: wrap in quotes and escape the characters that are special inside them.
    let mut q = String::from("\"");
    for ch in exe.to_string_lossy().chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            q.push('\\');
            if ch == '\\' {
                q.push('\\');
            }
        }
        q.push(ch);
    }
    q.push('"');

    let icon_dir = data.join("icons/hicolor/256x256/apps");
    std::fs::create_dir_all(&icon_dir).map_err(|e| e.to_string())?;
    std::fs::write(icon_dir.join("streamd.png"), include_bytes!("../assets/icon.png")).map_err(|e| e.to_string())?;

    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=streamd\nComment=Video player\nExec={q} %U\nIcon=streamd\nTerminal=false\nCategories=AudioVideo;Player;Video;\n\
         MimeType=application/x-streamd;application/x-bittorrent;x-scheme-handler/magnet;video/mp4;video/x-matroska;video/webm;\n"
    );
    std::fs::write(apps.join("streamd.desktop"), desktop).map_err(|e| e.to_string())?;

    let mime = data.join("mime/packages");
    std::fs::create_dir_all(&mime).map_err(|e| e.to_string())?;
    std::fs::write(
        mime.join("streamd.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n  \
         <mime-type type=\"application/x-streamd\">\n    <comment>streamd locked folder</comment>\n    \
         <magic priority=\"60\"><match type=\"string\" value=\"STREAMD\" offset=\"0\"/></magic>\n    \
         <glob pattern=\"*.streamd\"/>\n    <icon name=\"streamd\"/>\n  </mime-type>\n</mime-info>\n",
    )
    .map_err(|e| e.to_string())?;

    // These helpers are optional (not every desktop has them), so a missing one is not an error.
    let run = |prog: &str, args: &[&str]| {
        let _ = Command::new(prog).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
    };
    run("update-mime-database", &[&data.join("mime").to_string_lossy()]);
    run("update-desktop-database", &[&apps.to_string_lossy()]);
    run("xdg-mime", &["default", "streamd.desktop", "application/x-streamd", "application/x-bittorrent", "x-scheme-handler/magnet"]);
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn register_impl() -> Result<(), String> {
    Err("this system is not supported".into())
}

#[cfg(target_os = "macos")]
fn register_impl() -> Result<(), String> {
    Ok(())
}
