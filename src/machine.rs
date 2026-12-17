//! `bhai daemon`: the one process per machine a paired phone reaches through the relay.
//! It lists the sessions live on this machine, starts new ones in folders under the
//! configured `[remote] roots`, stops them, and forwards each one's control routes.

use std::path::{Component, Path, PathBuf};

/// `[remote] roots` as directories that exist, `~` expanded and symlinks resolved.
pub fn roots(configured: &[String], home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = configured
        .iter()
        .filter_map(|root| expand(root, home))
        .filter_map(|root| root.canonicalize().ok())
        .filter(|root| root.is_dir())
        .collect();
    found.dedup();
    found
}

fn expand(path: &str, home: &Path) -> Option<PathBuf> {
    let path = path.trim();
    if path == "~" {
        return Some(home.to_path_buf());
    }
    match path.strip_prefix("~/") {
        Some(rest) => Some(home.join(rest)),
        None => Some(PathBuf::from(path)).filter(|p| p.is_absolute()),
    }
}

/// The directory `requested` names, if a phone may start a session there: absolute or
/// under `~`, no `..`, an existing directory, and inside one of `roots` once every
/// symlink on the way is resolved.
pub fn folder(requested: &str, roots: &[PathBuf], home: &Path) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Err(
            "starting sessions remotely is off: set [remote] roots in ~/.config/bhai/config.toml"
                .into(),
        );
    }
    if requested.is_empty() || requested.len() > 4096 || requested.contains('\0') {
        return Err("invalid folder".into());
    }
    let path = expand(requested, home).ok_or("the folder must be an absolute path or under ~")?;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("the folder may not contain ..".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|_| format!("{} does not exist", path.display()))?;
    if !resolved.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if !roots.iter().any(|root| resolved.starts_with(root)) {
        return Err(format!(
            "{} is outside the folders [remote] roots allows",
            path.display()
        ));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// home/work/app, home/other, home/work/link -> home/other, home/work/file.
    fn tree() -> (Tree, PathBuf, Vec<PathBuf>) {
        let dir = crate::tools::temp_dir().canonicalize().unwrap();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("work/app")).unwrap();
        std::fs::create_dir_all(home.join("other")).unwrap();
        std::fs::write(home.join("work/file"), "").unwrap();
        std::os::unix::fs::symlink(home.join("other"), home.join("work/link")).unwrap();
        let roots = roots(&["~/work".into(), "~/missing".into()], &home);
        (Tree(dir), home, roots)
    }

    #[test]
    fn folders_under_a_root_are_allowed_however_they_are_typed() {
        let (_tree, home, roots) = tree();
        assert_eq!(roots, [home.join("work")]);
        let app = home.join("work/app");
        for typed in [
            app.display().to_string(),
            format!("{}/", app.display()),
            "~/work/app".into(),
            "~/work/app/".into(),
            "~/work".into(),
            format!("{}/./app", home.join("work").display()),
        ] {
            let expected = if typed.ends_with("work") {
                home.join("work")
            } else {
                app.clone()
            };
            assert_eq!(folder(&typed, &roots, &home), Ok(expected), "{typed}");
        }
    }

    #[test]
    fn escapes_are_refused() {
        let (_tree, home, roots) = tree();
        for typed in [
            "~/work/../other",
            "~/work/app/../../other",
            "~/other",
            "~/work/link",
            "~/work/link/",
            "~/work/file",
            "~/work/missing",
            "work/app",
            "~",
            "/",
            "",
        ] {
            assert!(folder(typed, &roots, &home).is_err(), "{typed} allowed");
        }
        let none = folder("~/work/app", &[], &home).unwrap_err();
        assert!(none.contains("[remote] roots"), "{none}");
    }
}
