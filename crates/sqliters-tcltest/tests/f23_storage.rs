//! Storage-layer tests of the 3.54.1 -> trunk range (roadmap F2.3).  Each script under
//! `tests/tcl/` is run with the `tclsuite` runner; the expected values in the scripts come
//! from the C testfixture built from trunk (`target/sqlite-ref/testfixture`), which passes
//! the same scripts.

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
}

fn run_script(name: &str) {
    let root = workspace_root();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tcl").join(name);
    let work = std::env::temp_dir().join(format!("sqliters-f23-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&work).expect("work dir");
    let out = Command::new(env!("CARGO_BIN_EXE_tclsuite"))
        .arg("--verbose")
        .arg(&script)
        .current_dir(&work)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("TMPDIR", &work)
        .env("CARGO_MANIFEST_DIR", &root)
        .env("SQLITE_TESTDIR", root.join("sqlite/test"))
        .output()
        .expect("run tclsuite");
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        out.status.success() && text.contains("(0 failed)") && !text.contains("SKIP"),
        "{name} failed:\n{text}"
    );
}

#[test]
fn wal_frames_are_written_page_data_first() {
    run_script("walorder.test");
}

#[test]
fn serialize_returns_null_on_a_read_error() {
    run_script("serializeio.test");
}

#[test]
fn modeof_uri_parameter_sets_the_mode_of_a_new_database() {
    run_script("modeof.test");
}

#[test]
fn incrblob_write_handles_respect_partial_index_columns_and_no_writer() {
    run_script("incrblobwrite.test");
}

#[test]
fn insert_into_a_page_with_corrupt_free_space_fails() {
    run_script("insertfree.test");
}

#[test]
fn vdbe_trunk_changes_clear_bindings_readonly_triggers_and_rce_stale() {
    run_script("vdbetrunk.test");
}

#[test]
fn tcl_object_representations_decide_how_dollar_variables_bind() {
    run_script("objrep1.test");
    run_script("objrep2.test");
    run_script("objrep3.test");
    run_script("objrep4.test");
}
