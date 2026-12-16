use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
};

use nanocode_executor::{
    UnixListener, UnixStream,
    fs::{self, DirBuilder},
    process::Command,
};
use nanocode_io::AsyncReadExt;
use nanocode_sync::future::{Either, select};

pub const NAME: &str = "Nanocode Computer Use";
pub const IDENTIFIER: &str = "xyz.nanocode.cua";
pub const SERVE: &str = "mcp-socket";
const EXECUTABLE: &str = "nanocode-cua-driver";

pub fn path() -> Result<PathBuf, String> {
    let home =
        std::env::var_os("HOME").ok_or("HOME is unset, so the computer use app has no place")?;
    Ok(PathBuf::from(home)
        .join("Applications")
        .join(format!("{NAME}.app")))
}

fn info_text() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>{EXECUTABLE}</string>
	<key>CFBundleIdentifier</key>
	<string>{IDENTIFIER}</string>
	<key>CFBundleName</key>
	<string>{NAME}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>LSUIElement</key>
	<true/>
</dict>
</plist>
"#
    )
}

pub async fn installed() -> Result<Option<PathBuf>, String> {
    let app = path()?;
    match fs::read_to_string(app.join("Contents/Info.plist")).await {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {}: {error}", app.display())),
        Ok(text) if text == info_text() => Ok(Some(app)),
        Ok(_) => Err(format!(
            "{} is not this nanocode's ({}): run nc cua install",
            app.display(),
            env!("CARGO_PKG_VERSION")
        )),
    }
}

pub const SHIPPED: &str = "nanocode-cua.app";

pub enum Signature {
    Release,
    AdHoc,
}

fn team() -> Option<&'static str> {
    option_env!("NANOCODE_APPLE_TEAM_ID").filter(|team| !team.is_empty())
}

pub fn requirement() -> Result<String, String> {
    let team = team().ok_or("this nanocode was built without NANOCODE_APPLE_TEAM_ID, so it accepts no release signature for the computer use app")?;
    Ok(format!(
        "anchor apple generic and identifier \"{IDENTIFIER}\" and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"{team}\""
    ))
}

async fn tool(program: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .await
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

pub async fn verify(app: &Path) -> Result<(), String> {
    let info = fs::read_to_string(app.join("Contents/Info.plist"))
        .await
        .map_err(|error| format!("cannot read {}: {error}", app.display()))?;
    if info != info_text() {
        return Err(format!(
            "{} is not this nanocode's ({}) computer use app",
            app.display(),
            env!("CARGO_PKG_VERSION")
        ));
    }
    let requirement = format!("-R={}", requirement()?);
    tool(
        "/usr/bin/codesign",
        &[
            "--verify".as_ref(),
            "--strict".as_ref(),
            requirement.as_ref(),
            app.as_os_str(),
        ],
    )
    .await
    .map_err(|error| {
        format!(
            "{} does not carry nanocode's release signature: {error}",
            app.display()
        )
    })
}

pub async fn write(app: &Path, driver: &Path) -> Result<(), String> {
    let failed =
        |what: &str, error: std::io::Error| format!("cannot {what} {}: {error}", app.display());
    let executable = app.join("Contents/MacOS");
    fs::create_dir_all(&executable)
        .await
        .map_err(|error| failed("create", error))?;
    fs::write(app.join("Contents/Info.plist"), info_text())
        .await
        .map_err(|error| failed("write", error))?;
    fs::copy(driver, executable.join(EXECUTABLE))
        .await
        .map_err(|error| failed("copy the driver into", error))?;
    Ok(())
}

pub async fn install(driver: &Path) -> Result<(PathBuf, Signature), String> {
    let app = path()?;
    let failed =
        |what: &str, error: std::io::Error| format!("cannot {what} {}: {error}", app.display());
    let shipped = driver
        .parent()
        .ok_or_else(|| format!("{} has no directory", driver.display()))?
        .join(SHIPPED);
    let release = fs::try_exists(&shipped)
        .await
        .map_err(|error| format!("cannot read {}: {error}", shipped.display()))?;
    if release {
        verify(&shipped).await?;
    }
    match fs::read_to_string(app.join("Contents/Info.plist")).await {
        Ok(text) if text.contains(&format!("<string>{IDENTIFIER}</string>")) => {
            fs::remove_dir_all(&app)
                .await
                .map_err(|error| failed("replace", error))?
        }
        Ok(_) => {
            return Err(format!(
                "{} is another app: move it away first",
                app.display()
            ));
        }
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && !fs::try_exists(&app).await.unwrap_or(true) => {}
        Err(error) => return Err(failed("read", error)),
    }
    if release {
        if let Some(parent) = app.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|error| failed("create the folder of", error))?;
        }
        tool("/usr/bin/ditto", &[shipped.as_os_str(), app.as_os_str()]).await?;
        verify(&app).await?;
        return Ok((app, Signature::Release));
    }
    write(&app, driver).await?;
    tool(
        "/usr/bin/codesign",
        &[
            "--force".as_ref(),
            "--sign".as_ref(),
            "-".as_ref(),
            "--identifier".as_ref(),
            IDENTIFIER.as_ref(),
            app.as_os_str(),
        ],
    )
    .await?;
    Ok((app, Signature::AdHoc))
}

pub async fn launch(app: &Path) -> Result<UnixStream, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nanocode-cua-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .await
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let connected = accept(app, &dir.join("driver.sock")).await;
    let removed = fs::remove_dir_all(&dir)
        .await
        .map_err(|error| format!("cannot remove {}: {error}", dir.display()));
    let stream = connected?;
    removed?;
    Ok(stream)
}

async fn accept(app: &Path, socket: &Path) -> Result<UnixStream, String> {
    let listener = UnixListener::bind(socket)
        .map_err(|error| format!("cannot listen on {}: {error}", socket.display()))?;
    let mut open = Command::new("/usr/bin/open");
    open.args(["-n", "-g", "-W", "-a"])
        .arg(app)
        .arg("--args")
        .arg(SERVE)
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = open
        .spawn()
        .map_err(|error| format!("cannot open {}: {error}", app.display()))?;
    let accepted = match select(Box::pin(listener.accept()), Box::pin(child.wait())).await {
        Either::Left((accepted, _)) => Ok(accepted),
        Either::Right((exited, _)) => Err(exited),
    };
    match accepted {
        Ok(Ok((stream, _))) => {
            drop(nanocode_platform::spawn_task(async move {
                let _ = child.wait().await;
            }));
            Ok(stream)
        }
        Ok(Err(error)) => Err(format!("{NAME} did not connect: {error}")),
        Err(exited) => {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr).await;
            }
            Err(format!(
                "{} exited before it connected ({}): {}",
                app.display(),
                exited.map_or_else(|error| error.to_string(), |status| status.to_string()),
                stderr.trim()
            ))
        }
    }
}
