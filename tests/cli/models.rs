//! `models` tests: the listing against an empty and a complete cache, the
//! unknown-name error, and the MCP server failing open for a preset that was
//! never pulled. Everything offline — the real download is the `#[ignore]`d
//! unit test in `src/decision/preset.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
use serde_json::json;
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
use std::sync::mpsc;
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
use std::time::{Duration, Instant};

use super::common::*;

const LAYA_REVISION: &str = "d42786bdff8a7550316339c5fbf8f46caa83ea1b";

/// An empty `ARGOSY_DECISION_CACHE_DIR` (the base; presets live under its
/// `argosy/decision`).
fn empty_decision_cache(scratch: &TempDir) -> PathBuf {
    let cache = scratch.path().join("decision-cache");
    fs::create_dir_all(&cache).unwrap();
    cache
}

/// A complete `laya` artifact in `cache`, laid out as a finished pull leaves
/// it: every file animist loads plus the manifest written last.
fn complete_laya(cache: &Path) -> PathBuf {
    let dir = cache.join("argosy/decision/laya").join(LAYA_REVISION);
    fs::create_dir_all(dir.join("tokenizer")).unwrap();
    for file in [
        "laya.onnx",
        "laya.onnx.data",
        "laya_config.json",
        "tokenizer/tokenizer.json",
        "model.onnx",
        "readout.json",
    ] {
        fs::write(dir.join(file), "x").unwrap();
    }
    write_manifest(&dir, LAYA_REVISION);
    dir
}

fn write_manifest(dir: &Path, revision: &str) {
    fs::write(
        dir.join(".argosy-preset.json"),
        format!(r#"{{"preset":"laya","repo":"receptron/laya-onnx","revision":"{revision}"}}"#),
    )
    .unwrap();
}

#[cfg(feature = "decision-tract")]
#[test]
fn models_help_documents_both_verbs_and_the_download() {
    argosy_bin()
        .args(["models", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("pull"))
        .stdout(predicate::str::contains("1.7 GB"));
    argosy_bin()
        .args(["models", "pull", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--no-verify"))
        .stdout(predicate::str::contains("sample decision"));
}

#[cfg(feature = "decision-tract")]
#[test]
fn models_list_json_emits_the_documented_keys_against_an_empty_cache() {
    let scratch = TempDir::new().unwrap();
    let cache = empty_decision_cache(&scratch);
    let output = argosy_bin()
        .args(["models", "list", "--json"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .get_output()
        .clone();
    let models: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(models.len(), 1, "laya is the only preset");
    let laya = &models[0];
    let mut keys: Vec<&str> = laya
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "downloaded",
            "family",
            "name",
            "path",
            "repo",
            "revision",
            "size_bytes"
        ],
        "exactly the documented keys"
    );
    assert_eq!(laya["name"], "laya");
    assert_eq!(laya["family"], "laya");
    assert_eq!(laya["repo"], "receptron/laya-onnx");
    assert_eq!(laya["revision"], LAYA_REVISION);
    assert_eq!(laya["size_bytes"], 1_692_649_114);
    assert_eq!(laya["downloaded"], false);
    assert_eq!(laya["path"], Value::Null);

    argosy_bin()
        .args(["models", "list"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .stdout(predicate::str::contains("laya"))
        .stdout(predicate::str::contains("receptron/laya-onnx@d42786bdff8a"))
        .stdout(predicate::str::contains("~1.7 GB"))
        .stdout(predicate::str::contains("not downloaded"))
        .stdout(predicate::str::contains(
            cache.join("argosy/decision").display().to_string(),
        ))
        .stdout(predicate::str::contains("argosy models pull"));
}

#[cfg(feature = "decision-tract")]
#[test]
fn a_complete_artifact_lists_as_downloaded_and_pulls_as_already_there() {
    let scratch = TempDir::new().unwrap();
    let cache = empty_decision_cache(&scratch);
    let dir = complete_laya(&cache);

    let output = argosy_bin()
        .args(["models", "list", "--json"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .get_output()
        .clone();
    let models: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(models[0]["downloaded"], true);
    assert_eq!(
        models[0]["path"].as_str().map(PathBuf::from),
        Some(dir.clone())
    );

    // Nothing to fetch and nothing to verify: exit 0, no network, no compile.
    argosy_bin()
        .args(["models", "pull", "laya"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .stdout(predicate::str::contains("already downloaded"))
        .stdout(predicate::str::contains(dir.display().to_string()))
        .stderr(predicate::str::is_empty());
    let output = argosy_bin()
        .args(["models", "pull", "laya", "--json"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .get_output()
        .clone();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["already_downloaded"], true);
    assert_eq!(report["sample"], Value::Null);
    assert_eq!(report["revision"], LAYA_REVISION);
    assert_eq!(
        report["path"].as_str().map(PathBuf::from),
        Some(dir.clone())
    );

    // A manifest for another revision is not the pinned one.
    write_manifest(&dir, "0000000000000000000000000000000000000000");
    argosy_bin()
        .args(["models", "list", "--json"])
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .assert()
        .success()
        .stdout(predicate::str::contains("\"downloaded\": false"));
}

#[cfg(feature = "decision-tract")]
#[test]
fn pulling_an_unknown_model_fails_with_the_preset_list() {
    let scratch = TempDir::new().unwrap();
    argosy_bin()
        .args(["models", "pull", "nope"])
        .env("ARGOSY_DECISION_CACHE_DIR", empty_decision_cache(&scratch))
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "unknown decision model `nope` (presets: laya)",
        ));
}

#[cfg(feature = "decision-tract")]
#[test]
fn config_validates_a_preset_before_it_is_pulled() {
    let scratch = TempDir::new().unwrap();
    let config_home = scratch.path().join("xdg-config");
    fs::create_dir_all(config_home.join("argosy")).unwrap();
    fs::write(
        config_home.join("argosy").join("argosy.bml"),
        "decision { enabled = true  provider = \"tract\"  model = \"laya\" }\n",
    )
    .unwrap();
    argosy_bin()
        .args(["config"])
        .env("XDG_CONFIG_HOME", &config_home)
        .env("ARGOSY_DECISION_CACHE_DIR", empty_decision_cache(&scratch))
        .assert()
        .success();

    fs::write(
        config_home.join("argosy").join("argosy.bml"),
        "decision { enabled = true  provider = \"tract\"  model = \"nope\" }\n",
    )
    .unwrap();
    argosy_bin()
        .args(["config"])
        .env("XDG_CONFIG_HOME", &config_home)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "`nope` is not a decision.tract.decision_models entry (configured: none; presets: laya)",
        ));
}

#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
fn send(stdin: &mut std::process::ChildStdin, id: Option<u64>, method: &str, params: Value) {
    let mut request = json!({ "jsonrpc": "2.0", "method": method, "params": params });
    if let Some(id) = id {
        request["id"] = json!(id);
    }
    writeln!(stdin, "{request}").unwrap();
}

/// How long the server gets to answer a request, or to exit on EOF, before
/// the test fails instead of hanging until the CI timeout.
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
const MCP_DEADLINE: Duration = Duration::from_secs(120);

/// Reads the server's stdout lines on a helper thread, so a wedged server
/// fails at the deadline rather than blocking the test.
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
fn lines(stdout: ChildStdout) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// The JSON-RPC response with `id`, skipping notifications the server
/// interleaves, within the deadline.
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
fn response(lines: &mpsc::Receiver<String>, id: u64) -> Value {
    loop {
        let line = lines.recv_timeout(MCP_DEADLINE).unwrap_or_else(|err| {
            panic!("no response to request {id} within {MCP_DEADLINE:?}: {err}")
        });
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value["id"].as_u64() == Some(id) {
            return value;
        }
    }
}

/// Drains stderr on a helper thread and waits for the server to exit on
/// its own once stdin is closed, killing it at the deadline.
#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
fn finish(mut child: Child, stderr: ChildStderr) -> (std::process::ExitStatus, String) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Read to true EOF, lossily: a non-UTF-8 byte from a native
        // dependency must not end the drain early while the server runs.
        let mut stderr = stderr;
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    // stderr reaches EOF only when the process is gone.
    let logged = match rx.recv_timeout(MCP_DEADLINE) {
        Ok(logged) => logged,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the server did not exit on stdin EOF within {MCP_DEADLINE:?}: {err}");
        }
    };
    let deadline = Instant::now() + MCP_DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                panic!("the server closed stderr but did not exit within {MCP_DEADLINE:?}");
            }
        }
    };
    (status, logged)
}

#[cfg(all(feature = "decision-tract", feature = "mcp", feature = "default-index"))]
#[test]
fn mcp_fails_open_for_a_preset_that_was_never_pulled() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = fixture_project(&scratch);
    let config_home = scratch.path().join("xdg-config");
    fs::create_dir_all(config_home.join("argosy")).unwrap();
    fs::write(
        config_home.join("argosy").join("argosy.bml"),
        "index { search_mode = \"lexical\" }\n\
         decision { enabled = true  provider = \"tract\"  model = \"laya\" }\n",
    )
    .unwrap();
    let cache = empty_decision_cache(&scratch);

    let mut child = Command::new(env!("CARGO_BIN_EXE_argosy"))
        .args(["mcp"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("ARGOSY_DECISION_CACHE_DIR", &cache)
        .env("HOME", scratch.path().join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let lines = lines(child.stdout.take().unwrap());
    let stderr = child.stderr.take().unwrap();

    send(
        &mut stdin,
        Some(0),
        "initialize",
        json!({
            "protocolVersion": rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE,
            "capabilities": {},
            "clientInfo": { "name": "models-test", "version": "0" },
        }),
    );
    let initialized = response(&lines, 0);
    assert!(initialized["result"].is_object(), "{initialized}");
    send(&mut stdin, None, "notifications/initialized", json!({}));
    send(
        &mut stdin,
        Some(1),
        "tools/call",
        json!({ "name": "ask", "arguments": { "cwd": &project, "query": "how do we bill a customer" } }),
    );
    let answer = response(&lines, 1);
    let ask = &answer["result"]["structuredContent"];
    assert_eq!(ask["mode"], "search", "{answer}");
    let note = ask["note"].as_str().expect("a note explains the mode");
    assert!(note.contains("argosy models pull laya"), "{note}");
    let decision_cache = cache.join("argosy/decision").display().to_string();
    assert!(note.contains(&decision_cache), "{note}");

    // EOF on stdin ends the server; its stderr carries the startup note.
    drop(stdin);
    let (status, logged) = finish(child, stderr);
    assert!(
        status.success(),
        "the server exits cleanly on EOF: {logged}"
    );
    assert!(
        logged
            .contains("decision provider tract/laya (in-process) not ready (advisory, fail-open)"),
        "{logged}"
    );
    assert!(logged.contains("argosy models pull laya"), "{logged}");
    assert!(
        !logged.contains("enabled (advisory, fail-open)"),
        "{logged}"
    );
}
