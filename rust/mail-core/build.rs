//! Embeds the build's git commit as `AGENT_MAIL_BUILD`: the short sha, with `-dirty` when tracked
//! files under the Rust workspace differ from HEAD, or `unknown` outside a git checkout.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    let workspace = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo"))
        .parent()
        .expect("mail-core sits in the workspace")
        .to_path_buf();
    // Rebuild when the commit, the index or any workspace source changes, so the sha and the
    // dirty flag stay current.
    for entry in [
        "mail-core",
        "agent-mail",
        "agent-maild",
        "agent-mail-tray",
        "Cargo.toml",
        "Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={}", workspace.join(entry).display());
    }
    let build = match git(&workspace, &["rev-parse", "--short=7", "HEAD"]) {
        Some(sha) => {
            for (flag, file) in [
                ("--git-dir", "HEAD"),
                ("--git-dir", "index"),
                ("--git-common-dir", "packed-refs"),
            ] {
                if let Some(dir) = git(&workspace, &["rev-parse", "--path-format=absolute", flag]) {
                    println!(
                        "cargo:rerun-if-changed={}",
                        Path::new(&dir).join(file).display()
                    );
                }
            }
            if let (Some(dir), Some(head)) = (
                git(
                    &workspace,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                ),
                git(&workspace, &["symbolic-ref", "-q", "HEAD"]),
            ) {
                println!(
                    "cargo:rerun-if-changed={}",
                    Path::new(&dir).join(head).display()
                );
            }
            let dirty = git(
                &workspace,
                &["status", "--porcelain", "--untracked-files=no", "--", "."],
            )
            .is_some_and(|changes| !changes.is_empty());
            if dirty {
                format!("{sha}-dirty")
            } else {
                sha
            }
        }
        None => "unknown".to_owned(),
    };
    println!("cargo:rustc-env=AGENT_MAIL_BUILD={build}");
}
