use std::process::ExitCode;

#[cfg(target_os = "macos")]
use nanocode_computer::{bundle, embedded};

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    match nanocode_executor::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => {
            eprintln!("nanocode-cua-driver: could not start its runtime: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
async fn run() -> ExitCode {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    let done = match arguments[..] {
        ["mcp"] => match bundle::installed().await {
            Ok(Some(app)) => embedded::relay(&app).await,
            Ok(None) => embedded::serve_stdio().await,
            Err(error) => Err(error),
        },
        [bundle::SERVE, socket] => embedded::serve_socket(std::path::Path::new(socket)).await,
        ["install-app", driver] => bundle::install(std::path::Path::new(driver))
            .await
            .map(|(app, signature)| match signature {
                bundle::Signature::Release => println!("{}: {}", bundle::NAME, app.display()),
                bundle::Signature::AdHoc => println!(
                    "{}: {} (signed ad hoc: this nanocode was built without the release app, so macOS forgets its permissions whenever it is rebuilt)",
                    bundle::NAME,
                    app.display()
                ),
            }),
        ["write-app", app, driver] => {
            bundle::write(std::path::Path::new(app), std::path::Path::new(driver)).await
        }
        ["verify-app", app] => bundle::verify(std::path::Path::new(app)).await,
        ["requirement"] => bundle::requirement().map(|requirement| println!("{requirement}")),
        ["permissions"] => permissions(false).await,
        ["request-permissions"] => permissions(true).await,
        _ => Err(format!(
            "usage: nanocode-cua-driver mcp | permissions | request-permissions | install-app DRIVER | write-app APP DRIVER | verify-app APP | requirement | {} SOCKET",
            bundle::SERVE
        )),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("nanocode-cua-driver: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
async fn permissions(request: bool) -> Result<(), String> {
    let (holder, permissions) = match bundle::installed().await? {
        Some(app) => (
            app.display().to_string(),
            embedded::app_permissions(&app, request).await?,
        ),
        None => (
            "the app that runs nanocode".to_owned(),
            if request {
                embedded::request_permissions()
            } else {
                embedded::permissions()
            },
        ),
    };
    let state = |granted| if granted { "granted" } else { "not granted" };
    println!(
        "holder: {holder}\naccessibility: {}\nscreen recording: {}",
        state(permissions.accessibility),
        state(permissions.screen_recording)
    );
    if request && !permissions.accessibility {
        println!(
            "macOS 27 and later shows no prompt for it, and earlier versions show none to an app asked recently: add {holder} with + under System Settings › Privacy & Security › System & App Protection Override (Accessibility before macOS 27), then restart it"
        );
    }
    if request && !permissions.screen_recording {
        println!(
            "macOS asks for Screen & System Audio Recording only once per app: turn {holder} on, or add it with +, in the settings page this opens, then restart it"
        );
        let opened = nanocode_executor::process::Command::new("/usr/bin/open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
            .status()
            .await
            .map_err(|error| format!("cannot open System Settings: {error}"))?;
        if !opened.success() {
            return Err(format!("open could not show System Settings ({opened})"));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("nanocode-cua-driver: the built-in cua-driver runs only on macOS");
    ExitCode::FAILURE
}
