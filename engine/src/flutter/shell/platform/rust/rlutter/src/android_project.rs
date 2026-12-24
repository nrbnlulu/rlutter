//! The generated Gradle project in `android/`, which packages the Rust
//! runner for Android. Created once and then owned by the user.

use std::{fs, io, path::Path};

use anyhow::{Context, Result, bail};

use crate::project::Project;

pub const DEFAULT_ORG: &str = "com.example";
const ANDROID_BACKUP: &str = "android.flutter-backup";

struct File {
    path: &'static str,
    contents: &'static [u8],
    templated: bool,
    executable: bool,
}

macro_rules! file {
    ($path:literal, $source:literal) => {
        File {
            path: $path,
            contents: include_bytes!($source),
            templated: false,
            executable: false,
        }
    };
    ($path:literal, $source:literal, template) => {
        File {
            path: $path,
            contents: include_bytes!($source),
            templated: true,
            executable: false,
        }
    };
}

const FILES: &[File] = &[
    file!(
        "settings.gradle",
        "../templates/android-rs/settings.gradle",
        template
    ),
    file!("build.gradle", "../templates/android-rs/build.gradle"),
    file!(
        "gradle.properties",
        "../templates/android-rs/gradle.properties"
    ),
    file!(".gitignore", "../templates/android-rs/.gitignore"),
    file!("gradlew.bat", "../templates/android-rs/gradlew.bat"),
    File {
        path: "gradlew",
        contents: include_bytes!("../templates/android-rs/gradlew"),
        templated: false,
        executable: true,
    },
    file!(
        "gradle/wrapper/gradle-wrapper.jar",
        "../templates/android-rs/gradle/wrapper/gradle-wrapper.jar"
    ),
    file!(
        "gradle/wrapper/gradle-wrapper.properties",
        "../templates/android-rs/gradle/wrapper/gradle-wrapper.properties"
    ),
    file!(
        "app/build.gradle",
        "../templates/android-rs/app/build.gradle.tmpl",
        template
    ),
    file!(
        "app/src/main/AndroidManifest.xml",
        "../templates/android-rs/app/src/main/AndroidManifest.xml.tmpl",
        template
    ),
    file!(
        "app/src/main/java/dev/flutter/rs/RustActivity.java",
        "../templates/android-rs/app/src/main/java/dev/flutter/rs/RustActivity.java.tmpl",
        template
    ),
    file!(
        "app/src/main/res/values/styles.xml",
        "../templates/android-rs/app/src/main/res/values/styles.xml"
    ),
    file!(
        "app/src/main/res/mipmap-mdpi/ic_launcher.png",
        "../templates/android-rs/app/src/main/res/mipmap-mdpi/ic_launcher.png"
    ),
    file!(
        "app/src/main/res/mipmap-hdpi/ic_launcher.png",
        "../templates/android-rs/app/src/main/res/mipmap-hdpi/ic_launcher.png"
    ),
    file!(
        "app/src/main/res/mipmap-xhdpi/ic_launcher.png",
        "../templates/android-rs/app/src/main/res/mipmap-xhdpi/ic_launcher.png"
    ),
    file!(
        "app/src/main/res/mipmap-xxhdpi/ic_launcher.png",
        "../templates/android-rs/app/src/main/res/mipmap-xxhdpi/ic_launcher.png"
    ),
    file!(
        "app/src/main/res/mipmap-xxxhdpi/ic_launcher.png",
        "../templates/android-rs/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png"
    ),
];

pub fn android_dir(project: &Project) -> std::path::PathBuf {
    project.dir.join("android")
}

/// Keeps Flutter's existing settings alongside the selected toolchain paths.
pub fn ensure_local_properties(project: &Project, flutter_root: &Path, sdk: &Path) -> Result<()> {
    let destination = android_dir(project).join("local.properties");
    let existing = if destination.is_file() {
        fs::read_to_string(&destination)?
    } else {
        String::new()
    };
    let mut contents = String::new();
    for line in existing.lines() {
        if matches!(
            line.split_once('=').map(|(key, _)| key.trim()),
            Some("sdk.dir" | "flutter.sdk")
        ) {
            continue;
        }
        contents.push_str(line);
        contents.push('\n');
    }
    contents.push_str(&format!(
        "sdk.dir={}\nflutter.sdk={}\n",
        sdk.display(),
        flutter_root.display()
    ));
    crate::util::write_if_changed(&destination, &contents)?;
    Ok(())
}

/// Keep the established `<org>.<project>.rs` default application ID.
pub fn default_application_id(org: &str, project_name: &str) -> String {
    format!("{org}.{project_name}.rs")
}

pub fn is_rlutter_project(dir: &Path) -> bool {
    fs::read_to_string(dir.join("settings.gradle"))
        .is_ok_and(|settings| settings.contains("rlutterFlutterRoot"))
        || fs::read_to_string(dir.join("app/src/main/AndroidManifest.xml"))
            .is_ok_and(|manifest| manifest.contains("dev.flutter.rs.RustActivity"))
}

/// Creates or migrates the Android project. Returns whether it was generated.
pub fn ensure(project: &Project, org: &str) -> Result<bool> {
    let tooling = project.flutter_rs_dir();
    fs::create_dir_all(&tooling)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(tooling.join("android-project.lock"))?;
    lock.lock()?;

    let dir = android_dir(project);
    if fs::symlink_metadata(project.dir.join(ANDROID_BACKUP)).is_ok() {
        ignore_backup(&project.dir)?;
    }
    let legacy = project.dir.join("android-rs");
    let has_legacy = legacy.join("app/build.gradle").is_file();
    if has_legacy {
        replace_project(&dir, &legacy)?;
        eprintln!("Moved {} to {}", legacy.display(), dir.display());
    }
    if has_legacy || is_rlutter_project(&dir) {
        migrate_legacy(project)?;
        disable_release_shrinking(project)?;
        write_activity(project)?;
        return Ok(false);
    }

    // Generate before moving the old project out of the way. A failed scaffold
    // can be retried without having touched the user's active Android project.
    let staging = tooling.join("android-project-staging");
    write_project(&staging, project, org)?;
    replace_project(&dir, &staging)?;
    Ok(true)
}

fn same_directory(first: &Path, second: &Path) -> bool {
    match (first.canonicalize(), second.canonicalize()) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

fn replace_project(destination: &Path, source: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", destination.display()));
        }
    };
    let mut backup = None;
    if let Some(metadata) = metadata {
        if metadata.is_symlink() && same_directory(destination, source) {
            crate::util::remove_path(destination)?;
        } else {
            let path = destination.with_file_name(ANDROID_BACKUP);
            match fs::symlink_metadata(&path) {
                Ok(_) => bail!(
                    "cannot back up {}: {} already exists",
                    destination.display(),
                    path.display()
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("inspect {}", path.display()));
                }
            }
            ignore_backup(
                destination
                    .parent()
                    .context("Android project has no parent")?,
            )?;
            fs::rename(destination, &path).with_context(|| {
                format!("back up {} to {}", destination.display(), path.display())
            })?;
            backup = Some(path);
        }
    }
    if let Err(error) = fs::rename(source, destination) {
        if let Some(backup) = backup {
            fs::rename(&backup, destination).with_context(|| {
                format!(
                    "could not move {} to {} ({error}) or restore the original from {}",
                    source.display(),
                    destination.display(),
                    backup.display()
                )
            })?;
        }
        return Err(error)
            .with_context(|| format!("move {} to {}", source.display(), destination.display()));
    }
    if let Some(backup) = backup {
        eprintln!(
            "Backed up the previous Android project to {}",
            backup.display()
        );
    }
    Ok(())
}

fn ignore_backup(dir: &Path) -> Result<()> {
    let path = dir.join(".gitignore");
    let mut contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let rule = format!("/{ANDROID_BACKUP}");
    if contents.trim_end().lines().last() != Some(rule.as_str()) {
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(&rule);
        contents.push('\n');
        crate::util::write_if_changed(&path, &contents)?;
    }
    Ok(())
}

fn write_project(dir: &Path, project: &Project, org: &str) -> Result<()> {
    let application_id = default_application_id(org, &project.name);
    for file in FILES {
        let destination = dir.join(file.path);
        fs::create_dir_all(destination.parent().expect("template paths have a parent"))?;
        if file.templated {
            let text = std::str::from_utf8(file.contents).context("template is not UTF-8")?;
            fs::write(
                &destination,
                text.replace("{{projectName}}", &project.name)
                    .replace("{{applicationId}}", &application_id),
            )?;
        } else {
            fs::write(&destination, file.contents)?;
        }
        if file.executable {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))?;
            }
        }
    }
    Ok(())
}

fn disable_release_shrinking(project: &Project) -> Result<()> {
    let path = android_dir(project).join("app/build.gradle");
    let mut text = fs::read_to_string(&path)?;
    if !text.contains("// rlutter: preserve Dart JNI plugin methods") {
        text.push_str("\nandroid {\n    buildTypes {\n        release {\n            // rlutter: preserve Dart JNI plugin methods\n            minifyEnabled false\n            shrinkResources false\n        }\n    }\n}\n");
        fs::write(path, text)?;
    }
    Ok(())
}

/// Flutter writes the Java registrant into the same Android project we package.
pub fn ensure_plugin_registrant(project: &Project) -> Result<()> {
    const REGISTRANT: &str = "app/src/main/java/io/flutter/plugins/GeneratedPluginRegistrant.java";
    let destination = android_dir(project).join(REGISTRANT);
    if !destination.is_file() {
        let metadata = project.dir.join(".flutter-plugins-dependencies");
        if metadata.is_file() {
            anyhow::bail!(
                "Flutter did not generate {} for Android plugins; run `flutter pub get`",
                destination.display()
            );
        }
        crate::util::write_if_changed(
            &destination,
            "package io.flutter.plugins;\npublic final class GeneratedPluginRegistrant {\n  public static void registerWith(io.flutter.embedding.engine.FlutterEngine engine) {}\n}\n",
        )?;
    }
    Ok(())
}

/// Tool-owned activity glue is refreshed on every build.
fn write_activity(project: &Project) -> Result<()> {
    let destination =
        android_dir(project).join("app/src/main/java/dev/flutter/rs/RustActivity.java");
    crate::util::write_if_changed(
        &destination,
        &include_str!(
            "../templates/android-rs/app/src/main/java/dev/flutter/rs/RustActivity.java.tmpl"
        )
        .replace("{{projectName}}", &project.name),
    )?;
    Ok(())
}

/// Upgrades generated GameActivity projects while retaining application IDs,
/// permissions, signing configuration and other user edits. Back up each
/// changed configuration before the one-time migration.
fn migrate_legacy(project: &Project) -> Result<()> {
    let dir = android_dir(project);
    let manifest_path = dir.join("app/src/main/AndroidManifest.xml");
    let manifest = fs::read_to_string(&manifest_path).unwrap_or_default();
    if !manifest.contains("com.google.androidgamesdk.GameActivity") {
        return Ok(());
    }
    let backup = dir.join(".rlutter-gameactivity-backup");
    for file in [
        "settings.gradle",
        "build.gradle",
        "app/build.gradle",
        "app/src/main/AndroidManifest.xml",
        "gradle.properties",
        "gradle/wrapper/gradle-wrapper.properties",
    ] {
        let from = dir.join(file);
        let to = backup.join(file);
        if !to.exists() {
            fs::create_dir_all(to.parent().unwrap())?;
            fs::copy(from, to)?;
        }
    }
    let ignore = dir.join(".gitignore");
    let mut ignore_text = fs::read_to_string(&ignore).unwrap_or_default();
    for entry in [
        ".rlutter-gameactivity-backup/",
        "app/src/main/java/io/flutter/plugins/GeneratedPluginRegistrant.java",
    ] {
        if !ignore_text.lines().any(|line| line == entry) {
            ignore_text.push_str(&format!("\n{entry}\n"));
        }
    }
    fs::write(ignore, ignore_text)?;
    let settings_path = dir.join("settings.gradle");
    let settings = fs::read_to_string(&settings_path)?;
    let settings = settings.replacen("pluginManagement {", "pluginManagement {\n    def flutterSdkPath = providers.gradleProperty(\"rlutterFlutterRoot\").get()\n    includeBuild(\"${flutterSdkPath}/packages/flutter_tools/gradle\")", 1);
    let settings = settings.replacen("\n}\n", "\n}\nplugins {\n    id \"dev.flutter.flutter-plugin-loader\" version \"1.0.0\"\n    id \"com.android.application\" version \"9.3.1\" apply false\n    id \"org.jetbrains.kotlin.android\" version \"2.4.20\" apply false\n}\n", 1);
    fs::write(settings_path, settings)?;
    let root = dir.join("build.gradle");
    let root_text = fs::read_to_string(&root)?;
    let root_text = root_text
        .lines()
        .filter(|line| !line.contains("id \"com.android.application\" version"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&root, format!("{root_text}\n"))?;
    let wrapper = dir.join("gradle/wrapper/gradle-wrapper.properties");
    fs::write(
        &wrapper,
        fs::read_to_string(&wrapper)?.replace("gradle-9.0.0-bin.zip", "gradle-9.5.0-bin.zip"),
    )?;
    let properties = dir.join("gradle.properties");
    let mut properties_text = fs::read_to_string(&properties)?;
    for flag in ["android.newDsl=false", "android.builtInKotlin=false"] {
        if !properties_text.contains(flag) {
            properties_text.push_str(&format!("\n{flag}\n"));
        }
    }
    fs::write(properties, properties_text)?;
    let app = dir.join("app/build.gradle");
    let gradle = fs::read_to_string(&app)?;
    let gradle = gradle.replacen("id \"com.android.application\"", "id \"com.android.application\"\n    id \"org.jetbrains.kotlin.android\"\n    id \"dev.flutter.flutter-gradle-plugin\"", 1);
    let gradle = gradle
        .lines()
        .filter(|line| {
            !line.contains("assets.srcDirs")
                && !line.contains("androidx.games:games-activity")
                && !line.contains("force \"org.jetbrains.kotlin:")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let gradle = gradle.replacen("android {", "android {\n    ndkVersion flutter.ndkVersion\n    compileOptions {\n        sourceCompatibility JavaVersion.VERSION_17\n        targetCompatibility JavaVersion.VERSION_17\n    }\n    kotlinOptions { jvmTarget = \"17\" }", 1);
    fs::write(app, format!("{gradle}\nflutter {{ source \"../..\" }}\n"))?;
    let mut manifest = manifest.replace(
        "com.google.androidgamesdk.GameActivity",
        "dev.flutter.rs.RustActivity",
    );
    // Keep all user permissions and activity attributes.
    if let Some(start) = manifest
        .find("            <meta-data\n                android:name=\"android.app.lib_name\"")
        && let Some(end) = manifest[start..].find("/>")
    {
        manifest.replace_range(start..start + end + 2, "");
    }
    manifest = manifest.replace("</application>", "    <meta-data android:name=\"flutterEmbedding\" android:value=\"2\" />\n    </application>");
    fs::write(manifest_path, manifest)?;
    eprintln!(
        "Migrated the Android project to FlutterActivity; previous configuration saved in {}",
        backup.display()
    );
    Ok(())
}

/// The app's id, read from `app/build.gradle` (the user may have changed it).
pub fn application_id(project: &Project) -> Result<String> {
    let gradle = android_dir(project).join("app").join("build.gradle");
    let text =
        fs::read_to_string(&gradle).with_context(|| format!("cannot read {}", gradle.display()))?;
    parse_application_id(&text)
        .ok_or_else(|| anyhow::anyhow!("no applicationId found in {}", gradle.display()))
}

fn parse_application_id(gradle: &str) -> Option<String> {
    for line in gradle.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("applicationId") else {
            continue;
        };
        // Not `applicationIdSuffix` and friends.
        if !rest.starts_with(|c: char| c.is_whitespace() || c == '=') {
            continue;
        }
        let value = rest.trim().trim_start_matches('=').trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'');
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

pub fn apk_path(project: &Project, mode: &str) -> std::path::PathBuf {
    android_dir(project)
        .join("app")
        .join("build")
        .join("outputs")
        .join("apk")
        .join(mode)
        .join(format!("app-{mode}.apk"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testing::tempdir;

    fn project(name: &str) -> Project {
        let dir = tempdir(name);
        fs::write(
            dir.join("pubspec.yaml"),
            "name: demo_app\nrust-shell: true\n",
        )
        .unwrap();
        Project::load(&dir).unwrap()
    }

    #[test]
    fn generated_activity_configures_backtraces_before_loading_native_runtime() {
        let project = project("android_debug_backtraces");
        ensure(&project, "com.test").unwrap();
        let activity = fs::read_to_string(
            android_dir(&project).join("app/src/main/java/dev/flutter/rs/RustActivity.java"),
        )
        .unwrap();
        let configure = activity
            .find("Os.setenv(\"RUST_LIB_BACKTRACE\", \"0\", false)")
            .unwrap();
        let load = activity.find("System.loadLibrary").unwrap();
        assert!(configure < load);
        assert!(activity.contains("ApplicationInfo.FLAG_DEBUGGABLE"));
    }

    #[test]
    fn generated_project_is_filled_in_and_gradlew_is_executable() {
        let p = project("android_project_gen");
        assert!(ensure(&p, "dev.example").unwrap());
        let dir = android_dir(&p);
        let gradle = fs::read_to_string(dir.join("app/build.gradle")).unwrap();
        assert!(gradle.contains("applicationId \"dev.example.demo_app.rs\""));
        assert!(gradle.contains("minifyEnabled false"));
        assert!(!gradle.contains("{{"));
        let manifest = fs::read_to_string(dir.join("app/src/main/AndroidManifest.xml")).unwrap();
        assert!(manifest.contains("dev.flutter.rs.RustActivity") && !manifest.contains("{{"));
        assert!(
            fs::read_to_string(dir.join("settings.gradle"))
                .unwrap()
                .contains("demo_app_android")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("gradlew"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }
        assert!(
            fs::metadata(dir.join("gradle/wrapper/gradle-wrapper.jar"))
                .unwrap()
                .len()
                > 10_000
        );
        assert_eq!(application_id(&p).unwrap(), "dev.example.demo_app.rs");
        assert!(p.dir.join("android/app/build.gradle").is_file());
        assert!(!dir.is_symlink());
        assert!(!p.dir.join("android-rs").exists());
        assert!(manifest.contains("android:icon=\"@mipmap/ic_launcher\""));
        assert!(
            dir.join("app/src/main/res/mipmap-mdpi/ic_launcher.png")
                .is_file()
        );
    }

    #[test]
    fn local_properties_are_created_and_keep_other_flutter_values() {
        let p = project("android_local_properties");
        ensure(&p, "dev.example").unwrap();
        let path = android_dir(&p).join("local.properties");
        fs::write(&path, "flutter.sdk=/old\nflutter.versionCode=42\n").unwrap();
        ensure_local_properties(&p, Path::new("/flutter"), Path::new("/sdk")).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents,
            "flutter.versionCode=42\nsdk.dir=/sdk\nflutter.sdk=/flutter\n"
        );
        ensure_local_properties(&p, Path::new("/flutter"), Path::new("/sdk")).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), contents);
    }

    #[test]
    fn an_existing_project_keeps_its_id_and_preserves_jni_methods() {
        let p = project("android_project_keep");
        ensure(&p, "a.b").unwrap();
        let gradle = android_dir(&p).join("app/build.gradle");
        fs::write(&gradle, "applicationId 'my.custom.id'\n").unwrap();
        assert!(!ensure(&p, "other.org").unwrap());
        assert!(!ensure(&p, "other.org").unwrap());
        assert_eq!(application_id(&p).unwrap(), "my.custom.id");
        let gradle = fs::read_to_string(&gradle).unwrap();
        assert_eq!(
            gradle
                .matches("// rlutter: preserve Dart JNI plugin methods")
                .count(),
            1
        );
    }

    #[test]
    fn existing_rlutter_project_replaces_stock_android_after_backup() {
        let p = project("android_both_directories");
        let legacy = p.dir.join("android-rs");
        write_project(&legacy, &p, "my.company").unwrap();
        let dir = android_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        let gitignore = p.dir.join(".gitignore");
        fs::write(&gitignore, "/android/custom.gradle").unwrap();
        fs::write(dir.join("custom.gradle"), "stock configuration").unwrap();
        let icon = Path::new("app/src/main/res/mipmap-mdpi/ic_launcher.png");
        fs::write(legacy.join(icon), "custom icon").unwrap();

        assert!(!ensure(&p, "com.example").unwrap());
        assert!(!ensure(&p, "com.example").unwrap());
        assert!(!legacy.exists());
        assert_eq!(application_id(&p).unwrap(), "my.company.demo_app.rs");
        assert_eq!(fs::read_to_string(dir.join(icon)).unwrap(), "custom icon");
        assert_eq!(
            fs::read_to_string(p.dir.join("android.flutter-backup/custom.gradle")).unwrap(),
            "stock configuration"
        );
        assert_eq!(
            fs::read_to_string(gitignore).unwrap(),
            "/android/custom.gradle\n/android.flutter-backup\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn old_android_symlink_is_replaced_with_the_real_project() {
        let p = project("android_symlink_migration");
        let legacy = p.dir.join("android-rs");
        write_project(&legacy, &p, "dev.example").unwrap();
        let dir = android_dir(&p);
        crate::util::replace_link(&dir, Path::new("android-rs")).unwrap();
        assert!(!ensure(&p, "com.example").unwrap());
        assert!(dir.is_dir() && !dir.is_symlink());
        assert!(!legacy.exists());
        assert!(!p.dir.join("android.flutter-backup").exists());
    }

    #[test]
    fn no_plugin_project_gets_an_empty_registrant() {
        let p = project("android_no_plugin_registrant");
        ensure(&p, "com.example").unwrap();
        ensure_plugin_registrant(&p).unwrap();
        assert!(
            android_dir(&p)
                .join("app/src/main/java/io/flutter/plugins/GeneratedPluginRegistrant.java")
                .is_file()
        );
    }

    #[test]
    fn gameactivity_migration_keeps_user_configuration_and_its_backup() {
        let p = project("android_project_migrate");
        let dir = p.dir.join("android-rs");
        fs::create_dir_all(dir.join("app/src/main")).unwrap();
        fs::create_dir_all(dir.join("gradle/wrapper")).unwrap();
        fs::write(
            dir.join("settings.gradle"),
            "pluginManagement {\n    repositories { google() }\n}\ninclude(\":app\")\n",
        )
        .unwrap();
        fs::write(
            dir.join("build.gradle"),
            "plugins { id \"com.android.application\" version \"8.5.2\" apply false }\n",
        )
        .unwrap();
        fs::write(dir.join("gradle.properties"), "android.useAndroidX=true\n").unwrap();
        fs::write(
            dir.join("gradle/wrapper/gradle-wrapper.properties"),
            "distributionUrl=https\\://services.gradle.org/distributions/gradle-9.0.0-bin.zip\n",
        )
        .unwrap();
        fs::write(dir.join("app/build.gradle"), "plugins {\n    id \"com.android.application\"\n}\nandroid {\n    defaultConfig {\n        applicationId \"custom.example\"\n    }\n    sourceSets { main { jniLibs.srcDirs = [\"${rlutterStageDir}/jniLibs\"] } }\n}\ndependencies { implementation \"androidx.games:games-activity:4.4.0\" }\n").unwrap();
        fs::write(dir.join("app/src/main/AndroidManifest.xml"), "<manifest><uses-permission android:name=\"android.permission.CAMERA\"/><application><activity android:name=\"com.google.androidgamesdk.GameActivity\" /></application></manifest>\n").unwrap();
        assert!(!ensure(&p, "unused").unwrap());
        let dir = android_dir(&p);
        let manifest = fs::read_to_string(dir.join("app/src/main/AndroidManifest.xml")).unwrap();
        assert!(manifest.contains("android.permission.CAMERA"));
        assert!(manifest.contains("dev.flutter.rs.RustActivity"));
        assert_eq!(application_id(&p).unwrap(), "custom.example");
        assert!(
            fs::read_to_string(dir.join("settings.gradle"))
                .unwrap()
                .contains("com.android.application\" version \"9.3.1")
        );
        assert!(
            !fs::read_to_string(dir.join("build.gradle"))
                .unwrap()
                .contains("com.android.application")
        );
        assert!(
            fs::read_to_string(dir.join("gradle.properties"))
                .unwrap()
                .contains("android.newDsl=false")
        );
        assert!(
            fs::read_to_string(dir.join("gradle/wrapper/gradle-wrapper.properties"))
                .unwrap()
                .contains("gradle-9.5.0-bin.zip")
        );
        assert!(
            fs::read_to_string(
                dir.join(".rlutter-gameactivity-backup/app/src/main/AndroidManifest.xml")
            )
            .unwrap()
            .contains("GameActivity")
        );
        assert!(!ensure(&p, "unused").unwrap());
    }

    #[test]
    fn application_id_parsing_accepts_gradle_spellings() {
        assert_eq!(
            parse_application_id("  applicationId \"a.b\"\n"),
            Some("a.b".into())
        );
        assert_eq!(
            parse_application_id("applicationId = 'a.b'"),
            Some("a.b".into())
        );
        assert_eq!(
            parse_application_id("applicationIdSuffix \".x\"\nname 'q'"),
            None
        );
        assert_eq!(
            parse_application_id("applicationIdSuffix \".x\"\napplicationId \"a.b\""),
            Some("a.b".into())
        );
        assert_eq!(parse_application_id("namespace \"a.b\""), None);
    }
}
