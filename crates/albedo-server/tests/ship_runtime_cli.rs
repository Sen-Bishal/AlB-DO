//! Runtime selection through the real Docker and Fly ship commands.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const STAGED: &str = "albedo-linux-amd64";

fn albedo(app: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_albedo"));
    cmd.current_dir(app)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .env("ALBEDO_NO_TUI", "1")
        .env_remove("ALBEDO_RUNTIME_IMAGE");
    cmd
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn init(work: &Path) -> (PathBuf, PathBuf) {
    let home = work.join("home");
    fs::create_dir_all(&home).unwrap();
    let output = albedo(work, &home)
        .args(["init", "app with spaces"])
        .output()
        .unwrap();
    assert!(output.status.success(), "init: {}", text(&output));
    (work.join("app with spaces"), home)
}

fn ship(app: &Path, home: &Path, target: &str, image: Option<&str>) -> Output {
    let mut cmd = albedo(app, home);
    cmd.args(["ship", "--target", target]);
    if let Some(image) = image {
        cmd.env("ALBEDO_RUNTIME_IMAGE", image);
    }
    cmd.output().unwrap()
}

fn assert_image(app: &Path, image: &str) {
    let dockerfile = fs::read_to_string(app.join("Dockerfile")).unwrap();
    let from: Vec<_> = dockerfile
        .lines()
        .filter(|line| line.starts_with("FROM "))
        .collect();
    assert_eq!(
        from,
        vec![
            "FROM node:22-bookworm AS deps".to_string(),
            format!("FROM {image} AS builder"),
            format!("FROM {image} AS runtime"),
        ]
    );
    for forbidden in [STAGED, "debian:bookworm-slim", "apt-get", "cargo build"] {
        assert!(!dockerfile.contains(forbidden), "{forbidden}: {dockerfile}");
    }
    for required in [
        "RUN albedo ship --target binary",
        "COPY --from=builder /out/albedo-app /app/albedo-app",
        "ENV ALBEDO_FORGE_DB=/data/forge.db",
        "VOLUME /data",
        "HEALTHCHECK",
    ] {
        assert!(dockerfile.contains(required), "{required}: {dockerfile}");
    }
}

#[test]
fn docker_and_fly_default_to_the_versioned_image_with_crlf_and_spaced_paths() {
    let work = tempfile::tempdir().unwrap();
    let (app, home) = init(work.path());
    let config = app.join("albedo.config.ts");
    let contents = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        contents.replace("\r\n", "\n").replace('\n', "\r\n"),
    )
    .unwrap();
    let image = format!("ghcr.io/sen-bishal/albedo:{}", env!("CARGO_PKG_VERSION"));
    for target in ["docker", "fly"] {
        let output = ship(&app, &home, target, None);
        assert!(output.status.success(), "{target}: {}", text(&output));
        assert_image(&app, &image);
        assert!(
            !app.join(STAGED).exists(),
            "ship must not stage the host binary"
        );
    }
    let fly: toml::Value = fs::read_to_string(app.join("fly.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(fly["build"]["dockerfile"].as_str(), Some("Dockerfile"));
}

#[test]
fn staged_runtime_wins_until_an_image_override_replaces_it_in_both_targets() {
    let work = tempfile::tempdir().unwrap();
    let (app, home) = init(work.path());
    let staged = app.join(STAGED);
    let bytes = b"\x7fELF\x02\x01\x01\0 test staged runtime";
    fs::write(&staged, bytes).unwrap();
    let image = format!(
        "registry.example:5443/team/albedo@sha256:{}",
        "a".repeat(64)
    );
    for target in ["docker", "fly"] {
        let output = ship(&app, &home, target, Some(" \t "));
        assert!(
            output.status.success(),
            "staged {target}: {}",
            text(&output)
        );
        let dockerfile = fs::read_to_string(app.join("Dockerfile")).unwrap();
        assert!(dockerfile.contains("COPY albedo-linux-amd64 /usr/local/bin/albedo"));
        let output = ship(&app, &home, target, Some(&format!("  {image}  ")));
        assert!(
            output.status.success(),
            "override {target}: {}",
            text(&output)
        );
        assert_image(&app, &image);
        assert_eq!(fs::read(&staged).unwrap(), bytes);
    }
}

#[test]
fn malformed_staged_files_fail_without_replacing_deployment_files_and_can_be_overridden() {
    let work = tempfile::tempdir().unwrap();
    let (app, home) = init(work.path());
    let staged = app.join(STAGED);
    for bad in [b"".as_slice(), b"ELF", b"MZ\x90\0 Windows executable"] {
        fs::write(&staged, bad).unwrap();
        for name in ["Dockerfile", ".dockerignore", "fly.toml"] {
            fs::write(app.join(name), "keep existing contents\r\n").unwrap();
        }
        let output = ship(&app, &home, "fly", None);
        assert!(!output.status.success(), "{}", text(&output));
        assert!(text(&output).contains("no ELF header"), "{}", text(&output));
        for name in ["Dockerfile", ".dockerignore", "fly.toml"] {
            assert_eq!(
                fs::read_to_string(app.join(name)).unwrap(),
                "keep existing contents\r\n"
            );
        }
        let output = ship(&app, &home, "fly", Some("registry.example/albedo:dev"));
        assert!(output.status.success(), "{}", text(&output));
        assert_image(&app, "registry.example/albedo:dev");
    }
}

#[test]
fn independent_projects_can_ship_concurrently_without_leaking_image_overrides() {
    let works = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let apps: Vec<_> = works.iter().map(|work| init(work.path())).collect();
    let mut children: Vec<_> = apps
        .iter()
        .enumerate()
        .map(|(i, (app, home))| {
            albedo(app, home)
                .args(["ship", "--target", "docker"])
                .env(
                    "ALBEDO_RUNTIME_IMAGE",
                    format!("registry.example/albedo:case-{i}"),
                )
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for (i, child) in children.drain(..).enumerate() {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert_image(&apps[i].0, &format!("registry.example/albedo:case-{i}"));
    }
}

#[cfg(windows)]
#[test]
fn an_image_override_does_not_open_a_windows_sharing_locked_staged_file() {
    use std::os::windows::fs::OpenOptionsExt;

    let work = tempfile::tempdir().unwrap();
    let (app, home) = init(work.path());
    let staged = app.join(STAGED);
    fs::write(&staged, b"MZ locked host executable").unwrap();
    let _locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&staged)
        .unwrap();
    let output = ship(&app, &home, "docker", Some("registry.example/albedo:dev"));
    assert!(output.status.success(), "{}", text(&output));
    assert_image(&app, "registry.example/albedo:dev");
}
