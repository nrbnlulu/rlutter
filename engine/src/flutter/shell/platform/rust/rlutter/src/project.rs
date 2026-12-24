//! The Flutter application being built.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cli::RustPlatform;

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RustShell {
    Legacy(bool),
    Platforms(BTreeMap<RustPlatform, bool>),
}

impl Default for RustShell {
    fn default() -> Self {
        Self::Legacy(false)
    }
}

#[derive(Deserialize)]
struct Pubspec {
    name: String,
    #[serde(
        rename = "rust-shell",
        default,
        deserialize_with = "deserialize_rust_shell"
    )]
    rust_shell: Option<RustShell>,
}

fn deserialize_rust_shell<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<RustShell>, D::Error> {
    RustShell::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub name: String,
    pub rust_shell: RustShell,
}

impl Project {
    pub fn load(dir: &Path) -> Result<Self> {
        let pubspec_path = dir.join("pubspec.yaml");
        let text = fs::read_to_string(&pubspec_path)
            .with_context(|| format!("cannot read {}", pubspec_path.display()))?;
        Self::from_pubspec(dir, &text)
    }

    fn from_pubspec(dir: &Path, text: &str) -> Result<Self> {
        let pubspec: Pubspec = serde_norway::from_str(text)
            .with_context(|| format!("invalid {}", dir.join("pubspec.yaml").display()))?;
        Ok(Self {
            dir: dir.to_owned(),
            name: pubspec.name,
            rust_shell: pubspec.rust_shell.unwrap_or_default(),
        })
    }

    pub fn configure(dir: &Path, platforms: &[RustPlatform]) -> Result<Self> {
        let path = dir.join("pubspec.yaml");
        let original =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let Some(updated) = enable_rust_shell_in_pubspec(&original, platforms)
            .with_context(|| format!("cannot configure {}", path.display()))?
        else {
            return Self::from_pubspec(dir, &original);
        };
        let project = Self::from_pubspec(dir, &updated)?;
        fs::write(&path, updated).with_context(|| format!("write {}", path.display()))?;
        Ok(project)
    }

    /// Finds the project containing the current directory.
    pub fn discover() -> Result<Self> {
        let start = env::current_dir()?;
        for dir in start.ancestors() {
            if dir.join("pubspec.yaml").is_file() {
                return Self::load(dir);
            }
        }
        bail!(
            "no pubspec.yaml found in {} or any parent directory",
            start.display()
        )
    }

    pub fn rust_shell_enabled(&self, platform: RustPlatform) -> bool {
        match &self.rust_shell {
            RustShell::Legacy(enabled) => *enabled,
            RustShell::Platforms(platforms) => platforms.get(&platform) == Some(&true),
        }
    }

    pub fn require_rust_shell(&self, platform: RustPlatform) -> Result<()> {
        if matches!(self.rust_shell, RustShell::Legacy(false))
            || !self.runner_dir().join("Cargo.toml").is_file()
        {
            bail!(
                "{} is not a Rust-shell project. Run `rlutter create` (in a new directory, or \
                 an existing Flutter project) to add the Rust shell.",
                self.name
            );
        }
        self.require_platform(platform)
    }

    pub fn require_platform(&self, platform: RustPlatform) -> Result<()> {
        if !self.rust_shell_enabled(platform) {
            bail!(
                "the Rust shell is not enabled for {} in pubspec.yaml; set `{}: true` under `rust-shell`",
                platform.name(),
                platform.name()
            );
        }
        Ok(())
    }

    pub fn runner_dir(&self) -> PathBuf {
        self.dir.join("runner-rs")
    }

    pub fn flutter_rs_dir(&self) -> PathBuf {
        self.dir.join(".dart_tool").join("flutter_rs")
    }

    pub fn sdk_dir(&self) -> PathBuf {
        self.flutter_rs_dir().join("sdk")
    }

    /// Where rlutter writes its build outputs.
    pub fn build_dir(&self) -> PathBuf {
        self.dir.join("build").join("rlutter")
    }

    pub fn package_config(&self) -> PathBuf {
        self.dir.join(".dart_tool").join("package_config.json")
    }

    pub fn package_graph(&self) -> PathBuf {
        self.dir.join(".dart_tool").join("package_graph.json")
    }
}

/// Adds requested targets without changing the other platform flags.
fn enable_rust_shell_in_pubspec(
    pubspec: &str,
    platforms: &[RustPlatform],
) -> Result<Option<String>> {
    let parsed: Pubspec = serde_norway::from_str(pubspec)?;
    let has_config = parsed.rust_shell.is_some();
    let mut enabled = match parsed.rust_shell {
        Some(RustShell::Legacy(true)) => return Ok(None),
        Some(_) if platforms.is_empty() => return Ok(None),
        Some(RustShell::Platforms(configured)) => {
            if platforms
                .iter()
                .all(|platform| configured.get(platform) == Some(&true))
            {
                return Ok(None);
            }
            configured
        }
        _ => BTreeMap::new(),
    };
    if platforms.is_empty() {
        enabled.insert(RustPlatform::host(), true);
    }
    enabled.extend(platforms.iter().map(|&platform| (platform, true)));

    let mut block = String::from("rust-shell:\n");
    for (platform, enabled) in enabled {
        block.push_str(&format!("  {}: {enabled}\n", platform.name()));
    }
    let key = if has_config { "rust-shell" } else { "name" };
    let mut offset = 0;
    for line in pubspec.split_inclusive('\n') {
        let end = offset + line.len();
        let matches_key = !line.starts_with(char::is_whitespace)
            && line.split_once(':').is_some_and(|(prefix, _)| {
                let prefix = prefix.trim_end();
                prefix == key
                    || prefix.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) == Some(key)
                    || prefix.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(key)
            });
        if matches_key {
            if has_config {
                let mut value_end = end;
                let mut next = end;
                for continuation in pubspec[end..].split_inclusive('\n') {
                    let trimmed = continuation.trim();
                    if !continuation.starts_with(char::is_whitespace)
                        && !trimmed.starts_with(['#', '}', ']'])
                    {
                        break;
                    }
                    next += continuation.len();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        value_end = next;
                    }
                }
                return Ok(Some(format!(
                    "{}{block}{}",
                    &pubspec[..offset],
                    &pubspec[value_end..]
                )));
            }
            let newline = if line.ends_with('\n') { "" } else { "\n" };
            return Ok(Some(format!(
                "{}{newline}{block}{}",
                &pubspec[..end],
                &pubspec[end..]
            )));
        }
        offset = end;
    }
    bail!("pubspec.yaml has no editable top-level `{key}` key")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testing::tempdir;

    #[test]
    fn loads_name_and_rust_shell_flag() {
        let dir = tempdir("project_load");
        fs::write(
            dir.join("pubspec.yaml"),
            "name: demo\nrust-shell: true\nflutter:\n  uses-material-design: true\n",
        )
        .unwrap();
        let project = Project::load(&dir).unwrap();
        assert_eq!(project.name, "demo");
        assert!(project.rust_shell_enabled(RustPlatform::Linux));
        assert!(project.rust_shell_enabled(RustPlatform::Android));
        assert!(
            project.require_rust_shell(RustPlatform::Linux).is_err(),
            "runner-rs/Cargo.toml is missing"
        );
    }

    #[test]
    fn flag_defaults_to_false() {
        let dir = tempdir("project_default");
        fs::write(dir.join("pubspec.yaml"), "name: demo\n").unwrap();
        assert!(
            !Project::load(&dir)
                .unwrap()
                .rust_shell_enabled(RustPlatform::Linux)
        );
    }

    #[test]
    fn platform_map_enables_only_explicit_true_entries() {
        let dir = tempdir("project_platforms");
        fs::write(
            dir.join("pubspec.yaml"),
            "name: demo\nrust-shell:\n  linux: true\n  windows: false\n  android: true\n",
        )
        .unwrap();
        fs::create_dir(dir.join("runner-rs")).unwrap();
        fs::write(dir.join("runner-rs/Cargo.toml"), "").unwrap();
        let project = Project::load(&dir).unwrap();
        assert!(project.require_rust_shell(RustPlatform::Linux).is_ok());
        assert!(project.require_rust_shell(RustPlatform::Android).is_ok());
        assert!(!project.rust_shell_enabled(RustPlatform::Macos));
        assert!(!project.rust_shell_enabled(RustPlatform::Windows));
    }

    #[test]
    fn pubspec_patch_inserts_after_name_and_is_idempotent() {
        let original = "# header\nname: demo\ndescription: x\n";
        let platforms = [
            RustPlatform::Linux,
            RustPlatform::Android,
            RustPlatform::Linux,
        ];
        let patched = enable_rust_shell_in_pubspec(original, &platforms)
            .unwrap()
            .unwrap();
        assert_eq!(
            patched,
            "# header\nname: demo\nrust-shell:\n  linux: true\n  android: true\ndescription: x\n"
        );
        assert!(
            enable_rust_shell_in_pubspec(&patched, &platforms)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pubspec_patch_handles_missing_trailing_newline() {
        let patched = enable_rust_shell_in_pubspec("name: demo", &[RustPlatform::Macos])
            .unwrap()
            .unwrap();
        assert_eq!(patched, "name: demo\nrust-shell:\n  macos: true\n");
    }

    #[test]
    fn configure_adds_explicit_platforms_without_resetting_existing_flags() {
        let dir = tempdir("project_configure_platforms");
        let path = dir.join("pubspec.yaml");
        fs::write(
            &path,
            "name: demo\n# Keep this comment\ndescription: test\n",
        )
        .unwrap();
        Project::configure(&dir, &[RustPlatform::Linux]).unwrap();
        let original = fs::read_to_string(&path).unwrap().replace(
            "  linux: true\n",
            "  linux: true\n  windows: false\n  android: false\n",
        );
        fs::write(&path, original).unwrap();
        let project = Project::configure(&dir, &[RustPlatform::Android]).unwrap();
        assert!(project.rust_shell_enabled(RustPlatform::Linux));
        assert!(project.rust_shell_enabled(RustPlatform::Android));
        assert!(!project.rust_shell_enabled(RustPlatform::Windows));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "name: demo\nrust-shell:\n  linux: true\n  windows: false\n  android: true\n# Keep this comment\ndescription: test\n"
        );
    }

    #[test]
    fn configure_leaves_invalid_pubspec_untouched() {
        let dir = tempdir("project_configure_invalid");
        let path = dir.join("pubspec.yaml");
        let original = "name: demo\ndependencies: [\n";
        fs::write(&path, original).unwrap();
        assert!(Project::configure(&dir, &[RustPlatform::Android]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
}
