//! Machine-checked release contract.
//!
//! The release asset naming, checksum format, and `telex version --json` surface are
//! a stable contract that the installers (`install.sh` / `install.ps1`) and the
//! downstream `telex upgrade` release-discovery node depend on. This test couples
//! those facts to the code that produces them, so a one-sided change (renaming a
//! target, dropping a `version --json` field, changing the archive grammar) fails at
//! repo-test time rather than silently at a user's install or upgrade.
//!
//! See `docs/developing/releasing.md` for the human-facing contract description.

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Read the full target inventory shared by compile and native proof jobs.
fn release_matrix_targets() -> Vec<String> {
    let matrix: Vec<Value> =
        serde_json::from_str(&read(".github/scripts/release-targets.json")).unwrap();
    matrix
        .iter()
        .map(|entry| entry["target"].as_str().unwrap().to_owned())
        .collect()
}

/// Extract `[package].version` from a Cargo.toml string, scoped to the `[package]`
/// section (robust to a future `[workspace.package]` block). Returns "" if absent,
/// which callers assert against so workspace-inheritance drift fails loudly.
fn package_version(cargo_toml: &str) -> String {
    let mut in_pkg = false;
    for line in cargo_toml.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            in_pkg = t.starts_with("[package]");
            continue;
        }
        if in_pkg {
            if let Some(rest) = t.strip_prefix("version") {
                if let Some(val) = rest.trim_start().strip_prefix('=') {
                    return val.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    String::new()
}

/// Extract the literal `target="<triple>"` assignments from install.sh case arms.
fn install_sh_targets() -> Vec<String> {
    extract_all(&read("install.sh"), "target=\"", '"')
}

/// Extract the literal `$target = '<triple>'` assignments from install.ps1 switch arms.
fn install_ps1_targets() -> Vec<String> {
    extract_all(&read("install.ps1"), "$target = '", '\'')
}

/// Collect every substring that follows `marker` up to the next `close` char.
fn extract_all(haystack: &str, marker: &str, close: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = haystack;
    while let Some(idx) = rest.find(marker) {
        let after = &rest[idx + marker.len()..];
        if let Some(end) = after.find(close) {
            out.push(after[..end].to_string());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

#[test]
fn release_coupled_versions_match_the_package() {
    let expected = env!("CARGO_PKG_VERSION");
    assert_eq!(package_version(&read("Cargo.toml")), expected);
    let marketplace: Value =
        serde_json::from_str(&read(".github/plugin/marketplace.json")).unwrap();
    assert_eq!(marketplace["metadata"]["version"], expected);
    let plugins = marketplace["plugins"].as_array().unwrap();
    let plugin = plugins.iter().find(|p| p["name"] == "telex").unwrap();
    assert_eq!(plugin["version"], expected);
    let manifest: Value = serde_json::from_str(&read("copilot/plugin/plugin.json")).unwrap();
    assert_eq!(manifest["version"], expected);
    let bootstrap = read("copilot/plugin/skills/telex/SKILL.md");
    assert_eq!(
        extract_all(&bootstrap, "--plugin-version ", '\n'),
        vec![expected.to_string()]
    );
    let lock: toml::Value = toml::from_str(&read("Cargo.lock")).unwrap();
    let package = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"].as_str() == Some("telex"))
        .unwrap();
    assert_eq!(package["version"].as_str(), Some(expected));
    assert!(
        read("tests/release_candidate.py").contains(&format!(
            "parser.add_argument(\"--tag\", default=\"v{expected}\")"
        )),
        "the explicit proof default must follow the current release candidate"
    );
}

#[test]
fn installer_targets_are_a_subset_of_the_release_matrix() {
    let matrix = release_matrix_targets();
    let sh = install_sh_targets();
    let ps1 = install_ps1_targets();
    // Fail loudly if either extractor stops matching (e.g. a quoting reformat in an
    // installer) instead of silently degrading the subset check into a no-op.
    assert!(
        !sh.is_empty(),
        "install.sh target extraction returned nothing; the parser drifted from the file"
    );
    assert!(
        !ps1.is_empty(),
        "install.ps1 target extraction returned nothing; the parser drifted from the file"
    );
    // Pin the specific targets each installer must be able to fetch. This catches a
    // *single dropped arm* (e.g. removing the macOS Intel case), which the non-empty
    // guard above alone would miss.
    for expected in [
        "x86_64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ] {
        assert!(
            sh.iter().any(|t| t == expected),
            "install.sh no longer resolves target `{expected}`; a platform arm was dropped"
        );
    }
    for expected in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
        assert!(
            ps1.iter().any(|t| t == expected),
            "install.ps1 no longer resolves target `{expected}`; a platform arm was dropped"
        );
    }
    for t in sh.iter().chain(ps1.iter()) {
        assert!(
            matrix.contains(t),
            "installer target `{t}` is not built by release.yml matrix {matrix:?}; \
             every platform an installer can request must be produced by the release workflow"
        );
    }
}

#[cfg(feature = "self-update")]
#[test]
fn in_binary_upgrade_targets_equal_the_release_matrix() {
    // Assert SET EQUALITY between telex::release::SUPPORTED_TARGETS and the release.yml build
    // matrix, so a matrix change in EITHER direction (a new or removed target) breaks this repo
    // test rather than a user's `telex upgrade`.
    use std::collections::BTreeSet;
    let matrix: BTreeSet<String> = release_matrix_targets().into_iter().collect();
    let supported: BTreeSet<String> = telex::release::SUPPORTED_TARGETS
        .iter()
        .map(|t| t.triple.to_string())
        .collect();
    assert_eq!(
        supported, matrix,
        "telex::release::SUPPORTED_TARGETS and the release.yml build matrix must be identical; \
         a target present in one but not the other means `telex upgrade` and the release workflow \
         disagree on platform support"
    );
    // Every installer-fetched target must be a self-update target too.
    let installers: BTreeSet<String> = install_sh_targets()
        .into_iter()
        .chain(install_ps1_targets())
        .collect();
    assert!(
        installers.is_subset(&supported),
        "installers fetch targets not covered by the in-binary self-update set: {:?}",
        installers.difference(&supported).collect::<Vec<_>>()
    );
}

#[test]
fn release_publish_verifies_a_checksum_sidecar_for_every_archive() {
    // The in-binary `telex upgrade` release path is fail-closed on a missing checksum. That
    // stance depends on every published archive actually having a `.sha256` sibling.
    // `fail_on_unmatched_files` only asserts the publish glob matched >=1 file, so the release
    // workflow must have an explicit sidecar-presence guard before publish. Assert its behavior.
    let release = read(".github/workflows/release.yml");
    assert!(
        release.contains("missing checksum sidecar for"),
        "release.yml must fail the publish job when an archive lacks a .sha256 sidecar; the \
         fail-closed in-binary upgrader depends on this guarantee"
    );
    assert!(
        release.contains("archive for orphan sidecar"),
        "release.yml must also fail publish on a lone .sha256 with no matching archive \
         (bidirectional pairing), so a packaging slip cannot strand a platform"
    );
    assert!(
        release.contains("${archive}.sha256"),
        "the sidecar guard must check for a same-name `${{archive}}.sha256` sibling"
    );
}

#[test]
fn ci_requires_the_official_v021_to_exact_candidate_proof() {
    let ci = read(".github/workflows/ci.yml");
    assert!(
        ci.contains("Released v0.2.1 upgrade proof (Windows)")
            && ci.contains("TELEX_RELEASED_V021_EXE")
            && ci.contains("TELEX_V021_EXPECTED_HEAD")
            && ci.contains("released_v021_writer_installs_exact_candidate")
            && ci.contains("released-v021-upgrade-proof-"),
        "CI must retain the official released-v0.2.1 writer proof and its evidence artifact"
    );
    assert!(
        !ci.contains("Remove-Item -LiteralPath $root -Recurse -Force"),
        "the hosted proof must retain its disposable root for ephemeral runner teardown"
    );
}

#[test]
fn ci_retains_windows_heap_corruption_diagnostics() {
    let ci = read(".github/workflows/ci.yml");
    let capture = read("tests/capture_windows_crash_evidence.ps1");
    assert!(
        ci.contains("Windows heap diagnostics")
            && ci.contains("Windows Error Reporting\\LocalDumps")
            && ci.contains("PageHeapFlags")
            && ci.contains("0x02000000")
            && ci.contains("CARGO_PROFILE_DEV_DEBUG")
            && ci.contains("CARGO_PROFILE_TEST_DEBUG")
            && ci.contains("matching telex.exe and telex.pdb")
            && ci.contains("Prebuild workspace test symbols")
            && ci.contains("Fail on collected Windows crash dumps")
            && ci.contains("capture_windows_crash_evidence.ps1")
            && ci.contains("telex-crash-symbols")
            && ci.contains("daemon_process_sqlite")
            && ci.contains("windows-build-test-crash-")
            && ci.contains("windows-heap-diagnostics-"),
        "Windows CI must retain full-dump and PageHeap evidence for native heap failures"
    );
    assert!(
        capture.contains("native crash dump:")
            && capture.contains("$EvidenceName-telex.exe")
            && capture.contains("$EvidenceName-telex.pdb"),
        "crash collection must preserve a matching executable/PDB pair before failing"
    );
    assert!(
        capture.contains("crash dump directory is unavailable")
            && capture.contains("SnapshotSymbols")
            && ci.contains("Snapshot SQLite process-test symbols")
            && ci.contains("Snapshot Postgres process-test symbols")
            && ci.contains("Settle and check final PageHeap dumps"),
        "dump enumeration and final PageHeap settlement must fail closed"
    );
}

#[test]
fn hosted_native_capture_preserves_abnormal_child_status_and_invocation() {
    let ci = read(".github/workflows/ci.yml");
    let setup = read("tests/configure_windows_postmortem.ps1");
    let process = read("tests/daemon_process_sqlite.rs");
    assert!(
        ci.contains("configure_windows_postmortem.ps1")
            && ci.contains("Unregister disposable postmortem debugger")
            && setup.contains("github-hosted")
            && setup.contains("Get-AuthenticodeSignature")
            && setup.contains("postmortem preflight produced no native dump")
            && setup.contains("capture changed the probe exit status")
            && setup.contains("[Convert]::ToUInt32(\"c0000005\", 16)")
            && setup.contains("LocalDumps\\telex-capture-probe.exe")
            && setup.contains("-Path $probeWer -Name DumpFolder -Value $probe")
            && setup.contains("0xc0000005"),
        "hosted postmortem capture must verify a dump and the original native status"
    );
    assert!(
        ci.contains("TELEX_PROCESS_EVIDENCE")
            && process.contains("cmd.get_program()")
            && process.contains("cmd.get_args()")
            && process.contains("invocation[\"pid\"]")
            && process.contains("preserve child stdout")
            && process.contains("preserve child stderr"),
        "native failures must retain the child PID, argv and captures"
    );
}

#[test]
fn ordinary_windows_job_keeps_postmortem_dump_capture_wired() {
    let ci = read(".github/workflows/ci.yml");
    let setup = read("tests/configure_windows_postmortem.ps1");
    assert!(
        ci.contains("telex-crash-postmortem")
            && ci.contains("-DumpDirectory (Join-Path $env:RUNNER_TEMP \"telex-crash-dumps\")")
            && setup.contains("[string]$DumpDirectory"),
        "the ordinary Windows job must keep its native postmortem dump capture"
    );
}

fn version_triple(version: &str) -> (u64, u64, u64) {
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().expect("numeric version component"));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next())
}

/// Mio < 1.2.4 can report an error after a named-pipe read or write was submitted, which leaves
/// the completion without its reserved reference (tokio-rs/mio#2014, issue #166). The lock pins
/// this repository's build graph; the Windows normal-dependency floor protects consumers that
/// resolve telex with their own lock file.
#[test]
fn windows_named_pipe_transport_requires_fixed_mio() {
    const FIXED: (u64, u64, u64) = (1, 2, 4);
    let manifest: toml::Value = toml::from_str(&read("Cargo.toml")).unwrap();
    let mio = &manifest["target"]["cfg(windows)"]["dependencies"]["mio"];
    let requirement = mio["version"].as_str().expect("mio floor version");
    assert!(
        requirement
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
            && version_triple(requirement) == FIXED,
        "the Windows mio floor must be the caret requirement 1.2.4, found {requirement}"
    );
    assert_eq!(
        mio["default-features"].as_bool(),
        Some(false),
        "the floor must not enable Mio default features"
    );
    // Tokio 1.38.x wraps Mio 0.8, which would sit beside the Mio floor above.
    let tokio = &manifest["target"]["cfg(windows)"]["dependencies"]["tokio"];
    let tokio_requirement = tokio["version"].as_str().expect("windows tokio floor");
    assert!(
        tokio_requirement
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
            && version_triple(tokio_requirement) >= (1, 39, 1),
        "the Windows tokio floor must be a caret requirement of at least 1.39.1, found {tokio_requirement}"
    );
    let lock: toml::Value = toml::from_str(&read("Cargo.lock")).unwrap();
    let versions: Vec<&str> = lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"].as_str() == Some("mio"))
        .map(|package| package["version"].as_str().unwrap())
        .collect();
    assert_eq!(
        versions.len(),
        1,
        "exactly one Mio must be locked: {versions:?}"
    );
    assert!(
        version_triple(versions[0]) >= FIXED && version_triple(versions[0]).0 == 1,
        "the locked Mio must be 1.2.4 or a later 1.x release, found {}",
        versions[0]
    );
}

#[test]
fn source_metadata_invocation_grammar_is_stable() {
    // `telex upgrade` reads the downloaded binary's metadata by spawning
    // `telex --json version --root <path>`. That invocation grammar is a cross-version
    // contract (an older telex installs a newer one this way); assert it stays valid and
    // exposes every field the upgrade path reads.
    let bin = telex_bin();
    let tmp = std::env::temp_dir().join(format!("telex-argv-contract-{}", std::process::id()));
    let output = Command::new(&bin)
        .args(["--json", "version", "--root"])
        .arg(&tmp)
        .env("TELEX_LAUNCHER_ACTIVE", "1")
        .output()
        .expect("run telex --json version --root <path>");
    assert!(
        output.status.success(),
        "`telex --json version --root <path>` must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let v: Value = serde_json::from_slice(&output.stdout).expect("valid version JSON");
    // Fields consumed by src/commands/upgrade.rs::source_metadata.
    assert!(v["version"]["package_version"].is_string());
    assert!(v["version"]["build_id"]
        .as_str()
        .is_some_and(|build_id| !build_id.is_empty()));
    assert!(v["version"]["supported_schema_min"].is_number());
    assert!(v["version"]["supported_schema_max"].is_number());
    assert!(v["daemon_metadata"]["protocol_version"]["major"].is_number());
    assert!(v["daemon_metadata"]["protocol_version"]["minor"].is_number());
    assert!(v["daemon_metadata"]["required_capabilities"].is_array());
    assert!(v["copilot"]["bridge_protocol"].is_number());
    assert!(v["copilot"]["min_compatible_plugin_version"].is_string());
    std::fs::remove_dir_all(&tmp).ok();
}

#[test]
fn version_flag_distinguishes_same_semver_builds() {
    let output = Command::new(telex_bin())
        .arg("--version")
        .output()
        .expect("run telex --version");
    assert!(
        output.status.success(),
        "telex --version exited with failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains(env!("CARGO_PKG_VERSION")),
        "version flag must retain the package version: {text:?}"
    );
    assert!(
        text.contains(env!("TELEX_BUILD_ID")),
        "version flag must expose the build identifier: {text:?}"
    );
}

#[test]
fn build_id_rebuilds_when_packed_branch_gains_a_loose_ref() {
    let root =
        std::env::temp_dir().join(format!("telex-packed-ref-build-id-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(root.join("src")).expect("create fixture src");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"build-id-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .expect("write fixture Cargo.toml");
    std::fs::write(root.join("build.rs"), read("build.rs")).expect("write fixture build.rs");
    std::fs::write(
        root.join("src").join("main.rs"),
        "fn main() { println!(\"{}\\n{}\", env!(\"TELEX_BUILD_ID\"), env!(\"TELEX_SOURCE_REVISION\")); }\n",
    )
    .expect("write fixture main");
    std::fs::write(root.join("tracked.txt"), "one\n").expect("write fixture source");

    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .expect("run fixture git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.email", "telex-test@example.invalid"]);
    git(&["config", "user.name", "Telex Test"]);
    git(&["config", "commit.gpgsign", "false"]);
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "initial"]);
    git(&["branch", "-M", "nested/current"]);
    let first = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
        .expect("initial head utf8")
        .trim()
        .to_string();
    let packed_refs = root.join(".git").join("packed-refs");
    assert!(
        !packed_refs.exists(),
        "fixture should start without packed refs"
    );

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let run = |repo: &std::path::Path, overrides: &[(&str, &str)]| {
        let output = Command::new(&cargo)
            .args(["build", "--message-format=json"])
            .current_dir(repo)
            .env("CARGO_TARGET_DIR", repo.join("target"))
            .env_remove("TELEX_BUILD_ID")
            .env_remove("GITHUB_SHA")
            .envs(overrides.iter().copied())
            .output()
            .expect("build fixture");
        assert!(
            output.status.success(),
            "fixture cargo build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let messages: Vec<Value> = String::from_utf8(output.stdout)
            .expect("fixture Cargo output utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("fixture Cargo JSON"))
            .collect();
        let artifact = messages
            .iter()
            .find(|message| {
                message["reason"] == "compiler-artifact"
                    && message["target"]["name"] == "build-id-fixture"
            })
            .expect("fixture executable artifact");
        let fresh = artifact["fresh"].as_bool().expect("artifact freshness");
        let executable = artifact["executable"]
            .as_str()
            .expect("artifact executable");
        let output = Command::new(executable)
            .output()
            .expect("run exact fixture");
        assert!(
            output.status.success(),
            "fixture executable failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = String::from_utf8(output.stdout).expect("fixture output utf8");
        let (id, revision) = actual
            .trim()
            .split_once('\n')
            .expect("build and source IDs");
        let expected = git(&["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"]);
        assert_eq!(revision, String::from_utf8(expected.stdout).unwrap().trim());
        let id = id.to_owned();
        (id, fresh)
    };

    assert_eq!(run(&root, &[]), (first.clone(), false));
    assert_eq!(
        run(&root, &[]),
        (first.clone(), true),
        "an unchanged loose checkout without packed-refs must stay fresh"
    );

    git(&["pack-refs", "--all", "--prune"]);
    let loose_ref = root
        .join(".git")
        .join("refs")
        .join("heads")
        .join("nested")
        .join("current");
    assert!(!loose_ref.exists(), "fixture branch should be packed-only");
    let nested_parent = loose_ref.parent().expect("nested ref parent");
    if nested_parent.exists() {
        std::fs::remove_dir(nested_parent).expect("remove empty nested ref directory");
    }
    assert_eq!(run(&root, &[]), (first.clone(), false));
    assert_eq!(
        run(&root, &[]),
        (first.clone(), true),
        "a packed-only nested branch must stay fresh"
    );
    let packed_modified = std::fs::metadata(&packed_refs)
        .expect("packed refs metadata")
        .modified()
        .expect("packed refs modification time");

    std::fs::write(root.join("tracked.txt"), "two\n").expect("advance fixture source");
    git(&["add", "tracked.txt"]);
    git(&["commit", "--quiet", "-m", "advance"]);
    assert!(
        loose_ref.exists(),
        "advancing a packed branch should create its loose ref"
    );
    assert_eq!(
        std::fs::metadata(&packed_refs)
            .expect("packed refs metadata after advance")
            .modified()
            .expect("packed refs modification time after advance"),
        packed_modified,
        "loose-ref creation must be detected without packed-refs changing"
    );
    let second = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
        .expect("head utf8")
        .trim()
        .to_string();
    assert_ne!(first, second, "fixture HEAD must advance");
    assert_eq!(
        run(&root, &[]),
        (second.clone(), false),
        "build ID must advance"
    );
    assert_eq!(run(&root, &[]), (second.clone(), true));

    git(&["checkout", "--quiet", "--detach", &first]);
    std::fs::remove_file(&packed_refs).expect("remove fixture packed refs");
    assert_eq!(run(&root, &[]), (first.clone(), false));
    assert_eq!(
        run(&root, &[]),
        (first, true),
        "an unchanged detached checkout without packed-refs must stay fresh"
    );
    git(&["checkout", "--quiet", "--detach", &second]);
    assert_eq!(run(&root, &[]), (second.clone(), false));

    assert_eq!(
        run(
            &root,
            &[
                ("TELEX_BUILD_ID", " explicit \t id "),
                ("GITHUB_SHA", "ci-head")
            ]
        ),
        ("explicit-id".to_string(), false)
    );
    assert_eq!(
        run(&root, &[("GITHUB_SHA", " ci \t head ")]),
        ("ci-head".to_string(), false)
    );
    assert_eq!(run(&root, &[]), (second.clone(), false));

    let linked = root.join("linked-worktree");
    let linked_path = linked.to_str().expect("linked fixture path utf8");
    git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "linked/nested",
        linked_path,
    ]);
    git(&["pack-refs", "--all", "--prune"]);
    assert_eq!(run(&linked, &[]), (second.clone(), false));
    assert_eq!(
        run(&linked, &[]),
        (second.clone(), true),
        "a packed-only linked worktree must stay fresh"
    );
    std::fs::write(linked.join("tracked.txt"), "three\n").expect("advance linked source");
    git(&["-C", linked_path, "add", "tracked.txt"]);
    git(&[
        "-C",
        linked_path,
        "commit",
        "--quiet",
        "-m",
        "advance linked",
    ]);
    let linked_head = String::from_utf8(git(&["-C", linked_path, "rev-parse", "HEAD"]).stdout)
        .expect("linked head utf8")
        .trim()
        .to_string();
    assert_ne!(second, linked_head, "linked fixture HEAD must advance");
    assert_eq!(run(&linked, &[]), (linked_head.clone(), false));
    assert_eq!(run(&linked, &[]), (linked_head, true));
    let main_metadata = root.join(".git");
    assert_eq!(
        run(
            &linked,
            &[
                ("GIT_DIR", main_metadata.to_str().unwrap()),
                ("GIT_WORK_TREE", linked_path),
                ("TELEX_BUILD_ID", "configured-label"),
            ],
        ),
        ("configured-label".to_owned(), false)
    );
    std::fs::remove_dir_all(root).expect("remove build-ID fixtures");
}

#[test]
fn build_id_ignores_an_unrelated_ancestor_repository() {
    let outer = std::env::temp_dir().join(format!(
        "telex-unrelated-ancestor-build-id-{}",
        std::process::id()
    ));
    std::fs::remove_dir_all(&outer).ok();
    std::fs::create_dir_all(&outer).expect("create outer repo");

    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&outer)
            .output()
            .expect("run outer fixture git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.email", "telex-test@example.invalid"]);
    git(&["config", "user.name", "Telex Test"]);
    std::fs::write(outer.join("unrelated.txt"), "ancestor\n").expect("write outer source");
    git(&["add", "unrelated.txt"]);
    git(&["commit", "--quiet", "-m", "unrelated ancestor"]);

    let nested = outer.join("metadata-less-telex");
    std::fs::create_dir_all(nested.join("src")).expect("create nested fixture");
    std::fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"nested-build-id-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .expect("write nested Cargo.toml");
    std::fs::write(nested.join("build.rs"), read("build.rs")).expect("write nested build.rs");
    std::fs::write(
        nested.join("src").join("main.rs"),
        "fn main() { println!(\"{}\", env!(\"TELEX_BUILD_ID\")); }\n",
    )
    .expect("write nested main");

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["run", "--quiet"])
        .current_dir(&nested)
        .env("CARGO_TARGET_DIR", nested.join("target"))
        .env_remove("TELEX_BUILD_ID")
        .env_remove("GITHUB_SHA")
        .output()
        .expect("run nested fixture cargo");
    assert!(
        output.status.success(),
        "nested fixture cargo run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)
            .expect("nested fixture output utf8")
            .trim(),
        "unknown",
        "an unrelated ancestor repository must not supply Telex build identity"
    );

    std::fs::remove_dir_all(outer).ok();
}

#[test]
fn build_id_refreshes_when_source_becomes_a_standalone_repository() {
    let root = std::env::temp_dir().join(format!(
        "telex-build-id-ownership-transition-{}",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "telex-build-id-ownership-transition-target-{}",
        std::process::id()
    ));
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&target).ok();
    std::fs::create_dir_all(root.join("src")).expect("create transition fixture");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"ownership-transition-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .expect("write transition Cargo.toml");
    std::fs::write(root.join("build.rs"), read("build.rs")).expect("write transition build.rs");
    std::fs::write(
        root.join("src").join("main.rs"),
        "fn main() { println!(\"{}\", env!(\"TELEX_BUILD_ID\")); }\n",
    )
    .expect("write transition main");

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let run = || {
        let output = Command::new(&cargo)
            .args(["run", "--quiet"])
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", &target)
            .env_remove("TELEX_BUILD_ID")
            .env_remove("GITHUB_SHA")
            .output()
            .expect("run transition fixture cargo");
        assert!(
            output.status.success(),
            "transition fixture cargo run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("transition output utf8")
            .trim()
            .to_string()
    };

    assert_eq!(run(), "unknown");

    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .expect("run transition fixture git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.email", "telex-test@example.invalid"]);
    git(&["config", "user.name", "Telex Test"]);
    git(&["add", "Cargo.toml", "build.rs", "src/main.rs"]);
    git(&["commit", "--quiet", "-m", "initialize source repository"]);
    let head = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
        .expect("transition head utf8")
        .trim()
        .to_string();

    assert_eq!(
        run(),
        head,
        "creating manifest-local Git metadata must invalidate the prior unknown build"
    );
    std::fs::remove_dir_all(root).ok();
    std::fs::remove_dir_all(target).ok();
}

#[test]
fn archive_name_grammar_is_consistent_across_workflow_and_installers() {
    // The asset grammar is telex-<tag>-<target>.{zip,tar.gz}. Couple the grammar
    // fragments across the producing workflow and the consuming installers so a
    // rename on one side breaks this test, not a user's download.
    let release = read(".github/workflows/release.yml");
    let install_sh = read("install.sh");
    let install_ps1 = read("install.ps1");

    // Unix tar.gz grammar.
    assert!(
        release.contains("telex-${tag}-${target}.tar.gz"),
        "release.yml should package Unix assets as telex-${{tag}}-${{target}}.tar.gz"
    );
    assert!(
        install_sh.contains("telex-${tag}-${target}.tar.gz"),
        "install.sh should download telex-${{tag}}-${{target}}.tar.gz"
    );
    // Windows zip grammar.
    assert!(
        release.contains("telex-$tag-$target.zip"),
        "release.yml should package Windows assets as telex-$tag-$target.zip"
    );
    assert!(
        install_ps1.contains("telex-$tag-$target.zip"),
        "install.ps1 should download telex-$tag-$target.zip"
    );

    // The publish job's upload path and release `files:` glob must key off the same
    // telex-<version>-<target> prefix, so the build->publish artifact hand-off can
    // never silently ship an empty/partial asset set past fail_on_unmatched_files.
    // The build job sanitizes the ref (slash-safe for workflow_dispatch dry-runs);
    // on a real tag the sanitized version equals github.ref_name that publish uses.
    assert!(
        release.contains("path: dist/telex-${{ steps.ver.outputs.v }}-${{ matrix.target }}.${{ matrix.archive }}*"),
        "build must upload artifacts under the sanitized telex-<version>-<target> prefix"
    );
    assert!(
        release.contains("dist/telex-${{ github.ref_name }}-*"),
        "publish must select release assets by the telex-<ref_name>- prefix"
    );
    assert!(
        release.contains(r#"echo "v=${GITHUB_REF_NAME//\//-}""#),
        "build must sanitize '/' out of the ref for asset naming so workflow_dispatch \
         dry-runs on slash-containing branches still package correctly"
    );
}

#[test]
fn checksum_sidecar_format_is_the_contracted_shape() {
    // Contract: each asset has a sibling `<asset>.sha256` whose first whitespace-
    // separated token is the lowercase hex SHA-256. Installers parse field 1 only.
    let release = read(".github/workflows/release.yml");
    // Windows: "$hash  $archive" written to "$archive.sha256".
    assert!(
        release.contains("\"$hash  $archive\"") && release.contains("$archive.sha256"),
        "release.yml Windows packaging should emit `<hash>  <archive>` to <archive>.sha256"
    );
    // Unix: `shasum -a 256 "${archive}" > "${archive}.sha256"` (hash is field 1).
    assert!(
        release.contains("shasum -a 256") && release.contains("${archive}.sha256"),
        "release.yml Unix packaging should emit a `shasum -a 256` sidecar <archive>.sha256"
    );
    // Installers must key off field 1 (the hash).
    let install_sh = read("install.sh");
    assert!(
        install_sh.contains("awk '{print $1}'"),
        "install.sh should parse the sha256 sidecar's first field as the hash"
    );
}

fn telex_bin() -> PathBuf {
    // Cargo builds the `telex` binary before running integration tests and sets this
    // env var at compile time. Using env! (not option_env!) means a missing bin
    // target fails to compile rather than letting the runtime contract check
    // silently skip.
    PathBuf::from(env!("CARGO_BIN_EXE_telex"))
}

#[test]
fn version_json_exposes_the_upgrade_contract_surface() {
    // Lock the `telex version --json` keys that the downstream release-upgrade node
    // consumes. Renaming or dropping one of these is a breaking change to that
    // contract and must be caught here, not by the future upgrade implementer.
    let bin = telex_bin();
    let output = Command::new(&bin)
        .args(["--json", "version"])
        .output()
        .expect("run telex --json version");
    assert!(
        output.status.success(),
        "telex --json version exited with failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let v: Value =
        serde_json::from_slice(&output.stdout).expect("telex --json version emits valid JSON");

    // Package version (the binary's self-identified version).
    assert!(
        v["version"]["package_version"].is_string(),
        "version.package_version must be a string"
    );
    let build_id = v["version"]["build_id"]
        .as_str()
        .expect("version.build_id must be a string");
    assert!(
        !build_id.is_empty(),
        "version.build_id must be a non-empty string"
    );
    assert_eq!(
        build_id,
        env!("TELEX_BUILD_ID"),
        "version.build_id must identify the binary compiled for this test"
    );
    let text_output = Command::new(&bin)
        .args(["--text", "version"])
        .output()
        .expect("run telex version");
    assert!(
        text_output.status.success(),
        "telex version exited with failure: {}",
        String::from_utf8_lossy(&text_output.stderr)
    );
    let text = String::from_utf8_lossy(&text_output.stdout);
    assert!(
        text.lines().any(|line| line == format!("build {build_id}")),
        "telex version text must expose the JSON build id; output was {text:?}"
    );
    // The install root is always a concrete path; assert a non-null string, not mere
    // key presence (a JSON null would satisfy is_some but break upgrade tooling).
    assert!(
        v["version"]["install"]["root"].is_string(),
        "version.install.root must be a non-null string"
    );
    // These tag/binary fields are legitimately null before the first versioned
    // install, so assert presence only.
    for key in ["current_tag", "previous_tag", "active_tag"] {
        assert!(
            v["version"]["install"].get(key).is_some(),
            "version.install.{key} must be present for upgrade tooling"
        );
    }
    // Schema-compatibility window the upgrade path checks before switching binaries.
    assert!(
        v["version"]["supported_schema_min"].is_number(),
        "version.supported_schema_min must be a number for upgrade compatibility checks"
    );
    assert!(
        v["version"]["supported_schema_max"].is_number(),
        "version.supported_schema_max must be a number for upgrade compatibility checks"
    );
    // Daemon protocol handshake surface.
    assert!(
        v["daemon_metadata"]["protocol_version"]["major"].is_number(),
        "daemon_metadata.protocol_version.major must be a number"
    );
    assert!(
        v["daemon_metadata"]["protocol_version"]["minor"].is_number(),
        "daemon_metadata.protocol_version.minor must be a number"
    );
    assert!(
        v["daemon_metadata"]["required_capabilities"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "daemon_metadata.required_capabilities must be a non-empty array (upgrade compat)"
    );
    // Copilot bridge compatibility surface.
    assert!(
        v["copilot"]["bridge_protocol"].is_number(),
        "copilot.bridge_protocol must be a number"
    );
    assert!(
        v["copilot"]["min_compatible_plugin_version"].is_string(),
        "copilot.min_compatible_plugin_version must be a string"
    );
}

#[test]
fn release_compile_and_proof_share_policy_and_only_public_artifacts_reach_attestation() {
    let release = read(".github/workflows/release.yml");
    let (policy, rest) = release.split_once("\n  compile:\n").unwrap();
    let (compile, rest) = rest.split_once("\n  sign-windows:\n").unwrap();
    let (signers, rest) = rest.split_once("\n  build:\n").unwrap();
    let (build, rest) = rest.split_once("\n  postgres-proof:\n").unwrap();
    let (postgres, rest) = rest.split_once("\n  attest:\n").unwrap();
    let (attest, publish) = rest.split_once("\n  publish:\n").unwrap();
    assert!(policy.contains("targets: ${{ steps.policy.outputs.targets }}"));
    assert!(compile.contains("strategy: &release-matrix"));
    assert!(compile.contains("include: ${{ fromJSON(needs.verify-version.outputs.targets) }}"));
    assert!(build.contains("strategy: *release-matrix"));
    assert!(signers.contains("if: needs.verify-version.outputs.macos == 'true'"));
    assert!(build.contains("runner.os == 'Linux' && 'proof' || 'telex'"));
    assert!(postgres.contains("needs.verify-version.outputs.limited_rc == 'true'"));
    assert!(postgres.contains("'proof' || 'telex' }}-*-x86_64-unknown-linux-gnu"));
    for job in [attest, publish] {
        assert!(job.contains("needs.build.result == 'success'"));
        assert!(job.contains("needs.postgres-proof.result == 'success'"));
        assert!(job.contains("path: dist\n          pattern: telex-*"));
    }
    assert!(publish.contains("needs.attest.result == 'success'"));
    assert!(publish.contains("path: native-evidence/linux-proof"));
    assert!(publish.contains("dist/telex-${{ github.ref_name }}-*"));
}

#[test]
fn release_workflow_enforces_the_version_and_publish_guards() {
    // Assert the guard BEHAVIOR, not just a job display name: a flipped condition,
    // a broken extraction, or a dropped tag-gate must fail this test.
    let release = read(".github/workflows/release.yml");

    // The version-consistency guard derives the version from the tag and fails on
    // mismatch.
    assert!(
        release.contains("GITHUB_REF_NAME#v"),
        "version guard must derive the release version from the tag (GITHUB_REF_NAME#v)"
    );
    assert!(
        release.contains(r#"[ "${tag}" != "${crate}" ]"#),
        "version guard must fail-branch when the tag does not equal the crate version \
         (a flipped `!=`->`=` would defeat the guard)"
    );
    assert!(
        release.contains("exit 1"),
        "version guard must exit non-zero on mismatch"
    );

    // The dispatch policy runs for every ref. Only tag pushes may check the
    // tag, issue public attestations and upload release assets.
    let guard = "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')";
    for (start, end) in [
        (
            "      - name: Compare tag to Cargo.toml version",
            "  compile:",
        ),
        ("\n  attest:\n", "\n  publish:\n"),
        ("\n  publish:\n", "    steps:"),
    ] {
        let section = release
            .split_once(start)
            .unwrap()
            .1
            .split_once(end)
            .unwrap()
            .0;
        assert!(
            section.contains(guard),
            "missing tag push guard for {start}"
        );
    }
    let (before, publish) = release.split_once("\n  publish:\n").unwrap();
    assert!(publish.contains("needs: [verify-version, build, postgres-proof, attest]"));
    assert!(publish.contains("needs.attest.outputs.inventory"));
    assert!(!before.contains("contents: write"));
    assert!(!publish.contains("id-token: write"));
    assert_eq!(before.matches("id-token: write").count(), 2);
    assert!(before.contains("environment: windows-signing"));
    assert!(before.contains("environment: macos-signing"));
    assert!(before.contains("needs.sign-windows.result =="));
    assert!(before.contains("needs.sign-macos.result =="));
    assert!(before.contains("artifact-ids:"));
    assert!(
        before.find("signing.py stage").unwrap() < before.find("tests/release_bundle.py").unwrap()
    );

    assert!(
        release.contains("TELEX_BUILD_ID: ${{ github.sha }}"),
        "release builds must embed the exact release commit as the build identifier"
    );
    assert!(
        release.contains("Verify release binary build identity")
            && release.contains("metadata.version.build_id")
            && release.contains("does not match GITHUB_SHA"),
        "release workflow must reject an archive candidate whose binary build_id is not GITHUB_SHA"
    );

    // The [package].version the guard reads must be present and semver-shaped; if a
    // future refactor moved it to workspace inheritance this extraction would empty
    // out and fail here.
    let pkg = package_version(&read("Cargo.toml"));
    assert_eq!(
        pkg.split(['-', '+']).next().unwrap().split('.').count(),
        3,
        "Cargo.toml [package].version should have an X.Y.Z core, got {pkg:?}"
    );
    assert!(
        release.contains("prerelease: ${{ steps.version.outputs.prerelease }}")
            && release.contains("prerelease: ${{ needs.verify-version.outputs.prerelease == 'true' }}")
            && release.contains("make_latest: ${{ needs.verify-version.outputs.prerelease == 'true' && 'false' || 'true' }}"),
        "publish must use the verified version's prerelease classification, never mark a \
         prerelease Latest, and preserve GitHub's default Latest policy for stable releases"
    );
    let upload = release
        .split("      - name: Upload all assets before publication\n")
        .nth(1)
        .expect("draft upload step");
    let (stage, finalize) = upload
        .split_once("      - name: Verify the uploaded prerelease draft bytes\n")
        .expect("separate byte verification after successful uploads");
    assert!(stage.contains("id: release"));
    assert!(stage.contains("draft: ${{ needs.verify-version.outputs.prerelease == 'true' }}"));
    assert!(stage.contains("softprops/action-gh-release@3bb12739c298aeb8a4eeaf626c5b8d85266b0e65"));
    assert!(finalize.contains("tests/release_draft.py"));
    let (verification, publication) = finalize
        .split_once("      - name: Publish the fully verified prerelease draft\n")
        .expect("actual uploaded bytes must be verified before publication");
    assert!(verification.contains("Retain the prepublication draft verification"));
    assert!(verification.contains("path: evidence/draft-verification.json"));
    assert!(
        publication.contains("if: success() && needs.verify-version.outputs.prerelease == 'true'")
    );
    assert!(!publication.contains("always()") && !publication.contains("continue-on-error"));
    assert!(publication.contains("RELEASE_ID: ${{ steps.release.outputs.id }}"));
    assert!(publication.contains("--finalize"));
}

#[test]
fn installers_preserve_defaults_and_expose_isolated_proof_controls() {
    let ps = read("install.ps1");
    let sh = read("install.sh");
    for (script, name) in [(&ps, "install.ps1"), (&sh, "install.sh")] {
        for base in ["TELEX_UPGRADE_API_BASE", "TELEX_UPGRADE_DOWNLOAD_BASE"] {
            assert!(script.contains(base), "{name} must support {base}");
        }
        assert!(script.contains("https://api.github.com"));
        assert!(script.contains("https://github.com"));
    }
    assert!(ps.contains("if ($env:TELEX_NO_MODIFY_PATH -ne '1') {"));
    assert!(ps.contains("[Environment]::SetEnvironmentVariable('Path'"));
    assert!(ps.contains("User PATH unchanged (TELEX_NO_MODIFY_PATH=1)."));
}

/// Replicates the release.yml `awk` extraction of `[package].version` in Rust:
/// section-scoped, then strip quotes/whitespace and the `version=` prefix. Kept
/// deliberately separate from `package_version` so the parser-agreement test can
/// prove the two independent parsers resolve the same value on the real Cargo.toml.
fn awk_style_package_version(cargo_toml: &str) -> String {
    let mut in_pkg = false;
    for line in cargo_toml.lines() {
        if line.starts_with('[') {
            in_pkg = line.starts_with("[package]");
            continue;
        }
        // awk match: /^version[[:space:]]*=/
        let trimmed_key = line.trim_start_matches("version");
        let is_version_line =
            line.starts_with("version") && trimmed_key.trim_start().starts_with('=');
        if in_pkg && is_version_line {
            // gsub(/["[:space:]]/,"") then sub(/^version=/,"")
            let collapsed: String = line
                .chars()
                .filter(|c| *c != '"' && !c.is_whitespace())
                .collect();
            return collapsed.trim_start_matches("version=").to_string();
        }
    }
    String::new()
}

#[test]
fn workflow_awk_and_rust_version_parsers_agree() {
    // The release.yml awk gate and the Rust `package_version` helper are two
    // independent parsers of the same fact. If they diverge, the CI gate and this
    // test would disagree -- false confidence. Assert they resolve identically on the
    // real Cargo.toml, and that the result is non-empty (workspace-inheritance drift
    // would empty both).
    let cargo = read("Cargo.toml");
    let rust = package_version(&cargo);
    let awk = awk_style_package_version(&cargo);
    assert!(
        !rust.is_empty(),
        "Rust package_version parser resolved nothing"
    );
    assert_eq!(
        rust, awk,
        "the awk gate in release.yml and the Rust parser disagree on [package].version \
         ({awk:?} vs {rust:?}); keep the two extractions equivalent"
    );
}

#[test]
fn plugin_versions_track_the_crate_version() {
    // The Copilot plugin advertises a version that must move in lockstep with the
    // binary (version-matched plugin/binary compatibility). The release runbook
    // lists bumping these as a pre-cut step; enforce it here so a Cargo.toml bump
    // that forgets the plugin fails in CI, not at a user's `copilot plugin install`.
    let crate_version = package_version(&read("Cargo.toml"));
    assert!(
        !crate_version.is_empty(),
        "could not read [package].version from Cargo.toml"
    );

    let plugin: Value =
        serde_json::from_str(&read("copilot/plugin/plugin.json")).expect("plugin.json parses");
    assert_eq!(
        plugin["version"].as_str(),
        Some(crate_version.as_str()),
        "copilot/plugin/plugin.json version must match Cargo.toml [package].version"
    );

    let market: Value = serde_json::from_str(&read(".github/plugin/marketplace.json"))
        .expect("marketplace.json parses");
    assert_eq!(
        market["metadata"]["version"].as_str(),
        Some(crate_version.as_str()),
        "marketplace.json metadata.version must match Cargo.toml [package].version"
    );
    assert_eq!(
        market["plugins"][0]["version"].as_str(),
        Some(crate_version.as_str()),
        "marketplace.json plugin version must match Cargo.toml [package].version"
    );

    // The bootstrap skill's `--plugin-version <X>` example is a user-facing version
    // string; keep it in lockstep so a bump cannot leave a stale example behind.
    let skill = read("copilot/plugin/skills/telex/SKILL.md");
    assert!(
        skill.contains(&format!("--plugin-version {crate_version}")),
        "copilot/plugin/skills/telex/SKILL.md `--plugin-version` example must match \
         Cargo.toml [package].version ({crate_version})"
    );
}

// ---------------------------------------------------------------------------------------------
// Version axes (issue #106 / ADR 0052)
// ---------------------------------------------------------------------------------------------

/// The four release axes this feature touches, checked against a **frozen previous-release
/// fixture** rather than against a second copy of the current constants.
///
/// Comparing a constant to itself asserts nothing. Comparing it to a recorded previous value is
/// what makes "this axis is deliberately unchanged" a real, failing check: if someone bumps
/// `MIN_COMPATIBLE_PLUGIN_VERSION`, this test fails and forces the runbook to be updated with it.
///
/// The assertions are on the **relationship** the fixture declares (`expected_movement`), not on
/// hardcoded current values. That is what makes the runbook step executable: rolling the fixture
/// forward to record this release's values and resetting every axis to `unchanged` leaves this
/// test green, where a test that hardcoded both sides turned the documented step into an
/// instant CI failure with no instruction to also edit the test.
#[test]
fn station_intent_version_axes_match_the_frozen_previous_release_contract() {
    let fixture: Value =
        serde_json::from_str(&read("tests/fixtures/release/version-axes-previous.json"))
            .expect("parse the frozen version-axis fixture");
    let previous = &fixture["axes"];
    let movement = &fixture["expected_movement"];
    let expected = |axis: &str| {
        movement
            .get(axis)
            .and_then(Value::as_str)
            .unwrap_or("unchanged")
            .to_string()
    };

    let check_u64 = |axis: &str, current: u64| {
        let recorded = previous[axis].as_u64();
        match expected(axis).as_str() {
            "introduced" => assert!(
                previous[axis].is_null(),
                "{axis} is declared newly introduced, so the fixture must record it as null"
            ),
            "changed" => {
                let recorded = recorded.unwrap_or_else(|| {
                    panic!("{axis} is declared changed, so it must be recorded")
                });
                assert!(
                    current > recorded,
                    "{axis} is declared changed: current {current} must be greater than the \
                     recorded previous {recorded}"
                );
            }
            "unchanged" => assert_eq!(
                recorded,
                Some(current),
                "{axis} is an asserted-unchanged axis for this release; if it really changed, \
                 update tests/fixtures/release/version-axes-previous.json AND the release runbook"
            ),
            other => panic!("unknown expected_movement {other:?} for {axis}"),
        }
    };

    check_u64(
        "copilot_bridge_protocol",
        telex::commands::copilot::COPILOT_BRIDGE_PROTOCOL as u64,
    );
    let probe_protocol = read("copilot/bridge/probe-protocol.mjs");
    let js_u32 = |name: &str| {
        let pattern = format!("export const {name} = ");
        let value = probe_protocol
            .split(&pattern)
            .nth(1)
            .unwrap_or_else(|| panic!("{name} not found in probe-protocol.mjs"))
            .split(';')
            .next()
            .expect("constant terminator")
            .trim();
        value
            .parse::<u32>()
            .unwrap_or_else(|e| panic!("{name} must be a u32 literal, got {value:?}: {e}"))
    };
    assert_eq!(
        js_u32("COPILOT_BRIDGE_PROTOCOL"),
        telex::commands::copilot::COPILOT_BRIDGE_PROTOCOL,
        "the Rust and JavaScript bridge protocol constants must be bumped together"
    );
    assert_eq!(
        js_u32("BRIDGE_PROBE_MIN_PROTOCOL"),
        telex::daemon_reconcile::BRIDGE_PROBE_MIN_PROTOCOL,
        "the Rust and JavaScript minimum probe protocol constants must be bumped together"
    );
    check_u64("protocol_minor", telex::daemon_ipc::PROTOCOL_MINOR as u64);
    let proof = read("tests/release_candidate.py");
    let candidate_minors: Vec<_> = proof
        .lines()
        .filter_map(|line| line.strip_prefix("CANDIDATE_PROTOCOL_MINOR = "))
        .collect();
    assert_eq!(
        candidate_minors,
        [telex::daemon_ipc::PROTOCOL_MINOR.to_string()],
        "the shared candidate proof must pin the source daemon's exact IPC minor"
    );
    check_u64(
        "station_intent_schema_version",
        telex::station_intent::STATION_INTENT_SCHEMA_VERSION as u64,
    );
    assert_eq!(
        telex::daemon_reconcile::RECONCILE_MIN_DAEMON_MINOR,
        5,
        "the client capability gate must name the minor that actually introduced reconciliation"
    );
    assert_eq!(telex::daemon_ipc::CHECK_PUSH_MEMBER_MIN_DAEMON_MINOR, 6);
    assert_eq!(
        telex::station_intent::STATION_INTENT_SCHEMA_MIN_SUPPORTED,
        1
    );
    assert_eq!(
        telex::station_intent::STATION_INTENT_SCHEMA_MAX_SUPPORTED,
        telex::station_intent::STATION_INTENT_SCHEMA_VERSION
    );

    // The axis asserted UNCHANGED: a string, so it does not go through `check_u64`.
    assert_eq!(
        expected("min_compatible_plugin_version"),
        "unchanged",
        "MIN_COMPATIBLE_PLUGIN_VERSION is an asserted-unchanged axis for this release"
    );
    assert_eq!(
        previous["min_compatible_plugin_version"].as_str(),
        Some(telex::commands::copilot::MIN_COMPATIBLE_PLUGIN_VERSION),
        "MIN_COMPATIBLE_PLUGIN_VERSION is an asserted-unchanged axis for this release; \
         if the plugin/bridge contract really changed, update the fixture AND the release runbook"
    );

    // And the runbook must actually document all four axes.
    let runbook = read("docs/developing/releasing.md");
    for axis in [
        "STATION_INTENT_SCHEMA_VERSION",
        "COPILOT_BRIDGE_PROTOCOL",
        "PROTOCOL_MINOR",
        "MIN_COMPATIBLE_PLUGIN_VERSION",
    ] {
        assert!(
            runbook.contains(axis),
            "docs/developing/releasing.md must document the {axis} release axis"
        );
    }
    assert!(
        runbook.contains("expected_movement"),
        "the runbook must tell the releaser to reset expected_movement when rolling the fixture forward"
    );
}

/// A frozen V1 manifest must still load, and a rewrite must preserve a field this build does not
/// know about.
#[test]
fn station_intent_frozen_v1_fixture_loads_and_preserves_unknown_fields() {
    let raw = read("tests/fixtures/station_intent/v1/live.intent.json");
    let intent: telex::station_intent::StationIntentV1 =
        serde_json::from_str(&raw).expect("a frozen V1 manifest must still deserialize");
    intent
        .validate()
        .expect("a frozen V1 manifest must still validate");
    assert_eq!(intent.schema_version, 1);
    assert_eq!(intent.delivery_mode, "push");
    assert_eq!(intent.cc_watermark_ms, Some(1_785_000_000_123));
    assert_eq!(
        intent.extra.get("a_field_from_a_future_build"),
        Some(&serde_json::json!({"must": "survive a rewrite"})),
        "a V1 daemon must not drop a future build's field"
    );

    let rewritten = serde_json::to_string(&intent).expect("re-encode");
    let round_tripped: telex::station_intent::StationIntentV1 =
        serde_json::from_str(&rewritten).expect("re-decode");
    assert_eq!(round_tripped, intent);
    assert!(
        rewritten.contains("a_field_from_a_future_build"),
        "the unknown field must survive the rewrite, not just the in-memory copy"
    );
}
