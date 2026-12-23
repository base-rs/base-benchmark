# Using the Shared Benchmark Tooling

Use this guide to add a workload to a Base project and collect it with `base-benchmark`. The `base-project-benchmarks` and `base-project-performance` skills remain the methodology authority: where packages live, how to control the host, what to measure, and how to report. This guide covers how the tooling implements that.

## Write a workload binary

Put the workload in an unpublished `benchmarks/<subject>/` workspace package, named `<project>-benchmark-<subject>`, that depends on the measured library and on `base-benchmark` with `default-features = false`. That provides records, `Interval`, and `Window` without linking the runner into the measured binary. Tests that drive the binary through the runner can enable the default `runner` feature as a dev-dependency. This relies on Cargo's feature resolver 2 or later, the default since edition 2021, which keeps dev-dependency features out of ordinary builds.

```toml
[dependencies]
base-benchmark = { version = "0.1", default-features = false }

[dev-dependencies]
base-benchmark = "0.1"
```

The binary parses its own options, prepares inputs and checks correctness outside the measured interval, then writes one record to stdout:

```rust,ignore
use base_benchmark::{Interval, Metric, ProcessRecord, Unit};

let interval = Interval::start()?;
for _ in 0..iterations {
    operation(std::hint::black_box(&input));
}
let sample = interval
    .finish(iterations)?
    .with(Metric::total("output_bytes", Unit::Bytes, bytes_per_operation * iterations));
ProcessRecord::new("project/subject", serde_json::to_value(&configuration)?)
    .with_signature(format!("{length}:{checksum:016x}"))
    .with_sample(sample)
    .emit(&mut std::io::stdout())?;
```

- `Interval` reports measured-phase wall time, total CPU time, user and system CPU time, and voluntary and involuntary context switches. Total CPU time has microsecond resolution. Linux divides it between user and system time by scheduler ticks, so the split is declared with 10 ms resolution. Report project metrics as totals over the measured operations; summaries divide them by `operations`.
- Mark metrics that cover more than the measured operations with `Phase::Process` or `Phase::Attached`; those are never normalized. `Metric::mean` values are reported as they are, and so are `Metric::quantile` values, such as a 99th percentile latency with quantile 0.99. Values at different quantiles are different definitions, so a subject that reports another quantile under the same name is flagged rather than compared. Like every metric, a subject's quantile is the median, over its processes, of each process's median sample, not a quantile of every observation pooled together.
- Declare a direction, such as `lower_is_better()`, so paired changes can be counted as better or worse. Neutral metrics, such as output size, are summarized but not compared. Declare `with_resolution` for quantized metrics; the default is one unit.
- Put every parameter that changes the work in `parameters`. The runner rejects a campaign in which two artifacts run the same variant with different parameters, for example after a candidate changed a default.
- Set a signature only when equal values mean equivalent work. Every record in a campaign must report the same workload name and the same signature, or all omit it. Omit it when variants legitimately produce different output.
- Exit unsuccessfully, without a record, on any correctness failure. The runner treats a nonzero exit, a timeout, an invalid record, extra output, or a descendant that leaves the process group and keeps its output open as a failed sample, and stops the campaign.
- For tests of error paths, start the interval with `Interval::start_with` and an injected `ResourceSource`. `Workspace::smoke_executable` runs every scenario once against a binary built by Cargo, such as `CARGO_BIN_EXE_<name>` in the workload's own tests.

## Declare scenarios

```toml
[package.metadata.base-benchmark]
smoke-arguments = ["--iterations", "3", "--warmup", "1"]
measure-arguments = ["--iterations", "10000"]
variants = [{ name = "reference", arguments = ["--variant", "reference"] }, { name = "engine", arguments = ["--variant", "engine"] }]

[[package.metadata.base-benchmark.scenario]]
name = "list"
arguments = ["--workload", "list", "--items", "32"]
```

Keys are `binary` (needed only with several binary targets), `profile` (default `release`), `features`, `arguments` (prepended to every scenario's), `smoke-arguments`, `measure-arguments`, `variants`, and `baseline` (default: the first variant). A scenario can replace `smoke-arguments`, `measure-arguments`, `variants`, `baseline`, and `features`. Unknown keys are errors.

A scenario that needs other features, such as a diagnostic build that counts allocations or reports internal statistics, sets its own `features`. Preparation builds each tree once for every distinct feature set of the scenarios it prepares, and a run uses only the builds with exactly its scenario's features. Timed scenarios keep the package's features, so a diagnostic feature never reaches their builds. `--scenario NAME`, repeatable, prepares only the feature sets those scenarios need; a run of a scenario whose features were not prepared fails and says so. Each subject runs `arguments`, then its variant's arguments, then the smoke arguments in smoke mode or the measure arguments otherwise, so the two never collide.

## Declare a multi-process scenario

A scenario can declare **roles**, each one process, in its own process group, for every sample: **services**, such as a server, and exactly one **driver**, such as a load client. Exactly one role runs the **subject**, the artifact and variant being compared, with the scenario's `arguments`, its variants', and its `smoke-arguments` or `measure-arguments`, as a single-process scenario runs it; every other role runs the same program with the same arguments for every subject, so variants change only the subject. A role runs one of:

- the subject, with `subject = true`;
- a **helper**, a binary of a workspace package, with `binary = "NAME"`, of this package unless `package = "PACKAGE"` names another, built with `features` if given. Preparation builds each helper once, from the baseline tree, never salted for layout replicas, and every subject runs that same executable;
- an **external program**, with `external = "NAME"`, whose path on the measuring host each run gives with `--program NAME=PATH`, never in package metadata. The plan records its resolved path and SHA-256, and the campaign verifies its hash before every sample. Once the campaign holds the host lock, it runs the program with `--version`, on the CPUs of the role that runs it, and records the first line it prints, on stdout or else stderr, in the plan in `metadata.json`, or that its version is unknown when it fails, takes more than 10 seconds, or prints nothing.

A load client published separately, such as [base-benchmark-load](https://github.com/base-rs/base-benchmark-load), is by default an external program installed at a pinned version, for example with `cargo install --locked --root tools base-benchmark-load@VERSION` and `--program load=tools/bin/base-benchmark-load`. Alternatively, a workspace package can depend on it at a pinned version and wrap its library entry point, `base_benchmark_load::command`, in a binary that a role runs as a helper; it is then built with the workspace's toolchain and lockfile.

```toml
[[package.metadata.base-benchmark.scenario]]
name = "hello"
variants = [{ name = "native", arguments = ["base-native"] }, { name = "hyper", arguments = ["hyper-tokio"] }]

[[package.metadata.base-benchmark.scenario.role]]
name = "server"
kind = "service"
subject = true
ready = "{address}"

[[package.metadata.base-benchmark.scenario.role]]
name = "client"
kind = "driver"
external = "load"
invalid-responses = "responses_invalid"
arguments = ["closed", "--address", "{server.address}", "--connections", "64"]
smoke-arguments = ["--duration", "200ms"]
measure-arguments = ["--warmup", "2s", "--duration", "8s"]
```

Each sample is one **session**. Every executable is verified first, external programs included. Services start in declared order, and each is waited on until it prints, on stdout, a line matching its `ready` pattern, within `ready-timeout-seconds` (10 by default). A pattern matches a whole line: text outside braces must appear exactly, and each `{NAME}` captures a non-empty part; two captures need text between them. Earlier captures take precedence, each taking the longest part that lets the rest of the line match, so `listening on {host}:{port}` splits `listening on [::1]:8080` at its last colon. Matching takes time linear in the line's length, and lines longer than 64 KiB never match. `{{` and `}}` are literal braces. Later roles receive captured values in their arguments as `{ROLE.NAME}`, so endpoints, such as the address a server bound to port 0, are passed on rather than fixed in advance. Braces in the arguments of a multi-process scenario's roles, the subject's included, follow the same rule: write `{{` and `}}` for literal braces, as in `{{"to":"{server.address}"}}`; any other brace, and a reference to a value that no service started before the role captures, is an error when the scenario is planned. Then the driver runs to completion, and the services are stopped in reverse order: by default with `SIGTERM` to the service's process group, then `SIGKILL` to the group if it has not exited after `stop-grace-seconds` (10 by default). `stop` names another signal, `SIGINT`, `SIGHUP`, `SIGQUIT`, `SIGUSR1`, or `SIGUSR2`, or is `"exit"` for a service that exits by itself once the driver has finished. Drivers have no `ready` or `stop`.

- **The sample.** The driver writes the sample's record, exactly as a single-process workload does: its operations, its workload name, signature, and parameters, which the campaign checks as it checks any workload's. Leave values that change between samples without changing the work, such as the server's address, out of its parameters.
- **The measured window.** The driver marks when its counted operations start, after its connections are established and its warmup is done, and when they end. The runner sets `BASE_BENCHMARK_CONTROL=stdio` in the driver's environment, and the plan records it with the driver's role; the driver then writes `base-benchmark window start` and `base-benchmark window stop` on stdout as whole lines, each ending in a newline and flushed when it is sent, before any output of its record, and the runner writes `base-benchmark window started` to the driver's stdin once it has snapshotted every service, then closes the driver's stdin, so that is the only line the driver reads there. `base_benchmark::Window`, available with `default-features = false`, does this: `Window::from_environment()?` is `None` outside the runner, so the driver also runs by hand; `start_acknowledged()` waits for the acknowledgement, so the snapshot precedes the first counted operation, and `start()` does not; `stop()` never waits. A driver that sends no markers, sends one twice, stops before it starts, writes another line beginning `base-benchmark window`, writes a marker after output of its record, or ends its output with a marker without a newline fails its sample.
- **Service CPU.** Each service's CPU time between the markers, from its process CPU-time clock, every thread included but not its child processes, so for a server that forks workers, such as nginx, only the master's time is counted, and summaries warn that it covers only each service's own process, and the kernel's user and system split, at the clock tick's resolution, is journalled as the service's `window` metrics, in the `window` phase. It is the time the kernel accounts to the service's own threads: softirq processing done on its behalf, such as receiving and sending its network traffic, and other interrupt time are not included. For a network server that can be a large share of its cost, about a quarter of base-http's hello server's CPU in one measurement, so CPU per request understates it; whether to measure such time is an open question in [design/roles.md](https://github.com/base-rs/base-benchmark/blob/main/design/roles.md). Summaries show them as `ROLE/cpu_time`, `ROLE/user_cpu_time`, and `ROLE/system_cpu_time` totals, and each divided by the driver's operations as `ROLE/cpu_time_per_operation` and so on, marked `ns/op, approximate`: CPU per request, approximate because the window's edges, failed requests, and work such as draining after the stop marker are not exactly the counted operations. No other value of a service is divided.
- **Launch controls.** Every role starts as a single-process workload does: a cleared, recorded environment with its own stack padding, and the workspace root as its working directory. Every role, like every workload, also starts with the stop signals at their default dispositions and unblocked, even when `base-benchmark` itself started with them ignored, as under `nohup`, or blocked, as a launcher's signal mask passes to what it starts. The subject and helpers are staged under equal-length paths; external programs run from their resolved paths.
- **Placement.** `--role-cpus ROLE=CPUS`, once for each role, pins each role to its own CPUs; `--cpus` places only single-process scenarios. Recorded campaigns need a CPU set for every role, and summaries warn about roles without one. Two roles share a physical core when their CPU sets include the same logical CPU or SMT siblings, as the measuring host reports them, and then contend for it, which on a small host can dominate the result. Recorded campaigns refuse such sharing, and CPUs whose siblings the host does not report, and screening campaigns warn about them, when they start and in their summaries, unless the scenario declares `shared-placement = true`, for example to model a contended cloud host; its reports then label the placement as deliberately shared, and neither check applies. Only what the host reports can be checked: a virtual machine that hides SMT from its guest reports each virtual CPU as a core of its own, even when two are siblings on the host underneath. A role placed on a CPU that does not exist or is offline fails when the campaign is planned, in every mode. On a host with 4 cores and 8 threads, for example, the client on one physical core and the server on two or three others, with no role on another's SMT sibling, avoids sharing.
- **Deadline.** `--timeout-seconds` covers the whole session. When it passes, when the run is cancelled, or when any role fails, every role's process group still running is killed, in reverse start order, and every role is reaped, also in reverse start order, before the host lock is released.
- **Failures.** A service that never prints its ready line, exits before it is stopped (or, for `stop = "exit"`, before the driver has finished), or does not stop successfully, and a driver that exits unsuccessfully or writes an invalid record, stop the run with an error naming the role, as a failed sample does. A service that prints its ready line and has exited by the time it is to be stopped has exited before it was stopped, even if its exit is noticed before its ready line is read; one that exits without printing it has exited before it was ready. A service still running when its stop signal is sent is judged by how it then stops, so one that exits by itself with status 0 at that moment cannot be told apart from one that stopped successfully. A service stops successfully when it exits with status 0 or dies from its stop signal. A service killed after its grace period is journalled as `killed_after_grace` and does not fail the sample.
- **Request errors and invalid responses.** A sample's operations are its driver's successful operations only, so throughput, and every per-operation value, the driver's own included, is per successful operation; summaries of multi-process scenarios say so. Request errors the driver counts, such as timeouts and resets by kind, are ordinary metrics of its record, reported per success. Responses that fail the driver's validation are different: the driver role's `invalid-responses` names the total of its record that counts them, such as base-benchmark-load's `responses_invalid`, and a record without it fails the sample. In screening, a sample with any keeps its numbers, and the summary reports every comparison involving its subject as invalid, with no metrics, and warns first; a recorded campaign fails on any, rather than dropping the sample, which would choose which rounds count.
- **The journal.** Each sample of `samples.jsonl` lists every role, also when the sample failed: its command with captured values, CPUs, stack padding, executable hash, host, ready line and captures, exit status, and the end of its stderr, and for a service, of its stdout before the ready line. The plan in `metadata.json` records each external program's resolved path, SHA-256, and version, and a program changed during the campaign fails it.

For example, on a host with 4 cores and 8 threads whose SMT siblings are CPUs `N` and `N + 4`:

```sh
cargo install --locked --root tools base-benchmark-load@VERSION
base-benchmark prepare --tree main=../main --tree candidate=. --scenario hello
base-benchmark run hello --artifacts target/base-benchmark/prepared-TIME/artifacts.json --program load=tools/bin/base-benchmark-load --role-cpus client=1 --role-cpus server=2,3
```

## Run it

Add the Bake tasks to the private `bake/` package with `cargo add --manifest-path bake/Cargo.toml bake-benchmark` and `cargo bake --regenerate`. The `base-benchmark` command offers the same operations, options, and defaults; only the spelling differs where Bake has its own conventions. Run `cargo bake benchmark:run --help` or `base-benchmark help` for every option.

| Task | Purpose |
| --- | --- |
| `benchmark:list` | Show discovered suites, scenarios, variants, and each scenario's resolved baseline. Nothing is built. |
| `benchmark:smoke` | Build the current tree and run every scenario once with smoke arguments. Not performance evidence; no comparisons are computed. |
| `benchmark:prepare --tree LABEL=PATH ...` | Build trees, baseline first, into frozen artifacts plus `--replicas N` layout replicas of the baseline (one by default for two or more trees, otherwise none), once for each feature set of the scenarios, or of those named with `--scenario`. `--overlay true` builds every tree with this workspace's workload package. Writes `artifacts.json`. |
| `benchmark:run SCENARIO --artifacts FILE` | Collect `--rounds` seeded random rounds under the host lock. `--mode` is `screening` (default) or `recorded`. `--cpus` pins workloads, and `--role-cpus ROLE=CPUS` each role of a multi-process scenario; `--program NAME=PATH` gives an external program's path; `--perf-event` adds whole-process counters to single-process scenarios; `--stack-padding false` disables stack padding. |
| `benchmark:summarize DIR` | Regenerate `summary.json` from a complete campaign's raw samples. |

### Comparing revisions with the current workload

Scenario arguments always come from the current workspace, so every tree must contain a workload that accepts them. To compare revisions from before the workload existed, or with an older version of it, prepare with `--overlay true`. Each tree is then copied to a sibling directory, so relative path dependencies still resolve, its workload package directory is replaced with this workspace's, and the copy is built. The trees themselves are never modified.

- **Lockfiles.** The copy is built without `--locked`, since the workload may need dependencies the tree's lockfile lacks. Its lockfile is first seeded with the current workspace's entries for packages the tree does not lock, so that the workload's new dependencies resolve to the current versions in every tree. Where the workload needs a newer version of a package the tree locks, Cargo upgrades it for the whole tree, including the library being measured. Each artifact lists such changes, and any added package that resolved differently from the current workspace, in `lockfile_changes`, and recorded campaigns refuse them: the tree is then not built as it was locked.
- **The tree's workspace.** It must list the package as a member, by name or with a glob, and define whatever the package inherits with `workspace = true`. Inherited dependencies take the tree's versions and features, and the tree's `[patch]` applies.
- **Provenance.** Each artifact records the overlaid package's path and Git state, read once per preparation, and recorded campaigns require it to be committed and unmodified. Reports name the overlaid package and the artifacts built with it, and list each artifact's lockfile changes, and `summary.json` records the same in `overlays`, so an overlaid comparison describes itself.

Every task except `summarize` accepts `--manifest-path` for a standalone workspace, such as a benchmark suite excluded from the main workspace. Relative paths are resolved against the project root. The first SIGINT, SIGTERM, or SIGHUP stops preparation, writing no manifest and reporting it as cancelled: after the build in progress, or at once when the signal reaches Cargo too, as Ctrl-C does; or it kills the running workload's process group and records the campaign as cancelled; a second signal exits immediately. This holds even when `base-benchmark` started with these signals blocked; signals it started with ignored, as `nohup` ignores `SIGHUP`, stay ignored on Linux.

Recorded runs require:

- at least 10 rounds;
- explicit CPU placement, for every role of a multi-process scenario, on separate physical cores unless the scenario declares shared placement, a `--decision-rule`, and `--idle-host true`;
- committed, unmodified trees and out-of-tree path dependencies;
- the same toolchain, Cargo version, build environment variables, and Cargo configuration for every artifact;
- a layout replica when comparing separately built trees.

All unmet prerequisites are reported together.

Preparation finds out-of-tree path dependencies with `cargo metadata`, once per tree, run in the tree so that its Cargo configuration applies: offline, then, if that fails, with network access, which it says first, since a fresh Cargo cache lacks packages that only other workspace members need. If it still cannot read them, it warns, with Cargo's errors from both attempts, and records them as unknown, which recorded runs refuse. A cancelled preparation does not try again with network access.

Progress and the human report go to stderr; Bake's result is a compact JSON object with the campaign directory, `summary.json` path, evidence class, and warnings.

### Measuring on another host

A dedicated, otherwise idle machine gives steadier results than a development one. `prepare`, `run`, and `smoke` accept `--host HOST`, an SSH destination, to run there:

```sh
base-benchmark prepare --host bench.local --tree main=../main --tree candidate=.
base-benchmark run periodic --host bench.local --artifacts target/base-benchmark/prepared-TIME/artifacts.json --cpus 2-5
base-benchmark summarize target/base-benchmark/periodic-screening-TIME
```

- **Mirrored paths.** Every local path a command names is mirrored on the host at `DIRECTORY/mirror/ABSOLUTE-PATH`, where `--remote-directory DIRECTORY` defaults to `.cache/base-benchmark` in the remote user's home. Paths are made canonical locally: inputs must exist, and an output's existing ancestors are resolved, so a path named through a symlink, such as `/tmp` on macOS, maps to the same mirror each time, and no mirror leaves the directory. Before the command, the workspace, each `--tree`, and the trees' path dependencies outside them are copied there with `rsync`, without their top-level `target` directories but with their Git state, deleting files that no longer exist locally. A tree that is a linked worktree, as `git worktree add` makes, has its repository mirrored too, and its mirror names the mirrored repository. Relative path dependencies resolve within the mirrors, but an absolute `path =` in a manifest names that path on the host, which is not mirrored. Mirrors are keyed by local paths alone, so machines or users that share a host account need their own `--remote-directory`.
- **Outputs come back.** Commands get an explicit `--output`, the same default directory a local run would use. Afterwards that directory is copied back, also when the command failed or was cancelled, so such campaigns can be inspected locally. A command that failed before creating it has nothing to copy back, so its own error is all that is reported. A mirrored output whose local copy is gone is cleared first, so the command sees a new directory. Downloaded artifact manifests and campaigns name the host's paths: run prepared artifacts on the same host, and summarize campaigns anywhere.
- **Interruption.** SIGINT, SIGTERM, or SIGHUP locally, or a dropped connection, sends the host's command SIGTERM, and the cancelled campaign is still copied back when the connection allows. A remote `prepare` stops after the build in progress. SSH can still prompt on the terminal, for example for a password. If the connection is lost before the output comes back, it remains only in the host's mirror; running again with the same `--output` clears it, so copy it first if it matters.
- **The command on the host.** By default the host runs the crates.io release of this version, installed with `cargo install --locked` under `DIRECTORY/tool` when it is missing; an unreleased build needs `--remote-program PATH`, a path on the host, such as a build of the same revision there. Remote scripts run with `sh` from standard input, whatever the remote user's login shell.
- **Other arguments** pass unchanged and are checked by the host's command. `--lock` and `--program` name files on the host; a relative one is relative to the remote user's home.
- **Requirements.** `ssh`, and `rsync` 3.2.3 or later, on both machines, and a POSIX shell and Cargo on the host. `BASE_BENCHMARK_SSH` and `BASE_BENCHMARK_RSYNC` name other local programs. The host lock, CPU placement, and the idle-host declaration all apply to the host. Preparation does not take the host lock, so prepare before measuring rather than during another campaign.
- **Host documents.** The hosts that Base projects measure on are each described once, in base-benchmark's [hosts](https://github.com/base-rs/base-benchmark/blob/main/hosts/readme.md): hardware, settings, how to measure there, and the commands that gathered them. Link to a host's document rather than repeat it, and record each benchmark's CPU placement on it, with the measurements behind it, with the benchmark.

## Gate pull requests on instruction counts

Times on a hosted CI runner mean little, but the user-space instructions that callgrind counts are deterministic on one host, for the same paths and the same toolchain. The instruction gate counts each stage of a project's driver at a base revision and at the working tree, in one run, and fails where a stage grows by more than the project's threshold, unless the pull request states why. It runs no workload binary through the runner and writes no campaign: a workload binary can serve as its driver.

### Write the driver

The driver is a binary or example that runs one stage on one workload under one preset per process, as its arguments say. Each stage is a function that callgrind counts, with everything it calls:

```rust,ignore
#[inline(never)]
fn stage_render(config: &Config, text: &str) -> usize {
    // Async code runs its executor inside the stage: an async function's state machine can be inlined into its caller.
    futures::executor::block_on(render(config, text))
}
```

- Callgrind starts counting on entry to a function whose name matches `*::FUNCTION`, the last component of its path, and stops on its return, so that no function nested in it, such as a closure, or an executor or thread-local access instantiated with the stage's own types, matches too.
- The stage function must not be inlined, which would leave nothing to match, nor generic, whose instances' names end in their type arguments, nor recursive, since each nested entry toggles counting.
- A stage that counts nothing, as where its function is renamed or inlined, fails the gate. Prepare inputs and check correctness outside the stage.

### Declare the gate

In the workspace root's `Cargo.toml`, which `cargo package` leaves out of published packages:

```toml
[workspace.metadata.base-benchmark.instructions]
package = "project-benchmark-rendering"
driver = { binary = "project-benchmark-rendering" }  # or { example = "NAME" }
driver-paths = ["benchmarks/rendering"]  # files or directories copied from the working tree over the base
threshold = 0.01                         # required: 1%
workloads-command = ["cp", "benchmarks/rendering/instructions.json", "{directory}/workloads.json"]
```

`workloads-command` is run once, in the working tree, to write the runs to `{directory}/workloads.json`, in a directory it empties first. It can copy a committed file, as above, or generate the runs and their inputs. `{directory}` in the command and in each run's arguments is that directory, so inputs can be files there. Its output goes to stderr. Each run is the driver's arguments for one stage on one workload under one preset:

```json
[
  { "stage": "list", "preset": "engine", "workload": "plain", "function": "stage_measured",
    "arguments": ["--iterations", "100", "--workload", "list", "--variant", "engine", "--corpus", "plain"] }
]
```

- A run's `function` defaults to `stage_STAGE`. Stage names are words of ASCII letters and digits, the words a reason names them by, and `driver` is reserved. No stage, preset, and workload are run twice.
- Each stage under each preset is gated alone, over the geometric mean of its workloads, in the order the runs first name them. The geometric mean dilutes a cost that only some of the workloads bear; the table names each row's largest change.

### Run it

```sh
cargo bake benchmark:instructions --base main --description description.md --summary "$GITHUB_STEP_SUMMARY"
base-benchmark instructions --base main --description description.md
```

Both unpack `--base` with `git archive`, giving every file the time it is unpacked so that Cargo builds the base afresh, copy the working tree's driver over the base's, refusing a symbolic link in the base at or above a driver path, and build each tree with `$CARGO`, or else `cargo`, into its own target directory under `target/base-benchmark/instructions`, kept from run to run. Where the base cannot build the working tree's driver and has a driver of its own, each tree runs its own. Callgrind, `valgrind` on `PATH`, counts the runs in batches of as many as there are CPUs. The table goes to stderr and is appended to `--summary`; the result, on stdout for the command, is `passed` or `accepted` with a message.

A stage under a preset whose geometric mean grew by more than the threshold, or a changed driver, needs a reason: a line of the description, outside fenced code and HTML comments, that starts with `Instructions:`, gives three words or more, and names each such stage, and `driver` for a changed driver. A reason covers only what it names, and several such lines are read together. The gate fails with each item that needs a reason and what the reason lacks.

In CI, run it on each pull request against its first parent, with `fetch-depth: 2`, and again whenever the description is edited, so that a new reason is read: the `edited` event of `pull_request`.

### Counts compare only within a run

The counts are deterministic on one host, for the same paths and the same toolchain, and the gate compares two trees counted in one run. Counts from different runs are not comparable to the instruction:

- **The host's CPU.** glibc chooses its string and memory routines by the CPU's features, so a host with others runs different instructions; hiding CPU features from glibc moved cells by up to 0.94%.
- **The paths.** The length of the driver's arguments, the executable's path and a workload's, moves where its allocations fall, and with them the counts, by up to about 0.07% in base-markdown's workloads. Both trees therefore run from paths of the same length, `target-base` and `target-head`, with the same workload files; a checkout elsewhere, or another work directory, counts differently.
- **The toolchain.** Both trees are built with the same one in a run, and another compiles differently.

### What it cannot see

Instruction counts are not times. The gate sees instructions added above about the threshold of a stage's geometric mean, also in stages that a change reaches only through how shared code is compiled, and the allocator's own, since `malloc` and `free` run in user space.

- It does not see a branch or two per call, which is a fraction of a percent unless the stage does little else.
- It does not see costs under the threshold that pass one pull request at a time.
- It does not see a cost that one workload of several bears below about the threshold times their number.
- It does not see the kernel's work, system calls and page faults, nor the hardware's, cache misses and branch mispredictions, which can make a change slower without an instruction more.
- It does not see contention or waiting, nor anything outside the stage functions.

Memory layout does move counts, as above, and a small source change can move them by a few tenths of a percent either way, as the compiler inlines differently. Time what the gate cannot see with `benchmark:run`.

## How samples are launched

Code and stack layout can change a program's speed as much as a real optimization. Each sample therefore starts under controlled conditions:

- The host lock is `/tmp/base-benchmark-host.lock`, independent of `$TMPDIR`, and every user can take it. Under a private `/tmp`, pass a shared `--lock` explicitly.
- Every executable is staged under the campaign's `bin/` directory with a name of the same length, so the path copied onto the initial stack does not depend on the artifact's label.
- The environment contains only `PATH` and `LC_ALL=C`, plus, outside recorded campaigns, `LLVM_PROFILE_FILE` when the collector has it, so that coverage runs, such as a workload test that smokes its scenarios under `cargo llvm-cov`, collect the workload's profiles. The working directory is the workspace root. The campaign metadata records both.
- Stack padding adds `BASE_BENCHMARK_STACK_PADDING` with a random length from 0 to 4095 bytes, drawn from the campaign seed, so stack alignment varies between processes rather than being fixed for a build. The length is journalled with each sample.
- Layout replicas rebuild the baseline's source at other paths. A different path alone usually gives an identical executable, since Cargo identifies workspace members by their relative paths, so every crate of a replica is also built with a distinct `-C metadata` salt, which changes symbol hashes and therefore code layout throughout. A `RUSTC_WRAPPER` script adds it, running in turn the wrapper the build would otherwise use, such as sccache, found as Cargo finds it: `RUSTC_WRAPPER`, then `CARGO_BUILD_RUSTC_WRAPPER`, then `build.rustc-wrapper` in the Cargo configuration nearest the tree, then `$CARGO_HOME`'s, including files they `include`. Relative paths resolve as Cargo resolves them, and `--config` arguments do not apply, since preparation never passes any. A compilation cache keys on the compiler's arguments, which include the salt, so it never returns an unsalted build for a replica. The script lives in the replica's own target directory, inside the preparation's new output directory; Cargo does not hash a `RUSTC_WRAPPER`'s path, so a replica's executable depends only on its salt and the chained wrapper, and each artifact records its salt. Each replica is one more sample of build layout; several give a better estimate of how much layout alone moves a result. A summary warns about any replica that is still byte-identical to its baseline. Salting needs Unix; elsewhere replicas are unsalted.

## Interpret the results

Read warnings first. Each names every metric with the same hazard in one comparison or subject, and they are ordered by hazard: build layout first, such as a variant comparison whose sign reverses in the layout replica, then metric definitions, campaign controls, and last, metrics that changed in both directions. Interpret a candidate change against:

- the layout replicas' changes in the same rounds;
- the spread across rounds;
- the consistency of its direction, and the sign test.

A change within the replicas' range, a variant result that reverses in the replica, or a metric that moves both ways is not evidence of improvement. A comparison marked invalid, because a subject's driver counted invalid responses, is no comparison at all. A service's CPU per request is approximate, and leaves out softirq time spent on its behalf, so compare it between subjects measured alike rather than read it as the service's whole cost. Differences smaller than a metric's resolution count as ties. A percentage change is shown only when every round's baseline is at least 100 resolution quanta; otherwise the metric is reported as unresolved, with differences only. Counts are never shown as percentages. The sign test is the exact two-sided probability of a split at least as uneven if better and worse rounds were equally likely; it ignores magnitudes and is not corrected for the many metrics in one report. With five rounds it cannot fall below 0.0625.

Screening results are triage. Recorded results still need the predeclared rule and an investigation record, kept alongside the campaign directory. Before committing a campaign directory, check `metadata.json`: it records the collector's `PATH`, host name, and invocation.
