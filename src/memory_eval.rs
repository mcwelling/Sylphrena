//! `syl memory-eval <tasks.toml>`: does memory help on your own tasks?
//!
//! Each task runs several times with memory and as often without
//! (`--no-memory`), in a scratch clone of the project with a container of
//! its own, and a command of yours decides whether it worked:
//!
//! ```toml
//! runs = 3
//! timeout_minutes = 20
//!
//! [[task]]
//! name = "fix-flaky-test"
//! prompt = "tests/pool.rs fails now and then. Fix it."
//! check = "cargo test --test pool"   # passes when it exits 0
//! commit = "HEAD~3"                  # where to start (default: HEAD)
//! ```
//!
//! Every run calls the model, so this costs money and asks first. The check
//! runs in the container: the code it tests was written by the agent.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use syl_container::{shell_quote, Container};
use syl_core::api::types::Usage;
use syl_core::config::{build_config, AppConfig, CliArgs};
use syl_core::memory::{Memory, MemoryStore, Scope};
use syl_core::pricing::compute_cost_usd;
use syl_core::session::one_line;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tasks {
    #[serde(default = "three")]
    pub runs: usize,
    #[serde(default = "twenty")]
    pub timeout_minutes: u64,
    #[serde(rename = "task")]
    pub tasks: Vec<Task>,
}

fn three() -> usize {
    3
}

fn twenty() -> u64 {
    20
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub name: String,
    pub prompt: String,
    pub check: String,
    #[serde(default = "head")]
    pub commit: String,
}

fn head() -> String {
    "HEAD".to_string()
}

pub fn parse_tasks(text: &str) -> Result<Tasks> {
    let t: Tasks = toml::from_str(text)?;
    if t.tasks.is_empty() || t.runs == 0 {
        bail!("there must be at least one [[task]] and one run");
    }
    for (i, task) in t.tasks.iter().enumerate() {
        if t.tasks[..i].iter().any(|o| o.name == task.name) {
            bail!("two tasks are named {:?}", task.name);
        }
        if task.prompt.trim().is_empty() || task.check.trim().is_empty() {
            bail!("task {:?} needs a prompt and a check", task.name);
        }
    }
    Ok(t)
}

/// How one run went.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub passed: bool,
    /// The run itself broke (an API error, a timeout): it counts for
    /// neither side.
    pub broke: Option<String>,
    pub usage: Usage,
    pub cost_usd: f64,
    pub subscription: bool,
    pub requests: usize,
    /// Times a memory was opened.
    pub opened: usize,
    pub seconds: u64,
}

#[derive(Debug, Clone)]
pub struct Run {
    pub task: String,
    pub memory: bool,
    pub round: usize,
    pub outcome: Outcome,
}

/// Add what one line of `syl -p --output json` says to `out`. Subagents'
/// tokens are priced as the main model's.
pub fn count_event(line: &str, model: &str, out: &mut Outcome) {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return };
    let ev = if v["type"] == "subagent" { &v["event"] } else { &v };
    match ev["type"].as_str() {
        Some("usage") => {
            let n = |k: &str| ev["request"][k].as_u64().unwrap_or(0);
            let u = Usage {
                input_tokens: n("input_tokens"),
                output_tokens: n("output_tokens"),
                cache_read_tokens: n("cache_read_tokens"),
                cache_write_tokens: n("cache_write_tokens"),
            };
            if !out.subscription { out.cost_usd += compute_cost_usd(&u, model); }
            out.usage.input_tokens += u.input_tokens;
            out.usage.output_tokens += u.output_tokens;
            out.usage.cache_read_tokens += u.cache_read_tokens;
            out.usage.cache_write_tokens += u.cache_write_tokens;
            out.requests += 1;
        }
        Some("tool_call_finished") if ev["name"] == "memory_read" && ev["is_error"] == false => out.opened += 1,
        _ => {}
    }
}

/// The chance of a split at least this uneven among the pairs where only
/// one side passed, if memory made no difference (an exact sign test).
pub fn chance(only_with: usize, only_without: usize) -> f64 {
    let n = only_with + only_without;
    if n == 0 {
        return 1.0;
    }
    let mut term = 0.5f64.powi(n as i32);
    let mut tail = 0.0;
    for k in 0..=only_with.min(only_without) {
        tail += term;
        term *= (n - k) as f64 / (k + 1) as f64;
    }
    (2.0 * tail).min(1.0)
}

/// The result, as a table and a sentence.
pub fn report(runs: &[Run]) -> String {
    let subscription = runs.iter().any(|r| r.outcome.subscription);
    let mut names: Vec<&str> = Vec::new();
    for r in runs {
        if !names.contains(&r.task.as_str()) {
            names.push(&r.task);
        }
    }
    let side = |task: Option<&str>, memory: bool| {
        let of: Vec<&Outcome> = runs
            .iter()
            .filter(|r| r.memory == memory && r.outcome.broke.is_none() && task.is_none_or(|t| t == r.task))
            .map(|r| &r.outcome)
            .collect();
        let n = of.len();
        let passed = of.iter().filter(|o| o.passed).count();
        let mean = |f: &dyn Fn(&Outcome) -> f64| if n == 0 { 0.0 } else { of.iter().map(|o| f(o)).sum::<f64>() / n as f64 };
        let price = if subscription { "ChatGPT plan".to_string() } else { format!("${:.3}", mean(&|o| o.cost_usd)) };
        format!("{passed}/{n} passed, {price}, {:.0} requests, {:.0}s", mean(&|o| o.requests as f64), mean(&|o| o.seconds as f64))
    };
    let mut out = String::from("Per run, on average:\n");
    for t in names.iter().map(|t| Some(*t)).chain([None]) {
        out.push_str(&format!("\n{}\n  with memory     {}\n  without memory  {}\n", t.unwrap_or("ALL TASKS"), side(t, true), side(t, false)));
    }
    let (mut with, mut without, mut pairs) = (0, 0, 0);
    for a in runs.iter().filter(|r| r.memory && r.outcome.broke.is_none()) {
        let b = runs.iter().find(|b| !b.memory && b.task == a.task && b.round == a.round && b.outcome.broke.is_none());
        let Some(b) = b else { continue };
        pairs += 1;
        match (a.outcome.passed, b.outcome.passed) {
            (true, false) => with += 1,
            (false, true) => without += 1,
            _ => {}
        }
    }
    let p = chance(with, without);
    out.push_str(&format!(
        "\nOf {pairs} pairs, memory alone passed {with} and no memory alone passed {without}. "
    ));
    out.push_str(&if with + without == 0 {
        "No difference.".to_string()
    } else if p < 0.05 {
        format!("A split this uneven would come up {:.1}% of the time by chance.", p * 100.0)
    } else {
        format!("A split this uneven would come up {:.0}% of the time by chance, so this doesn't settle it.", p * 100.0)
    });
    let broke: Vec<String> = runs
        .iter()
        .filter_map(|r| r.outcome.broke.as_ref().map(|b| format!("  {} (round {}, memory {}): {}", r.task, r.round + 1, if r.memory { "on" } else { "off" }, one_line(b, 200))))
        .collect();
    if !broke.is_empty() {
        out.push_str(&format!("\n\nLeft out, because the run itself broke:\n{}", broke.join("\n")));
    }
    let opened: usize = runs.iter().map(|r| r.outcome.opened).sum();
    out.push_str(&format!("\nMemories were opened {opened} time(s)."));
    if !subscription {
        out.push_str(&format!(" Total cost: about ${:.2}.", runs.iter().map(|r| r.outcome.cost_usd).sum::<f64>()));
    }
    out
}

/// The scratch clone the runs happen in.
pub struct Scratch {
    pub dir: PathBuf,
    container: Arc<Container>,
    store: MemoryStore,
    memories: Vec<Memory>,
    exe: PathBuf,
    provider: String,
    model: String,
    timeout: Duration,
}

impl Scratch {
    /// Clone `project` into `dir`, with its config and the memories in use.
    pub fn new(
        project: &Path,
        dir: &Path,
        exe: &Path,
        user_dir: Option<&Path>,
        timeout: Duration,
        cli: &CliArgs,
        container: impl FnOnce(&Path, &AppConfig) -> Container,
    ) -> Result<Self> {
        // Only the user's: the clone holds their code, and sessions.
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(dir).with_context(|| format!("couldn't create {}", dir.display()))?;
        }
        let git = |args: &[&str]| -> Result<()> {
            let out = std::process::Command::new("git").args(args).output().context("git")?;
            if !out.status.success() {
                bail!("git {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(())
        };
        let (from, to) = (project.to_string_lossy(), dir.to_string_lossy());
        git(&["clone", "--quiet", "--no-hardlinks", &from, &to])?;
        // Nothing a run does can reach the project through it.
        git(&["-C", &to, "remote", "remove", "origin"])?;
        // The project may keep parts of .syl in git. Leave them out of every
        // checkout: it is read-only in the container, where checkouts run,
        // and the memories are put there by `reset`.
        git(&["-C", &to, "config", "core.sparseCheckout", "true"])?;
        git(&["-C", &to, "config", "sparse.expectFilesOutsideOfPatterns", "true"])?;
        std::fs::create_dir_all(dir.join(".git/info"))?;
        std::fs::write(dir.join(".git/info/sparse-checkout"), "/*\n!/.syl/\n")?;
        git(&["-C", &to, "read-tree", "-mu", "HEAD"])?;
        let syl = dir.join(".syl");
        std::fs::create_dir_all(&syl)?;
        if let Ok(config) = std::fs::read_to_string(project.join(".syl/config.toml")) {
            std::fs::write(syl.join("config.toml"), config)?;
        }
        let config = build_config(cli, &syl);
        if !config.memory {
            bail!("memory is turned off in config.toml, so there is nothing to compare");
        }
        if let Some(n) = config.untrusted_notice() {
            // Trust is for one directory. Both sides go without, alike.
            eprintln!("[syl] in the scratch clone, for both sides: {n}");
        }
        let memories = MemoryStore::new(project, user_dir).approved().into_iter().filter(|m| m.scope == Scope::Project).collect();
        Ok(Scratch {
            container: Arc::new(container(dir, &config)),
            store: MemoryStore::new(dir, user_dir),
            memories,
            exe: exe.to_path_buf(),
            provider: config.provider,
            model: config.model,
            timeout,
            dir: dir.to_path_buf(),
        })
    }

    /// Put the clone back to the task's start, and `.syl` to the start of a
    /// run: the project's memories, and no sessions.
    async fn reset(&self, commit: &str, cancel: &CancellationToken) -> Result<()> {
        // In the container, not here: a run could have left git hooks or
        // config behind, and they'd run on this machine. Ignored files (build
        // caches) stay, for both sides alike.
        let cmd = format!("git checkout --quiet --force --detach {} && git reset --quiet --hard && git clean -fdq -e .syl", shell_quote(commit));
        let out = self.container.exec(&cmd, Duration::from_secs(120), cancel).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        if !out.success() {
            bail!("couldn't go back to {commit}: {}", out.error_text().trim());
        }
        for d in ["memory", "sessions"] {
            let d = self.dir.join(".syl").join(d);
            if d.exists() {
                std::fs::remove_dir_all(&d)?;
            }
        }
        let dir = self.dir.join(".syl/memory");
        std::fs::create_dir_all(&dir)?;
        for m in &self.memories {
            std::fs::write(dir.join(format!("{}.md", m.key)), &m.raw)?;
        }
        self.store.approve(&self.memories)
    }

    pub async fn run(&self, task: &Task, commit: &str, memory: bool, cancel: &CancellationToken) -> Outcome {
        let start = std::time::Instant::now();
        let mut out = Outcome { subscription: self.provider == "chatgpt", ..Outcome::default() };
        let result = tokio::select! {
            r = tokio::time::timeout(self.timeout, self.attempt(task, commit, memory, cancel, &mut out)) => r,
            _ = cancel.cancelled() => Ok(Err(anyhow::anyhow!("stopped"))),
        };
        match result {
            Ok(Ok(passed)) => out.passed = passed,
            Ok(Err(e)) => out.broke = Some(format!("{e:#}")),
            // Too slow is a failure to do the task, not of the harness. What
            // it left running goes with the container.
            Err(_) => {
                let c = self.container.clone();
                let restarted = tokio::task::spawn_blocking(move || {
                    c.remove(false);
                    c.start_or_resume(false, &|m| eprintln!("{m}"))
                });
                if let Ok(Err(e)) = restarted.await {
                    eprintln!("[syl] couldn't restart the container: {e:#}");
                }
            }
        }
        out.seconds = start.elapsed().as_secs();
        out
    }

    async fn attempt(&self, task: &Task, commit: &str, memory: bool, cancel: &CancellationToken, out: &mut Outcome) -> Result<bool> {
        self.reset(commit, cancel).await?;
        let mut cmd = tokio::process::Command::new(&self.exe);
        cmd.args(["--output", "json", "--provider", &self.provider]);
        if !self.model.is_empty() {
            cmd.args(["--model", &self.model]);
        }
        if !memory {
            cmd.arg("--no-memory");
        }
        // The prompt on stdin, so none can be taken for an option.
        cmd.arg("-p").current_dir(&self.dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let mut child = cmd.spawn().context("couldn't start syl")?;
        {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child.stdin.take().context("no stdin")?;
            stdin.write_all(task.prompt.as_bytes()).await?;
        }
        let mut lines = BufReader::new(child.stdout.take().context("no stdout")?).lines();
        let mut errors = BufReader::new(child.stderr.take().context("no stderr")?).lines();
        // Drained alongside, or a chatty stderr would block the child.
        let last_error = tokio::spawn(async move {
            let mut last = String::new();
            while let Ok(Some(l)) = errors.next_line().await {
                if !l.trim().is_empty() {
                    last = l;
                }
            }
            last
        });
        while let Some(l) = lines.next_line().await? {
            count_event(&l, &self.model, out);
        }
        let status = child.wait().await?;
        // 2 is an answer cut off or declined: a result, if a poor one.
        if !matches!(status.code(), Some(0 | 2)) {
            bail!("syl ended with {status}: {}", last_error.await.unwrap_or_default());
        }
        let check = self.container.exec(&task.check, self.timeout, cancel).await;
        Ok(check.map_err(|e| anyhow::anyhow!("the check couldn't run: {e}"))?.success())
    }

    /// Remove the clone, its container and its approvals.
    pub fn clean_up(&self) {
        // Not its image: that is Syl's, shared with every project.
        self.container.remove(false);
        if let Err(e) = self.store.forget_approvals() {
            eprintln!("[syl] couldn't remove the scratch project's approvals: {e:#}");
        }
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("[syl] couldn't remove {}: {e}", self.dir.display());
        }
    }
}

/// `syl memory-eval`.
pub async fn run_eval(cli: &CliArgs) -> Result<i32> {
    use std::io::Write;
    let Some(file) = cli.positional.first() else { bail!("usage: syl memory-eval <tasks.toml> [--runs <n>] [--yes]") };
    let mut tasks = parse_tasks(&std::fs::read_to_string(file).with_context(|| file.clone())?).with_context(|| file.clone())?;
    if let Some(n) = cli.runs {
        tasks.runs = n;
    }
    let project = std::env::current_dir()?;
    let config = build_config(cli, &project.join(".syl"));
    let user_dir = config.user_dir;
    let billing = if config.provider == "chatgpt" { "This uses your ChatGPT plan." } else { "This uses your API key and costs money." };
    // Each task's start, fixed now: the scratch clone's HEAD moves.
    let mut commits = Vec::new();
    for t in &tasks.tasks {
        let out = std::process::Command::new("git").args(["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", t.commit)]).output()?;
        if !out.status.success() {
            bail!("task {:?}: no commit {:?} here", t.name, t.commit);
        }
        commits.push(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let count = MemoryStore::new(&project, user_dir.as_deref()).approved().len();
    let total = tasks.tasks.len() * tasks.runs * 2;
    println!(
        "{} task(s), {} time(s) each with memory ({count} memories) and without: {total} runs of the agent, each up to {} minutes. \
         {billing}",
        tasks.tasks.len(),
        tasks.runs,
        tasks.timeout_minutes
    );
    if count == 0 {
        println!("There are no memories, so both sides are nearly the same.");
    }
    if !cli.yes {
        print!("Go ahead? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Ok(1);
        }
    }
    let stamp = syl_core::session::new_session_id();
    let dir = std::env::temp_dir().join(format!("syl-memory-eval-{stamp}"));
    let timeout = Duration::from_secs(tasks.timeout_minutes.max(1) * 60);
    let scratch = match Scratch::new(&project, &dir, &std::env::current_exe()?, user_dir.as_deref(), timeout, cli, crate::headless::container_for) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stop.cancel();
        }
    });
    let results = project.join(".syl").join(format!("memory-eval-{stamp}.jsonl"));
    let runs = run_all(&tasks, &commits, &scratch, &cancel, &results).await;
    let c = scratch;
    let _ = tokio::task::spawn_blocking(move || c.clean_up()).await;
    println!("\n{}\n\nEvery run is in {}.", report(&runs?), results.display());
    Ok(if cancel.is_cancelled() { 130 } else { 0 })
}

/// Every run, one at a time, each written to `results` as it ends.
pub async fn run_all(tasks: &Tasks, commits: &[String], scratch: &Scratch, cancel: &CancellationToken, results: &Path) -> Result<Vec<Run>> {
    use std::io::Write;
    let c = scratch.container.clone();
    tokio::task::spawn_blocking(move || c.start_or_resume(false, &|m| eprintln!("{m}"))).await??;
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(results)?;
    let mut runs = Vec::new();
    for round in 0..tasks.runs {
        for (i, task) in tasks.tasks.iter().enumerate() {
            // Which side goes first alternates, so what warms up along the
            // way (build caches) favours neither.
            let first = (round + i) % 2 == 0;
            for memory in [first, !first] {
                if cancel.is_cancelled() {
                    return Ok(runs);
                }
                let o = scratch.run(task, &commits[i], memory, cancel).await;
                let word = match (&o.broke, o.passed) {
                    (Some(b), _) => format!("broke: {}", one_line(b, 120)),
                    (None, true) => "passed".into(),
                    (None, false) => "failed".into(),
                };
                let price = if o.subscription { "ChatGPT plan".to_string() } else { format!("${:.3}", o.cost_usd) };
                println!("{} · round {} · memory {} · {word} · {price} · {}s", task.name, round + 1, if memory { "on" } else { "off" }, o.seconds);
                writeln!(
                    log,
                    "{}",
                    json!({
                        "task": task.name, "commit": commits[i], "round": round + 1, "memory": memory, "passed": o.passed, "broke": o.broke,
                        "provider": scratch.provider, "cost_usd": (!o.subscription).then_some(o.cost_usd), "requests": o.requests, "memories_opened": o.opened, "seconds": o.seconds,
                        "input_tokens": o.usage.input_tokens, "output_tokens": o.usage.output_tokens,
                        "cache_read_tokens": o.usage.cache_read_tokens, "cache_write_tokens": o.usage.cache_write_tokens,
                    })
                )?;
                runs.push(Run { task: task.name.clone(), memory, round, outcome: o });
            }
        }
    }
    Ok(runs)
}
