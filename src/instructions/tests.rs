// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use super::*;
use crate::test_support::write_executable;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

/// A valid gate, with `extra` merged over it.
fn gate(extra: Value) -> io::Result<Gate> {
    let mut value = json!({
        "package": "driver",
        "driver": { "binary": "driver" },
        "driver-paths": ["driver"],
        "threshold": 0.01,
        "workloads-command": ["make", "{directory}"],
    });
    for (key, entry) in extra.as_object().unwrap() {
        if entry.is_null() {
            value.as_object_mut().unwrap().remove(key);
        } else {
            value[key] = entry.clone();
        }
    }
    Gate::parse(&value)
}

fn error(extra: Value) -> String {
    gate(extra).unwrap_err().to_string()
}

/// `sum` on `small` and `large` under `once`, on `small` under `twice`, and `product` on `small` under both, its function named.
fn runs() -> Vec<Run> {
    serde_json::from_value(json!([
        { "stage": "sum", "preset": "once", "workload": "small", "arguments": ["sum", "1", "100"] },
        { "stage": "sum", "preset": "once", "workload": "large", "arguments": ["sum", "1", "1000"] },
        { "stage": "sum", "preset": "twice", "workload": "small", "arguments": ["sum", "2", "100"] },
        { "stage": "product", "preset": "once", "workload": "small", "arguments": ["multiply", "1", "100"], "function": "stage_multiply" },
        { "stage": "product", "preset": "twice", "workload": "small", "arguments": ["multiply", "2", "100"], "function": "stage_multiply" },
    ]))
    .unwrap()
}

fn permissions(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_gate_names_its_driver_target() {
    let binary = gate(json!({})).unwrap();
    assert_eq!(
        binary.driver.target(Path::new("/t")),
        (["--bin", "driver"], PathBuf::from("/t/release/driver"))
    );
    let example = gate(json!({ "driver": { "example": "instructions" } })).unwrap();
    assert_eq!(
        example.driver.target(Path::new("/t")),
        (
            ["--example", "instructions"],
            PathBuf::from("/t/release/examples/instructions")
        )
    );
}

#[test]
fn a_gate_is_checked_when_it_is_read() {
    assert!(
        Gate::parse(&Value::Null)
            .unwrap_err()
            .to_string()
            .contains("the workspace declares no gate")
    );
    for (extra, message) in [
        // The threshold is the project's: there is no default.
        (json!({ "threshold": null }), "missing field `threshold`"),
        (json!({ "driver": null }), "missing field `driver`"),
        (
            json!({ "driver": { "library": "x" } }),
            "unknown variant `library`",
        ),
        (
            json!({ "driver": { "binary": "a", "example": "b" } }),
            "expected map with a single key",
        ),
        (
            json!({ "workloads-command": null }),
            "missing field `workloads-command`",
        ),
        (json!({ "unknown": 1 }), "unknown field `unknown`"),
        (
            json!({ "workloads-command": [] }),
            "`workloads-command` is empty",
        ),
        (json!({ "threshold": 0 }), "positive fraction"),
        (json!({ "threshold": -0.01 }), "positive fraction"),
        (json!({ "driver-paths": [] }), "names no path"),
        (json!({ "driver-paths": [""] }), "not a path inside"),
        (json!({ "driver-paths": ["/driver"] }), "not a path inside"),
        (json!({ "driver-paths": ["a/../b"] }), "not a path inside"),
    ] {
        let message_seen = error(extra.clone());
        assert!(
            message_seen.contains(message)
                && message_seen.starts_with("[workspace.metadata.base-benchmark.instructions]: "),
            "{extra}: {message_seen}"
        );
    }
}

#[test]
fn the_runs_are_checked_when_they_are_read() {
    let path = Path::new("/w/workloads.json");
    let error = |runs: &[Run]| check(path, runs).unwrap_err().to_string();
    let mut runs = runs();
    check(path, &runs).unwrap();
    assert_eq!(runs[0].function(), "stage_sum");
    assert_eq!(runs[3].function(), "stage_multiply");
    // The errors name the file the command wrote, not the gate's table.
    assert_eq!(
        error(&[]),
        "/w/workloads.json: the workloads command wrote no run"
    );
    runs.push(runs[1].clone());
    assert_eq!(
        error(&runs),
        "/w/workloads.json: sum on large under once is run twice"
    );
    // A stage of no name, or other characters, could never be named by a reason.
    for stage in ["", "html-body", "Driver"] {
        let mut runs = self::runs();
        runs[0].stage = stage.to_owned();
        assert_eq!(
            error(&runs),
            format!(
                "/w/workloads.json: stage {stage:?} must be a word of ASCII letters and digits other than `driver`"
            )
        );
    }
    let mut runs = self::runs();
    runs[0].preset = String::new();
    assert_eq!(
        error(&runs),
        "/w/workloads.json: a run of sum has no preset"
    );
    let mut runs = self::runs();
    runs[0].workload = String::new();
    assert_eq!(
        error(&runs),
        "/w/workloads.json: a run of sum has no workload"
    );
}

#[test]
fn callgrind_counts_each_run_within_its_function_alone() {
    let directory = tempfile::tempdir().unwrap();
    let mut request = InstructionsRequest::new("HEAD");
    // The stand-in records its arguments and counts their length, so each run's count is its own.
    request.valgrind = write_executable(
        &directory.path().join("valgrind"),
        "#!/bin/sh
echo \"$@\" >> \"$(dirname \"$0\")/arguments\"\necho \"==1== Collected : $(echo \"$@\" | wc -c)\" >&2\n",
    );
    let runs = runs();
    let counts = count(&request, Path::new("/d"), directory.path(), &runs).unwrap();
    let lines: Vec<String> = runs
        .iter()
        .map(|run| {
            format!(
                "--tool=callgrind --callgrind-out-file=/dev/null --toggle-collect=*::{} /d {}",
                run.function(),
                run.arguments.join(" ")
            )
        })
        .collect();
    // The pattern is anchored at the function's last path component, so that no function nested in it matches.
    let mut recorded: Vec<String> = std::fs::read_to_string(directory.path().join("arguments"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    recorded.sort();
    let mut expected = lines.clone();
    expected.sort();
    assert_eq!(recorded, expected);
    let lengths: Vec<u64> = lines.iter().map(|line| line.len() as u64 + 1).collect();
    assert_eq!(counts, lengths);
}

#[test]
fn a_run_that_counts_nothing_fails() {
    let directory = tempfile::tempdir().unwrap();
    let mut request = InstructionsRequest::new("HEAD");
    for (stderr, status) in [
        ("==1== Collected : 1234", 1),
        ("==1== Collected : 0", 0),
        ("no count", 0),
    ] {
        request.valgrind = write_executable(
            &directory
                .path()
                .join(format!("valgrind-{status}-{}", stderr.len())),
            &format!("#!/bin/sh\nprintf '%s\\n' '{stderr}' >&2\nexit {status}\n"),
        );
        let message = count(&request, Path::new("/d"), directory.path(), &runs()[..1])
            .unwrap_err()
            .to_string();
        assert!(
            message.starts_with(
                "callgrind of sum on small under once failed or counted nothing in `stage_sum`"
            ),
            "{message}"
        );
    }
    // A run that cannot be started, after another of its batch has been, stops that one too.
    let marker = format!("sleep 31.{}", std::process::id());
    request.valgrind = write_executable(
        &directory.path().join("valgrind-sleeping"),
        &format!("#!/bin/sh\nexec {marker}\n"),
    );
    let mut runs = runs();
    runs[1].arguments.push("nul\0byte".to_owned());
    let started = std::time::Instant::now();
    let error = count(&request, Path::new("/d"), directory.path(), &runs[..2]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    let left = Command::new("pgrep")
        .args(["-f", &marker])
        .output()
        .unwrap();
    assert!(
        left.stdout.is_empty(),
        "left running: {}",
        String::from_utf8_lossy(&left.stdout)
    );
    request.valgrind = directory.path().join("missing");
    let missing = count(&request, Path::new("/d"), directory.path(), &self::runs()).unwrap_err();
    assert!(missing.to_string().starts_with("cannot run "), "{missing}");
}

#[test]
fn a_stage_grows_by_the_geometric_mean_of_its_workloads() {
    // `sum` under `once` grows by 4% on `small` and by nothing on `large`: by about 1.98%.
    let before = [100, 1000, 100, 1000, 100];
    let after = [104, 1000, 100, 1005, 99];
    let (table, needs) = compare(&runs(), [&before, &after], "main", 0.01);
    assert_eq!(
        table,
        "| Stage | Preset | main | Working tree | Change | Largest workload change |\n\
         | --- | --- | --- | --- | --- | --- |\n\
         | sum | once | 1100 | 1104 | +1.98% | small +4.00% |\n\
         | sum | twice | 100 | 100 | +0.00% | small +0.00% |\n\
         | product | once | 1000 | 1005 | +0.50% | small +0.50% |\n\
         | product | twice | 100 | 99 | -1.00% | small -1.00% |\n"
    );
    // Only growth above the threshold needs a reason.
    assert_eq!(
        needs,
        [(
            "`sum` under `once` grew by 1.98%".to_owned(),
            "sum".to_owned()
        )]
    );
}

#[test]
fn a_reason_must_name_everything_that_needs_one() {
    assert_eq!(
        verdict(&[], "", 0.015).unwrap(),
        (
            Verdict::Passed,
            "No stage grew by more than 1.5%".to_owned()
        )
    );
    let needs = [
        ("`sum` under `once` grew by 2%".to_owned(), "sum".to_owned()),
        (
            "`sum` under `twice` grew by 2%".to_owned(),
            "sum".to_owned(),
        ),
        ("the driver changed".to_owned(), "driver".to_owned()),
    ];
    assert_eq!(
        verdict(&needs, "Instructions: sum now checks its driver input", 0.01).unwrap(),
        (
            Verdict::Accepted,
            "Accepted, as the pull request states, \"sum now checks its driver input\": `sum` under `once` grew by 2%; `sum` under `twice` grew by 2%; the driver changed".to_owned()
        )
    );
    let unnamed = verdict(&needs, "Instructions: the driver runs more", 0.01)
        .unwrap_err()
        .to_string();
    assert!(
        unnamed.ends_with("its reason, \"the driver runs more\", does not name `sum`"),
        "{unnamed}"
    );
    let none = verdict(&needs, "Instructions: n/a", 0.01)
        .unwrap_err()
        .to_string();
    assert!(
        none.starts_with("`sum` under `once` grew by 2%; `sum` under `twice` grew by 2%; the driver changed; state why")
            && none.ends_with("no line of it gives one"),
        "{none}"
    );
}

#[test]
fn a_reason_is_three_words_or_more_outside_code() {
    assert_eq!(
        reason("Text.\r\n\r\n  Instructions: the writer checks more now\r\n").as_deref(),
        Some("the writer checks more now")
    );
    for body in [
        "Instructions: n/a",
        "Instructions: -",
        "Instructions: TODO",
        "Instructions: two words",
        "Instructions:",
        "```\nInstructions: inside a fence of code\n```\n",
        "~~~ text\nInstructions: inside a fence of code\n~~~\n",
        "<!-- Instructions: a template's hidden reason -->\n",
        "<!--\nInstructions: a template's hidden reason\n-->\n",
        "Text <!-- a comment\nInstructions: still in the comment\n--> more text.\n",
    ] {
        assert_eq!(reason(body), None, "{body:?}");
    }
    assert_eq!(
        reason("```\ncode\n```\nInstructions: after the fence ends\n").as_deref(),
        Some("after the fence ends")
    );
    assert_eq!(
        reason("<!-- a note --> Instructions: after the comment ends\n").as_deref(),
        Some("after the comment ends")
    );
    assert_eq!(
        reason("Instructions: the driver runs more\nText.\nInstructions: HTML checks a table\n")
            .as_deref(),
        Some("the driver runs more; HTML checks a table")
    );
}

#[test]
fn a_reason_names_each_stage_as_a_word() {
    assert!(names("The driver runs more; HTML checks a table", "html"));
    assert!(names("`normalize` walks once more", "normalize"));
    assert!(!names("the driver runs more presets", "html"));
    assert!(!names("normalizes more", "normalize"));
    assert!(!names("the drivers changed", "driver"));
}

#[test]
fn an_unpacked_base_has_the_time_it_is_unpacked() {
    let work = tempfile::tempdir().unwrap();
    let (packed, unpacked) = (work.path().join("packed"), work.path().join("unpacked"));
    std::fs::create_dir_all(&packed).unwrap();
    std::fs::create_dir_all(&unpacked).unwrap();
    // A file as an archive of an old commit holds it, with the commit's time.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::write(packed.join("lib.rs"), "").unwrap();
    std::fs::File::options()
        .write(true)
        .open(packed.join("lib.rs"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let archive = work.path().join("base.tar");
    let pack = Command::new("tar")
        .arg("-c")
        .arg("-f")
        .arg(&archive)
        .arg("-C")
        .arg(&packed)
        .arg("lib.rs")
        .status()
        .unwrap();
    assert!(pack.success());
    let unpack = Command::new("sh")
        .args(["-c", &format!("{UNPACK} -C \"$0\" < \"$1\"")])
        .arg(&unpacked)
        .arg(&archive)
        .status()
        .unwrap();
    assert!(unpack.success());
    let modified = std::fs::metadata(unpacked.join("lib.rs"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(modified > old + std::time::Duration::from_secs(86_400));
}

#[test]
fn a_driver_is_its_files_and_directories() {
    let directory = tempfile::tempdir().unwrap();
    let (head, base) = (directory.path().join("head"), directory.path().join("base"));
    std::fs::create_dir_all(head.join("driver/src")).unwrap();
    std::fs::write(head.join("driver/src/main.rs"), "head").unwrap();
    std::fs::write(head.join("driver/Cargo.toml"), "toml").unwrap();
    std::fs::write(head.join("main.rs"), "file").unwrap();
    let paths = [PathBuf::from("driver"), PathBuf::from("main.rs")];
    let files = read_driver(&head, &paths).unwrap();
    assert_eq!(
        files,
        [
            (PathBuf::from("driver/Cargo.toml"), b"toml".to_vec()),
            (PathBuf::from("driver/src/main.rs"), b"head".to_vec()),
            (PathBuf::from("main.rs"), b"file".to_vec()),
        ]
    );
    // A base without the driver has none; written over, it holds the head's alone.
    assert!(read_driver(&base, &paths).is_err());
    std::fs::create_dir_all(base.join("driver/stale")).unwrap();
    std::fs::write(base.join("driver/stale/old.rs"), "").unwrap();
    std::fs::write(base.join("main.rs"), "base").unwrap();
    write_driver(&base, &paths, &files).unwrap();
    assert_eq!(read_driver(&base, &paths).unwrap(), files);
    write_driver(&directory.path().join("empty"), &paths, &files).unwrap();
}

#[test]
fn a_driver_that_cannot_be_written_fails() {
    let directory = tempfile::tempdir().unwrap();
    let tree = |name: &str| {
        let tree = directory.path().join(name);
        std::fs::create_dir_all(&tree).unwrap();
        tree
    };
    let files = [(PathBuf::from("driver/src/main.rs"), Vec::new())];
    // A file where the driver's directory goes.
    let blocked = tree("blocked");
    std::fs::write(blocked.join("driver"), "").unwrap();
    let error = write_driver(&blocked, &[PathBuf::from("driver/src")], &files).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
    // A directory where one of its files goes.
    let occupied = tree("occupied");
    std::fs::create_dir_all(occupied.join("driver/src/main.rs")).unwrap();
    let error = write_driver(&occupied, &[], &files).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
    // A driver directory, and a driver file, that cannot be removed.
    let locked = tree("locked");
    std::fs::create_dir_all(locked.join("driver/src")).unwrap();
    std::fs::write(locked.join("driver/src/main.rs"), "").unwrap();
    permissions(&locked.join("driver/src"), 0o555);
    let directory_error = write_driver(&locked, &[PathBuf::from("driver")], &[]).unwrap_err();
    let file_error =
        write_driver(&locked, &[PathBuf::from("driver/src/main.rs")], &[]).unwrap_err();
    permissions(&locked.join("driver/src"), 0o755);
    assert_eq!(directory_error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(file_error.kind(), io::ErrorKind::PermissionDenied);
    // A symbolic link at the driver's path or above it, through which it would be written elsewhere.
    let linked = tree("linked");
    let outside = tree("outside");
    std::os::unix::fs::symlink(&outside, linked.join("driver")).unwrap();
    for path in ["driver", "driver/src"] {
        let error = write_driver(&linked, &[PathBuf::from(path)], &files).unwrap_err();
        assert_eq!(
            error.to_string(),
            "[workspace.metadata.base-benchmark.instructions]: the base's driver is a symbolic link"
        );
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_program_that_cannot_start_fails() {
    let error = run(&mut Command::new("/no/such/program")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn runs_are_written_afresh_by_a_command() {
    let directory = tempfile::tempdir().unwrap();
    let out = directory.path().join("out");
    let command = |script: &str| {
        write_workloads(
            directory.path(),
            &[
                "sh".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                "{directory}".to_owned(),
            ],
            &out,
        )
    };
    let failed = command("exit 3").unwrap_err().to_string();
    assert!(failed.contains("failed: exit status: 3"), "{failed}");
    // A stale file of an earlier run is gone before the command runs.
    std::fs::write(out.join("workloads.json"), "[]").unwrap();
    let missing = command("true").unwrap_err().to_string();
    assert!(missing.starts_with("cannot read "), "{missing}");
    let invalid = command("echo '[{\"stage\": 1}]' > \"$0/workloads.json\"")
        .unwrap_err()
        .to_string();
    assert!(
        invalid.contains("workloads.json: invalid type"),
        "{invalid}"
    );
    let unchecked = command("echo '[]' > \"$0/workloads.json\"")
        .unwrap_err()
        .to_string();
    assert!(
        unchecked.ends_with("the workloads command wrote no run"),
        "{unchecked}"
    );
    let runs = command(
        "echo '[{\"stage\": \"a\", \"preset\": \"p\", \"workload\": \"w\", \"arguments\": [\"a\", \"{directory}/w\"]}]' > \"$0/workloads.json\"",
    )
    .unwrap();
    // `{directory}` in the command is replaced, as it is in each run's arguments.
    assert_eq!(
        runs[0].arguments,
        ["a".to_owned(), format!("{}/w", out.display())]
    );
    // A directory that cannot be emptied, or made.
    std::fs::create_dir_all(out.join("locked")).unwrap();
    std::fs::write(out.join("locked/file"), "").unwrap();
    permissions(&out.join("locked"), 0o555);
    let locked = command("true").unwrap_err();
    permissions(&out.join("locked"), 0o755);
    assert_eq!(locked.kind(), io::ErrorKind::PermissionDenied);
    std::fs::write(directory.path().join("file"), "").unwrap();
    let blocked = write_workloads(
        directory.path(),
        &["true".to_owned()],
        &directory.path().join("file/out"),
    )
    .unwrap_err();
    assert_eq!(blocked.kind(), io::ErrorKind::NotADirectory);
}
