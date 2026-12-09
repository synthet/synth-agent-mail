//! `--version` names the commit the binary was built from (af-adnw5).

#[test]
fn version_names_the_build_commit() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-mail-tray"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!(
            "agent-mail-tray {}",
            mail_core::build_info::version(env!("CARGO_PKG_VERSION"))
        )
    );
}
