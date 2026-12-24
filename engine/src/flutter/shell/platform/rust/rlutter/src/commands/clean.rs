use anyhow::Result;

use super::Ctx;
use crate::{
    android_project,
    cli::CleanArgs,
    project::Project,
    util::{remove_path, run},
};

pub fn run_clean(ctx: &Ctx, args: &CleanArgs) -> Result<()> {
    let project = Project::discover()?;
    // Keep `.dart_tool/flutter_rs/sdk`: it is expensive to download again.
    let flutter_rs = project.flutter_rs_dir();
    for path in [
        project.runner_dir().join("target"),
        project.dir.join("build"),
        flutter_rs.join("native_libs"),
        flutter_rs.join("native_libs.json"),
        flutter_rs.join("plugins"),
        flutter_rs.join("android"),
    ] {
        remove_path(&path)?;
    }
    let android = android_project::android_dir(&project);
    let legacy = project.dir.join("android-rs");
    let clean_android = android_project::is_rlutter_project(&android);
    for output in ["build", "app/build", ".gradle"] {
        remove_path(&legacy.join(output))?;
        if clean_android {
            remove_path(&android.join(output))?;
        }
    }
    if args.all {
        let mut command = ctx.flutter.command(None);
        command.arg("clean").current_dir(&project.dir);
        run(&mut command)?;
    }
    eprintln!("Cleaned {}.", project.name);
    Ok(())
}
