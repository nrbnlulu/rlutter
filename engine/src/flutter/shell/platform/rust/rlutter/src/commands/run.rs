use anyhow::{Context, Result, bail};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    io::{BufRead, BufReader},
    process::Stdio,
};

use super::Ctx;
use crate::{
    cli::RunArgs,
    device::{self, RunningApp},
    util::describe,
};

/// Builds and launches the app, attaching DevTools in debug/profile mode.
/// Debug also supports hot reload and hot restart; release streams output.
pub fn run_app(ctx: &Ctx, args: &RunArgs) -> Result<i32> {
    let mode = args.mode.resolve()?;
    if let Some(browser @ ("chrome" | "edge" | "web-server")) = args.device.as_deref() {
        if args.headless || args.vm_service_info_file.is_some() {
            bail!("--headless and --vm-service-info-file are only supported on native targets");
        }
        if ctx.sources.local_engine_src.is_some() {
            bail!("web runs use the selected Flutter SDK; omit --local-engine-src");
        }
        let mut command = ctx.flutter.command(None);
        command
            .args(["run", "-d", browser, "-t", &args.target])
            .arg(format!("--{}", mode.name()))
            .args(
                args.defines
                    .dart_defines
                    .iter()
                    .map(|d| format!("--dart-define={d}")),
            )
            .args(&args.flutter_args);
        eprintln!("$ {}", describe(&command));
        #[cfg(unix)]
        return Err(command.exec()).context("failed to start Flutter for web");
        #[cfg(windows)]
        return Ok(command
            .status()
            .context("failed to start Flutter for web")?
            .code()
            .unwrap_or(1));
    }
    if !args.flutter_args.is_empty() {
        bail!("arguments after -- require a Flutter web target (-d chrome, edge, or web-server)");
    }
    let device: Box<dyn device::Device> = if args.headless {
        let host: Box<dyn device::Device> = if crate::device::linux::LinuxHost::is_supported() {
            Box::new(crate::device::linux::LinuxHost)
        } else if crate::device::macos::MacosHost::is_supported() {
            Box::new(crate::device::macos::MacosHost)
        } else {
            bail!("headless rendering currently requires Linux x64 or macOS");
        };
        if args.device.as_deref().is_some_and(|d| d != host.platform()) {
            bail!(
                "headless rendering runs on the host (-d {})",
                host.platform()
            );
        }
        host
    } else {
        let mut devices = device::discover();
        if args.device.is_none() {
            let project = crate::project::Project::discover()?;
            let host = crate::cli::RustPlatform::host();
            let android = crate::cli::RustPlatform::Android;
            if !project.rust_shell_enabled(host) && !project.rust_shell_enabled(android) {
                project.require_rust_shell(host)?;
            }
            devices.retain(|device| {
                let platform = if device.platform() == "android" {
                    android
                } else {
                    host
                };
                project.rust_shell_enabled(platform)
            });
        }
        device::select(devices, args.device.as_deref())?
    };
    if let Some(path) = &args.vm_service_info_file {
        if !mode.config().vm_service || !matches!(device.platform(), "linux" | "macos" | "windows")
        {
            bail!("--vm-service-info-file requires a desktop debug or profile run");
        }
        crate::util::remove_path(path)?;
    }
    eprintln!("Running on {}", device.description());

    let mut app = if args.headless {
        crate::device::linux::launch_headless(
            super::build::build_desktop(
                ctx,
                mode,
                &args.target,
                &args.defines.dart_defines,
                std::env::consts::OS,
                crate::project::Project::discover()?,
            )?,
            mode,
            args.size,
            args.pixel_ratio,
        )?
    } else {
        device.launch(ctx, mode, &args.target, &args.defines.dart_defines)?
    };
    let stop = std::sync::Arc::clone(&app.stop);
    ctrlc::set_handler(move || stop())
        .map_err(|e| anyhow::anyhow!("cannot install Ctrl-C handler: {e}"))?;

    let code = if mode.config().vm_service {
        let result = attach(
            ctx,
            &*device,
            &app,
            mode,
            &args.target,
            &args.defines.dart_defines,
            args.vm_service_info_file.as_deref(),
        );
        // `q` in attach only detaches; the app is ours to stop.
        (app.stop)();
        result?
    } else {
        let code = (app.wait)().unwrap_or(0);
        // The app has exited; stop is idempotent and also releases the
        // device-side helpers (e.g. the adb logcat process on Android).
        (app.stop)();
        code
    };
    Ok(code)
}

fn attach(
    ctx: &Ctx,
    device: &dyn device::Device,
    app: &RunningApp,
    mode: crate::mode::BuildMode,
    target: &str,
    dart_defines: &[String],
    service_info_file: Option<&std::path::Path>,
) -> Result<i32> {
    let Some(uri) = &app.vm_service_uri else {
        bail!("the app did not report a Dart VM service to attach to");
    };
    let mut command = ctx.flutter.command(Some(&app.engine));
    command
        // Attach builds hot-reload and hot-restart kernels through the normal
        // Flutter command path, where this enables the matching Dart feature.
        .env("FLUTTER_WINDOWING", "true")
        .args(["attach", "-d"])
        .arg(device.flutter_device_id())
        .arg("--debug-url")
        .arg(uri)
        .args(["-t", target])
        .args(dart_defines.iter().map(|d| format!("--dart-define={d}")))
        .current_dir(&app.project.dir);
    command.arg(format!("--{}", mode.name()));
    eprintln!("$ {}", describe(&command));
    let Some(path) = service_info_file else {
        return Ok(command.status()?.code().unwrap_or(1));
    };
    // Publish Flutter's DDS URI, whose source mappings allow editor breakpoints
    // to resolve. The raw engine service URI lacks these mappings.
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut published = false;
    let result = (|| -> Result<()> {
        for line in BufReader::new(child.stdout.take().expect("piped")).lines() {
            let line = line?;
            println!("{line}");
            if let Some(uri) = debugger_uri(&line) {
                write_service_info(path, Some(uri))?;
                published = true;
                eprintln!("rlutter: debugger ready");
            }
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    if status.success() && !published {
        bail!("Flutter attach did not report its debugger service URI");
    }
    Ok(status.code().unwrap_or(1))
}

fn debugger_uri(line: &str) -> Option<&str> {
    let line = line.strip_prefix("A Dart VM Service on ")?;
    let (_, uri) = line.split_once(" is available at: ")?;
    let uri = uri.trim();
    uri.starts_with("http://").then_some(uri)
}

fn write_service_info(path: &std::path::Path, uri: Option<&str>) -> Result<()> {
    let Some(uri) = uri else {
        bail!("the app did not report a Dart VM service");
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec(&serde_json::json!({"uri": uri}))?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debugger_uri_uses_flutter_dds_instead_of_the_raw_engine_service() {
        assert_eq!(
            debugger_uri(
                "A Dart VM Service on Linux is available at: http://127.0.0.1:1234/auth=/"
            ),
            Some("http://127.0.0.1:1234/auth=/")
        );
        assert_eq!(
            debugger_uri("The Dart VM service is listening on http://127.0.0.1:4321/raw=/"),
            None
        );
        assert_eq!(
            debugger_uri("The Flutter DevTools debugger and profiler on Linux is available at:"),
            None
        );
    }

    #[test]
    fn service_info_uses_the_debug_adapter_format_and_creates_parents() {
        let path = crate::util::testing::tempdir("service_info").join("nested/service.json");
        write_service_info(&path, Some("http://127.0.0.1:1234/auth=/")).unwrap();
        let info: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(info["uri"], "http://127.0.0.1:1234/auth=/");
        assert!(write_service_info(&path, None).is_err());
    }
}
