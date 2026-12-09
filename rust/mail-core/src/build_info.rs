//! Which commit this build came from, so PCs can compare builds without hashing binaries.

/// The short git sha the workspace was built from, with `-dirty` when tracked workspace files
/// differed from it, or `unknown` when built outside a git checkout.
pub const BUILD: &str = env!("AGENT_MAIL_BUILD");

/// The `--version` text for a binary: `<package version> (<build>)`.
pub fn version(package: &str) -> String {
    format!("{package} ({BUILD})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_names_the_build() {
        assert_eq!(version("0.1.0"), format!("0.1.0 ({BUILD})"));
        let sha = BUILD.strip_suffix("-dirty").unwrap_or(BUILD);
        assert!(
            sha == "unknown" || (sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit())),
            "{BUILD}"
        );
    }
}
