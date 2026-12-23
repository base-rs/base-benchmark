// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

//! The instruction gate: each stage of a project's driver, counted by callgrind at a base revision and at the working tree, which fails where the geometric mean over the workloads of a stage's growth under a preset is more than the project's threshold, unless the pull request states why.
//!
//! Callgrind's counts are deterministic on one host, for the same paths and the same toolchain, so a gate compares two trees counted in one run, which hosted CI can hold to a threshold, as it cannot hold times. Counts from different runs are not comparable: they move with the host's CPU features, which glibc chooses its routines by, and with the length of the driver's arguments. A project declares its gate in `[workspace.metadata.base-benchmark.instructions]`; see the usage guide.
use crate::config::{self, METADATA_KEY, invalid_input};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The table of `[workspace.metadata.base-benchmark]` that declares the gate: `instructions`.
pub const INSTRUCTIONS_KEY: &str = "instructions";

/// How the base's archive is unpacked: with `-m`, which gives each file the time it is unpacked, rather than the base commit's time, which the archive records. The base is unpacked at the same paths on every run and built into the same target directory, so with the commit's times an older base than the last one's would look built already to Cargo, which compares times, and the last base's library would be counted in its place.
const UNPACK: &str = "tar -x -m";

/// The word a reason names a change to the driver by.
const DRIVER: &str = "driver";

/// A project's gate, as `[workspace.metadata.base-benchmark.instructions]` declares it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Gate {
    /// The package whose binary or example is the driver.
    pub package: String,
    pub driver: Driver,
    /// The files and directories, relative to the workspace root, that make up the driver. Both trees run the working tree's, which is copied over the base's, but for a base that cannot build it, which runs its own.
    pub driver_paths: Vec<PathBuf>,
    /// The growth of a stage's geometric mean, as a fraction, above which the gate fails without a reason, such as 0.01 for 1%. The project declares it; there is no default.
    pub threshold: f64,
    /// A command, run once in the working tree, that writes the runs to `{directory}/workloads.json` as a JSON array of [`Run`]s. `{directory}` in it, and in each run's arguments, is the directory to write them to, which is emptied first.
    pub workloads_command: Vec<String>,
}

/// The driver's target in the gate's package: `{ binary = "NAME" }` or `{ example = "NAME" }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Driver {
    Binary(String),
    Example(String),
}

impl Driver {
    /// The target, as Cargo selects it, and the executable that a release build into `target` makes.
    fn target(&self, target: &Path) -> ([&str; 2], PathBuf) {
        match self {
            Driver::Binary(name) => (["--bin", name], target.join("release").join(name)),
            Driver::Example(name) => (
                ["--example", name],
                target.join("release/examples").join(name),
            ),
        }
    }
}

/// One run of the driver, as the workloads command writes it: a stage on a workload under a preset, and the driver's arguments for it. Each stage under each preset is gated alone, over the geometric mean of its workloads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Run {
    /// The stage, a word of ASCII letters and digits, which a reason names it by.
    pub stage: String,
    pub preset: String,
    pub workload: String,
    pub arguments: Vec<String>,
    /// The function, `stage_STAGE` by default, matched by callgrind as `*::FUNCTION`: the last component of its path, so that no function nested in it, such as a closure or an executor instantiated with its future, matches too. It must not be inlined, generic, or recursive, and it must run any executor itself, since an async function's state machine can be inlined into its caller.
    pub function: Option<String>,
}

impl Run {
    pub fn function(&self) -> String {
        self.function
            .clone()
            .unwrap_or_else(|| format!("stage_{}", self.stage))
    }
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    invalid_input(format!(
        "[workspace.metadata.{METADATA_KEY}.{INSTRUCTIONS_KEY}]: {message}"
    ))
}

impl Gate {
    /// The gate of the workspace containing `manifest_path`, and the workspace's root, read from locked Cargo metadata.
    pub fn read(cargo: &Path, manifest_path: &Path) -> io::Result<(PathBuf, Gate)> {
        let metadata = config::metadata(cargo, manifest_path)?;
        let root = metadata["workspace_root"]
            .as_str()
            .expect("Cargo's metadata names the workspace root");
        let gate = Gate::parse(&metadata["metadata"][METADATA_KEY][INSTRUCTIONS_KEY])?;
        Ok((PathBuf::from(root), gate))
    }

    pub(crate) fn parse(value: &Value) -> io::Result<Gate> {
        if value.is_null() {
            return Err(invalid("the workspace declares no gate"));
        }
        let gate = Gate::deserialize(value).map_err(invalid)?;
        if gate.workloads_command.is_empty() {
            return Err(invalid("`workloads-command` is empty"));
        }
        if !(gate.threshold.is_finite() && gate.threshold > 0.0) {
            return Err(invalid(
                "`threshold` must be a positive fraction, such as 0.01 for 1%",
            ));
        }
        if gate.driver_paths.is_empty() {
            return Err(invalid("`driver-paths` names no path"));
        }
        for path in &gate.driver_paths {
            let mut components = path.components().peekable();
            if components.peek().is_none()
                || !components.all(|component| matches!(component, Component::Normal(_)))
            {
                return Err(invalid(format!(
                    "driver path {} is not a path inside the workspace",
                    path.display()
                )));
            }
        }
        Ok(gate)
    }

    /// Build the driver in `tree`, into `target`.
    fn build(&self, cargo: &Path, tree: &Path, target: &Path) -> io::Result<()> {
        run(Command::new(cargo)
            .current_dir(tree)
            .env("CARGO_TARGET_DIR", target)
            .args(["build", "--release", "--locked", "--package", &self.package])
            .args(self.driver.target(target).0))
    }
}

/// Check the runs that a workloads command wrote to `path`: some, each stage a word that a reason can name, each preset and workload named, and none twice.
fn check(path: &Path, runs: &[Run]) -> io::Result<()> {
    let invalid = |message: String| invalid_input(format!("{}: {message}", path.display()));
    if runs.is_empty() {
        return Err(invalid("the workloads command wrote no run".to_owned()));
    }
    for (index, run) in runs.iter().enumerate() {
        // A reason names a stage as a word of its own, so a name of other characters, or none, could never be named.
        if run.stage.is_empty()
            || !run
                .stage
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
            || run.stage.eq_ignore_ascii_case(DRIVER)
        {
            return Err(invalid(format!(
                "stage {:?} must be a word of ASCII letters and digits other than `{DRIVER}`",
                run.stage
            )));
        }
        for (kind, name) in [("preset", &run.preset), ("workload", &run.workload)] {
            if name.is_empty() {
                return Err(invalid(format!("a run of {} has no {kind}", run.stage)));
            }
        }
        if runs[..index].iter().any(|earlier| {
            (&earlier.stage, &earlier.preset, &earlier.workload)
                == (&run.stage, &run.preset, &run.workload)
        }) {
            return Err(invalid(format!(
                "{} on {} under {} is run twice",
                run.stage, run.workload, run.preset
            )));
        }
    }
    Ok(())
}

/// A request to run the gate.
#[derive(Clone, Debug)]
pub struct InstructionsRequest {
    /// The revision counted as the base, such as `HEAD^1`.
    pub base: String,
    /// The pull request's description, which may give a reason.
    pub description: String,
    /// A Markdown file that the table is appended to, such as `$GITHUB_STEP_SUMMARY`.
    pub summary: Option<PathBuf>,
    /// The valgrind program; `valgrind` from `PATH` by default.
    pub valgrind: PathBuf,
}

impl InstructionsRequest {
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            description: String::new(),
            summary: None,
            valgrind: PathBuf::from("valgrind"),
        }
    }
}

/// How a gate that did not fail ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Nothing needed a reason.
    Passed,
    /// The description gave a reason that names everything that needed one.
    Accepted,
}

/// A gate that did not fail. A gate that fails returns an error that lists each item that needs a reason and what the reason lacks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub result: Verdict,
    pub message: String,
}

/// Count each stage on each workload under each preset at `request.base` and at the working tree, and fail where the geometric mean over the workloads of a stage's growth under a preset is more than the threshold, or where the driver changed, unless `request.description` gives a reason that names each. The table goes to `errors` and to `request.summary`; the work, under `target/base-benchmark/instructions`, stays from run to run, so that Cargo builds only what changed.
pub fn instructions(
    cargo: &Path,
    manifest_path: &Path,
    request: &InstructionsRequest,
    errors: &mut dyn Write,
) -> io::Result<Outcome> {
    let (root, gate) = Gate::read(cargo, manifest_path)?;
    let work = root.join("target/base-benchmark/instructions");
    let directory = work.join("workloads");
    let runs = write_workloads(&root, &gate.workloads_command, &directory)?;
    let tree = work.join("base");
    unpack(&root, &request.base, &tree)?;
    // The base runs the working tree's driver, so that a change to the driver counts the same calls at both, and runs its own only where its library cannot build the working tree's.
    let head_driver = read_driver(&root, &gate.driver_paths)?;
    let base_driver = read_driver(&tree, &gate.driver_paths).ok();
    let driver_changed = base_driver
        .as_ref()
        .is_some_and(|base| *base != head_driver);
    write_driver(&tree, &gate.driver_paths, &head_driver)?;
    // Both trees' paths have the same length, since callgrind's counts move with the length of the driver's arguments.
    let (base_target, head_target) = (work.join("target-base"), work.join("target-head"));
    let mut own_driver = false;
    if let Err(error) = gate.build(cargo, &tree, &base_target) {
        let Some(base_driver) = base_driver.as_ref().filter(|_| driver_changed) else {
            return Err(error);
        };
        write_driver(&tree, &gate.driver_paths, base_driver)?;
        own_driver = true;
        gate.build(cargo, &tree, &base_target)?;
    }
    gate.build(cargo, &root, &head_target)?;
    let before = count(request, &gate.driver.target(&base_target).1, &root, &runs)?;
    let after = count(request, &gate.driver.target(&head_target).1, &root, &runs)?;
    let (mut table, mut needs) = compare(&runs, [&before, &after], &request.base, gate.threshold);
    let paths = gate
        .driver_paths
        .iter()
        .map(|path| format!("`{}`", path.display()))
        .collect::<Vec<_>>()
        .join(", ");
    if own_driver {
        table.push_str(&format!("\nThe driver, {paths}, differs from the base's, which cannot build it, so each counts what its own driver runs.\n"));
        needs.push((
            "the driver changed, and the base cannot build it, so each counted its own".to_owned(),
            DRIVER.to_owned(),
        ));
    } else if driver_changed {
        table.push_str(&format!("\nThe driver, {paths}, differs from the base's, and both are counted with the working tree's.\n"));
        needs.push(("the driver changed".to_owned(), DRIVER.to_owned()));
    }
    writeln!(errors, "{table}")?;
    if let Some(summary) = &request.summary {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(summary)?;
        write!(
            file,
            "Each stage's instructions, summed over the workloads, and the geometric mean of each workload's change.\n\n{table}"
        )?;
    }
    let (result, message) = verdict(&needs, &request.description, gate.threshold)?;
    Ok(Outcome { result, message })
}

/// Run `command`, in the working tree, to write the runs to `directory`, which it empties first, so that no runs of an earlier gate are read, and read and check them, with `{directory}` in their arguments replaced.
fn write_workloads(root: &Path, command: &[String], directory: &Path) -> io::Result<Vec<Run>> {
    if directory.exists() {
        std::fs::remove_dir_all(directory)?;
    }
    std::fs::create_dir_all(directory)?;
    let directory_text = directory.display().to_string();
    let mut arguments = command
        .iter()
        .map(|argument| argument.replace("{directory}", &directory_text));
    let program = arguments
        .next()
        .expect("a gate's workloads command is not empty");
    // Its output is progress, so it goes to stderr, leaving stdout to the gate's result.
    run(Command::new(program)
        .args(arguments)
        .current_dir(root)
        .stdout(io::stderr()))?;
    let path = directory.join("workloads.json");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read {}: {error}", path.display()),
        )
    })?;
    let mut runs: Vec<Run> = serde_json::from_str(&text)
        .map_err(|error| invalid(format!("{}: {error}", path.display())))?;
    check(&path, &runs)?;
    for run in &mut runs {
        for argument in &mut run.arguments {
            *argument = argument.replace("{directory}", &directory_text);
        }
    }
    Ok(runs)
}

/// Unpack `base`, as of the workspace root, into `tree`, afresh.
fn unpack(root: &Path, base: &str, tree: &Path) -> io::Result<()> {
    run(Command::new("sh")
        .current_dir(root)
        .args([
            "-c",
            &format!("rm -rf \"$1\" && mkdir -p \"$1\" && git archive --output \"$1.tar\" --end-of-options \"$0:./\" && {UNPACK} -C \"$1\" -f \"$1.tar\" && rm \"$1.tar\""),
        ])
        .arg(base)
        .arg(tree))
}

/// The driver's files under `root`, by path, with their contents: each path's file, or every file under its directory.
fn read_driver(root: &Path, paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for path in paths {
        collect(root, path, &mut files)?;
    }
    Ok(files)
}

fn collect(root: &Path, relative: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) -> io::Result<()> {
    let path = root.join(relative);
    if path.is_dir() {
        // As `prepare` reads a directory: an entry's error, which no test can provoke, is the listing's.
        let mut names = std::fs::read_dir(&path).and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()
        })?;
        names.sort();
        for name in names {
            collect(root, &relative.join(name), files)?;
        }
    } else {
        files.push((relative.to_owned(), std::fs::read(&path)?));
    }
    Ok(())
}

/// Replace the driver's paths under `tree` with `files`, refusing a symbolic link at a driver path or above it in `tree`, through which the driver would be written outside it.
fn write_driver(tree: &Path, paths: &[PathBuf], files: &[(PathBuf, Vec<u8>)]) -> io::Result<()> {
    for path in paths {
        for ancestor in path
            .ancestors()
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
        {
            if std::fs::symlink_metadata(tree.join(ancestor))
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                return Err(invalid(format!(
                    "the base's {} is a symbolic link",
                    ancestor.display()
                )));
            }
        }
        let path = tree.join(path);
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
    }
    for (path, contents) in files {
        let path = tree.join(path);
        std::fs::create_dir_all(path.parent().expect("a driver file is inside the tree"))?;
        std::fs::write(path, contents)?;
    }
    Ok(())
}

/// Each run's count, as `driver` runs it under callgrind, in batches of as many as there are CPUs. A count of none, as where the stage's function is renamed or inlined, fails.
fn count(
    request: &InstructionsRequest,
    driver: &Path,
    root: &Path,
    runs: &[Run],
) -> io::Result<Vec<u64>> {
    let jobs = std::thread::available_parallelism().map_or(1, usize::from);
    let mut counts = Vec::new();
    for batch in runs.chunks(jobs) {
        let mut children = Vec::new();
        for run in batch {
            let spawned = Command::new(&request.valgrind)
                .args(["--tool=callgrind", "--callgrind-out-file=/dev/null"])
                .arg(format!("--toggle-collect=*::{}", run.function()))
                .arg(driver)
                .args(&run.arguments)
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn();
            match spawned {
                Ok(child) => children.push(child),
                Err(error) => {
                    // The runs this batch started are stopped and waited for, so that none outlives the gate.
                    for mut child in children {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    return Err(io::Error::new(
                        error.kind(),
                        format!("cannot run {}: {error}", request.valgrind.display()),
                    ));
                }
            }
        }
        // Every run of the batch is waited for before any is judged, so that none is left running.
        let outputs: Vec<Output> = children
            .into_iter()
            .map(|child| {
                child
                    .wait_with_output()
                    .expect("a callgrind this gate started can be waited for")
            })
            .collect();
        for (run, output) in batch.iter().zip(outputs) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let count = stderr
                .lines()
                .find_map(|line| line.split_once("Collected : ")?.1.trim().parse().ok())
                .filter(|&count: &u64| output.status.success() && count > 0)
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "callgrind of {} on {} under {} failed or counted nothing in `{}`: {}\n{stderr}",
                        run.stage,
                        run.workload,
                        run.preset,
                        run.function(),
                        output.status
                    ))
                })?;
            counts.push(count);
        }
    }
    Ok(counts)
}

/// The table of each stage under each preset, in the order the runs first name them, and what needs a reason, each with the word that the reason must name it by: each stage whose geometric mean over its workloads grew by more than `threshold`.
fn compare(
    runs: &[Run],
    [before, after]: [&[u64]; 2],
    base: &str,
    threshold: f64,
) -> (String, Vec<(String, String)>) {
    let mut table = format!(
        "| Stage | Preset | {base} | Working tree | Change | Largest workload change |\n| --- | --- | --- | --- | --- | --- |\n"
    );
    let mut needs = Vec::new();
    let mut groups: Vec<(&str, &str)> = Vec::new();
    for run in runs {
        if !groups.contains(&(&run.stage, &run.preset)) {
            groups.push((&run.stage, &run.preset));
        }
    }
    for (stage, preset) in groups {
        // The workloads that run the stage under the preset, as each tree counted them.
        let counted: Vec<(&str, u64, u64)> = runs
            .iter()
            .zip(before.iter().zip(after))
            .filter(|(run, _)| run.stage == stage && run.preset == preset)
            .map(|(run, (before, after))| (run.workload.as_str(), *before, *after))
            .collect();
        let logs: f64 = counted
            .iter()
            .map(|(_, before, after)| (*after as f64 / *before as f64).ln())
            .sum();
        let change = (logs / counted.len() as f64).exp() - 1.0;
        let (workload, largest_before, largest_after) = counted
            .iter()
            .max_by(|x, y| growth(x.1, x.2).abs().total_cmp(&growth(y.1, y.2).abs()))
            .expect("a stage under a preset has a run");
        let sum_before: u64 = counted.iter().map(|run| run.1).sum();
        let sum_after: u64 = counted.iter().map(|run| run.2).sum();
        table.push_str(&format!(
            "| {stage} | {preset} | {sum_before} | {sum_after} | {:+.2}% | {workload} {:+.2}% |\n",
            change * 100.0,
            growth(*largest_before, *largest_after) * 100.0
        ));
        if change > threshold {
            needs.push((
                format!("`{stage}` under `{preset}` grew by {:.2}%", change * 100.0),
                stage.to_owned(),
            ));
        }
    }
    (table, needs)
}

/// The fraction by which `before` grew to `after`.
fn growth(before: u64, after: u64) -> f64 {
    after as f64 / before as f64 - 1.0
}

/// Whether `needs` pass: with none, or with a reason in `description` that names each.
fn verdict(
    needs: &[(String, String)],
    description: &str,
    threshold: f64,
) -> io::Result<(Verdict, String)> {
    if needs.is_empty() {
        return Ok((
            Verdict::Passed,
            format!(
                "No stage grew by more than {}%",
                (threshold * 10_000.0).round() / 100.0
            ),
        ));
    }
    let items = needs
        .iter()
        .map(|(item, _)| item.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    // A reason covers only what it names, so one about the driver waives no stage's growth.
    let reason = reason(description);
    let mut unnamed: Vec<&str> = needs
        .iter()
        .map(|(_, word)| word.as_str())
        .filter(|word| !reason.as_deref().is_some_and(|reason| names(reason, word)))
        .collect();
    unnamed.dedup();
    let ask = "state why in a line of the pull request's description, outside code and comments, that starts with `Instructions:`, gives a reason of three words or more, and names each stage that grew and `driver` for a change to the driver";
    let lacking = unnamed
        .iter()
        .map(|word| format!("`{word}`"))
        .collect::<Vec<_>>()
        .join(", ");
    match reason {
        Some(reason) if unnamed.is_empty() => Ok((
            Verdict::Accepted,
            format!("Accepted, as the pull request states, \"{reason}\": {items}"),
        )),
        Some(reason) => Err(io::Error::other(format!(
            "{items}; {ask}: its reason, \"{reason}\", does not name {lacking}"
        ))),
        None => Err(io::Error::other(format!(
            "{items}; {ask}: no line of it gives one"
        ))),
    }
}

/// Whether `reason` names `word`, as a word of its own in any case.
fn names(reason: &str, word: &str) -> bool {
    reason
        .split(|character: char| !character.is_alphanumeric())
        .any(|each| each.eq_ignore_ascii_case(word))
}

/// The reason that `body`, a pull request's description, gives for a regression: what follows `Instructions:` on each line that starts with it, outside fenced code and HTML comments, which a template's hidden text is, but for one under three words, as a placeholder such as `n/a` or `TODO` is, joined by semicolons.
fn reason(body: &str) -> Option<String> {
    let mut reasons = Vec::new();
    let mut fence: Option<&str> = None;
    let mut comment = false;
    for line in body.lines() {
        if let Some(open) = fence {
            let line = line.trim();
            if line.starts_with(open) && line.trim_end_matches(open).is_empty() {
                fence = None;
            }
            continue;
        }
        // The line's text outside comments, which can span lines.
        let mut visible = String::new();
        let mut rest = line;
        loop {
            let (marker, inside) = if comment {
                ("-->", true)
            } else {
                ("<!--", false)
            };
            let Some(at) = rest.find(marker) else {
                if !inside {
                    visible.push_str(rest);
                }
                break;
            };
            if !inside {
                visible.push_str(&rest[..at]);
            }
            comment = !comment;
            rest = &rest[at + marker.len()..];
        }
        let visible = visible.trim();
        if let Some(marker) = ["```", "~~~"]
            .into_iter()
            .find(|marker| visible.starts_with(*marker))
        {
            fence = Some(marker);
        } else if let Some(reason) = visible.strip_prefix("Instructions:").map(str::trim)
            && reason.split_whitespace().count() >= 3
        {
            reasons.push(reason.to_owned());
        }
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Run `command`, failing unless it succeeds.
fn run(command: &mut Command) -> io::Result<()> {
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{command:?} failed: {status}")))
    }
}

#[cfg(test)]
mod tests;
