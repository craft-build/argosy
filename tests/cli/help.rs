//! `--help` documentation tests.

use predicates::prelude::*;

use super::common::*;

#[test]
fn help_documents_the_package_memory_guarantee() {
    argosy_bin()
        .args(["package", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("memory"))
        .stdout(predicate::str::contains("NEVER included"));
}

#[test]
fn help_documents_import_export_and_history() {
    for (command, words) in [
        ("import", &["--overwrite", "refused"][..]),
        ("export", &["--version", "must not exist"][..]),
        ("history", &["kept versions"][..]),
        ("cleanup", &["default.pre-store", "index.db", "--yes"][..]),
    ] {
        for word in words {
            argosy_bin()
                .args([command, "--help"])
                .assert()
                .success()
                .stdout(predicate::str::contains(*word));
        }
    }
}

#[test]
fn help_documents_the_catalog_write_target_and_redaction() {
    argosy_bin()
        .args(["catalog", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("state dir"))
        .stdout(predicate::str::contains("README.md"))
        .stdout(predicate::str::contains("redact_home"));
}

#[cfg(feature = "mcp")]
#[test]
fn help_documents_the_mcp_stdio_transport_and_model_download() {
    // The model download fires on `mcp` first runs too, not just `index build`.
    argosy_bin()
        .args(["mcp", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("stdio"))
        .stdout(predicate::str::contains("90 MB"));
}

#[cfg(feature = "default-index")]
#[test]
fn help_documents_the_index_default_location_and_model_download() {
    argosy_bin()
        .args(["index", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("store"))
        .stdout(predicate::str::contains("state dir"));

    argosy_bin()
        .args(["index", "build", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("90 MB"))
        .stdout(predicate::str::contains("download"));
}
