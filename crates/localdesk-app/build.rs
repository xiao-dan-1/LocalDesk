use std::{path::Path, process::Command};

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn watch(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn main() -> Result<(), &'static str> {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").ok_or("missing CARGO_MANIFEST_DIR")?;
    let root = Path::new(&manifest)
        .ancestors()
        .nth(2)
        .ok_or("expected the app manifest directory under <workspace>/crates")?;
    // Watch inputs, not the repository root (which also contains target and dist).
    for name in [
        "crates",
        "scripts",
        ".cargo",
        "Cargo.toml",
        "Cargo.lock",
        ".gitignore",
    ] {
        watch(&root.join(name));
    }
    let repo = git(root, &["rev-parse", "--show-toplevel"])
        .and_then(|s| Path::new(s.trim_end()).canonicalize().ok())
        .is_some_and(|top| root.canonicalize().is_ok_and(|path| path == top));
    if repo {
        for name in ["HEAD", "index", "packed-refs"] {
            if let Some(path) = git(root, &["rev-parse", "--git-path", name]) {
                watch(&root.join(path.trim_end()));
            }
        }
        if let Some(head) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
            if let Some(path) = git(root, &["rev-parse", "--git-path", head.trim_end()]) {
                let reference = root.join(path.trim_end());
                if reference.exists() {
                    watch(&reference);
                } else if let Some(parent) = reference.parent() {
                    watch(parent);
                }
            }
        }
        if let Some(files) = git(root, &["ls-files", "-z"]) {
            for name in files
                .split_terminator('\0')
                .filter(|name| !name.contains('/'))
            {
                watch(&root.join(name));
            }
        }
    }
    let commit = repo
        .then(|| git(root, &["rev-parse", "--short=12", "HEAD"]))
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let state = match commit
        .as_ref()
        .and_then(|_| git(root, &["status", "--porcelain"]))
    {
        Some(s) if s.is_empty() => "clean",
        Some(_) => "dirty",
        None => "unknown",
    };
    let commit = commit.as_deref().unwrap_or("unknown").trim();
    println!("cargo:rustc-env=LOCALDESK_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=LOCALDESK_GIT_WORKTREE_STATE={state}");
    println!("cargo:rustc-env=LOCALDESK_GIT_DIRTY={}", state != "clean");
    Ok(())
}
