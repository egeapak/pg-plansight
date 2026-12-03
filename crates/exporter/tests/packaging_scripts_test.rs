//! Tests covering shipped packaging maintainer scripts (`debian/` and `rpm/`).
//!
//! Kept under `tests/` (which is excluded from the crates.io tarball alongside
//! `debian/` and `rpm/`) so `cargo test` against a published crate tarball does
//! not fail on `include_str!("../debian/postinst")`.

/// Guards the packaging fix: the maintainer scripts must install the shipped
/// example config rather than generating one from a heredoc.
#[test]
fn maintainer_scripts_install_the_shipped_example_config() {
    let scripts = [
        ("debian/postinst", include_str!("../debian/postinst")),
        (
            "rpm/post_install_script",
            include_str!("../rpm/post_install_script"),
        ),
    ];

    for (name, body) in scripts {
        let generates_config = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with('#'))
            .any(|l| l.contains("config.toml") && (l.contains("cat >") || l.contains("cat >>")));

        assert!(
            !generates_config,
            "{name} still generates config.toml from a heredoc; install the \
             shipped example.toml instead so the schema stays verified"
        );

        assert!(
            body.contains("example.toml"),
            "{name} should install the shipped example.toml as the default config"
        );
    }
}

/// RPM `%posttrans` must restart an already-active service on upgrade; `start`
/// is a no-op when the unit is still running.
#[test]
fn rpm_posttrans_restarts_active_service() {
    let body = include_str!("../rpm/post_trans_script");
    let has_restart = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .any(|l| l.contains("systemctl restart pg-plansight-exporter.service"));
    assert!(
        has_restart,
        "rpm/post_trans_script must use `systemctl restart`, not `start`"
    );
}

/// Every scriptlet path in `[package.metadata.generate-rpm]` must exist.
#[test]
fn rpm_scriptlet_paths_exist() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Value = toml::from_str(include_str!("../Cargo.toml")).unwrap();

    let rpm_meta = manifest
        .get("package")
        .and_then(|p| p.get("metadata"))
        .and_then(|m| m.get("generate-rpm"))
        .expect("[package.metadata.generate-rpm] is missing");

    let keys = [
        "pre_install_script",
        "post_install_script",
        "pre_uninstall_script",
        "post_uninstall_script",
        "post_trans_script",
    ];

    for key in keys {
        let value = rpm_meta
            .get(key)
            .unwrap_or_else(|| panic!("{key} is not wired into the RPM metadata"))
            .as_str()
            .unwrap_or_else(|| panic!("{key} must be a string"));

        assert!(
            manifest_dir.join(value).is_file(),
            "{key} = {value:?} does not resolve to a file under {}; \
             cargo-generate-rpm would silently ship the path as script content",
            manifest_dir.display()
        );
    }
}
