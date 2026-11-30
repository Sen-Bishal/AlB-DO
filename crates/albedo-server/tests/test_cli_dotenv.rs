//! T-0067 · `albedo test` reads `.env.local` and `.env` the way `albedo dev`
//! does, through the real binary.
//!
//! Before T-0067 an app whose config names a secret (`bearerEnv`, OAuth client,
//! webhook secret…) could not be tested without exporting every variable in the
//! shell first: the test servers boot like `serve`, and boot refuses a missing
//! secret. `albedo dev` already read the git-ignored `.env` files; the test
//! runner, which is also a development command, did not.

use std::fs;
use std::path::Path;
use std::process::Command;

fn albedo(cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_albedo"));
    cmd.current_dir(cwd);
    cmd.env("USERPROFILE", home);
    cmd.env("HOME", home);
    cmd.env("NO_COLOR", "1");
    cmd.env("ALBEDO_NO_TUI", "1");
    cmd.env_remove("T0067_TOKEN");
    cmd
}

fn run(cmd: &mut Command) -> (bool, String) {
    let out = cmd.output().expect("albedo runs");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn albedo_test_reads_the_projects_dotenv_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let (ok, out) = run(albedo(dir.path(), &home).args(["init", "app"]));
    assert!(ok, "init: {out}");
    let app = dir.path().join("app");

    // A source whose credential must be in the environment at boot.
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).unwrap();
    let anchor = "export default {";
    assert!(config.contains(anchor), "scaffold config shape changed");
    let config = config.replacen(
        anchor,
        "export default {\n  sources: { t0067: { base: \"https://example.test\", auth: { bearerEnv: \"T0067_TOKEN\" } } },",
        1,
    );
    fs::write(&config_path, config).unwrap();
    fs::write(
        app.join("src/routes/boots.test.tsx"),
        "import { test, expect, visit } from \"albedo/test\";\n\
         test(\"the app boots\", () => { expect(visit(\"/\").status).toBe(200); });\n",
    )
    .unwrap();

    // No .env, nothing in the shell: boot refuses, naming the variable.
    let (ok, out) = run(albedo(&app, &home).arg("test"));
    assert!(!ok, "must fail without the secret: {out}");
    assert!(
        out.contains("T0067_TOKEN"),
        "names the missing variable: {out}"
    );

    // The same secret in .env: the suite runs.
    fs::write(app.join(".env"), "# local only\nT0067_TOKEN=from-dotenv\n").unwrap();
    let (ok, out) = run(albedo(&app, &home).arg("test"));
    assert!(ok, "must pass with the secret in .env: {out}");
    // The scaffold brings test files of its own; what matters is that this one
    // ran and nothing was left unrun for want of a secret.
    assert!(out.contains("the app boots"), "the test ran: {out}");
    assert!(!out.contains("did not run"), "every file ran: {out}");
    assert!(
        out.contains("from .env"),
        "says where the environment came from: {out}"
    );
}
