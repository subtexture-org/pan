//! pand — the Pan daemon.
//!
//!   pand          run in the foreground; refuses if a pand is already up
//!   pand restart  kill EVERY pand on this machine, then run in the foreground
//!   pand start    the same as restart
//!   pand stop     kill EVERY pand on this machine and exit
//!   pand status   say whether one is running, and what it has been doing
//!   pand check-config [file]
//!                 read a config file and say whether pand would accept it
//!   pand rename-property <org/store> <from> <to>
//!                 with no pand running: give a Pan property its new name in
//!                 everything one store holds
//!   pand move-addresses <org/store>
//!                 with no pand running: rewrite one store's addresses to
//!                 begin with the squad and user its soul's .lex/repo.yml
//!                 names. The old graph store is removed once the new one
//!                 is in place.
//!   pand purge <org/store> [--rejected] [--dry-run]
//!                 with no pand running: empty the trash and write the graph
//!                 and indexes again so nothing removed leaves a trace in
//!                 the store's folder; with --rejected, first remove every
//!                 image marked rejected
//!   pand help     every command, what it needs and when to use it
//!
//! The full text a person reads is `HELP` below; keep the two in step.
//!
//! pand has no launchd job: a terminal starts pand and owns it. `stop` still
//! boots out the label below in case a plist with it is ever loaded.
//!
//! No flags. Everything else is in `~/.config/pan/config.yml` (stores,
//! default, port, model endpoints); a missing file means one store at `~/.pan`
//! and no model stages.
//!
//! "Every pand" means: the launchd job `ai.repolex.pand` is booted out so it
//! cannot respawn, then every process named pand (other than this one) gets
//! SIGTERM, then SIGKILL if it is still there five seconds later. Two pands
//! alive at once, one under launchd and one in a terminal, fight over the
//! same stores; start and stop must leave exactly one or zero.

use anyhow::Result;
use std::sync::Arc;

const LAUNCHD_LABEL: &str = "ai.repolex.pand";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {
            refuse_if_already_running();
            serve()
        }
        ["restart"] | ["start"] => {
            stop_all();
            serve()
        }
        ["stop"] => {
            stop_all();
            Ok(())
        }
        ["status"] => status(),
        ["daemon", "run"] => {
            refuse_if_already_running();
            serve()
        }
        ["daemon", "start"] => start_detached(),
        ["daemon", "stop"] => {
            stop_all();
            Ok(())
        }
        ["daemon", "restart"] => {
            stop_all();
            start_detached()
        }
        ["daemon", "status"] => status(),
        ["daemon", "status", "--json"] => status_json(),
        ["check-config"] => check_config(None),
        ["check-config", file] => check_config(Some(file)),
        ["config-toml", file] => {
            let raw = std::fs::read_to_string(file)?;
            print!("{}", pan::daemon::config::yaml_as_toml(&raw)?);
            Ok(())
        }
        ["move-addresses", store] => move_addresses(store),
        ["purge", store, flags @ ..] if flags.iter().all(|f| *f == "--rejected" || *f == "--dry-run") => {
            purge(store, flags.contains(&"--rejected"), flags.contains(&"--dry-run"))
        }
        ["rename-property", store, from, to] => rename_property(store, from, to),
        ["help"] | ["--help"] | ["-h"] => {
            println!("{}", help());
            Ok(())
        }
        _ => {
            eprintln!("pand does not know that command.\n\n{}", help());
            std::process::exit(2);
        }
    }
}

/// What `pand help` prints: every command, what it needs, what it does and
/// when to reach for it.
fn help() -> String {
    format!(
        "pand {version}: the Pan daemon. It serves every Pan store on this machine over HTTP\n\
         and runs the model stages (captions, embeddings, faces and the rest) on new images.\n\
         \n\
         There are no flags. Everything pand can be told is in its config file:\n  \
           {config}\n\
         That file lists the stores, the default store, the port and the model endpoints.\n\
         With no config file pand serves one store at ~/.pan and runs no model stages.\n\
         \n\
         Every URL pand answers begins /pan, then the store: /pan/{{org}}/{{store}}/...\n\
         A soul's store is squad/username (mysquad/alice), from the `squad:` and\n\
         `username:` lines in the soul's .lex/repo.yml. Any other store is a folder whose\n\
         own pan.yml says `org:` and `storage_id:`; each is `default` when not written, so\n\
         a Pan set up on its own serves default/default. Every command takes that same\n\
         org/store. `pan store list` lists them; `pan store add` sets one up.\n\
         \n\
         COMMANDS\n\
         \n  \
           pand\n      \
               Start pand in this terminal and keep it running here until ctrl-c.\n      \
               Takes nothing. If a pand is already running it starts nothing, says\n      \
               which process that is, and exits.\n      \
               Use it to start pand when none is running.\n\
         \n  \
           pand restart\n      \
               Stop every pand on this machine, then start this build in this terminal.\n      \
               Takes nothing. Each running pand is asked to stop and given five seconds\n      \
               to finish what it is writing before it is killed.\n      \
               Use it after installing a new build, or after changing the config file.\n\
         \n  \
           pand start\n      \
               Exactly the same as `pand restart`.\n\
         \n  \
           pand stop\n      \
               Stop every pand on this machine and start nothing. Takes nothing.\n      \
               Use it before `pand move-addresses`, or to take every store offline.\n\
         \n  \
           pand daemon run | start | stop | restart | status [--json]\n      \
               The same five verbs every daemon of the Subtexture stack takes.\n      \
               `run` is `pand` alone: in this terminal, until ctrl-c.\n      \
               `start` starts pand in the background and returns once it answers;\n      \
               when one is already answering it does nothing.\n      \
               `stop` is `pand stop`. `restart` stops every pand, then starts one in\n      \
               the background. `status` is `pand status`; with --json it prints the\n      \
               health answer as JSON and exits 1 when no pand answers.\n      \
               `pan daemon ...` does the same.\n\
         \n  \
           pand status\n      \
               Say whether a pand is running, its version, how long it has been up, and\n      \
               for each store how many images it holds and how far each model stage has\n      \
               got. Takes nothing and changes nothing.\n      \
               Use it to see whether pand is up and whether it is still working through\n      \
               new images.\n\
         \n  \
           pand check-config [file]\n      \
               Read a config file and say whether pand would accept it: how many stores,\n      \
               which port, which model stages are on. A mistake is reported with the\n      \
               line it is on. Changes nothing, and works whether or not pand is running.\n      \
               [file] is the path of a config file to check; without it, the config\n      \
               file named above is checked.\n      \
               Use it after editing the config and before `pand restart`.\n\
         \n  \
           pand config-toml <file>\n      \
               Print a YAML config file as the same settings in TOML. Changes nothing.\n      \
               Comments are not carried over. Use it once, to move from config.yml to\n      \
               config.toml: save the output as config.toml in the same folder (or in\n      \
               the Subtexture folder, pan/config.toml), check it with\n      \
               `pand check-config <that file>`, then move config.yml away.\n\
         \n  \
           pand rename-property <org/store> <from> <to>\n      \
               Give one of Pan's properties its new name in everything one store holds:\n      \
               the graph, the record files, and the XMP inside each image and video.\n      \
               <from> and <to> are the names without pan:, for example\n      \
               pand rename-property mysquad/alice model enrichmentModel.\n      \
               pand must be stopped first; this command refuses to run beside one.\n      \
               Only the name changes. Stopped part way, the store does not open until\n      \
               the same command has been run again to the end.\n\
         \n  \
           pand move-addresses <org/store>\n      \
               Rewrite every address in one store so it begins with the squad and user\n      \
               that the soul's .lex/repo.yml names, for example\n      \
               https://subtexture.org/mysquad/alice/pan/Image/abcd2345.\n      \
               <org/store> names the store, for example mysquad/alice.\n      \
               pand must be stopped first; this command refuses to run beside one.\n      \
               It builds a new graph store beside the old one, checks that the two hold\n      \
               the same number of statements, rewrites the store's record files, and\n      \
               only then puts the new graph store in place. No image or video file is\n      \
               touched. Once the new graph store is in place the old one is removed.\n      \
               A store whose addresses are already right is left alone, and the command\n      \
               says so. If it is interrupted, pand will not open that store until the\n      \
               same command is run again, which finishes the job.\n      \
               Use it once per store, when pand's start-up log says that a store's\n      \
               addresses do not begin where its .lex/repo.yml says they should.\n\
         \n  \
           pand purge <org/store> [--rejected] [--dry-run]\n      \
               Remove for good what a store no longer holds, so that no trace of it is\n      \
               left anywhere in the store's folder. Use it before a folder is published.\n      \
               pand must be stopped first; this command refuses to run beside one.\n      \
               It empties the whole trash, removes anything in _ignore/ Pan does not use\n      \
               (such as the copy of the graph a move of addresses kept), copies the graph\n      \
               into a new graph store that replaces the old one, and writes every search\n      \
               index again. With --rejected it first removes every image and video\n      \
               marked rejected (pan:isRejected true): their files, any other file named\n      \
               with their ids, their statements and their vectors.\n      \
               Then it reads every statement and every file left for the ids, addresses\n      \
               and hashes of what was removed, and fails loudly if any is found.\n      \
               With --dry-run it only says what would be removed. Without, it says the\n      \
               same and asks before it starts; it runs only at a terminal.\n      \
               There is no undo. Outside the store's folder nothing is touched.\n\
         \n  \
           pand help\n      \
               Print this. `pand --help` and `pand -h` do the same.\n\
         \n\
         The command for working with what is inside a store (putting images in, queries,\n\
         sets, the trash) is `pan`, which talks to a running pand. Run `pan` alone for its help.",
        version = env!("CARGO_PKG_VERSION"),
        config = pan::daemon::config::config_file().display()
    )
}

/// Every pand process on this machine except this one.
fn other_pands() -> Vec<u32> {
    let me = std::process::id();
    std::process::Command::new("pgrep")
        .args(["-x", "pand"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok())
                .filter(|p| *p != me)
                .collect()
        })
        .unwrap_or_default()
}

/// Say so and stop, rather than letting the store layer fail on a lock file
/// somebody has to recognise. Two pands cannot share a
/// store: the first one to open it holds the lock until it exits, so the
/// second gets "Resource temporarily unavailable" on a path deep inside a
/// repository, which says nothing about the actual problem.
fn refuse_if_already_running() {
    let pids = other_pands();
    if pids.is_empty() {
        return;
    }
    let who = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("pand is already running (pid {who}).");
    if let Some((version, up)) = running_version_and_uptime() {
        eprintln!("  it is answering, version {version}, up {up}.");
    } else {
        eprintln!("  it is not answering on its port, so it may be wedged.");
    }
    eprintln!("  pand restart   stop it and run this build here");
    eprintln!("  pand stop      stop it and leave nothing running");
    eprintln!("  pand status    what it is doing right now");
    std::process::exit(1);
}

/// The running daemon's version and how long it has been up, when it answers.
fn running_version_and_uptime() -> Option<(String, String)> {
    let cfg = pan::daemon::config::DaemonConfig::load().ok()?;
    let h: serde_json::Value = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?
        .get(format!("{}/pan/health", cfg.base_url()))
        .send()
        .ok()?
        .json()
        .ok()?;
    let secs = h["uptime_secs"].as_u64().unwrap_or(0);
    Some((
        h["version"].as_str().unwrap_or("?").to_string(),
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    ))
}

fn serve() -> Result<()> {
    use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

    // Every line goes two places: the terminal that started pand, and
    // ~/.pan/logs/pand.log (appended across starts), so the log outlives
    // the terminal that owns the process.
    let log_dir = pan::daemon::config::default_store_dir().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("pand.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=info".into());
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(
            fmt::layer()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file)),
        )
        .init();
    tracing::info!(log = %log_path.display(), "pand logging here as well as to this terminal");

    let cfg = pan::daemon::config::DaemonConfig::load()?;
    tracing::info!(config = %cfg.path.display(), stores = cfg.stores.len(), stages = cfg.models.len(), "pand starting");
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg)?);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(pan::daemon::http::serve(daemon))
}

/// Is pand running, and is it making model calls? Plain words, exit 0 when it
/// is running and answering, 1 otherwise — so a script can ask too.
/// What pand's health route answers, or None when no pand answers.
fn health() -> Option<serde_json::Value> {
    let cfg = pan::daemon::config::DaemonConfig::load().ok()?;
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .ok()?
        .get(format!("{}/pan/health", cfg.base_url()))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json::<serde_json::Value>())
        .ok()
}

/// `pand daemon status --json`: the health answer as it is, for a program to
/// read. Exits 1 with `{"running": false}` when no pand answers.
fn status_json() -> Result<()> {
    match health() {
        Some(h) => {
            println!("{}", serde_json::to_string_pretty(&h)?);
            Ok(())
        }
        None => {
            println!("{{\"running\": false}}");
            std::process::exit(1);
        }
    }
}

/// How long `pand daemon start` waits for the new pand to answer. Opening a
/// large store takes a while, and pand answers only once every store is open.
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Where a detached pand's terminal output goes: the stack's log folder on a
/// Subtexture machine, Pan's own otherwise. pand's log proper is written by
/// pand itself; this file catches what a crash prints.
fn detached_output_file() -> std::path::PathBuf {
    match tessera::SubtexturePaths::from_env() {
        Ok(paths) if paths.is_subtexture_installed() => paths.log_file("pand"),
        _ => pan::daemon::config::config_dir().join("logs").join("pand.out"),
    }
}

/// `pand daemon start`: start pand in the background and return once it
/// answers. Does nothing when one is already answering.
fn start_detached() -> Result<()> {
    use std::os::unix::process::CommandExt;
    if let Some(h) = health() {
        println!("pand is already running (pid {})", h["pid"].as_u64().unwrap_or(0));
        return Ok(());
    }
    refuse_if_already_running();
    let out_path = detached_output_file();
    if let Some(dir) = out_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::OpenOptions::new().create(true).append(true).open(&out_path)?;
    // Its own process group, so closing this terminal does not take it down.
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0)
        .spawn()?;
    let began = std::time::Instant::now();
    while began.elapsed() < START_WAIT {
        if let Some(h) = health() {
            println!("pand started (pid {})", h["pid"].as_u64().unwrap_or(0));
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            eprintln!("pand stopped while starting ({status}). What it printed is in {}", out_path.display());
            std::process::exit(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    eprintln!(
        "pand has not answered after {} seconds. It is still starting (pid {}); what it prints is in {}",
        START_WAIT.as_secs(),
        child.id(),
        out_path.display()
    );
    std::process::exit(1);
}

fn status() -> Result<()> {
    let cfg = pan::daemon::config::DaemonConfig::load()?;
    let url = format!("{}/pan/health", cfg.base_url());
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()?;
    let pids: Vec<String> = other_pands().iter().map(|p| p.to_string()).collect();
    match client
        .get(&url)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json::<serde_json::Value>())
    {
        Ok(h) => {
            let up = h["uptime_secs"].as_u64().unwrap_or(0);
            let stages: Vec<String> = h["stages"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or("?")))
                        .collect()
                })
                .unwrap_or_default();
            println!(
                "pand is RUNNING — pid {}, up {}h {:02}m {:02}s, version {}",
                h["pid"].as_u64().unwrap_or(0),
                up / 3600,
                (up % 3600) / 60,
                up % 60,
                h["version"].as_str().unwrap_or("?")
            );
            println!(
                "  serving {} for {} store(s), default {}",
                cfg.base_url(),
                h["stores"].as_array().map(|a| a.len()).unwrap_or(0),
                h["default"].as_str().unwrap_or("?")
            );
            println!(
                "  since start: {} image(s) stored, {} model call(s) made",
                h["images_stored"].as_u64().unwrap_or(0),
                h["model_calls"].as_u64().unwrap_or(0)
            );
            if let Some(rows) = h["counts"].as_array() {
                println!(
                    "  {:<24} {:>7} {:>7} {:>8} {:>7} {:>6} {:>7}",
                    "store", "images", "thumbs", "captions", "embeds", "poses", "regions"
                );
                for r in rows {
                    let g = |k: &str| r[k].as_u64().unwrap_or(0);
                    println!(
                        "  {:<24} {:>7} {:>7} {:>8} {:>7} {:>6} {:>7}",
                        r["store"].as_str().unwrap_or("?"),
                        g("images"),
                        g("thumbnails"),
                        g("captions"),
                        g("embeddings"),
                        g("poses"),
                        g("regions")
                    );
                }
            }
            if stages.is_empty() {
                println!("  model stages: none configured (ingest only)");
            } else {
                println!("  model stages: {}", stages.join("; "));
            }
            println!(
                "  log: {}",
                pan::daemon::config::default_store_dir()
                    .join("logs")
                    .join("pand.log")
                    .display()
            );
            if pids.len() > 1 {
                println!(
                    "  WARNING: {} pand processes exist ({}); `pand stop` kills them all",
                    pids.len(),
                    pids.join(", ")
                );
            }
            Ok(())
        }
        Err(_) if pids.is_empty() => {
            println!("pand is NOT running (nothing answers on {} and no pand process exists). Start it with: pand", cfg.base_url());
            std::process::exit(1);
        }
        Err(e) => {
            println!(
                "pand is NOT answering on {} but a pand process exists (pid {}): {e}\n  `pand stop` kills it; then `pand`",
                cfg.base_url(),
                pids.join(", ")
            );
            std::process::exit(1);
        }
    }
}

/// Kill every other pand on this machine. Prints what it did, in plain words.
fn stop_all() {
    use std::process::Command;

    // 1. The launchd job, so it cannot respawn what we are about to kill.
    let uid = unsafe { libc_getuid() };
    let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
    let out = Command::new("launchctl")
        .args(["bootout", &target])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            eprintln!("pand stop: launchd job {LAUNCHD_LABEL} booted out (it will not respawn)")
        }
        Ok(_) => eprintln!("pand stop: no launchd job {LAUNCHD_LABEL} was loaded"),
        Err(e) => eprintln!("pand stop: could not run launchctl: {e}"),
    }

    // 2. Every process named pand, except this one.
    let pids = other_pands;
    let first = pids();
    if first.is_empty() {
        eprintln!("pand stop: no other pand process was running");
        return;
    }
    for p in &first {
        let _ = Command::new("kill")
            .args(["-TERM", &p.to_string()])
            .status();
    }
    eprintln!("pand stop: sent SIGTERM to pand process(es) {:?}", first);
    for _ in 0..50 {
        if pids().is_empty() {
            eprintln!("pand stop: all pand processes have exited");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let left = pids();
    for p in &left {
        let _ = Command::new("kill")
            .args(["-KILL", &p.to_string()])
            .status();
    }
    eprintln!("pand stop: {:?} did not exit in 5 s; sent SIGKILL", left);
    std::thread::sleep(std::time::Duration::from_millis(200));
    let still = pids();
    if still.is_empty() {
        eprintln!("pand stop: all pand processes have exited");
    } else {
        eprintln!(
            "pand stop: STILL RUNNING after SIGKILL: {:?} — check `ps -p {}`",
            still,
            still
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
    }
}

extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

/// Run the start-time loader over a config file without starting anything,
/// so an editor can check a file before it replaces the live one. Prompt
/// names are looked up in the real prompts folder, so
/// a candidate written anywhere checks the same as the live file would.
/// Prints what passed and exits 0, or the loader's own message and exits 1.
fn check_config(file: Option<&str>) -> Result<()> {
    let live = pan::daemon::config::config_file();
    let dir = live.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let path = match file {
        Some(f) => std::path::PathBuf::from(f),
        None => live.clone(),
    };
    if !path.exists() {
        eprintln!("{}: no such file", path.display());
        std::process::exit(1);
    }
    match pan::daemon::config::DaemonConfig::load_from_with(
        &path,
        Some(&dir.join("prompts")),
        false,
    ) {
        Ok(cfg) => {
            let on: Vec<String> = cfg
                .active_models()
                .map(|(stage, ep)| format!("{stage} ({})", ep.model))
                .collect();
            println!(
                "ok: {} — {} store(s), port {}, passes on: {}",
                path.display(),
                cfg.stores.len(),
                cfg.port,
                if on.is_empty() {
                    "none".to_string()
                } else {
                    on.join(", ")
                }
            );
            Ok(())
        }
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
    }
}

/// `pand rename-property <store-id> <from> <to>`: give one of Pan's own
/// properties its new name in everything one store holds. Runs only while no
/// pand is up; the store's lock is taken for the length of the rename.
fn rename_property(store_id: &str, from: &str, to: &str) -> Result<()> {
    refuse_if_already_running();
    let cfg = pan::daemon::config::DaemonConfig::load()?;
    let entries = pan::daemon::registry::resolve_all(&cfg.stores)?;
    let Some(entry) = entries.iter().find(|e| e.id == store_id) else {
        let known: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        anyhow::bail!("there is no store named {store_id}. A store is named org/store, for a soul squad/username; the stores in the config are: {}", known.join(", "));
    };
    let layout = pan::layout::PanLayout::resolve(&entry.root, cfg.media_root_for(&entry.id).as_deref());
    println!("{store_id} at {}: renaming pan:{from} to pan:{to}", entry.root.display());
    let started = std::time::Instant::now();
    let r = pan::rename::rename_property(&layout, from, to, &|line| println!("  {line}"))?;
    println!(
        "{store_id}: renamed in {:.0?}. {} statements, {} of {} .nq files, {} of {} media files.",
        started.elapsed(),
        r.statements,
        r.record_files,
        r.record_files_seen,
        r.media_files,
        r.media_files_seen
    );
    Ok(())
}

/// `pand move-addresses <store-id>`: move one store's addresses to the root
/// its soul's `.lex/repo.yml` declares. Runs only while no pand is up; the
/// store's lock is taken for the length of the move.
fn move_addresses(store_id: &str) -> Result<()> {
    refuse_if_already_running();
    let cfg = pan::daemon::config::DaemonConfig::load()?;
    let entries = pan::daemon::registry::resolve_all(&cfg.stores)?;
    let Some(entry) = entries.iter().find(|e| e.id == store_id) else {
        let known: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        anyhow::bail!("there is no store named {store_id}. A store is named org/store, for a soul squad/username; the stores in the config are: {}", known.join(", "));
    };
    let layout = pan::layout::PanLayout::resolve(&entry.root, cfg.media_root_for(&entry.id).as_deref());
    let declared = pan::address::declared_at(&entry.root)?.addresses;
    let Some(stored) = pan::migrate::stored_root(&layout)? else {
        println!("{store_id}: nothing is stored yet; it will open under {}", declared.root());
        return Ok(());
    };
    if stored == declared.root() {
        println!("{store_id}: its addresses already begin with {stored}; nothing to move");
        return Ok(());
    }
    println!("{store_id} at {}: moving addresses from {stored} to {}", entry.root.display(), declared.root());
    let started = std::time::Instant::now();
    let r = pan::migrate::move_addresses(&layout, &stored, declared.root(), &|line| println!("  {line}"))?;
    println!(
        "{store_id}: moved in {:.0?}. {} statements ({} rewritten), {} files rewritten, {} files needed nothing. The old graph store is removed.",
        started.elapsed(),
        r.statements,
        r.statements_changed,
        r.files_rewritten,
        r.files_unchanged
    );
    Ok(())
}

/// `pand purge <store-id> [--rejected] [--dry-run]`: empty the trash and
/// write the graph and indexes again so nothing removed leaves a trace in the
/// store's folder; with `--rejected`, remove every media object marked
/// rejected first. Runs only while no pand is up, and asks at a terminal
/// before it starts.
fn purge(store_id: &str, rejected: bool, dry_run: bool) -> Result<()> {
    use std::io::{IsTerminal, Write};
    refuse_if_already_running();
    let cfg = pan::daemon::config::DaemonConfig::load()?;
    let entries = pan::daemon::registry::resolve_all(&cfg.stores)?;
    let Some(entry) = entries.iter().find(|e| e.id == store_id) else {
        let known: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        anyhow::bail!("there is no store named {store_id}. The stores pand serves are: {}", known.join(", "));
    };
    let media_root = cfg.media_root_for(&entry.id);
    let open = || pan::Pan::open_with(&entry.root, &entry.id, media_root.as_deref());
    let store = open()?;
    let plan = if rejected { store.purge_plan_rejected()? } else { store.purge_plan(&[])? };
    let gb = |b: u64| b as f64 / 1e9;
    println!("{store_id} at {}", entry.root.display());
    if rejected {
        println!("  {} media marked rejected", plan.ids.len());
    }
    println!("  {} files, {:.2} GB ({} of them named with an id but not in the graph)", plan.files.len(), gb(plan.bytes), plan.stray);
    println!("  {} statements ({} of them pointing at the media from elsewhere)", plan.statements.len(), plan.incoming);
    println!("  {} vectors, across {} search indexes that will all be written again", plan.vectors, plan.indexes.len());
    println!("  trash: {} items, {:.2} GB, all removed", plan.trash.len(), gb(plan.trash_bytes));
    if plan.leftovers.is_empty() {
        println!("  nothing else in _ignore/ to remove");
    } else {
        println!("  also removed, as Pan does not use them ({:.2} GB):", gb(plan.leftover_bytes));
        for p in &plan.leftovers {
            println!("    {}", p.display());
        }
    }
    if dry_run {
        println!("dry run: nothing was changed.");
        return Ok(());
    }
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        anyhow::bail!("a purge cannot be undone, so it asks first, and this is not a terminal. Run it at a terminal; nothing was changed.");
    }
    print!("This cannot be undone. Type purge to go ahead: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != "purge" {
        println!("nothing was changed.");
        return Ok(());
    }
    let started = std::time::Instant::now();
    let r = pan::purge::purge(store, &plan, &open, &|line| println!("  {line}"))?;
    println!(
        "{store_id}: purged in {:.0?}; {} media removed. {} files ({:.2} GB) removed; graph {} -> {} statements; \
         {} indexes written again; {} trash items and {} leftovers removed.",
        started.elapsed(),
        r.purged,
        r.files,
        gb(r.bytes),
        r.statements_before,
        r.statements_after,
        r.indexes.len(),
        r.trash,
        r.leftovers
    );
    println!(
        "check: {} statements and {} files ({:.1} GB) read; no trace of what was removed found.",
        r.check.statements,
        r.check.files,
        gb(r.check.bytes)
    );
    Ok(())
}
