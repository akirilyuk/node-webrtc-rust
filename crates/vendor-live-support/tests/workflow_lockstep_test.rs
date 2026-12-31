//! Guard (`test.vacuous-pass`): a live test that no workflow runs, or that a workflow runs with
//! a missing key as a skip, is a green check that proves nothing.
//!
//! - Every `crates/vendor-*/tests/live_test.rs` has `.github/workflows/vendor-live-<id>.yml`
//!   with the fork-skip `if`, `_LIVE_REQUIRED: '1'`, the cargo command, `--test-threads=1`, and a
//!   pull_request path filter that covers the vendor crate, the workflow, the support crate's
//!   `Cargo.toml` and exactly the support files its test targets reach (see below), and no other
//!   vendor's crate.
//! - The support files are computed from the sources: the test targets named by the workflow's
//!   own `cargo test` commands, `node_webrtc_rust_vendor_live_support::<module>` in them, then
//!   `crate::<module>` between the support files (comments and `#[cfg(test)]` modules ignored).
//!   `lib.rs` always counts; the fixture folder counts when the reached code includes a fixture.
//!   A workflow that lists too few or too many files fails with its name and the file.
//! - A vendor with `tests/live_fullstack.rs` (the real `VoiceAgent` / STT actor path) also runs
//!   it in that workflow, as an extra `--test live_fullstack` step of the same job.
//! - Every `crates/vendor-*/tests/live_bench.rs` is a vendor option of `vendor-bench.yml`.
//!
//! The checkers are plain functions over the workflow text so the negative tests can feed them
//! a broken workflow.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Vendor ids (`fishaudio`, `deepgram`, ...) of the crates that have `tests/<file>`.
fn vendors_with(file: &str) -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(repo_root().join("crates"))
        .expect("crates dir")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let id = name.strip_prefix("vendor-")?.to_string();
            entry
                .path()
                .join("tests")
                .join(file)
                .is_file()
                .then_some(id)
        })
        .collect();
    ids.sort();
    ids
}

/// The lines under `pull_request:` that belong to it (deeper indent than the next sibling key).
fn pull_request_section(workflow: &str) -> String {
    let mut lines = workflow.lines();
    let mut section = String::new();
    for line in lines.by_ref() {
        if line.trim_end() == "  pull_request:" {
            break;
        }
    }
    for line in lines {
        let indent = line.len() - line.trim_start().len();
        if !line.trim().is_empty() && indent <= 2 {
            break;
        }
        section.push_str(line);
        section.push('\n');
    }
    section
}

const SUPPORT: &str = "crates/vendor-live-support";
const SUPPORT_CRATE: &str = "node_webrtc_rust_vendor_live_support";
const FIXTURES_GLOB: &str = "crates/vendor-live-support/fixtures/**";

/// Source text without `//` comments (a `//` after a `:` is a URL) and without `#[cfg(test)]`
/// blocks, so only code that a live run compiles into the helper is read.
fn code_only(source: &str) -> String {
    let mut text = String::new();
    for line in source.lines() {
        let mut cut = line.len();
        let mut from = 0;
        while let Some(at) = line[from..].find("//") {
            let at = from + at;
            if !line[..at].ends_with(':') {
                cut = at;
                break;
            }
            from = at + 2;
        }
        text.push_str(&line[..cut]);
        text.push('\n');
    }
    while let Some(start) = text.find("#[cfg(test)]") {
        let Some(open) = text[start..].find('{').map(|i| start + i) else {
            text.truncate(start);
            break;
        };
        let mut depth = 0usize;
        let mut end = text.len();
        for (i, c) in text[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        text.replace_range(start..end, "");
    }
    text
}

/// The first path segments after `<prefix>::` in `text`: `prefix::a::b` gives `a`, and
/// `prefix::{a, b::c}` gives `a` and `b`.
fn first_segments(text: &str, prefix: &str) -> BTreeSet<String> {
    let ident = |s: &str| -> String {
        s.trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
    };
    let mut out = BTreeSet::new();
    let needle = format!("{prefix}::");
    let mut rest = text;
    while let Some(at) = rest.find(&needle) {
        let before_ok = !rest[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let tail = &rest[at + needle.len()..];
        rest = tail;
        if !before_ok {
            continue;
        }
        if let Some(group) = tail.strip_prefix('{') {
            let mut depth = 0usize;
            let mut item_start = true;
            for (i, c) in group.char_indices() {
                if depth == 0 && item_start && !c.is_whitespace() {
                    out.insert(ident(&group[i..]));
                    item_start = false;
                }
                match c {
                    '{' => depth += 1,
                    '}' if depth == 0 => break,
                    '}' => depth -= 1,
                    ',' if depth == 0 => item_start = true,
                    _ => {}
                }
            }
            out.remove("");
        } else {
            let name = ident(tail);
            if !name.is_empty() {
                out.insert(name);
            }
        }
    }
    out
}

/// The test files (`crates/vendor-<id>/tests/<target>.rs`) that the `cargo test` commands of a
/// workflow build. Panics on a selector this check does not understand, so it never guesses.
fn workflow_test_files(workflow_name: &str, workflow: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in workflow
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
    {
        let Some(at) = line.find("cargo test -p node-webrtc-rust-vendor-") else {
            continue;
        };
        let command = line[at..]
            .split(" -- ")
            .next()
            .unwrap_or("")
            .split(" 2>&1")
            .next()
            .unwrap_or("");
        let mut words = command.split_whitespace().skip(3);
        let krate = words
            .next()
            .and_then(|c| c.strip_prefix("node-webrtc-rust-"))
            .unwrap_or_else(|| panic!("{workflow_name}: cannot read the crate of `{command}`"));
        let mut targets = 0;
        while let Some(word) = words.next() {
            match word {
                "--test" => {
                    let target = words.next().unwrap_or_else(|| {
                        panic!("{workflow_name}: `--test` without a target in `{command}`")
                    });
                    files.push(format!("crates/{krate}/tests/{target}.rs"));
                    targets += 1;
                }
                "--features" => {
                    words.next();
                }
                other => panic!(
                    "{workflow_name}: the lockstep test cannot compute the helper files for `{other}` in `{command}`; use `--test <target>` selectors"
                ),
            }
        }
        assert!(
            targets > 0,
            "{workflow_name}: `{command}` has no `--test <target>` selector"
        );
    }
    files
}

/// Panics on an import form that `first_segments` cannot follow, so the check never guesses.
fn assert_readable(what: &str, code: &str, prefix: &str) {
    let flat = code.split_whitespace().collect::<Vec<_>>().join(" ");
    for form in [
        format!("{prefix} as "),
        format!("{prefix}::*"),
        format!("{prefix}::{{*"),
        format!("{prefix}::{{self"),
        format!("{prefix}::{{ self"),
        "super::".to_string(),
    ] {
        assert!(
            !(flat.contains(&form) && (prefix == "crate" || form != "super::")),
            "{what}: the lockstep test cannot follow `{form}`; name the helper module in the path"
        );
    }
    assert!(
        !code.lines().any(|l| {
            let l = l.trim().trim_start_matches("pub ");
            l.starts_with("mod ") && l.ends_with(';')
        }),
        "{what}: the lockstep test does not follow `mod <file>;`"
    );
}

/// The helper files that `test_sources` reach, as repo-relative path filters. `module_source`
/// returns the source of `src/<module>.rs`; `lib_source` is `src/lib.rs`.
fn support_closure(
    test_sources: &[String],
    lib_source: &str,
    modules: &[String],
    module_source: &dyn Fn(&str) -> String,
) -> BTreeSet<String> {
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut uses_lib_item = false;
    for source in test_sources {
        let code = code_only(source);
        assert_readable("live test", &code, SUPPORT_CRATE);
        for name in first_segments(&code, SUPPORT_CRATE) {
            if modules.contains(&name) {
                reached.insert(name);
            } else {
                uses_lib_item = true;
            }
        }
    }
    let lib = code_only(lib_source);
    let mut paths = BTreeSet::from([
        format!("{SUPPORT}/src/lib.rs"),
        format!("{SUPPORT}/Cargo.toml"),
    ]);
    let mut pending: Vec<String> = reached.iter().cloned().collect();
    let mut lib_done = false;
    loop {
        if uses_lib_item && !lib_done {
            // A root item of lib.rs was used: what the non-test code of lib.rs touches counts too.
            lib_done = true;
            for module in modules {
                if lib.contains(&format!("{module}::")) && reached.insert(module.clone()) {
                    pending.push(module.clone());
                }
            }
            if lib.contains("include_bytes!(\"../fixtures/") {
                paths.insert(FIXTURES_GLOB.to_string());
            }
        }
        let Some(module) = pending.pop() else { break };
        let code = code_only(&module_source(&module));
        assert_readable(&format!("{SUPPORT}/src/{module}.rs"), &code, "crate");
        if code.contains("include_bytes!(\"../fixtures/") {
            paths.insert(FIXTURES_GLOB.to_string());
        }
        for next in first_segments(&code, "crate") {
            if !modules.contains(&next) {
                uses_lib_item = true;
            } else if reached.insert(next.clone()) {
                pending.push(next);
            }
        }
    }
    paths.extend(reached.into_iter().map(|m| format!("{SUPPORT}/src/{m}.rs")));
    paths
}

/// The helper files that the live tests of workflow `name` reach, from the real sources.
fn expected_support_paths(name: &str, workflow: &str) -> BTreeSet<String> {
    let src = repo_root().join(SUPPORT).join("src");
    let lib_source = fs::read_to_string(src.join("lib.rs")).expect("support lib.rs");
    let modules: Vec<String> = lib_source
        .lines()
        .filter_map(|l| l.strip_prefix("pub mod "))
        .filter_map(|l| l.strip_suffix(';'))
        .map(str::to_string)
        .collect();
    let tests: Vec<String> = workflow_test_files(name, workflow)
        .iter()
        .map(|file| {
            fs::read_to_string(repo_root().join(file))
                .unwrap_or_else(|e| panic!("{name}: cannot read {file}: {e}"))
        })
        .collect();
    support_closure(&tests, &lib_source, &modules, &|module| {
        fs::read_to_string(src.join(format!("{module}.rs"))).expect("support module")
    })
}

/// What is wrong with the support files that `listed` (the `pull_request` paths) names, against
/// `expected`. Each problem names the file.
fn check_support_paths(listed: &[String], expected: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    for path in expected {
        if !listed.contains(path) {
            problems.push(format!(
                "pull_request `paths` is missing `{path}` (a test of this workflow reaches it)"
            ));
        }
    }
    for path in listed {
        let covers_support = path
            .strip_suffix("**")
            .is_some_and(|dir| SUPPORT.starts_with(dir));
        if path.starts_with('!') || covers_support {
            problems.push(format!(
                "pull_request `paths` has `{path}`; list the helper files the tests reach"
            ));
        }
    }
    for path in listed.iter().filter(|p| p.starts_with(SUPPORT)) {
        if expected.contains(path) {
            continue;
        }
        if path.ends_with("/**") && path != FIXTURES_GLOB {
            problems.push(format!(
                "pull_request `paths` has the wildcard `{path}`; list the helper files the tests reach"
            ));
        } else {
            problems.push(format!(
                "pull_request `paths` lists `{path}`, which no test of this workflow reaches"
            ));
        }
    }
    problems
}

/// Everything wrong with the live-test workflow of vendor `id`, empty when it is fine.
fn check_live_workflow(
    id: &str,
    workflow: &str,
    has_fullstack: bool,
    support: &BTreeSet<String>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut require = |ok: bool, what: String| {
        if !ok {
            problems.push(what);
        }
    };
    require(
        workflow.contains("github.event.pull_request.head.repo.full_name == github.repository"),
        "missing the fork-skip `if:` (github.event.pull_request.head.repo.full_name == github.repository)"
            .into(),
    );
    require(
        workflow.contains("_LIVE_REQUIRED: '1'"),
        "missing `_LIVE_REQUIRED: '1'` (a missing key must fail the job, not skip)".into(),
    );
    let command =
        format!("cargo test -p node-webrtc-rust-vendor-{id} --features live --test live_test");
    require(workflow.contains(&command), format!("missing `{command}`"));
    if has_fullstack {
        let command = format!(
            "cargo test -p node-webrtc-rust-vendor-{id} --features live --test live_fullstack"
        );
        require(
            workflow.contains(&command),
            format!("missing `{command}` (crates/vendor-{id}/tests/live_fullstack.rs exists)"),
        );
    }
    require(
        workflow.contains("--test-threads=1"),
        "missing `--test-threads=1`".into(),
    );
    let paths = pull_request_section(workflow);
    for wanted in [
        format!("crates/vendor-{id}/**"),
        format!(".github/workflows/vendor-live-{id}.yml"),
    ] {
        require(
            paths.contains(&wanted),
            format!("pull_request `paths` is missing `{wanted}`"),
        );
    }
    // One vendor's change runs only its own live job; a harness file runs only the jobs whose
    // tests reach it.
    let listed: Vec<String> = paths
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .map(|p| p.trim_matches(['\'', '"']).to_string())
        .collect();
    problems.extend(check_support_paths(&listed, support));
    for path in &listed {
        if let Some(rest) = path.strip_prefix("crates/vendor-") {
            let owner = rest.split('/').next().unwrap_or("");
            if owner != id && owner != "live-support" && !shares_crate(id, owner) {
                problems.push(format!(
                    "pull_request `paths` lists another vendor's crate `{path}`"
                ));
            }
        }
    }
    problems
}

/// The repository variable that may gate vendor `id`'s live workflow.
fn gate_expression(id: &str) -> String {
    format!("vars.{}_LIVE_ENABLED == 'true'", id.to_uppercase())
}

/// Whether the live workflow carries any `*_LIVE_ENABLED` gate.
fn has_any_gate(workflow: &str) -> bool {
    workflow.contains("_LIVE_ENABLED")
}

/// Vendors whose live workflow is gated by a repository variable until their keys exist
/// (user decision 2026-10-20). The set is closed: the gate must not spread silently.
const GATED_VENDORS: [&str; 3] = ["aws", "azure", "google"];

/// Everything wrong with a gate: a workflow that carries one still needs the fork-skip and
/// `_LIVE_REQUIRED: '1'` (checked by `check_live_workflow`), and the gate must be exactly the
/// vendor's own variable, on the job-level `if:`.
fn check_gate(id: &str, workflow: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if !has_any_gate(workflow) {
        return problems;
    }
    let gate = gate_expression(id);
    let gated_if = workflow.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("if:") && l.contains(&gate)
    });
    if !gated_if {
        problems.push(format!("the job `if:` must contain `{gate}`"));
    }
    problems
}

/// Everything wrong with `vendor-bench.yml` for vendor `id`.
fn check_bench_workflow(id: &str, workflow: &str) -> Vec<String> {
    let listed = workflow
        .lines()
        .any(|line| line.trim() == format!("- {id}"));
    if listed {
        Vec::new()
    } else {
        vec![format!(
            "`{id}` is not in the vendor options of vendor-bench.yml"
        )]
    }
}

fn read_workflow(name: &str) -> Option<String> {
    fs::read_to_string(repo_root().join(".github/workflows").join(name)).ok()
}

#[test]
fn every_live_test_has_a_complete_workflow() {
    let ids = vendors_with("live_test.rs");
    assert!(
        !ids.is_empty(),
        "no crates/vendor-*/tests/live_test.rs found"
    );
    let fullstack = vendors_with("live_fullstack.rs");
    for id in &fullstack {
        assert!(
            ids.contains(id),
            "vendor-{id} has live_fullstack.rs but no live_test.rs"
        );
    }
    let mut failures = Vec::new();
    for id in &ids {
        let name = format!("vendor-live-{id}.yml");
        match read_workflow(&name) {
            None => failures.push(format!(
                "{name}: missing (crates/vendor-{id}/tests/live_test.rs exists)"
            )),
            Some(workflow) => {
                let support = expected_support_paths(&name, &workflow);
                for problem in check_live_workflow(id, &workflow, fullstack.contains(id), &support)
                {
                    failures.push(format!("{name}: {problem}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Fish Audio speech-to-speech runs on the OpenAI crate's Realtime GA session, so its workflow
/// also triggers on that crate's sources.
fn shares_crate(id: &str, other: &str) -> bool {
    id == "s2s-fishaudio" && other == "s2s-openai"
}

#[test]
fn pull_request_paths_are_scoped_to_the_vendor() {
    let ids = vendors_with("live_test.rs");
    assert!(
        !ids.is_empty(),
        "no crates/vendor-*/tests/live_test.rs found"
    );
    let mut failures = Vec::new();
    for id in &ids {
        let name = format!("vendor-live-{id}.yml");
        let Some(workflow) = read_workflow(&name) else {
            failures.push(format!("{name}: missing"));
            continue;
        };
        let listed: Vec<String> = pull_request_section(&workflow)
            .lines()
            .filter_map(|l| l.trim().strip_prefix("- "))
            .map(|p| p.trim_matches(['\'', '"']).to_string())
            .collect();
        for wanted in [
            format!("crates/vendor-{id}/**"),
            format!(".github/workflows/vendor-live-{id}.yml"),
            "crates/vendor-live-support/Cargo.toml".to_string(),
            "crates/vendor-live-support/src/lib.rs".to_string(),
        ] {
            if !listed.contains(&wanted) {
                failures.push(format!("{name}: pull_request `paths` lacks `{wanted}`"));
            }
        }
        for wildcard in [
            "crates/vendor-live-support/**",
            "crates/vendor-live-support/src/**",
        ] {
            if listed.iter().any(|p| p == wildcard) {
                failures.push(format!(
                    "{name}: pull_request `paths` still has the `{wildcard}` wildcard"
                ));
            }
        }
        for other in ids.iter().filter(|o| *o != id) {
            let foreign = format!("crates/vendor-{other}/");
            if !shares_crate(id, other) && listed.iter().any(|p| p.starts_with(&foreign)) {
                failures.push(format!(
                    "{name}: pull_request `paths` lists vendor-{other}'s crate"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn every_live_bench_is_a_vendor_bench_option() {
    let ids = vendors_with("live_bench.rs");
    if ids.is_empty() {
        return;
    }
    let workflow = read_workflow("vendor-bench.yml")
        .expect("vendor-bench.yml must exist once a live_bench.rs exists");
    let failures: Vec<String> = ids
        .iter()
        .flat_map(|id| check_bench_workflow(id, &workflow))
        .collect();
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

const FORK_SKIP: &str = "github.event.pull_request.head.repo.full_name == github.repository";

/// The `- id` items under `options:` of the workflow_dispatch `vendor` input.
fn dispatch_options(workflow: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut in_options = false;
    for line in workflow.lines() {
        let trimmed = line.trim();
        if trimmed == "options:" {
            in_options = true;
        } else if in_options {
            match trimmed.strip_prefix("- ") {
                Some(id) => ids.push(id.to_string()),
                None => break,
            }
        }
    }
    ids.sort();
    ids
}

/// Everything wrong with the trigger, fork-skip and vendor lists of `vendor-bench.yml`.
fn check_bench_trigger(workflow: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if !workflow.contains("workflow_dispatch:") {
        problems.push("missing the workflow_dispatch trigger".to_string());
    }
    let pr = pull_request_section(workflow);
    let pr_lines: Vec<&str> = pr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if pr_lines != ["types: [labeled]"] {
        problems.push(format!(
            "the pull_request trigger must be exactly `types: [labeled]` (no paths, no other types), found {pr_lines:?}"
        ));
    }
    let guarded = workflow.lines().any(|l| {
        let l = l.trim_start();
        l.starts_with("if:")
            && l.contains("github.event.label.name == 'vendor-bench'")
            && l.contains(FORK_SKIP)
    });
    if !guarded {
        problems.push(format!(
            "the job `if:` needs both `github.event.label.name == 'vendor-bench'` and the fork-skip `{FORK_SKIP}`"
        ));
    }
    if !workflow.contains("benchmarks/scripts/bench-vendors.mjs") {
        problems.push(
            "the job must run benchmarks/scripts/bench-vendors.mjs (it sets <VENDOR>_LIVE_REQUIRED=1)"
                .to_string(),
        );
    }
    if !workflow.contains("--require") {
        problems.push("a single chosen vendor must run with --require".to_string());
    }
    if !dispatch_options(workflow).iter().any(|o| o == "all") {
        problems.push("the vendor input needs an `all` option".to_string());
    }
    problems
}

/// A vendor with `tests/live_endpoints.rs` (the endpoint probe) runs it in its live workflow,
/// in the same cargo command as `live_test`.
#[test]
fn endpoint_probe_runs_in_the_live_workflow() {
    let ids = vendors_with("live_endpoints.rs");
    assert!(
        ids.iter().any(|id| id == "mistral"),
        "mistral has the probe"
    );
    for id in ids {
        let workflow = read_workflow(&format!("vendor-live-{id}.yml"))
            .unwrap_or_else(|| panic!("vendor-live-{id}.yml"));
        assert!(
            workflow.contains(&format!(
                "cargo test -p node-webrtc-rust-vendor-{id} --features live --test live_test --test live_endpoints"
            )),
            "{id}: the live workflow does not run --test live_endpoints"
        );
    }
}

#[test]
fn vendor_bench_trigger_if_and_vendor_lists_are_in_lockstep() {
    let workflow = read_workflow("vendor-bench.yml").expect("vendor-bench.yml");
    let problems = check_bench_trigger(&workflow);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    let expected = [
        "deepgram",
        "elevenlabs",
        "cartesia",
        "assemblyai",
        "google",
        "groq",
        "azure",
        "aws",
        "openai",
        "fishaudio",
        "mistral",
    ];
    let options = dispatch_options(&workflow);
    for id in expected {
        assert!(
            options.iter().any(|o| o == id),
            "dispatch options lack {id}"
        );
        assert!(
            repo_root()
                .join("crates")
                .join(format!("vendor-{id}"))
                .is_dir(),
            "no crates/vendor-{id}"
        );
    }
    // Every crate that has a bench is a dispatch option.
    for id in vendors_with("live_bench.rs") {
        assert!(options.contains(&id), "{id} is not a dispatch option");
    }
}

fn good_bench() -> String {
    format!(
        "on:
  pull_request:
    types: [labeled]
  workflow_dispatch:
    inputs:
      vendor:
        type: choice
        options:
          - all
          - deepgram
          - groq
      runs:
        default: '5'
jobs:
  bench:
    if: github.event_name == 'workflow_dispatch' || (github.event.label.name == 'vendor-bench' && {FORK_SKIP})
    steps:
      - run: |
          if [ \"$VENDORS\" != all ]; then args+=(--require); fi
          node benchmarks/scripts/bench-vendors.mjs \"${{args[@]}}\"
"
    )
}

#[test]
fn bench_checker_accepts_a_complete_workflow() {
    assert_eq!(check_bench_trigger(&good_bench()), Vec::<String>::new());
}

#[test]
fn bench_workflow_with_pull_request_paths_fails() {
    let bad = good_bench().replace(
        "    types: [labeled]\n",
        "    types: [labeled]\n    paths:\n      - 'crates/**'\n",
    );
    let problems = check_bench_trigger(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("no paths"), "{problems:?}");
}

#[test]
fn bench_workflow_without_fork_skip_on_label_path_fails() {
    let bad = good_bench().replace(&format!(" && {FORK_SKIP}"), "");
    let problems = check_bench_trigger(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("fork-skip"), "{problems:?}");
}

#[test]
fn bench_workflow_that_does_not_run_the_cli_fails() {
    let bad = good_bench().replace("benchmarks/scripts/bench-vendors.mjs", "cargo test");
    let problems = check_bench_trigger(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("bench-vendors.mjs"), "{problems:?}");
}

#[test]
fn bench_workflow_without_the_all_option_fails() {
    let bad = good_bench().replace("          - all\n", "");
    let problems = check_bench_trigger(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("`all` option"), "{problems:?}");
}

// --- negative tests: the checker must reject a broken workflow and say what is missing ---

/// The helper files that the tests of the synthetic workflow `good_workflow` reach.
fn x_support() -> BTreeSet<String> {
    [
        "crates/vendor-live-support/src/lib.rs",
        "crates/vendor-live-support/src/env.rs",
        "crates/vendor-live-support/Cargo.toml",
    ]
    .map(String::from)
    .into()
}

fn good_workflow(id: &str) -> String {
    format!(
        "on:
  pull_request:
    paths:
      - 'crates/vendor-{id}/**'
      - 'crates/vendor-live-support/src/lib.rs'
      - 'crates/vendor-live-support/src/env.rs'
      - 'crates/vendor-live-support/Cargo.toml'
      - '.github/workflows/vendor-live-{id}.yml'
  workflow_dispatch:
jobs:
  live:
    if: github.event_name == 'workflow_dispatch' || github.event.pull_request.head.repo.full_name == github.repository
    steps:
      - env:
          X_LIVE_REQUIRED: '1'
        run: |
          cargo test -p node-webrtc-rust-vendor-{id} --features live --test live_test -- --nocapture --test-threads=1
"
    )
}

#[test]
fn checker_accepts_a_complete_workflow() {
    assert_eq!(
        check_live_workflow("x", &good_workflow("x"), false, &x_support()),
        Vec::<String>::new()
    );
}

#[test]
fn checker_requires_the_fullstack_step_when_the_vendor_has_one() {
    let with_step = format!(
        "{}          cargo test -p node-webrtc-rust-vendor-x --features live --test live_fullstack -- --nocapture --test-threads=1\n",
        good_workflow("x")
    );
    assert_eq!(
        check_live_workflow("x", &with_step, true, &x_support()),
        Vec::<String>::new()
    );
    let problems = check_live_workflow("x", &good_workflow("x"), true, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("--test live_fullstack"),
        "{problems:?}"
    );
}

#[test]
fn checker_rejects_a_missing_fork_skip() {
    let bad = good_workflow("x").replace(
        " || github.event.pull_request.head.repo.full_name == github.repository",
        "",
    );
    let problems = check_live_workflow("x", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("fork-skip"), "{problems:?}");
}

#[test]
fn checker_rejects_a_missing_required_flag() {
    let bad = good_workflow("x").replace("X_LIVE_REQUIRED: '1'", "X_LIVE_REQUIRED: '0'");
    let problems = check_live_workflow("x", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("_LIVE_REQUIRED: '1'"), "{problems:?}");
}

#[test]
fn checker_rejects_a_wrong_path_filter() {
    let bad = good_workflow("x").replace("      - 'crates/vendor-live-support/src/env.rs'\n", "");
    let problems = check_live_workflow("x", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("crates/vendor-live-support/src/env.rs"),
        "{problems:?}"
    );

    let wildcard = good_workflow("x").replace(
        "      - 'crates/vendor-live-support/src/lib.rs'\n      - 'crates/vendor-live-support/src/env.rs'\n      - 'crates/vendor-live-support/Cargo.toml'\n",
        "      - 'crates/vendor-live-support/**'\n",
    );
    assert!(!check_live_workflow("x", &wildcard, false, &x_support()).is_empty());

    let foreign = good_workflow("x").replace(
        "      - 'crates/vendor-live-support/Cargo.toml'\n",
        "      - 'crates/vendor-live-support/Cargo.toml'\n      - 'crates/vendor-y/**'\n",
    );
    let problems = check_live_workflow("x", &foreign, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("another vendor"), "{problems:?}");

    // A path that is only mentioned outside the pull_request block does not count.
    let elsewhere = good_workflow("x")
        .replace("      - '.github/workflows/vendor-live-x.yml'\n", "")
        + "# .github/workflows/vendor-live-x.yml\n";
    let problems = check_live_workflow("x", &elsewhere, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("vendor-live-x.yml"), "{problems:?}");
}

#[test]
fn checker_rejects_a_missing_command_or_thread_pin() {
    let bad = good_workflow("x").replace("--test-threads=1", "");
    let problems = check_live_workflow("x", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("--test-threads=1"), "{problems:?}");

    let wrong_crate = good_workflow("x").replace("vendor-x --features", "vendor-y --features");
    let problems = check_live_workflow("x", &wrong_crate, false, &x_support());
    assert!(
        problems
            .iter()
            .any(|p| p.contains("cargo test -p node-webrtc-rust-vendor-x")),
        "{problems:?}"
    );
}

#[test]
fn bench_checker_names_the_vendor_that_is_not_an_option() {
    let workflow = "        options:\n          - deepgram\n          - groq\n";
    assert!(check_bench_workflow("groq", workflow).is_empty());
    let problems = check_bench_workflow("cartesia", workflow);
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("cartesia"), "{problems:?}");
}

// ---- PR integration runs every vendor crate test target ----

/// Vendor ids of the crates that have a `live` feature, with their PR-integration test targets:
/// every `tests/*.rs` except the `live_*` files (live_test, live_bench and other key-gated
/// targets), which run only in `vendor-live-*.yml` / `vendor-bench.yml`.
fn pr_integration_targets() -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut dirs: Vec<_> = fs::read_dir(repo_root().join("crates"))
        .expect("crates dir")
        .filter_map(Result::ok)
        .collect();
    dirs.sort_by_key(|e| e.file_name());
    for entry in dirs {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix("vendor-") else {
            continue;
        };
        let manifest = fs::read_to_string(entry.path().join("Cargo.toml")).unwrap_or_default();
        if !manifest
            .lines()
            .any(|l| l.starts_with("live =") || l.starts_with("live="))
        {
            continue;
        }
        let mut targets: Vec<String> = fs::read_dir(entry.path().join("tests"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|t| {
                let file = t.file_name().to_string_lossy().into_owned();
                let stem = file.strip_suffix(".rs")?.to_string();
                (!stem.starts_with("live_")).then_some(stem)
            })
            .collect();
        targets.sort();
        if !targets.is_empty() {
            out.push((id.to_string(), targets));
        }
    }
    out
}

/// Everything wrong with `run-pr-integration.sh` for the vendor crates in `crates`.
fn check_pr_integration(script: &str, crates: &[(String, Vec<String>)]) -> Vec<String> {
    let joined = script.replace("\\\n", " ");
    let mut problems = Vec::new();
    for (id, targets) in crates {
        let needle = format!("cargo test -p node-webrtc-rust-vendor-{id} ");
        let Some(line) = joined
            .lines()
            .map(str::trim)
            .find(|l| !l.starts_with('#') && l.contains(&needle) && l.contains("--features live"))
        else {
            problems.push(format!(
                "vendor-{id}: no `{needle}--features live` step in run-pr-integration.sh"
            ));
            continue;
        };
        // A bare `cargo test -p ...` runs every target; with `--test` selectors each must be named.
        if line.contains("--test ") {
            for target in targets {
                if !line.contains(&format!("--test {target}")) {
                    problems.push(format!(
                        "vendor-{id}: step does not run tests/{target}.rs (`--test {target}`)"
                    ));
                }
            }
        }
    }
    problems
}

#[test]
fn every_vendor_crate_test_target_runs_in_pr_integration() {
    let script = fs::read_to_string(repo_root().join("scripts/ci/run-pr-integration.sh"))
        .expect("run-pr-integration.sh");
    let crates = pr_integration_targets();
    assert!(crates.len() >= 9, "found only {crates:?}");
    let problems = check_pr_integration(&script, &crates);
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn pr_integration_checker_rejects_a_missing_crate() {
    let crates = vec![
        ("azure".to_string(), vec!["http_pool_test".to_string()]),
        ("groq".to_string(), vec!["http_pool_test".to_string()]),
    ];
    let script = "cargo test -p node-webrtc-rust-vendor-azure --features live\n";
    let problems = check_pr_integration(script, &crates);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("vendor-groq"));
}

#[test]
fn pr_integration_checker_rejects_a_missing_target_and_a_missing_feature() {
    let crates = vec![(
        "azure".to_string(),
        vec!["http_pool_test".to_string(), "vendor_test".to_string()],
    )];
    let missing_target =
        "cargo test -p node-webrtc-rust-vendor-azure --features live --test vendor_test\n";
    assert_eq!(check_pr_integration(missing_target, &crates).len(), 1);
    let no_feature = "cargo test -p node-webrtc-rust-vendor-azure\n";
    assert_eq!(check_pr_integration(no_feature, &crates).len(), 1);
}

// ---- repository-variable gate on the keyless vendors ----

#[test]
fn only_google_azure_and_aws_are_gated_and_each_by_its_own_variable() {
    let mut gated = Vec::new();
    let mut failures = Vec::new();
    for id in vendors_with("live_test.rs") {
        let name = format!("vendor-live-{id}.yml");
        let workflow = read_workflow(&name).unwrap_or_default();
        if has_any_gate(&workflow) {
            gated.push(id.clone());
        }
        for problem in check_gate(&id, &workflow) {
            failures.push(format!("{name}: {problem}"));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    assert_eq!(
        gated, GATED_VENDORS,
        "the set of gated live workflows changed"
    );
}

fn gated_workflow(id: &str) -> String {
    good_workflow(id).replace(
        "    if: github.event_name == 'workflow_dispatch' || github.event.pull_request.head.repo.full_name == github.repository\n",
        &format!(
            "    if: (github.event_name == 'workflow_dispatch' || github.event.pull_request.head.repo.full_name == github.repository) && {}\n",
            gate_expression(id)
        ),
    )
}

#[test]
fn gated_workflow_with_everything_else_intact_is_accepted() {
    let workflow = gated_workflow("google");
    assert!(workflow.contains("vars.GOOGLE_LIVE_ENABLED == 'true'"));
    assert_eq!(check_gate("google", &workflow), Vec::<String>::new());
    assert_eq!(
        check_live_workflow("google", &workflow, false, &x_support()),
        Vec::<String>::new()
    );
}

#[test]
fn gated_workflow_without_the_required_flag_is_reported() {
    let bad = gated_workflow("azure").replace("X_LIVE_REQUIRED: '1'", "X_LIVE_REQUIRED: '0'");
    let problems = check_live_workflow("azure", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("_LIVE_REQUIRED: '1'"), "{problems:?}");
}

#[test]
fn gated_workflow_that_lost_the_fork_skip_is_reported() {
    let bad = gated_workflow("aws").replace(
        "github.event.pull_request.head.repo.full_name == github.repository",
        "true",
    );
    let problems = check_live_workflow("aws", &bad, false, &x_support());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("fork-skip"), "{problems:?}");
}

#[test]
fn gate_on_the_wrong_variable_is_reported() {
    let bad = gated_workflow("google").replace("GOOGLE_LIVE_ENABLED", "AZURE_LIVE_ENABLED");
    let problems = check_gate("google", &bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("vars.GOOGLE_LIVE_ENABLED == 'true'"),
        "{problems:?}"
    );
}

// ---- the helper files a live workflow lists are the ones its tests reach ----

fn modules(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn fake_modules(module: &str) -> String {
    match module {
        "a" => "use crate::b::thing;\n#[cfg(test)]\nmod tests {\n    use crate::c::other;\n}\n",
        "b" => "// crate::c::in_a_comment\npub fn thing() { crate::d::deep(); }\n",
        "d" => "pub fn deep() {}\n",
        _ => "pub fn leaf() {}\n",
    }
    .to_string()
}

#[test]
fn closure_follows_crate_paths_between_helper_files_and_skips_tests_and_comments() {
    let all = modules(&["a", "b", "c", "d", "e"]);
    let test = "use node_webrtc_rust_vendor_live_support::a::run;\n\
                // node_webrtc_rust_vendor_live_support::e::unused\n";
    let got = support_closure(&[test.to_string()], "pub mod a;\n", &all, &fake_modules);
    let names: Vec<&str> = got.iter().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "crates/vendor-live-support/Cargo.toml",
            "crates/vendor-live-support/src/a.rs",
            "crates/vendor-live-support/src/b.rs",
            "crates/vendor-live-support/src/d.rs",
            "crates/vendor-live-support/src/lib.rs",
        ]
    );
}

#[test]
fn closure_reads_grouped_imports_and_lib_items_with_their_modules_and_fixture() {
    let all = modules(&["a", "b", "c", "d", "e"]);
    let lib = "pub mod a;\nconst F: &[u8] = include_bytes!(\"../fixtures/x.pcm\");\n\
               pub fn fixture() { c::leaf(); }\n\
               #[cfg(test)]\nmod tests { fn t() { e::leaf(); } }\n";
    let test = "use node_webrtc_rust_vendor_live_support::{fixture, d::deep};\n";
    let got = support_closure(&[test.to_string()], lib, &all, &fake_modules);
    assert!(
        got.contains("crates/vendor-live-support/src/c.rs"),
        "{got:?}"
    );
    assert!(
        got.contains("crates/vendor-live-support/src/d.rs"),
        "{got:?}"
    );
    assert!(got.contains(FIXTURES_GLOB), "{got:?}");
    assert!(
        !got.contains("crates/vendor-live-support/src/e.rs"),
        "a #[cfg(test)] use in lib.rs must not count: {got:?}"
    );
    // Without a lib.rs item in the test, neither the fixture nor lib.rs's modules count.
    let plain = "use node_webrtc_rust_vendor_live_support::d::deep;\n";
    let got = support_closure(&[plain.to_string()], lib, &all, &fake_modules);
    assert!(!got.contains(FIXTURES_GLOB) && !got.contains("crates/vendor-live-support/src/c.rs"));
}

#[test]
fn workflow_test_files_come_from_its_own_cargo_commands() {
    let workflow = "      - run: |
          cargo test -p node-webrtc-rust-vendor-y --features live --test live_test --test live_endpoints -- --nocapture 2>&1 | tee a.log
          cargo test -p node-webrtc-rust-vendor-y --features live --test live_fullstack -- --test-threads=1
          # cargo test -p node-webrtc-rust-vendor-z --test commented
";
    assert_eq!(
        workflow_test_files("w.yml", workflow),
        [
            "crates/vendor-y/tests/live_test.rs",
            "crates/vendor-y/tests/live_endpoints.rs",
            "crates/vendor-y/tests/live_fullstack.rs",
        ]
    );
}

#[test]
#[should_panic(expected = "cannot compute the helper files for `--benches`")]
fn a_cargo_selector_the_check_does_not_understand_stops_it() {
    workflow_test_files(
        "w.yml",
        "cargo test -p node-webrtc-rust-vendor-y --features live --benches -- --nocapture",
    );
}

const GEMINI: &str = "vendor-live-s2s-gemini.yml";

fn gemini_workflow() -> String {
    read_workflow(GEMINI).expect("vendor-live-s2s-gemini.yml")
}

fn gemini_paths(workflow: &str) -> Vec<String> {
    pull_request_section(workflow)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .map(|p| p.trim_matches(['\'', '"']).to_string())
        .collect()
}

/// The reason for the rewrite: nwr#789 changed `runner_config.rs` alone and started every live job.
#[test]
fn a_runner_config_change_alone_does_not_match_the_gemini_workflow() {
    let workflow = gemini_workflow();
    let expected = expected_support_paths(GEMINI, &workflow);
    assert!(
        !expected.contains("crates/vendor-live-support/src/runner_config.rs"),
        "{expected:?}"
    );
    let listed = gemini_paths(&workflow);
    let touched = "crates/vendor-live-support/src/runner_config.rs";
    // GitHub's `paths` match a file by name or by a `/**` directory prefix.
    let matches = |p: &String| {
        p == touched
            || p.strip_suffix("**")
                .is_some_and(|dir| touched.starts_with(dir))
    };
    assert!(
        !listed.iter().any(matches),
        "a runner_config.rs change would start the Gemini job: {listed:?}"
    );
    // It does reach the vendors that run the runner config in full-stack tests.
    let deepgram = read_workflow("vendor-live-deepgram.yml").expect("deepgram workflow");
    assert!(expected_support_paths("vendor-live-deepgram.yml", &deepgram).contains(touched));
}

fn gemini_problems(workflow: &str) -> Vec<String> {
    let expected = expected_support_paths(GEMINI, workflow);
    check_live_workflow("s2s-gemini", workflow, false, &expected)
}

#[test]
fn real_gemini_workflow_is_accepted() {
    assert_eq!(gemini_problems(&gemini_workflow()), Vec::<String>::new());
}

#[test]
fn a_workflow_missing_one_reached_helper_file_names_workflow_and_file() {
    let bad =
        gemini_workflow().replace("      - 'crates/vendor-live-support/src/vad_gate.rs'\n", "");
    let problems = gemini_problems(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("crates/vendor-live-support/src/vad_gate.rs")
            && problems[0].contains("missing"),
        "{problems:?}"
    );
    // The failing real-workflow assertion names the workflow too.
    let named = format!("{GEMINI}: {}", problems[0]);
    assert!(named.starts_with("vendor-live-s2s-gemini.yml: "));
}

#[test]
fn a_workflow_listing_one_helper_file_no_test_reaches_names_the_file() {
    let bad = gemini_workflow().replace(
        "      - 'crates/vendor-live-support/Cargo.toml'\n",
        "      - 'crates/vendor-live-support/src/runner_config.rs'\n      - 'crates/vendor-live-support/Cargo.toml'\n",
    );
    let problems = gemini_problems(&bad);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("crates/vendor-live-support/src/runner_config.rs")
            && problems[0].contains("no test of this workflow reaches"),
        "{problems:?}"
    );
}

#[test]
fn the_old_src_wildcard_is_rejected_with_the_files_to_list_instead() {
    let bad = gemini_workflow().replace(
        "      - 'crates/vendor-live-support/src/lib.rs'\n      - 'crates/vendor-live-support/src/env.rs'\n      - 'crates/vendor-live-support/src/vad_gate.rs'\n",
        "      - 'crates/vendor-live-support/src/**'\n",
    );
    assert_ne!(bad, gemini_workflow(), "the real workflow layout changed");
    let problems = gemini_problems(&bad);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("wildcard `crates/vendor-live-support/src/**`")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("missing `crates/vendor-live-support/src/lib.rs`")),
        "{problems:?}"
    );
}

#[test]
fn segments_after_a_nested_import_group_are_read() {
    let names = first_segments("use crate::{\n    a::{x, y},\n    b::z,\n};\n", "crate");
    assert_eq!(names, BTreeSet::from(["a".to_string(), "b".to_string()]));
}

#[test]
fn a_lib_item_used_by_a_helper_file_brings_the_fixture_and_the_modules_of_lib() {
    let all = modules(&["a", "c"]);
    let lib = "const F: &[u8] = include_bytes!(\"../fixtures/x.pcm\");\n\
               pub fn fixture() { c::leaf(); }\n";
    let test = "use node_webrtc_rust_vendor_live_support::a::run;\n";
    let got = support_closure(&[test.to_string()], lib, &all, &|module| {
        if module == "a" {
            "use crate::fixture;\n".to_string()
        } else {
            String::new()
        }
    });
    assert!(got.contains(FIXTURES_GLOB), "{got:?}");
    assert!(
        got.contains("crates/vendor-live-support/src/c.rs"),
        "{got:?}"
    );
}

#[test]
fn import_forms_the_check_cannot_follow_stop_it() {
    for (code, prefix) in [
        (
            "use node_webrtc_rust_vendor_live_support as support;",
            SUPPORT_CRATE,
        ),
        (
            "use node_webrtc_rust_vendor_live_support::*;",
            SUPPORT_CRATE,
        ),
        ("mod common;", SUPPORT_CRATE),
        ("use super::stt::measure_stt;", "crate"),
    ] {
        let result = std::panic::catch_unwind(|| assert_readable("x", code, prefix));
        assert!(result.is_err(), "accepted `{code}`");
    }
}

#[test]
fn a_quoted_negated_or_broader_glob_over_the_helper_crate_is_rejected() {
    for extra in [
        "\"crates/vendor-live-support/src/**\"",
        "'!crates/vendor-live-support/src/env.rs'",
        "'crates/**'",
    ] {
        let cargo = "      - 'crates/vendor-live-support/Cargo.toml'\n";
        let bad = good_workflow("x").replace(cargo, &format!("{cargo}      - {extra}\n"));
        let problems = check_live_workflow("x", &bad, false, &x_support());
        assert_eq!(problems.len(), 1, "{extra}: {problems:?}");
    }
}
